use std::time::Instant;
use super::*;

pub(super) fn resolve_module_attributed_dynamic_deps(graph: &DependencyGraph, record: &mut CachedTestRecord) {
    if !record
        .dynamic_dependencies
        .iter()
        .any(|d| d.starts_with("__tctx_mod_dep__:"))
    {
        return;
    }
    let trans_deps: std::collections::HashSet<&str> = graph
        .transitive_dep_ids_for_test
        .get(&record.test_file)
        .map(|ids| {
            ids.iter()
                .filter_map(|&id| graph.file_index_to_path.get(id as usize).map(String::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut resolved = BTreeSet::new();
    for entry in std::mem::take(&mut record.dynamic_dependencies) {
        if let Some(rest) = entry.strip_prefix("__tctx_mod_dep__:") {
            if let Some((mod_rel, data_rel)) = rest.split_once("::")
                && trans_deps.contains(mod_rel)
            {
                resolved.insert(data_rel.to_string());
            }
        } else {
            resolved.insert(entry);
        }
    }
    record.dynamic_dependencies = resolved.into_iter().collect();
}

/// Returns `(modified_during_run, has_untrackable_dep)`:
/// - `modified_during_run`: a newly discovered tracked runtime dep was modified at/after run start;
/// - `has_untrackable_dep`: a captured runtime dep could not be indexed (missing/oversized/excluded),
///   so caching this run would miss future creation or edits of that path.
pub(super) fn classify_runtime_deps_stability(
    guard: &RootState,
    record: &CachedTestRecord,
    prev_known: &BTreeSet<String>,
) -> (bool, bool) {
    let run_start_i64 = i64::try_from(record.started_unix_ms).unwrap_or(i64::MAX);
    let mut modified_during_run = false;
    let mut has_untrackable = false;
    for dep in &record.dynamic_dependencies {
        let Some(node) = guard.graph.files.get(dep) else {
            has_untrackable = true;
            continue;
        };
        if !prev_known.contains(dep) {
            let mtime_ms = node.stamp.map(|st| {
                st.mtime_sec
                    .saturating_mul(1000)
                    .saturating_add(st.mtime_nsec / 1_000_000)
            });
            // Reuse cached `FileStamp` inode `ctime` directly (no extra disk `stat` under `RootState` lock)
            // so writes with preserved or backdated `mtime` are still detected as mid-run edits.
            let ctime_ms = node.stamp.map(|st| {
                st.ctime_sec
                    .saturating_mul(1000)
                    .saturating_add(st.ctime_nsec / 1_000_000)
            });
            if mtime_ms.is_none_or(|m| m >= run_start_i64)
                || ctime_ms.is_some_and(|c| c >= run_start_i64)
            {
                modified_during_run = true;
            }
        }
    }
    (modified_during_run, has_untrackable)
}

pub(super) fn authorized_clippy_fix_crates(
    root: &Path,
    norm_targets: &[String],
    all_files: &BTreeMap<String, crate::ast_graph::FileNode>,
) -> BTreeSet<String> {
    let mut all_crates = BTreeSet::new();
    for k in all_files.keys() {
        if k.ends_with(".rs") {
            all_crates.insert(rust_crate_dir_on_disk(root, k));
        }
    }
    let mut authorized = BTreeSet::new();
    if all_crates.is_empty() {
        return authorized;
    }
    for raw in norm_targets {
        if raw.contains("::") {
            continue;
        }
        let trimmed = raw.trim().replace('\\', "/");
        if trimmed == "." || trimmed == "./" {
            return all_crates;
        }
        let norm = trimmed.trim_start_matches("./").trim_end_matches('/');
        if norm.is_empty() {
            continue;
        }
        // Individual files (e.g. `app.py`, `src/lib.rs`, `foo.ts`) never authorize crate-wide clippy --fix.
        if !root.join(norm).is_dir() {
            continue;
        }
        let prefix = format!("{norm}/");
        for crate_dir in &all_crates {
            if crate_dir == norm || crate_dir.starts_with(&prefix) {
                authorized.insert(crate_dir.clone());
            }
        }
    }
    authorized
}

pub(super) fn execute_ruff_check(
    spec: &Spec,
    rel_files: &[String],
    fix: bool,
) -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
    execute_ruff_check_tracked(spec, rel_files, fix, None)
}

pub(super) fn execute_ruff_check_tracked(
    spec: &Spec,
    rel_files: &[String],
    fix: bool,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
) -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let mut checked: BTreeSet<String> = BTreeSet::new();
    if rel_files.is_empty() {
        return (by_file, checked);
    }
    let py_files: Vec<String> = rel_files
        .iter()
        .filter(|f| f.ends_with(".py"))
        .cloned()
        .collect();
    let fe_files: Vec<String> = rel_files
        .iter()
        .filter(|f| crate::ast_graph::is_frontend_source_path(f))
        .cloned()
        .collect();
    let rs_files: Vec<String> = rel_files
        .iter()
        .filter(|f| f.ends_with(".rs"))
        .cloned()
        .collect();

    let active_langs = usize::from(!py_files.is_empty())
        + usize::from(!fe_files.is_empty())
        + usize::from(!rs_files.is_empty());

    let run_py = || -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
        let mut out = BTreeMap::new();
        let mut ok_files = BTreeSet::new();
        if py_files.is_empty() {
            return (out, ok_files);
        }
        let Some(ruff_cmd) = spec.effective_ruff_cmd() else {
            // Ruff not configured/installed in workspace; mark clean so we don't repeatedly re-probe.
            ok_files.extend(py_files.iter().cloned());
            return (out, ok_files);
        };
        let Some((program, base_args)) = ruff_cmd.split_first() else {
            ok_files.extend(py_files.iter().cloned());
            return (out, ok_files);
        };
        let mut command = Command::new(program);
        command.current_dir(&spec.root);
        command.args(base_args);
        command.arg("check");
        if fix {
            command.arg("--fix");
        }
        command.arg("--output-format=json");
        if let Ok(cache_dir) = crate::catalog::cache_dir() {
            command
                .arg("--cache-dir")
                .arg(cache_dir.join("ruff-cache"));
        }
        for f in &py_files {
            command.arg(f);
        }
        if let Ok(output) = run_command_with_timeout_tracked(
            &mut command,
            Duration::from_secs(15),
            2 * 1024 * 1024,
            None,
            active_pgids,
        ) && !output.timed_out
            && !output.cancelled
            && matches!(output.status.code(), Some(0 | 1))
            && serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout).is_ok()
        {
            out.extend(parse_ruff_json_output(
                &output.stdout,
                &spec.root,
                &py_files,
            ));
            ok_files.extend(py_files.iter().cloned());
        }
        (out, ok_files)
    };

    let run_fe = || -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
        if fe_files.is_empty() {
            return (BTreeMap::new(), BTreeSet::new());
        }
        let (mut out, mut ok_files, fallback_files) =
            execute_eslint_check(spec, &fe_files, fix, active_pgids);
        if !fallback_files.is_empty() {
            let (biome_out, biome_ok) =
                execute_biome_check(spec, &fallback_files, fix, active_pgids);
            out.extend(biome_out);
            ok_files.extend(biome_ok);
        }
        (out, ok_files)
    };

    let run_rs = || -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
        if rs_files.is_empty() {
            return (BTreeMap::new(), BTreeSet::new());
        }
        if !fix
            && crate::pressure::adaptive_enabled()
            && crate::pressure::current_pressure_level() == crate::pressure::PressureLevel::Critical
        {
            return (BTreeMap::new(), BTreeSet::new());
        }
        execute_clippy_check(spec, &rs_files, fix, active_pgids)
    };

    if active_langs > 1 && crate::pressure::effective_parallel_workers(active_langs) > 1 {
        let active_lane = crate::runner::cargo_lanes::current_cargo_lane();
        let ((py_res, py_ok), (fe_res, fe_ok), (rs_res, rs_ok)) = std::thread::scope(|scope| {
            let py_h = scope.spawn(run_py);
            let fe_h = scope.spawn(run_fe);
            let rs_h = scope.spawn(move || {
                let _lane_guard = crate::runner::cargo_lanes::CargoLaneGuard::enter(active_lane);
                run_rs()
            });
            (
                py_h.join().unwrap_or_default(),
                fe_h.join().unwrap_or_default(),
                rs_h.join().unwrap_or_default(),
            )
        });
        by_file.extend(py_res);
        by_file.extend(fe_res);
        by_file.extend(rs_res);
        checked.extend(py_ok);
        checked.extend(fe_ok);
        checked.extend(rs_ok);
    } else {
        let (py_res, py_ok) = run_py();
        let (fe_res, fe_ok) = run_fe();
        let (rs_res, rs_ok) = run_rs();
        by_file.extend(py_res);
        by_file.extend(fe_res);
        by_file.extend(rs_res);
        checked.extend(py_ok);
        checked.extend(fe_ok);
        checked.extend(rs_ok);
    }

    (by_file, checked)
}

pub(super) fn ensure_node_dir_in_path(command: &mut Command) {
    let node_bin = crate::catalog::detect_node_bin();
    let node_path = Path::new(&node_bin);
    let Some(node_dir) = node_path.parent() else {
        return;
    };
    if node_dir.as_os_str().is_empty() || !node_dir.is_dir() {
        return;
    }
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&current).collect();
    if !dirs.iter().any(|d| d == node_dir) {
        dirs.insert(0, node_dir.to_path_buf());
        if let Ok(joined) = std::env::join_paths(dirs) {
            command.env("PATH", joined);
        }
    }
}

fn auto_discovered_named_subdir_targets(
    workdir: &Path,
    subdir: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let dir = workdir.join(subdir);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_file()
            && p.extension().and_then(|e| e.to_str()) == Some("rs")
            && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
        {
            out.push((format!("{subdir}/{stem}.rs"), stem.to_string()));
        } else if p.is_dir()
            && p.join("main.rs").is_file()
            && let Some(stem) = p.file_name().and_then(|s| s.to_str())
        {
            out.push((format!("{subdir}/{stem}/main.rs"), stem.to_string()));
        }
    }
    out.sort();
    out
}

/// Maps the modified/requested `.rs` files in a single crate to the minimal set of Cargo target
/// flags (`--lib`, `--bin <name>`, `--test <name>`, `--example <name>`, `--bench <name>`) so
/// `cargo clippy` NEVER compiles unrelated binaries, integration tests, examples, or benches.
/// Returns `None` when every targeted file belongs exclusively to targets whose `required-features`
/// are unsatisfied by default features (so clippy can safely skip rather than widen to `--all-targets`).
fn matches_auto_subdir_target_root(workdir: &Path, subdir: &str, rel_in: &str) -> Option<String> {
    let sub_rel = rel_in.strip_prefix(&format!("{subdir}/"))?;
    let name = rust_bin_name_from_bin_rel(sub_rel)?;
    let flat = format!("{subdir}/{name}.rs");
    let nested = format!("{subdir}/{name}/main.rs");
    if (rel_in == flat && workdir.join(&flat).is_file())
        || ((rel_in == nested || rel_in.starts_with(&format!("{subdir}/{name}/")))
            && workdir.join(&nested).is_file())
    {
        Some(name)
    } else {
        None
    }
}

pub(super) fn resolve_clippy_target_args_for_files(
    workdir: &Path,
    crate_dir: &str,
    group_files: &[String],
) -> Option<Vec<String>> {
    if group_files.is_empty() { return None; }
    let manifest = parse_cargo_manifest_targets(workdir);
    let mut mod_cache = CrateModTreeCache::default();
    let mut target_tree_cache: std::collections::HashMap<String, BTreeSet<String>> = std::collections::HashMap::new();
    let mut tree_contains = |root_rel: &str, needle: &str| -> bool {
        let tree = target_tree_cache
            .entry(root_rel.to_string())
            .or_insert_with(|| collect_rust_target_tree_files(workdir, root_rel, false).into_iter().collect());
        tree.contains(needle)
    };
    let bin_is_eligible = |bn: &str| manifest.custom_bin_required_features.get(bn).is_none_or(|rf| cargo_required_features_satisfied(workdir, rf, &[]));
    let test_is_eligible = |tn: &str| manifest.custom_test_required_features.get(tn).is_none_or(|rf| cargo_required_features_satisfied(workdir, rf, &[]));
    let example_is_eligible = |en: &str| manifest.custom_example_required_features.get(en).is_none_or(|rf| cargo_required_features_satisfied(workdir, rf, &[]));
    let bench_is_eligible = |bn: &str| manifest.custom_bench_required_features.get(bn).is_none_or(|rf| cargo_required_features_satisfied(workdir, rf, &[]));

    let (mut need_lib, mut need_all_bins, mut need_build_script, mut fallback_all_targets, mut saw_ineligible) = (false, false, false, false, false);
    let (mut specific_bins, mut specific_tests, mut specific_examples, mut specific_benches) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new(), BTreeSet::new());

    for f in group_files {
        let rel_in = rel_path_in_crate(crate_dir, f);
        if manifest.build_script.as_deref() == Some(rel_in) { need_build_script = true; continue; }
        let mut matched = false;
        if manifest.lib_path.as_deref() == Some(rel_in) { need_lib = true; matched = true; }
        if let Some(names) = manifest.custom_bins.get(rel_in) {
            for bn in names { if bin_is_eligible(bn) { specific_bins.insert(bn.clone()); } else { saw_ineligible = true; } }
            matched = true;
        }
        if let Some(names) = manifest.custom_tests.get(rel_in) {
            for tn in names { if test_is_eligible(tn) { specific_tests.insert(tn.clone()); } else { saw_ineligible = true; } }
            matched = true;
        }
        if let Some(names) = manifest.custom_examples.get(rel_in) {
            for en in names { if example_is_eligible(en) { specific_examples.insert(en.clone()); } else { saw_ineligible = true; } }
            matched = true;
        }
        if let Some(names) = manifest.custom_benches.get(rel_in) {
            for bn in names { if bench_is_eligible(bn) { specific_benches.insert(bn.clone()); } else { saw_ineligible = true; } }
            matched = true;
        }
        if !matched && rel_in == "src/main.rs" && let Some(ref mb) = manifest.main_bin {
            if bin_is_eligible(mb) { specific_bins.insert(mb.clone()); } else { saw_ineligible = true; }
            matched = true;
        }
        if !matched && manifest.autobins && let Some(bn) = matches_auto_subdir_target_root(workdir, "src/bin", rel_in) {
            if bin_is_eligible(&bn) { specific_bins.insert(bn); } else { saw_ineligible = true; }
            matched = true;
        }
        if !matched && manifest.autotests && let Some((tn, _)) = rust_integration_test_owner(workdir, "", rel_in) {
            if test_is_eligible(&tn) { specific_tests.insert(tn); } else { saw_ineligible = true; }
            matched = true;
        }
        if !matched && manifest.autoexamples && let Some(en) = matches_auto_subdir_target_root(workdir, "examples", rel_in) {
            if example_is_eligible(&en) { specific_examples.insert(en); } else { saw_ineligible = true; }
            matched = true;
        }
        if !matched && manifest.autobenches && let Some(bn) = matches_auto_subdir_target_root(workdir, "benches", rel_in) {
            if bench_is_eligible(&bn) { specific_benches.insert(bn); } else { saw_ineligible = true; }
            matched = true;
        }
        if matched { continue; }
        match mod_cache.resolve_child_target_ownership(workdir, &manifest, rel_in, None) {
            RustTargetChildOwnership::UniqueLib(_) => need_lib = true,
            RustTargetChildOwnership::UniqueBin(bn, _) => {
                if bn.is_empty() { need_all_bins = true; } else if bin_is_eligible(&bn) { specific_bins.insert(bn); } else { saw_ineligible = true; }
            }
            RustTargetChildOwnership::MultipleBins(bin_list) => {
                for (bn, _) in bin_list {
                    if bn.is_empty() { need_all_bins = true; } else if bin_is_eligible(&bn) { specific_bins.insert(bn); } else { saw_ineligible = true; }
                }
            }
            RustTargetChildOwnership::UniqueTest(tn, _) => {
                if test_is_eligible(&tn) { specific_tests.insert(tn); } else { saw_ineligible = true; }
            }
            RustTargetChildOwnership::Ambiguous => {
                let mut narrowed = false;
                if let Some(ref lp) = manifest.lib_path && tree_contains(lp, rel_in) { need_lib = true; narrowed = true; }
                for (bn, root_rel) in collect_rust_bin_roots_and_names(workdir) {
                    if tree_contains(&root_rel, rel_in) {
                        if bin_is_eligible(&bn) { specific_bins.insert(bn); } else { saw_ineligible = true; }
                        narrowed = true;
                    }
                }
                for (tn, root_rel) in collect_rust_integration_test_roots_and_names(workdir) {
                    if tree_contains(&root_rel, rel_in) {
                        if test_is_eligible(&tn) { specific_tests.insert(tn); } else { saw_ineligible = true; }
                        narrowed = true;
                    }
                }
                if !narrowed { fallback_all_targets = true; }
            }
            RustTargetChildOwnership::None => {
                if rel_in.starts_with("tests/") {
                    let integ_targets = collect_rust_integration_test_roots_and_names(workdir);
                    let mut linked = false;
                    for (tn, root_rel) in &integ_targets {
                        if tree_contains(root_rel, rel_in) {
                            if test_is_eligible(tn) { specific_tests.insert(tn.clone()); } else { saw_ineligible = true; }
                            linked = true;
                        }
                    }
                    if !linked {
                        if !integ_targets.is_empty() {
                            for (tn, _) in integ_targets { if test_is_eligible(&tn) { specific_tests.insert(tn); } else { saw_ineligible = true; } }
                        } else { fallback_all_targets = true; }
                    }
                } else if rel_in.starts_with("examples/") {
                    let mut ex_roots: Vec<(String, String)> = manifest.custom_examples.iter().flat_map(|(p, ns)| ns.iter().map(move |n| (p.clone(), n.clone()))).collect();
                    if manifest.autoexamples { ex_roots.extend(auto_discovered_named_subdir_targets(workdir, "examples")); }
                    let mut linked = false;
                    for (root_rel, en) in &ex_roots {
                        if tree_contains(root_rel, rel_in) {
                            if example_is_eligible(en) { specific_examples.insert(en.clone()); } else { saw_ineligible = true; }
                            linked = true;
                        }
                    }
                    if !linked { fallback_all_targets = true; }
                } else if rel_in.starts_with("benches/") {
                    let mut bench_roots: Vec<(String, String)> = manifest.custom_benches.iter().flat_map(|(p, ns)| ns.iter().map(move |n| (p.clone(), n.clone()))).collect();
                    if manifest.autobenches { bench_roots.extend(auto_discovered_named_subdir_targets(workdir, "benches")); }
                    let mut linked = false;
                    for (root_rel, bn) in &bench_roots {
                        if tree_contains(root_rel, rel_in) {
                            if bench_is_eligible(bn) { specific_benches.insert(bn.clone()); } else { saw_ineligible = true; }
                            linked = true;
                        }
                    }
                    if !linked { fallback_all_targets = true; }
                } else if rel_in.starts_with("src/") && manifest.lib_path.is_some() { need_lib = true; }
                else if rel_in.starts_with("src/") && let Some(ref mb) = manifest.main_bin {
                    if bin_is_eligible(mb) { specific_bins.insert(mb.clone()); } else { saw_ineligible = true; }
                } else { fallback_all_targets = true; }
            }
        }
    }
    let has_any = need_lib || need_all_bins || !specific_bins.is_empty() || !specific_tests.is_empty() || !specific_examples.is_empty() || !specific_benches.is_empty();
    if need_build_script && !has_any && !fallback_all_targets {
        if manifest.lib_path.is_some() { need_lib = true; }
        else if let Some((bn, _)) = collect_rust_bin_roots_and_names(workdir).into_iter().find(|(bn, _)| bin_is_eligible(bn)) { specific_bins.insert(bn); }
        else if let Some((tn, _)) = collect_rust_integration_test_roots_and_names(workdir).into_iter().find(|(tn, _)| test_is_eligible(tn)) { specific_tests.insert(tn); }
        else { fallback_all_targets = true; }
    }
    if fallback_all_targets { return Some(vec!["--all-targets".to_string()]); }
    let mut args = Vec::new();
    let mut seen_target_args: BTreeSet<(String, String)> = BTreeSet::new();
    if need_lib && seen_target_args.insert(("--lib".to_string(), String::new())) { args.push("--lib".to_string()); }
    if need_all_bins && seen_target_args.insert(("--bins".to_string(), String::new())) { args.push("--bins".to_string()); }
    for bn in specific_bins { if seen_target_args.insert(("--bin".to_string(), bn.clone())) { args.push("--bin".to_string()); args.push(bn); } }
    for tn in specific_tests { if seen_target_args.insert(("--test".to_string(), tn.clone())) { args.push("--test".to_string()); args.push(tn); } }
    for en in specific_examples { if seen_target_args.insert(("--example".to_string(), en.clone())) { args.push("--example".to_string()); args.push(en); } }
    for bn in specific_benches { if seen_target_args.insert(("--bench".to_string(), bn.clone())) { args.push("--bench".to_string()); args.push(bn); } }
    if args.is_empty() { if saw_ineligible { None } else { Some(vec!["--all-targets".to_string()]) } } else { Some(args) }
}

pub(super) fn execute_clippy_check(
    spec: &Spec,
    rs_files: &[String],
    fix: bool,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
) -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let mut checked: BTreeSet<String> = BTreeSet::new();
    if std::env::var_os("TCTX_CLIPPY_BIN").is_some_and(|v| v == "none" || v == "0") {
        checked.extend(rs_files.iter().cloned());
        return (by_file, checked);
    }
    let cargo_cmd = spec.effective_cargo_cmd();
    let Some((program, base_args)) = cargo_cmd.split_first() else {
        checked.extend(rs_files.iter().cloned());
        return (by_file, checked);
    };
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in rs_files {
        groups.entry(rust_crate_dir_on_disk(&spec.root, f)).or_default().push(f.clone());
    }
    for (crate_dir, group_files) in groups {
        let workdir = if crate_dir.is_empty() { spec.root.clone() } else { spec.root.join(&crate_dir) };
        if !workdir.join("Cargo.toml").is_file() || !cargo_manifest_has_package(&workdir) {
            checked.extend(group_files);
            continue;
        }
        let Some(target_args) = resolve_clippy_target_args_for_files(&workdir, &crate_dir, &group_files) else {
            checked.extend(group_files);
            continue;
        };
        let manifest = parse_cargo_manifest_targets(&workdir);
        let mut command = Command::new(program);
        command.current_dir(&workdir);
        apply_cargo_exec_env(&mut command, "lint");
        command.args(base_args);
        command.arg("clippy");
        if let Some(pkg_name) = cargo_manifest_package_name(&workdir)
            && ((is_cargo_workspace_root(&spec.root) && crate_is_root_workspace_member(&spec.root, &crate_dir))
                || has_enclosing_cargo_workspace(&workdir))
        {
            command.arg("-p").arg(pkg_name);
        }
        for ta in &target_args { command.arg(ta); }
        if !fix && manifest.lib_test_enabled && target_args.len() == 1 && target_args[0] == "--lib" {
            command.arg("--profile").arg("test");
        }
        command.arg("--no-deps").arg("--quiet");
        if fix { command.arg("--fix").arg("--allow-dirty").arg("--allow-staged"); }
        command.arg("--message-format=json");
        let clippy_timeout_secs = std::env::var("TCTX_CLIPPY_TIMEOUT_SECS")
            .ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&s| (10..=600).contains(&s))
            .unwrap_or_else(|| spec.policy.pytest_timeout_secs.clamp(60, 180));
        if let Ok(output) = run_command_with_timeout_tracked(&mut command, Duration::from_secs(clippy_timeout_secs), 4 * 1024 * 1024, None, active_pgids) {
            if output.cancelled {
                break;
            }
            if !output.timed_out {
                let (parsed_diags, saw_json_line) = parse_clippy_json_output_for_crate_checked(&output.stdout, &spec.root, &crate_dir, &group_files);
                if output.status.success() || saw_json_line {
                    for (file, diags) in parsed_diags { by_file.entry(file).or_default().extend(diags); }
                    checked.extend(group_files);
                }
            }
        }
    }
    (by_file, checked)
}

fn resolve_linter_rel_file(
    raw_file: &str,
    root_prefix: &str,
    known_set: &std::collections::HashSet<&str>,
    known_rel_files: &[String],
) -> String {
    if let Some(stripped) = raw_file.strip_prefix(root_prefix) {
        return stripped.to_string();
    }
    let clean = raw_file.trim_start_matches("./");
    if known_set.contains(clean) {
        return clean.to_string();
    }
    let mut best: Option<(usize, &str)> = None;
    let mut ambiguous = false;
    for k in known_rel_files {
        let ks = k.as_str();
        let score = if path_matches_suffix_on_boundary(raw_file, ks) {
            Some(ks.len())
        } else if !clean.is_empty() && path_matches_suffix_on_boundary(ks, clean) {
            Some(clean.len())
        } else {
            None
        };
        if let Some(score) = score {
            match best {
                Some((best_len, _)) if score > best_len => {
                    best = Some((score, ks));
                    ambiguous = false;
                }
                Some((best_len, best_k)) if score == best_len && best_k != ks => {
                    ambiguous = true;
                }
                None => best = Some((score, ks)),
                _ => {}
            }
        }
    }
    if !ambiguous
        && let Some((_, matched)) = best
    {
        return matched.to_string();
    }
    clean.to_string()
}

pub fn parse_clippy_json_output(
    stdout: &[u8],
    workspace_root: &Path,
    known_rel_files: &[String],
) -> BTreeMap<String, Vec<RuffDiagnostic>> {
    parse_clippy_json_output_for_crate(stdout, workspace_root, "", known_rel_files)
}

pub(super) fn parse_clippy_json_output_for_crate(
    stdout: &[u8],
    workspace_root: &Path,
    crate_dir: &str,
    known_rel_files: &[String],
) -> BTreeMap<String, Vec<RuffDiagnostic>> {
    parse_clippy_json_output_for_crate_checked(stdout, workspace_root, crate_dir, known_rel_files).0
}

pub(super) fn parse_clippy_json_output_for_crate_checked(
    stdout: &[u8],
    workspace_root: &Path,
    crate_dir: &str,
    known_rel_files: &[String],
) -> (BTreeMap<String, Vec<RuffDiagnostic>>, bool) {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let mut saw_json_line = false;
    let text = String::from_utf8_lossy(stdout);
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let root_prefix = format!("{}/", root_str.trim_end_matches('/'));
    let crate_prefix = if crate_dir.is_empty() {
        String::new()
    } else {
        format!("{}/", crate_dir.trim_matches('/'))
    };
    let known_set: std::collections::HashSet<&str> =
        known_rel_files.iter().map(String::as_str).collect();

    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let Some(reason) = val.get("reason").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if matches!(reason, "compiler-message" | "compiler-artifact" | "build-finished" | "build-script-executed") {
            saw_json_line = true;
        }
        if reason != "compiler-message" {
            continue;
        }
        let Some(msg_obj) = val.get("message") else {
            continue;
        };
        let level = msg_obj
            .get("level")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !matches!(level, "error" | "warning") {
            continue;
        }
        let Some(spans) = msg_obj.get("spans").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let Some(primary_span) = spans
            .iter()
            .find(|s| s.get("is_primary").and_then(serde_json::Value::as_bool) == Some(true))
            .or_else(|| spans.first())
        else {
            continue;
        };
        let raw_file = primary_span
            .get("file_name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .replace('\\', "/");
        let mut rel_file = if let Some(stripped) = raw_file.strip_prefix(&root_prefix) {
            stripped.to_string()
        } else {
            raw_file.trim_start_matches("./").to_string()
        };
        if !crate_prefix.is_empty()
            && !rel_file.starts_with(&crate_prefix)
            && !workspace_root.join(&rel_file).is_file()
        {
            let cand = format!("{crate_prefix}{rel_file}");
            if workspace_root.join(&cand).is_file() || known_set.contains(cand.as_str()) {
                rel_file = cand;
            }
        }
        if !known_set.is_empty() && !known_set.contains(rel_file.as_str()) {
            continue;
        }
        let row = primary_span
            .get("line_start")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1) as usize;
        let column = primary_span
            .get("column_start")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1) as usize;
        let code = msg_obj
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("clippy")
            .to_string();
        let message = msg_obj
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let fixable = msg_obj
            .get("children")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|ch| {
                ch.iter().any(|c| {
                    c.get("spans")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|sp| {
                            sp.iter()
                                .any(|s| s.get("suggested_replacement").is_some_and(|r| !r.is_null()))
                        })
                })
            });
        by_file.entry(rel_file.clone()).or_default().push(RuffDiagnostic {
            file: rel_file,
            row,
            column,
            code,
            message,
            fixable,
            fix_message: None,
        });
    }
    (by_file, saw_json_line)
}

pub(super) fn execute_biome_check(
    spec: &Spec,
    fe_files: &[(String, bool)],
    fix: bool,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
) -> (BTreeMap<String, Vec<RuffDiagnostic>>, BTreeSet<String>) {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let mut checked: BTreeSet<String> = BTreeSet::new();
    let mut groups: BTreeMap<String, (Vec<String>, bool)> = BTreeMap::new();
    for (f, eslint_failed) in fe_files {
        let pkg_dir = frontend_workdir_key(&spec.root, f);
        let entry = groups.entry(pkg_dir).or_insert_with(|| (Vec::new(), false));
        entry.0.push(f.clone());
        entry.1 |= *eslint_failed;
    }
    for (pkg_dir, (group, eslint_failed)) in groups {
        let Some((biome_bin, workdir)) =
            crate::catalog::detect_biome_cmd_for_dir(&spec.root, &pkg_dir)
        else {
            // Only mark clean when neither ESLint nor Biome is installed for this package.
            // If ESLint was installed and crashed/timed out, leave uncached.
            if !eslint_failed {
                checked.extend(group);
            }
            continue;
        };
        let mut command = Command::new(biome_bin);
        ensure_node_dir_in_path(&mut command);
        command.current_dir(&workdir);
        command.arg("check");
        if fix {
            command.arg("--write");
        }
        command.arg("--reporter=json");
        for f in &group {
            let arg_path = if !pkg_dir.is_empty() && workdir != spec.root {
                f.strip_prefix(&format!("{pkg_dir}/")).unwrap_or(f)
            } else {
                f.as_str()
            };
            command.arg(arg_path);
        }
        if let Ok(output) = run_command_with_timeout_tracked(
            &mut command,
            Duration::from_secs(15),
            2 * 1024 * 1024,
            None,
            active_pgids,
        ) && !output.timed_out
            && !output.cancelled
            && matches!(output.status.code(), Some(0 | 1))
            && serde_json::from_slice::<serde_json::Value>(&output.stdout)
                .ok()
                .and_then(|v| v.get("diagnostics").and_then(serde_json::Value::as_array).map(|_| ()))
                .is_some()
        {
            by_file.extend(parse_biome_json_output(&output.stdout, &spec.root, &group));
            checked.extend(group);
        }
    }
    (by_file, checked)
}

pub fn parse_biome_json_output(
    stdout: &[u8],
    workspace_root: &Path,
    known_rel_files: &[String],
) -> BTreeMap<String, Vec<RuffDiagnostic>> {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return by_file;
    };
    let Some(diags) = val.get("diagnostics").and_then(serde_json::Value::as_array) else {
        return by_file;
    };
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let root_prefix = format!("{}/", root_str.trim_end_matches('/'));
    let known_set: std::collections::HashSet<&str> =
        known_rel_files.iter().map(String::as_str).collect();

    for d in diags {
        let raw_file = d
            .get("location")
            .and_then(|l| l.get("path"))
            .and_then(|p| p.get("file").or(Some(p)))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .replace('\\', "/");
        let rel_file = resolve_linter_rel_file(&raw_file, &root_prefix, &known_set, known_rel_files);
        let code = d
            .get("category")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("biome")
            .to_string();
        let message = d
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let fixable = d
            .get("tags")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some("fixable")));
        by_file.entry(rel_file.clone()).or_default().push(RuffDiagnostic {
            file: rel_file,
            row: 1,
            column: 1,
            code,
            message,
            fixable,
            fix_message: None,
        });
    }
    by_file
}

pub(super) type EslintCheckResult = (
    BTreeMap<String, Vec<RuffDiagnostic>>,
    BTreeSet<String>,
    Vec<(String, bool)>,
);

fn eslint_timeout_cooldown_cache()
-> &'static Mutex<std::collections::HashMap<(PathBuf, String), Instant>> {
    static CACHE: std::sync::OnceLock<Mutex<std::collections::HashMap<(PathBuf, String), Instant>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn eslint_missing_config_stderr(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    text.contains("couldn't find an eslint.config")
        || text.contains("eslint couldn't find a configuration file")
        || text.contains("no eslint configuration found")
}

fn dir_has_eslint_config(dir: &Path) -> bool {
    const CONFIG_NAMES: &[&str] = &[
        "eslint.config.js",
        "eslint.config.mjs",
        "eslint.config.cjs",
        "eslint.config.ts",
        "eslint.config.mts",
        "eslint.config.cts",
        ".eslintrc",
        ".eslintrc.js",
        ".eslintrc.cjs",
        ".eslintrc.json",
        ".eslintrc.yml",
        ".eslintrc.yaml",
    ];
    CONFIG_NAMES.iter().any(|name| dir.join(name).is_file())
}

pub(super) fn execute_eslint_check(
    spec: &Spec,
    fe_files: &[String],
    fix: bool,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
) -> EslintCheckResult {
    const ESLINT_TIMEOUT_COOLDOWN: Duration = Duration::from_secs(120);
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let mut checked: BTreeSet<String> = BTreeSet::new();
    let mut fallback_files: Vec<(String, bool)> = Vec::new();
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in fe_files {
        let pkg_dir = frontend_workdir_key(&spec.root, f);
        groups.entry(pkg_dir).or_default().push(f.clone());
    }
    for (pkg_dir, group) in groups {
        let Some((eslint_bin, detected_workdir)) =
            crate::catalog::detect_eslint_cmd_for_dir(&spec.root, &pkg_dir)
        else {
            fallback_files.extend(group.into_iter().map(|f| (f, false)));
            continue;
        };
        let pkg_abs = if pkg_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(&pkg_dir)
        };
        let workdir = if !pkg_dir.is_empty()
            && detected_workdir == spec.root
            && dir_has_eslint_config(&pkg_abs)
        {
            pkg_abs.clone()
        } else {
            detected_workdir
        };
        let cooldown_key = (workdir.clone(), pkg_dir.clone());
        if !fix {
            let in_cooldown = eslint_timeout_cooldown_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&cooldown_key)
                .is_some_and(|until| Instant::now() < *until);
            if in_cooldown {
                fallback_files.extend(group.into_iter().map(|f| (f, true)));
                continue;
            }
        }
        let mut command = Command::new(eslint_bin);
        ensure_node_dir_in_path(&mut command);
        command.current_dir(&workdir);
        command.arg("--format=json");
        if fix {
            command.arg("--fix");
        }
        for f in &group {
            let arg_path = if !pkg_dir.is_empty() && workdir != spec.root {
                f.strip_prefix(&format!("{pkg_dir}/")).unwrap_or(f)
            } else {
                f.as_str()
            };
            command.arg(arg_path);
        }
        match run_command_with_timeout_tracked(
            &mut command,
            Duration::from_secs(20),
            2 * 1024 * 1024,
            None,
            active_pgids,
        ) {
            Ok(output)
                if !output.timed_out
                    && !output.cancelled
                    && matches!(output.status.code(), Some(0 | 1))
                    && serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout).is_ok() =>
            {
                eslint_timeout_cooldown_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&cooldown_key);
                by_file.extend(parse_eslint_json_output(&output.stdout, &spec.root, &group));
                checked.extend(group);
            }
            Ok(output)
                if !output.timed_out
                    && !output.cancelled
                    && output.status.code() == Some(2)
                    && eslint_missing_config_stderr(&output.stderr)
                    && !dir_has_eslint_config(&pkg_abs) =>
            {
                // ESLint binary is present at workspace/package root, and this package has no ESLint
                // configuration file; fall back cleanly to Biome or clean cache without looping.
                fallback_files.extend(group.into_iter().map(|f| (f, false)));
            }
            Ok(output) if output.timed_out => {
                let mut cache = eslint_timeout_cooldown_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if cache.len() >= 256 {
                    let now = Instant::now();
                    cache.retain(|_, until| now < *until);
                }
                cache.insert(cooldown_key, Instant::now() + ESLINT_TIMEOUT_COOLDOWN);
                fallback_files.extend(group.into_iter().map(|f| (f, true)));
            }
            _ => {
                // ESLint crashed/timed out/malformed JSON; allow Biome fallback, but mark eslint_failed=true
                // so missing Biome won't silently cache these files as clean.
                fallback_files.extend(group.into_iter().map(|f| (f, true)));
            }
        }
    }
    (by_file, checked, fallback_files)
}

pub fn parse_eslint_json_output(
    stdout: &[u8],
    workspace_root: &Path,
    known_rel_files: &[String],
) -> BTreeMap<String, Vec<RuffDiagnostic>> {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let Ok(items) = serde_json::from_slice::<Vec<serde_json::Value>>(stdout) else {
        return by_file;
    };
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let root_prefix = format!("{}/", root_str.trim_end_matches('/'));

    let known_set: std::collections::HashSet<&str> =
        known_rel_files.iter().map(String::as_str).collect();
    for item in items {
        let raw_file = item
            .get("filePath")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .replace('\\', "/");
        let rel_file = resolve_linter_rel_file(&raw_file, &root_prefix, &known_set, known_rel_files);
        let Some(messages) = item.get("messages").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for msg in messages {
            let code = msg
                .get("ruleId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("eslint")
                .to_string();
            let message = msg
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let row = msg
                .get("line")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1) as usize;
            let column = msg
                .get("column")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1) as usize;
            let fixable = msg.get("fix").is_some_and(|v| !v.is_null());
            by_file.entry(rel_file.clone()).or_default().push(RuffDiagnostic {
                file: rel_file.clone(),
                row,
                column,
                code,
                message,
                fixable,
                fix_message: None,
            });
        }
    }
    by_file
}

pub fn parse_ruff_json_output(
    stdout: &[u8],
    workspace_root: &Path,
    known_rel_files: &[String],
) -> BTreeMap<String, Vec<RuffDiagnostic>> {
    let mut by_file: BTreeMap<String, Vec<RuffDiagnostic>> = BTreeMap::new();
    let Ok(items) = serde_json::from_slice::<Vec<serde_json::Value>>(stdout) else {
        return by_file;
    };
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let root_prefix = format!("{}/", root_str.trim_end_matches('/'));

    let known_set: std::collections::HashSet<&str> =
        known_rel_files.iter().map(String::as_str).collect();
    for item in items {
        let raw_file = item
            .get("filename")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .replace('\\', "/");
        let rel_file = resolve_linter_rel_file(&raw_file, &root_prefix, &known_set, known_rel_files);
        let code = item
            .get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| item.get("name").and_then(serde_json::Value::as_str))
            .unwrap_or("RUFF")
            .to_string();
        let message = item
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let row = item
            .get("location")
            .and_then(|l| l.get("row"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1) as usize;
        let column = item
            .get("location")
            .and_then(|l| l.get("column"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1) as usize;
        let fix_obj = item.get("fix").filter(|v| !v.is_null());
        let fixable = fix_obj.is_some();
        let fix_message = fix_obj
            .and_then(|f| f.get("message"))
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);

        by_file.entry(rel_file.clone()).or_default().push(RuffDiagnostic {
            file: rel_file,
            row,
            column,
            code,
            message,
            fixable,
            fix_message,
        });
    }
    by_file
}

pub(super) fn flight_key(test_file: &str, dep_hash: &str) -> String {
    format!("{test_file}@{dep_hash}")
}

pub fn sort_targets_fail_first(targets: &mut [String], cache: &RootCache) {
    targets.sort_by_key(|tf| {
        let prev_failed = cache
            .latest_by_file
            .get(tf)
            .is_some_and(|rec| !rec.outcome.is_green());
        let prev_dur = cache
            .latest_by_file
            .get(tf)
            .map(|rec| rec.duration_ms)
            .unwrap_or(u64::MAX / 2);
        (!prev_failed, prev_dur, tf.clone())
    });
}

pub(super) fn is_source_changed_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error.to_string().starts_with("SOURCE_CHANGED_DURING_TEST")
}


