use super::*;

/// Returns true only when the original user request explicitly named `test_file` (or a `::node`
/// inside it), as opposed to targeting a whole crate directory or workspace.
fn orig_request_explicitly_named_file(orig_targets: &[String], test_file: &str) -> bool {
    let norm_tf = test_file.trim().trim_start_matches("./").replace('\\', "/");
    orig_targets.iter().any(|raw| {
        let base = raw
            .split("::")
            .next()
            .unwrap_or(raw)
            .trim()
            .trim_start_matches("./")
            .trim_end_matches('/')
            .replace('\\', "/");
        base == norm_tf
    })
}

fn parse_libtest_listed_names(stdout: &[u8]) -> Vec<String> {
    let listed = String::from_utf8_lossy(stdout);
    listed
        .lines()
        .filter_map(|line| line.trim().strip_suffix(": test").map(ToOwned::to_owned))
        .collect()
}

/// Splits `--exact` test name lists into argv-safe chunks (<= `max_bytes` total per invocation)
/// so large crates (thousands of tests) never fail with OS `E2BIG` (`ARG_MAX`) errors.
fn chunk_exact_test_names(names: &[String], max_bytes: usize) -> Vec<Vec<String>> {
    if names.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut cur_bytes = 0usize;
    for name in names {
        let item_bytes = name.len().saturating_add(1);
        if !cur.is_empty() && cur_bytes.saturating_add(item_bytes) > max_bytes {
            chunks.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur.push(name.clone());
        cur_bytes = cur_bytes.saturating_add(item_bytes);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// Checks whether a precompiled Rust test binary can safely be executed directly without
/// re-invoking `cargo test` (avoiding Cargo lock contention and manifest re-parsing).
/// Falls back to `cargo test` whenever `.cargo/config` sets a runner/`[env]`, `build.rs` exists,
/// or the test file references `CARGO_BIN_EXE_*` / `CARGO_TARGET_TMPDIR` / `CARGO_CRATE_NAME`.
const MAX_DIRECT_EXE_SCAN_BYTES: u64 = 4 * 1024 * 1024;

fn read_bounded_regular_file_for_direct_exe(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_DIRECT_EXE_SCAN_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn strip_rust_line_comments_for_directive_scan(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") { continue; }
        let code = if let Some(idx) = line.find("//") {
            let prefix = &line[..idx];
            if prefix.bytes().filter(|&b| b == b'"').count() % 2 == 0 { prefix } else { line }
        } else { line };
        out.push_str(code);
        out.push('\n');
    }
    out
}

fn can_use_direct_rust_exe(root: &Path, crate_dir: &str, workdir: &Path, test_files: &[&str]) -> bool {
    if cargo_config_disables_direct_exe(root, crate_dir) { return false; }
    let manifest = parse_cargo_manifest_targets(workdir);
    if manifest.has_dynamic_lib_crate_type { return false; }
    if let Some(ref build_rel) = manifest.build_script {
        let Some(raw_bsrc) = read_bounded_regular_file_for_direct_exe(&workdir.join(build_rel)) else { return false; };
        let bsrc = strip_rust_line_comments_for_directive_scan(&raw_bsrc);
        if bsrc.contains("rustc-env") || bsrc.contains("rustc-link-search") || bsrc.contains("rustc-link-lib") || bsrc.contains("rustc-link-arg") || bsrc.contains("rustc-cdylib-link-arg") {
            return false;
        }
    }
    for tf in test_files {
        let Some(src) = read_bounded_regular_file_for_direct_exe(&root.join(tf)) else { return false; };
        if src.contains("CARGO_BIN_EXE_") || src.contains("CARGO_TARGET_TMPDIR") || src.contains("CARGO_PRIMARY_PACKAGE") || src.contains("CARGO_CRATE_NAME") {
            return false;
        }
    }
    true
}

fn cargo_args_eligible_for_ws_lib_batch(extra_args: &[String]) -> bool {
    let mut i = 0usize;
    while i < extra_args.len() {
        match extra_args[i].as_str() {
            "--locked" | "--offline" | "--frozen" | "--release" | "-r" | "--quiet" | "-q" => i += 1,
            "--profile" | "--target" | "-j" | "--jobs" => { if i + 1 >= extra_args.len() { return false; } i += 2; }
            a if a.starts_with("--profile=") || a.starts_with("--target=") || a.starts_with("--jobs=") || (a.starts_with("-j") && a.len() > 2) => i += 1,
            _ => return false,
        }
    }
    true
}

fn parse_cargo_failed_packages_from_json(stdout: &[u8], ws_packages: &[(String, String)]) -> BTreeMap<String, String> {
    let pkg_to_dir: std::collections::HashMap<&str, &str> = ws_packages.iter().map(|(d, p)| (p.as_str(), d.as_str())).collect();
    let mut errors_by_crate: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in String::from_utf8_lossy(stdout).lines() {
        let t = line.trim();
        if !t.starts_with('{') { continue; }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(t) else { continue; };
        if val.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") { continue; }
        let Some(msg) = val.get("message") else { continue; };
        if msg.get("level").and_then(serde_json::Value::as_str) != Some("error") { continue; }
        let target_pkg = val.get("target").and_then(|tg| tg.get("name")).and_then(serde_json::Value::as_str)
            .or_else(|| val.get("package_id").and_then(serde_json::Value::as_str).and_then(|id| id.split(['#', ' ']).nth(1)).map(|s| s.split('@').next().unwrap_or(s)));
        let rendered = msg.get("rendered").and_then(serde_json::Value::as_str)
            .or_else(|| msg.get("message").and_then(serde_json::Value::as_str))
            .unwrap_or("compilation error");
        if let Some(pkg) = target_pkg {
            let norm_pkg = pkg.replace('_', "-");
            if let Some(&cdir) = pkg_to_dir.get(pkg).or_else(|| pkg_to_dir.get(norm_pkg.as_str())) {
                errors_by_crate.entry(cdir.to_string()).or_default().push(rendered.to_string());
            }
        }
    }
    errors_by_crate.into_iter().map(|(k, v)| (k, truncate_str(&v.join("\n"), 4096))).collect()
}

pub(super) fn extract_cargo_json_compile_errors(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout_str = String::from_utf8_lossy(stdout);
    let stderr_str = String::from_utf8_lossy(stderr);
    let mut error_msgs = Vec::new();
    let mut other_msgs = Vec::new();
    let mut non_json_lines = Vec::new();
    for line in stdout_str.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('{')
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(t)
        {
            if val.get("reason").and_then(serde_json::Value::as_str) == Some("compiler-message")
                && let Some(msg) = val.get("message")
            {
                let level = msg
                    .get("level")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let rendered = msg
                    .get("rendered")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| msg.get("message").and_then(serde_json::Value::as_str))
                    .unwrap_or("")
                    .trim();
                if !rendered.is_empty() {
                    if level == "error" || level == "error: internal compiler error" {
                        error_msgs.push(rendered.to_string());
                    } else if level != "note" && level != "help" {
                        other_msgs.push(rendered.to_string());
                    }
                }
            }
            continue;
        }
        non_json_lines.push(line);
    }
    let mut parts = Vec::new();
    if !error_msgs.is_empty() {
        parts.push(error_msgs.join("\n"));
        if !stderr_str.trim().is_empty() {
            parts.push(stderr_str.trim().to_string());
        }
    } else {
        if !stderr_str.trim().is_empty() {
            parts.push(stderr_str.trim().to_string());
        }
        if !other_msgs.is_empty() {
            parts.push(other_msgs.join("\n"));
        }
    }
    if parts.is_empty() && !non_json_lines.is_empty() {
        parts.push(non_json_lines.join("\n"));
    }
    if parts.is_empty() {
        return truncate_str(&stdout_str, 8192);
    }
    truncate_str(&parts.join("\n"), 8192)
}

fn apply_direct_rust_exe_env(cmd: &mut Command, workdir: &Path, source_label: &str) {
    apply_cargo_exec_env(cmd, source_label);
    let abs_workdir = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    cmd.env("CARGO_MANIFEST_DIR", &abs_workdir);
    cmd.env("CARGO_MANIFEST_PATH", abs_workdir.join("Cargo.toml"));
    if let Some((pkg_name, pkg_ver)) = cargo_manifest_package_name_and_version(workdir) {
        cmd.env("CARGO_PKG_NAME", &pkg_name);
        if let Some(ver) = pkg_ver {
            cmd.env("CARGO_PKG_VERSION", ver);
        }
    }
}

enum RustTargetListOutcome {
    Listed(Vec<String>),
    /// Compilation failed during `-- --list`; return a normal failed/error test record with the
    /// real compiler diagnostic excerpt instead of aborting the RPC with a truncated stderr error.
    CompileFailed {
        excerpt: String,
        duration_ms: u64,
        exit_code: i32,
    },
}

/// Lists all libtest test names for a `(crate_dir, target_cache_key)` target ONCE and caches the
/// result for the entire batch. Prefers invoking the already-precompiled test binary directly with
/// `--list` (~5ms, zero Cargo process or lock contention), falling back to `cargo test -- --list`.
#[allow(clippy::too_many_arguments)]
fn list_rust_target_tests(
    cache: &mut BTreeMap<(String, String), Vec<String>>,
    spec: &Spec,
    crate_dir: &str,
    target_cache_key: &str,
    artifact_kind: Option<&RustArtifactKind>,
    precompiled_executables: &BTreeMap<(String, RustArtifactKind), PathBuf>,
    precompiled_ok: bool,
    program: &str,
    base_args: &[String],
    cwd: &Path,
    pkg_for_cwd: Option<&str>,
    target_flag_args: &[String],
    cargo_extra_args: &[String],
    source_label: &str,
    list_timeout: Duration,
    active_pgid: Option<&AtomicI32>,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
    context_label: &str,
) -> Result<RustTargetListOutcome> {
    const MAX_LIST_BYTES: usize = 8 * 1024 * 1024;
    let cache_key = (crate_dir.to_string(), target_cache_key.to_string());
    if let Some(cached) = cache.get(&cache_key) {
        return Ok(RustTargetListOutcome::Listed(cached.clone()));
    }

    // Fast path: invoke the precompiled test binary directly with `--list`. `--list` only prints
    // registered test names without running any test body, so Cargo's runtime env is unnecessary.
    if let Some(kind) = artifact_kind
        && let Some(exe_path) = precompiled_executables.get(&(crate_dir.to_string(), kind.clone()))
        && exe_path.is_file()
        && !cargo_config_disables_direct_exe(&spec.root, crate_dir)
    {
        let mut direct_cmd = Command::new(exe_path);
        direct_cmd.current_dir(cwd);
        apply_cargo_exec_env(&mut direct_cmd, source_label);
        direct_cmd.arg("--list");
        if let Ok(out) = run_command_with_timeout_tracked(
            &mut direct_cmd,
            list_timeout,
            MAX_LIST_BYTES,
            active_pgid,
            active_pgids,
        ) {
            if out.cancelled {
                return Err(invalid(
                    "TEST_CANCELLED: cargo test --list child process group was terminated",
                )
                .into());
            }
            if !out.timed_out && out.status.success() && out.stdout.len() < MAX_LIST_BYTES {
                let names = parse_libtest_listed_names(&out.stdout);
                cache.insert(cache_key, names.clone());
                return Ok(RustTargetListOutcome::Listed(names));
            }
        }
    }

    // Fallback: invoke `cargo test <target> -- --list`.
    let mut list_cmd = Command::new(program);
    list_cmd.current_dir(cwd);
    apply_cargo_exec_env(&mut list_cmd, source_label);
    list_cmd.args(base_args);
    list_cmd.arg("test");
    if let Some(pn) = pkg_for_cwd {
        list_cmd.arg("-p").arg(pn);
    }
    for tfa in target_flag_args {
        list_cmd.arg(tfa);
    }
    for arg in cargo_extra_args {
        list_cmd.arg(arg);
    }
    list_cmd.arg("--").arg("--list");
    let effective_timeout = if precompiled_ok {
        list_timeout
    } else {
        cargo_compile_timeout_for(spec)
    };
    let list_out = run_command_with_timeout_tracked(
        &mut list_cmd,
        effective_timeout,
        MAX_LIST_BYTES,
        active_pgid,
        active_pgids,
    )?;
    if list_out.cancelled {
        return Err(
            invalid("TEST_CANCELLED: cargo test --list child process group was terminated").into(),
        );
    }
    if list_out.timed_out {
        return Err(invalid(format!(
            "cargo test --list timed out after {}s while scoping {context_label}",
            effective_timeout.as_secs()
        ))
        .into());
    }
    if !list_out.status.success() {
        let stdout_str = String::from_utf8_lossy(&list_out.stdout);
        let stderr_str = String::from_utf8_lossy(&list_out.stderr);
        let combined = match (stdout_str.trim().is_empty(), stderr_str.trim().is_empty()) {
            (true, _) => stderr_str.to_string(),
            (_, true) => stdout_str.to_string(),
            (false, false) => format!("{}\n{}", stdout_str.trim(), stderr_str.trim()),
        };
        let excerpt = extract_cargo_error_excerpt(&combined, 4096);
        let is_compile_err = combined.contains("error[E")
            || combined.contains("could not compile")
            || combined.contains("aborting due to");
        if is_compile_err {
            return Ok(RustTargetListOutcome::CompileFailed {
                excerpt,
                duration_ms: list_out.duration_ms.max(1),
                exit_code: list_out.status.code().filter(|&c| c != 0).unwrap_or(101),
            });
        }
        return Err(invalid(format!(
            "cargo test --list failed while scoping {context_label}: {}",
            truncate_str(&excerpt, 2048)
        ))
        .into());
    }
    if list_out.stdout.len() >= MAX_LIST_BYTES {
        return Err(invalid(format!(
            "cargo test --list output exceeded {MAX_LIST_BYTES} bytes while scoping {context_label}"
        ))
        .into());
    }
    let names = parse_libtest_listed_names(&list_out.stdout);
    cache.insert(cache_key, names.clone());
    Ok(RustTargetListOutcome::Listed(names))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_cargo_test_batch(
    spec: &Spec,
    invocation_targets: &[String],
    dep_hashes: &BTreeMap<String, String>,
    k_expr: Option<&str>,
    mark_expr: Option<&str>,
    extra_args: &[String],
    source_label: &str,
    active_pgid: Option<&AtomicI32>,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
    environment_hash: &str,
) -> Result<(Vec<CachedTestRecord>, String)> {
    let mut explicit_cargo_target: Option<&str> = None;
    let mut explicit_cargo_cwd: Option<PathBuf> = None;
    let mut orig_request_targets: Vec<String> = Vec::new();
    let mut orig_request_was_empty = false;
    let mut has_orig_metadata = false;
    let filtered_extra_args: Vec<String> = extra_args
        .iter()
        .filter_map(|a| {
            if let Some(ct) = a.strip_prefix("__tctx_cargo_target__=") {
                explicit_cargo_target = Some(ct);
                None
            } else if let Some(cwd) = a.strip_prefix("__tctx_cargo_cwd__=") {
                explicit_cargo_cwd = Some(PathBuf::from(cwd));
                None
            } else if let Some(ot) = a.strip_prefix("__tctx_orig_target__=") {
                has_orig_metadata = true;
                orig_request_targets.push(ot.to_string());
                None
            } else if a == "__tctx_orig_empty__" {
                has_orig_metadata = true;
                orig_request_was_empty = true;
                None
            } else if a.starts_with("__tctx_fe_runner__=") {
                None
            } else {
                Some(a.clone())
            }
        })
        .collect();
    let filtered_extra_args = normalize_cargo_config_args(&spec.root, &filtered_extra_args);
    let extra_args = filtered_extra_args.as_slice();
    let cargo_cmd = spec.effective_cargo_cmd();
    let Some((program, base_args)) = cargo_cmd.split_first() else {
        return Err(invalid("empty cargo_cmd").into());
    };
    let timeout = Duration::from_secs(spec.policy.pytest_timeout_secs);
    let compile_timeout = cargo_compile_timeout_for(spec);
    let mut records = Vec::new();
    let mut all_outputs = Vec::new();
    let has_explicit_node = invocation_targets.iter().any(|t| t.contains("::"));

    // Group eligible `--lib` unit test files by crate_dir so multiple unit test modules in the same crate
    // run in a single `cargo test --lib` invocation instead of spawning cargo N times.
    // When `-k` or harness `--` flags (e.g. `--exact`) are present, route through `individual_files`
    // (which reuses the single `--no-run` precompilation and intersects `-k` / `--exact` strictly
    // against each selected file's module ownership via `-- --list`).
    let has_k_or_harness_flags = k_expr.is_some_and(|k| !k.trim().is_empty())
        || extra_args.iter().any(|a| a == "--");
    let mut files_by_crate: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for test_file in dep_hashes.keys() {
        files_by_crate
            .entry(rust_crate_dir_on_disk(&spec.root, test_file))
            .or_default()
            .push(test_file.clone());
    }
    let mut crate_manifest_info: BTreeMap<String, CargoManifestTargets> = BTreeMap::new();
    let mut crate_custom_path_flags: BTreeMap<String, bool> = BTreeMap::new();
    let crate_mod_caches: std::cell::RefCell<BTreeMap<String, CrateModTreeCache>> =
        std::cell::RefCell::new(BTreeMap::new());
    for crate_dir in files_by_crate.keys() {
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(crate_dir)
        };
        crate_manifest_info.insert(crate_dir.clone(), parse_cargo_manifest_targets(&workdir));
        crate_custom_path_flags.insert(
            crate_dir.clone(),
            crate_uses_custom_mod_path(&spec.root, crate_dir),
        );
    }
    let resolve_child_owner_cached = |crate_dir: &str,
                                      workdir: &Path,
                                      manifest: &CargoManifestTargets,
                                      rel_in: &str,
                                      explicit_target: Option<&str>|
     -> RustTargetChildOwnership {
        let mut caches = crate_mod_caches.borrow_mut();
        let entry = caches.entry(crate_dir.to_string()).or_default();
        entry.resolve_child_target_ownership(workdir, manifest, rel_in, explicit_target)
    };
    let custom_mod_prefix_cached = |crate_dir: &str,
                                    workdir: &Path,
                                    manifest: &CargoManifestTargets,
                                    rel_in: &str|
     -> Option<String> {
        let mut caches = crate_mod_caches.borrow_mut();
        let entry = caches.entry(crate_dir.to_string()).or_default();
        entry.custom_mod_prefix_for_file(workdir, manifest, rel_in)
    };
    // Filter out files ONLY when ALL target identities owning the file are disabled (via
    // `test = false` or unsatisfied `required-features`) on default runs (`explicit_cargo_target.is_none()`),
    // so an enabled `[lib]`, `[[test]]`, or `[[bin]]` sharing the same path is NEVER dropped!
    let is_feature_disabled_test_file = |crate_dir: &str, test_file: &str| -> bool {
        if explicit_cargo_target.is_some() {
            return false;
        }
        let Some(manifest) = crate_manifest_info.get(crate_dir) else {
            return false;
        };
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(crate_dir)
        };
        let rel_in = rel_path_in_crate(crate_dir, test_file);
        let is_lib = manifest.lib_path.as_deref() == Some(rel_in);
        let has_enabled_lib = is_lib && manifest.lib_test_enabled;
        let test_names = manifest.custom_tests.get(rel_in);
        let has_enabled_test = test_names.is_some_and(|names| {
            names.iter().any(|tn| {
                !manifest.test_disabled.contains(tn)
                    && manifest
                        .custom_test_required_features
                        .get(tn)
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            })
        });
        let bin_names = manifest.custom_bins.get(rel_in);
        let has_enabled_bin = bin_names.is_some_and(|names| {
            names.iter().any(|bn| {
                !manifest.bin_test_disabled.contains(bn)
                    && manifest
                        .custom_bin_required_features
                        .get(bn)
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            })
        });
        // Also check auto-discovered targets (`src/main.rs`, `src/bin/*`, `tests/*`) so a disabled
        // `[lib] path = "src/main.rs", test = false` NEVER hides an enabled auto-discovered binary!
        let has_enabled_auto_main_bin = rel_in == "src/main.rs"
            && manifest.main_bin.as_ref().is_some_and(|mb| {
                !manifest.bin_test_disabled.contains(mb)
                    && manifest
                        .custom_bin_required_features
                        .get(mb)
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            });
        let has_enabled_auto_src_bin = manifest.autobins
            && rel_in
                .strip_prefix("src/bin/")
                .and_then(rust_bin_name_from_bin_rel)
                .is_some_and(|bn| {
                    !manifest.bin_test_disabled.contains(&bn)
                        && manifest
                            .custom_bin_required_features
                            .get(&bn)
                            .is_none_or(|rf| {
                                cargo_required_features_satisfied(&workdir, rf, extra_args)
                            })
                });
        let has_enabled_auto_integ = manifest.autotests
            && crate::ast_graph::rust_integration_test_target_name(test_file).is_some_and(|tn| {
                !manifest.test_disabled.contains(&tn)
                    && manifest
                        .custom_test_required_features
                        .get(&tn)
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            });
        if has_enabled_lib
            || has_enabled_test
            || has_enabled_bin
            || has_enabled_auto_main_bin
            || has_enabled_auto_src_bin
            || has_enabled_auto_integ
        {
            return false;
        }
        if is_lib
            || test_names.is_some_and(|n| !n.is_empty())
            || bin_names.is_some_and(|n| !n.is_empty())
        {
            return true;
        }
        match resolve_child_owner_cached(crate_dir, &workdir, manifest, rel_in, explicit_cargo_target)
        {
            RustTargetChildOwnership::UniqueTest(target_name, _) => {
                manifest.test_disabled.contains(&target_name)
                    || manifest
                        .custom_test_required_features
                        .get(&target_name)
                        .is_some_and(|rf| {
                            !cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            }
            RustTargetChildOwnership::UniqueBin(bin_name, _) if !bin_name.is_empty() => {
                manifest.bin_test_disabled.contains(&bin_name)
                    || manifest
                        .custom_bin_required_features
                        .get(&bin_name)
                        .is_some_and(|rf| {
                            !cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            }
            RustTargetChildOwnership::MultipleBins(bin_list) if !bin_list.is_empty() => bin_list
                .iter()
                .all(|(bn, _)| {
                    !bn.is_empty()
                        && (manifest.bin_test_disabled.contains(bn)
                            || manifest
                                .custom_bin_required_features
                                .get(bn)
                                .is_some_and(|rf| {
                                    !cargo_required_features_satisfied(&workdir, rf, extra_args)
                                }))
                }),
            RustTargetChildOwnership::UniqueLib(_) => !manifest.lib_test_enabled,
            _ => false,
        }
    };
    // When an MCP/Native `test_run` targets >= 2 crates in a Cargo workspace (including testless
    // selected packages!) that requires unified feature resolution, execute a single unified
    // `cargo test -p <pkg1> -p <pkg2> ...` from `spec.root` instead of splitting per-member!
    let exec_test_files: Vec<String> = dep_hashes.keys().cloned().collect();
    let orig_slice_for_unif: &[String] = if has_orig_metadata {
        if orig_request_was_empty {
            &[]
        } else {
            orig_request_targets.as_slice()
        }
    } else {
        invocation_targets
    };
    let has_cli_feature_flags = extra_args.iter().take_while(|a| a.as_str() != "--").any(|a| {
        matches!(
            a.as_str(),
            "-F" | "--features" | "--all-features" | "--no-default-features"
        ) || a.starts_with("--features=")
            || a.starts_with("-F")
    });
    let selected_crate_dirs_for_unif =
        if orig_request_was_empty && files_by_crate.len() <= 1 && !has_cli_feature_flags {
            // When the orchestrator already narrowed an empty-target request via Merkle cache hits
            // to <= 1 dirty crate without CLI feature overrides, NEVER widen back to the full workspace!
            files_by_crate
                .keys()
                .filter(|cd| crate_is_root_workspace_member(&spec.root, cd))
                .map(|cd| if cd.is_empty() { ".".to_string() } else { cd.clone() })
                .collect()
        } else {
            requested_workspace_crate_dirs(&spec.root, orig_slice_for_unif, &exec_test_files)
        };
    if is_cargo_workspace_root(&spec.root)
        && selected_crate_dirs_for_unif.len() >= 2
        && workspace_needs_unified_cargo_features(
            &spec.root,
            &selected_crate_dirs_for_unif,
            extra_args,
        )
    {
        // Check the ORIGINAL user request targets (NOT the expanded `invocation_targets` `.rs`
        // list!) so directory targets (`["crates/a", "crates/b"]`) and full-workspace runs (`[]`)
        // execute cleanly while explicit `.rs` file/node selections across multiple unified crates
        // fail closed instead of silently widening!
        // Auto-partition explicit `.rs` file/node targets across multiple workspace crates instead
        // of failing hard with `UNIFIED_WORKSPACE_FILE_SCOPING`: fall through to per-crate
        // `files_by_crate` execution (which already scopes each crate via `-p <pkg>`).
        let has_specific_rs_file_targets =
            has_explicit_rs_file_targets(orig_slice_for_unif, has_explicit_node);
        let mut pkg_names: Vec<String> = Vec::new();
        if !has_specific_rs_file_targets {
            for crate_dir in &selected_crate_dirs_for_unif {
                let cdir = if crate_dir.is_empty() || crate_dir == "." {
                    spec.root.clone()
                } else {
                    spec.root.join(crate_dir)
                };
                let Some(pn) = cargo_manifest_package_name(&cdir)
                    .or_else(|| cargo_manifest_package_name_via_metadata(&cdir))
                else {
                    return Err(invalid(format!(
                        "UNRESOLVED_CARGO_PACKAGE_NAME: Cannot resolve Cargo package name for selected workspace crate '{crate_dir}'"
                    ))
                    .into());
                };
                if !pkg_names.contains(&pn) {
                    pkg_names.push(pn);
                }
            }
        }
        if !has_specific_rs_file_targets && pkg_names.len() >= 2 {
            let mut cmd = Command::new(program);
            cmd.current_dir(&spec.root);
            apply_cargo_exec_env(&mut cmd, source_label);
            cmd.args(base_args);
            cmd.arg("test");
            for pn in &pkg_names {
                cmd.arg("-p").arg(pn);
            }
            if let Some(ct) = explicit_cargo_target {
                if ct == "lib" {
                    cmd.arg("--lib");
                } else if ct == "bins" {
                    cmd.arg("--bins");
                } else if ct == "doc" {
                    cmd.arg("--doc");
                } else if let Some(b) = ct.strip_prefix("bin:") {
                    cmd.arg("--bin").arg(b);
                } else if let Some(t) = ct.strip_prefix("test:") {
                    cmd.arg("--test").arg(t);
                }
            }
            let sep_idx = extra_args.iter().position(|a| a == "--");
            let cargo_part = sep_idx.map_or(extra_args, |i| &extra_args[..i]);
            let harness_part = sep_idx.map_or(&[][..], |i| &extra_args[i + 1..]);
            for a in cargo_part {
                cmd.arg(a);
            }
            let has_k = k_expr.is_some_and(|k| !k.trim().is_empty());
            let has_ign = mark_expr.is_some_and(|m| m == "ignore" || m == "ignored");
            if has_k || has_ign || !harness_part.is_empty() {
                cmd.arg("--");
                if let Some(k) = k_expr.map(str::trim).filter(|k| !k.is_empty()) {
                    for term in crate::runner::k_pruner::split_rust_k_or_terms(k) {
                        cmd.arg(term);
                    }
                }
                if has_ign {
                    cmd.arg("--ignored");
                }
                for a in harness_part {
                    cmd.arg(a);
                }
            }
            let run_started = now_unix_ms();
            let exec_timeout = Duration::from_secs(spec.policy.pytest_timeout_secs.max(1));
            let unified_has_no_run = cargo_part.iter().any(|a| a == "--no-run");
            let unified_has_doc =
                cargo_part.iter().any(|a| a == "--doc") || explicit_cargo_target == Some("doc");
            let unified_run_timeout = if unified_has_no_run {
                compile_timeout
            } else {
                // Always precompile unified workspace under `compile_timeout` and execute under
                // `exec_timeout` so short `TCTX_CARGO_COMPILE_TIMEOUT_SECS` NEVER kills a longer
                // test AND short `exec_timeout` NEVER allows a hanging test to run 600s!
                let mut pre_cmd = Command::new(program);
                pre_cmd.current_dir(&spec.root);
                apply_cargo_exec_env(&mut pre_cmd, source_label);
                pre_cmd.args(base_args);
                if unified_has_doc {
                    pre_cmd.arg("build").arg("--lib");
                } else {
                    pre_cmd.arg("test").arg("--no-run");
                }
                for pn in &pkg_names {
                    pre_cmd.arg("-p").arg(pn);
                }
                if !unified_has_doc
                    && let Some(ct) = explicit_cargo_target
                {
                    if ct == "lib" {
                        pre_cmd.arg("--lib");
                    } else if ct == "bins" {
                        pre_cmd.arg("--bins");
                    } else if let Some(b) = ct.strip_prefix("bin:") {
                        pre_cmd.arg("--bin").arg(b);
                    } else if let Some(t) = ct.strip_prefix("test:") {
                        pre_cmd.arg("--test").arg(t);
                    }
                }
                for a in cargo_part {
                    if a != "--no-run"
                        && (!unified_has_doc || (a != "--doc" && a != "--no-fail-fast"))
                    {
                        pre_cmd.arg(a);
                    }
                }
                let pre_out = run_command_with_timeout_tracked(
                    &mut pre_cmd,
                    compile_timeout,
                    8 * 1024 * 1024,
                    active_pgid,
                    active_pgids,
                )?;
                if pre_out.cancelled {
                    return Err(invalid(
                        "TEST_CANCELLED: cargo test child process group was terminated",
                    )
                    .into());
                }
                if pre_out.timed_out {
                    return Err(invalid(format!(
                        "cargo test unified workspace compilation timed out after {}s",
                        compile_timeout.as_secs()
                    ))
                    .into());
                }
                if !pre_out.status.success() {
                    let stdout_s = String::from_utf8_lossy(&pre_out.stdout);
                    let stderr_s = String::from_utf8_lossy(&pre_out.stderr);
                    let combined = match (stdout_s.trim().is_empty(), stderr_s.trim().is_empty()) {
                        (true, _) => stderr_s.to_string(),
                        (_, true) => stdout_s.to_string(),
                        (false, false) => format!("{}\n{}", stdout_s.trim(), stderr_s.trim()),
                    };
                    let now = now_unix_ms();
                    let snippet = truncate_str(&combined, 8192);
                    for (idx, (tf, dh)) in dep_hashes.iter().enumerate() {
                        records.push(CachedTestRecord {
                            test_file: tf.clone(),
                            dep_hash: dh.clone(),
                            outcome: TestOutcome::Error,
                            passed: 0,
                            failed: 0,
                            skipped: 0,
                            errors: if idx == 0 { 1 } else { 0 },
                            duration_ms: pre_out.duration_ms.max(1),
                            updated_unix_ms: now,
                            started_unix_ms: run_started,
                            completed_unix_ms: now,
                            tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                            source: source_label.to_string(),
                            failed_nodeids: vec![format!("compile:{tf}")],
                            output_snippet: snippet.clone(),
                            environment_hash: environment_hash.to_string(),
                            runner_mode: "cargo_test".to_string(),
                            dynamic_dependencies: Vec::new(),
                            dynamic_dependencies_complete: true,
                            node_results: BTreeMap::new(),
                            external_module_stamps: BTreeMap::new(),
                            exit_code: Some(
                                pre_out
                                    .status
                                    .code()
                                    .filter(|&c| c != 0)
                                    .unwrap_or(101),
                            ),
                        });
                    }
                    return Ok((records, snippet));
                }
                if unified_has_doc {
                    compile_timeout.saturating_add(exec_timeout)
                } else {
                    exec_timeout
                }
            };
            let out = run_command_with_timeout_tracked(
                &mut cmd,
                unified_run_timeout,
                8 * 1024 * 1024,
                active_pgid,
                active_pgids,
            )?;
            if out.cancelled {
                return Err(invalid(
                    "TEST_CANCELLED: cargo test child process group was terminated",
                )
                .into());
            }
            if out.timed_out {
                return Err(invalid(format!(
                    "cargo test unified workspace execution timed out after {}s",
                    unified_run_timeout.as_secs()
                ))
                .into());
            }
            let stdout_s = String::from_utf8_lossy(&out.stdout);
            let stderr_s = String::from_utf8_lossy(&out.stderr);
            let combined = match (stdout_s.trim().is_empty(), stderr_s.trim().is_empty()) {
                (true, _) => stderr_s.to_string(),
                (_, true) => stdout_s.to_string(),
                (false, false) => format!("{}\n{}", stdout_s.trim(), stderr_s.trim()),
            };
            let ok = out.status.success();
            let stats = parse_cargo_test_output(&combined, "workspace", out.duration_ms, ok);
            let now = now_unix_ms();
            let overall_outcome = if !ok || stats.failed > 0 {
                TestOutcome::Failed
            } else if stats.errors > 0 {
                TestOutcome::Error
            } else if stats.passed > 0 && stats.skipped == 0 {
                TestOutcome::Passed
            } else {
                TestOutcome::Skipped
            };
            let snippet = truncate_str(&combined, 8192);
            for (idx, (tf, dh)) in dep_hashes.iter().enumerate() {
                records.push(CachedTestRecord {
                    test_file: tf.clone(),
                    dep_hash: dh.clone(),
                    outcome: overall_outcome,
                    passed: if idx == 0 { stats.passed } else { 0 },
                    failed: if idx == 0 { stats.failed } else { 0 },
                    skipped: if idx == 0 { stats.skipped } else { 0 },
                    errors: if idx == 0 { stats.errors } else { 0 },
                    duration_ms: if idx == 0 { stats.duration_ms.max(1) } else { 1 },
                    failed_nodeids: if idx == 0 {
                        stats.failed_nodeids.clone()
                    } else {
                        Vec::new()
                    },
                    output_snippet: if idx == 0 && !overall_outcome.is_green() {
                        snippet.clone()
                    } else {
                        String::new()
                    },
                    updated_unix_ms: now,
                    source: source_label.to_string(),
                    environment_hash: environment_hash.to_string(),
                    tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                    runner_mode: "cargo_test_unified".to_string(),
                    started_unix_ms: run_started,
                    completed_unix_ms: now,
                    dynamic_dependencies: Vec::new(),
                    // Unified multi-package results are never persisted as standalone per-file cache entries.
                    dynamic_dependencies_complete: false,
                    node_results: BTreeMap::new(),
                    external_module_stamps: BTreeMap::new(),
                    exit_code: if overall_outcome.is_green()
                        || overall_outcome == TestOutcome::Skipped
                    {
                        None
                    } else {
                        Some(out.status.code().filter(|&c| c != 0).unwrap_or(101))
                    },
                });
            }
            return Ok((records, snippet));
        }
    }
    for (crate_dir, crate_files) in &mut files_by_crate {
        crate_files.retain(|tf| !is_feature_disabled_test_file(crate_dir, tf));
    }

    let mut lib_groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut individual_files: Vec<String> = Vec::new();
    let mut skipped_orphan_files: BTreeSet<String> = BTreeSet::new();

    for test_file in dep_hashes.keys() {
        let crate_dir = rust_crate_dir_on_disk(&spec.root, test_file);
        if is_feature_disabled_test_file(&crate_dir, test_file) {
            continue;
        }
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(&crate_dir)
        };
        let rel_in = rel_path_in_crate(&crate_dir, test_file);
        let manifest = crate_manifest_info.get(&crate_dir);
        let has_lib = manifest.is_some_and(|m| m.lib_path.is_some());
        let is_lib_root = manifest
            .and_then(|m| m.lib_path.as_deref())
            .is_some_and(|lp| lp == rel_in);
        let is_custom_lib_crate = manifest
            .and_then(|m| m.lib_path.as_deref())
            .is_some_and(|lp| lp != "src/lib.rs");
        let is_custom_bin = manifest.is_some_and(|m| m.custom_bins.contains_key(rel_in));
        let is_custom_test = manifest.is_some_and(|m| m.custom_tests.contains_key(rel_in));
        let child_owner = manifest
            .map(|m| resolve_child_owner_cached(&crate_dir, &workdir, m, rel_in, explicit_cargo_target))
            .unwrap_or(RustTargetChildOwnership::None);
        let is_non_lib_child = matches!(
            child_owner,
            RustTargetChildOwnership::UniqueTest(_, _)
                | RustTargetChildOwnership::UniqueBin(_, _)
                | RustTargetChildOwnership::MultipleBins(_)
                | RustTargetChildOwnership::Ambiguous
        );
        let autotests = manifest.is_none_or(|m| m.autotests);
        let autobins = manifest.is_none_or(|m| m.autobins);
        let is_integration_owned = is_custom_test
            || (autotests
                && rust_integration_test_owner(&spec.root, &crate_dir, test_file).is_some())
            || matches!(child_owner, RustTargetChildOwnership::UniqueTest(_, _));
        let is_under_src = rel_in.starts_with("src/");
        let is_auto_bin_root = autobins
            && rel_in.strip_prefix("src/bin/").is_some_and(|bin_rel| {
                !bin_rel.contains('/')
                    || bin_rel
                        .strip_suffix("/main.rs")
                        .is_some_and(|d| !d.is_empty() && !d.contains('/'))
            });
        let is_crate_root_file = !is_integration_owned
            && (is_lib_root
                || is_custom_bin
                || (rel_in == "src/main.rs" && manifest.is_some_and(|m| m.main_bin.is_some()))
                || is_auto_bin_root);
        let crate_has_custom_path = crate_custom_path_flags
            .get(&crate_dir)
            .copied()
            .unwrap_or(false);
        // Fail fast BEFORE precompiling if a non-root `.rs` file in a `#[path]` crate has no
        // resolvable module owner: reject immediately when the user explicitly targeted that file,
        // and skip unmounted dead/orphan `.rs` files when targeting a crate directory/workspace
        // (matching `cargo test`, which never compiles unmounted files).
        if crate_has_custom_path
            && !is_integration_owned
            && !is_crate_root_file
            && matches!(child_owner, RustTargetChildOwnership::None)
        {
            let custom_pfx = manifest
                .and_then(|m| custom_mod_prefix_cached(&crate_dir, &workdir, m, rel_in));
            if custom_pfx.is_none() {
                if orig_request_explicitly_named_file(orig_slice_for_unif, test_file) {
                    return Err(invalid(format!(
                        "UNRESOLVED_RUST_MOD_PATH: Cannot safely determine module ownership for {test_file} because the crate uses custom #[path] modules; target the owning crate root or mounted module explicitly."
                    ))
                    .into());
                }
                skipped_orphan_files.insert(test_file.clone());
                continue;
            }
        }
        // Batch BOTH standard crates AND `#[path]` crates (including `src/lib.rs` root tests!)
        // into `lib_groups` whenever each module file resolves to a unique `[lib]` prefix, so
        // whole-crate runs execute in ONE batched `--lib` invocation instead of splitting `lib.rs`
        // or spawning `2N` sequential `cargo test` processes!
        let resolved_lib_mod_prefix: Option<String> = if is_lib_root
            && manifest.is_none_or(|m| m.lib_test_enabled)
            && !is_custom_bin
            && !is_custom_test
        {
            Some(String::new())
        } else if crate_has_custom_path {
            match &child_owner {
                RustTargetChildOwnership::UniqueLib(pfx) => Some(pfx.clone()),
                _ => None,
            }
        } else {
            rust_module_filter_for_file(test_file)
        };
        let lib_has_custom_harness =
            manifest.is_some_and(|m| m.harness_false_targets.contains("lib"));
        let is_lib_unit = !has_explicit_node
            && !has_k_or_harness_flags
            && is_under_src
            && resolved_lib_mod_prefix.is_some()
            && !lib_has_custom_harness
            && !is_integration_owned
            && !is_custom_bin
            && !is_custom_lib_crate
            && !is_non_lib_child
            && !test_file.ends_with("src/main.rs")
            && test_file != "src/main.rs"
            && !test_file.contains("src/bin/")
            && has_lib;
        if is_lib_unit
            && let Some(mod_pfx) = resolved_lib_mod_prefix
        {
            lib_groups
                .entry(crate_dir)
                .or_default()
                .push((test_file.clone(), mod_pfx));
        } else {
            individual_files.push(test_file.clone());
        }
    }
    if !skipped_orphan_files.is_empty() {
        for crate_files in files_by_crate.values_mut() {
            crate_files.retain(|tf| !skipped_orphan_files.contains(tf));
        }
        files_by_crate.retain(|_, v| !v.is_empty());
    }

    // When a crate has multiple cargo test invocations (e.g. `--lib` unit tests plus one or more
    // `--test <name>` integration tests), pre-compile all targeted artifacts in a single multi-core
    // `cargo test --no-run` pass so Cargo's jobserver builds and links them concurrently once.
    let mut precompiled_failed_crates: BTreeMap<String, (String, u64, i32)> = BTreeMap::new();
    let mut precompiled_executables: BTreeMap<(String, RustArtifactKind), PathBuf> = BTreeMap::new();
    let mut precompiled_duration_ms: BTreeMap<String, u64> = BTreeMap::new();

    let mut workspace_batched_crates: BTreeSet<String> = BTreeSet::new();
    let skip_ws_batch_for_partitioned_unified = is_cargo_workspace_root(&spec.root)
        && selected_crate_dirs_for_unif.len() >= 2
        && has_explicit_rs_file_targets(orig_slice_for_unif, has_explicit_node)
        && workspace_needs_unified_cargo_features(
            &spec.root,
            &selected_crate_dirs_for_unif,
            extra_args,
        );
    if files_by_crate.len() >= 2
        && !skip_ws_batch_for_partitioned_unified
        && cargo_args_eligible_for_ws_lib_batch(extra_args)
        && is_cargo_workspace_root(&spec.root)
    {
        let mut ws_packages: Vec<(String, String)> = Vec::new();
        for (crate_dir, crate_files) in &files_by_crate {
            let manifest = crate_manifest_info.get(crate_dir);
            let all_lib = manifest.is_some_and(|m| m.lib_path.is_some())
                && crate_files.iter().all(|tf| {
                    let rel_in = rel_path_in_crate(crate_dir, tf);
                    rust_integration_test_owner(&spec.root, crate_dir, tf).is_none()
                        && !manifest.is_some_and(|m| m.custom_bins.contains_key(rel_in) || m.custom_tests.contains_key(rel_in))
                        && !tf.ends_with("src/main.rs")
                        && tf != "src/main.rs"
                        && !tf.contains("src/bin/")
                });
            if all_lib
                && crate_is_root_workspace_member(&spec.root, crate_dir)
                && !crate_has_local_cargo_config(&spec.root, crate_dir)
                && let Some(pkg_name) = manifest.and_then(|m| m.pkg_name.as_ref())
            {
                ws_packages.push((crate_dir.clone(), pkg_name.clone()));
            }
        }
        if ws_packages.len() >= 2 {
            let mut command = Command::new(program);
            command.current_dir(&spec.root);
            apply_cargo_exec_env(&mut command, source_label);
            command.args(base_args);
            command.arg("test").arg("--no-run").arg("--message-format=json").arg("--lib");
            for (_, pkg_name) in &ws_packages { command.arg("-p").arg(pkg_name); }
            for a in extra_args { command.arg(a); }
            let output = run_command_with_timeout_tracked(&mut command, compile_timeout, 4 * 1024 * 1024, active_pgid, active_pgids)?;
            if output.timed_out {
                return Err(invalid(format!("cargo test compilation timed out after {}s", compile_timeout.as_secs())).into());
            }
            if output.cancelled {
                return Err(invalid("TEST_CANCELLED: cargo test child process group was terminated").into());
            }
            let parsed = parse_cargo_test_executables_workspace_json(&output.stdout, &spec.root);
            let per_crate_ms = (output.duration_ms / (ws_packages.len() as u64)).max(1);
            for (crate_dir, _) in &ws_packages {
                if parsed.contains_key(&(crate_dir.clone(), RustArtifactKind::Lib)) {
                    workspace_batched_crates.insert(crate_dir.clone());
                    precompiled_duration_ms.insert(crate_dir.clone(), per_crate_ms);
                }
            }
            for (k, v) in parsed { precompiled_executables.insert(k, v); }
            if !output.status.success() {
                let exit_code = output.status.code().filter(|&c| c != 0).unwrap_or(101);
                for (failed_crate, excerpt) in parse_cargo_failed_packages_from_json(&output.stdout, &ws_packages) {
                    workspace_batched_crates.insert(failed_crate.clone());
                    precompiled_failed_crates.insert(failed_crate, (excerpt, per_crate_ms, exit_code));
                }
            }
        }
    }

    for (crate_dir, crate_files) in &files_by_crate {
        if workspace_batched_crates.contains(crate_dir) {
            continue;
        }
        let lib_count = lib_groups.get(crate_dir).map_or(0, Vec::len);
        let indiv_count = crate_files.len().saturating_sub(if lib_count > 1 { lib_count } else { 0 });
        let total_invocations = usize::from(lib_count > 1) + indiv_count;
        if total_invocations == 0 {
            continue;
        }
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(crate_dir)
        };
        let manifest = crate_manifest_info.get(crate_dir);
        let main_bin_opt = manifest.and_then(|m| m.main_bin.clone());
        let has_lib = manifest.is_some_and(|m| m.lib_path.is_some());
        let mut need_lib = lib_count > 0;
        let mut need_bins = false;
        let mut specific_bins = BTreeSet::new();
        let mut specific_tests = BTreeSet::new();
        for tf in crate_files {
            let rel_in = rel_path_in_crate(crate_dir, tf);
            let child_owner = manifest
                .map(|m| {
                    resolve_child_owner_cached(crate_dir, &workdir, m, rel_in, explicit_cargo_target)
                })
                .unwrap_or(RustTargetChildOwnership::None);
            let bin_is_feature_eligible = |bn: &str| -> bool {
                manifest
                    .and_then(|m| m.custom_bin_required_features.get(bn))
                    .is_none_or(|rf| cargo_required_features_satisfied(&workdir, rf, extra_args))
            };
            let test_is_feature_eligible = |tn: &str| -> bool {
                manifest
                    .and_then(|m| m.custom_test_required_features.get(tn))
                    .is_none_or(|rf| cargo_required_features_satisfied(&workdir, rf, extra_args))
            };
            if explicit_cargo_target == Some("lib") {
                need_lib = true;
            } else if explicit_cargo_target == Some("bins") {
                if let Some(custom_bins) = manifest.and_then(|m| m.custom_bins.get(rel_in)) {
                    for bn in custom_bins {
                        if bin_is_feature_eligible(bn) {
                            specific_bins.insert(bn.clone());
                        }
                    }
                } else if let RustTargetChildOwnership::MultipleBins(ref bin_list) = child_owner {
                    for (bn, _) in bin_list {
                        if !bn.is_empty() {
                            if bin_is_feature_eligible(bn) {
                                specific_bins.insert(bn.clone());
                            }
                        } else {
                            need_bins = true;
                        }
                    }
                } else if let RustTargetChildOwnership::UniqueBin(ref bn, _) = child_owner {
                    if !bn.is_empty() {
                        if bin_is_feature_eligible(bn) {
                            specific_bins.insert(bn.clone());
                        }
                    } else {
                        need_bins = true;
                    }
                } else if (tf.ends_with("src/main.rs") || tf == "src/main.rs")
                    && let Some(ref main_bin) = main_bin_opt
                {
                    if bin_is_feature_eligible(main_bin) {
                        specific_bins.insert(main_bin.clone());
                    }
                } else if let Some((_, bin_rel)) = tf.rsplit_once("src/bin/")
                    && let Some(bin_name) = rust_bin_name_from_bin_rel(bin_rel)
                {
                    if bin_is_feature_eligible(&bin_name) {
                        specific_bins.insert(bin_name);
                    }
                } else {
                    need_bins = true;
                }
            } else if let Some(wanted_bin) =
                explicit_cargo_target.and_then(|ct| ct.strip_prefix("bin:"))
            {
                specific_bins.insert(wanted_bin.to_string());
            } else if let Some(wanted_test) =
                explicit_cargo_target.and_then(|ct| ct.strip_prefix("test:"))
            {
                specific_tests.insert(wanted_test.to_string());
            } else if let RustTargetChildOwnership::MultipleBins(ref bin_list) = child_owner {
                for (bn, _) in bin_list {
                    if !bn.is_empty() {
                        if manifest.is_none_or(|m| !m.bin_test_disabled.contains(bn))
                            && bin_is_feature_eligible(bn)
                        {
                            specific_bins.insert(bn.clone());
                        }
                    } else {
                        need_bins = true;
                    }
                }
            } else if let Some(custom_tests) = manifest.and_then(|m| m.custom_tests.get(rel_in)) {
                for tn in custom_tests {
                    let eligible = manifest.is_none_or(|m| !m.test_disabled.contains(tn))
                        && test_is_feature_eligible(tn);
                    if eligible {
                        specific_tests.insert(tn.clone());
                    }
                }
                if manifest.is_some_and(|m| {
                    m.lib_test_enabled && m.lib_path.as_deref() == Some(rel_in)
                }) {
                    need_lib = true;
                }
                if let Some(custom_bins) = manifest.and_then(|m| m.custom_bins.get(rel_in)) {
                    for bn in custom_bins {
                        let eligible = manifest.is_none_or(|m| !m.bin_test_disabled.contains(bn))
                            && bin_is_feature_eligible(bn);
                        if eligible {
                            specific_bins.insert(bn.clone());
                        }
                    }
                }
            } else if let RustTargetChildOwnership::UniqueTest(target_name, _) = child_owner {
                if manifest.is_none_or(|m| !m.test_disabled.contains(&target_name))
                    && test_is_feature_eligible(&target_name)
                {
                    specific_tests.insert(target_name);
                }
            } else if let RustTargetChildOwnership::UniqueBin(bin_name, _) = child_owner {
                if !bin_name.is_empty() {
                    if manifest.is_none_or(|m| !m.bin_test_disabled.contains(&bin_name))
                        && bin_is_feature_eligible(&bin_name)
                    {
                        specific_bins.insert(bin_name);
                    }
                } else {
                    need_bins = true;
                }
            } else if manifest.is_none_or(|m| m.autotests)
                && let Some((target_name, _)) =
                    rust_integration_test_owner(&spec.root, crate_dir, tf)
            {
                specific_tests.insert(target_name);
            } else if let Some(custom_bins) = manifest.and_then(|m| m.custom_bins.get(rel_in)) {
                for bn in custom_bins {
                    let eligible = explicit_cargo_target.is_some()
                        || (manifest.is_none_or(|m| !m.bin_test_disabled.contains(bn))
                            && manifest
                                .and_then(|m| m.custom_bin_required_features.get(bn))
                                .is_none_or(|rf| {
                                    cargo_required_features_satisfied(&workdir, rf, extra_args)
                                }));
                    if eligible {
                        specific_bins.insert(bn.clone());
                    }
                }
                if manifest.is_some_and(|m| {
                    m.lib_test_enabled && m.lib_path.as_deref() == Some(rel_in)
                }) {
                    need_lib = true;
                }
            } else if tf.ends_with("src/main.rs") || tf == "src/main.rs" {
                if let Some(ref main_bin) = main_bin_opt {
                    specific_bins.insert(main_bin.clone());
                } else {
                    need_bins = true;
                }
            } else if let Some((_, bin_rel)) = tf.rsplit_once("src/bin/")
                && let Some(bin_name) = rust_bin_name_from_bin_rel(bin_rel)
            {
                specific_bins.insert(bin_name);
            } else if has_lib
                && (rel_in.starts_with("src/")
                    || manifest
                        .and_then(|m| m.lib_path.as_deref())
                        .is_some_and(|lp| lp == rel_in))
            {
                need_lib = true;
            } else if let Some(ref main_bin) = main_bin_opt {
                specific_bins.insert(main_bin.clone());
            } else {
                need_bins = true;
            }
        }
        if !need_lib && !need_bins && specific_bins.is_empty() && specific_tests.is_empty() {
            // Never invoke bare `cargo test --no-run` without target selectors (which compiles every
            // binary, integration test, and test-enabled example in the crate).
            continue;
        }
        let extra_has_pkg = extra_args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "-p" || a == "--package" || a.starts_with("-p=") || a.starts_with("--package="));
        let (pre_cwd, pre_pkg_for_cwd): (&Path, Option<String>) =
            if let Some(ref ecwd) = explicit_cargo_cwd
                && ecwd != &workdir
                && !extra_has_pkg
                && let Some(pn) = cargo_manifest_package_name(&workdir)
            {
                (ecwd.as_path(), Some(pn))
            } else if !extra_has_pkg
                && ((is_cargo_workspace_root(&spec.root)
                    && crate_is_root_workspace_member(&spec.root, crate_dir))
                    || has_enclosing_cargo_workspace(&workdir))
                && let Some(pn) = cargo_manifest_package_name(&workdir)
            {
                (workdir.as_path(), Some(pn))
            } else {
                (workdir.as_path(), None)
            };
        let mut command = Command::new(program);
        command.current_dir(pre_cwd);
        apply_cargo_exec_env(&mut command, source_label);
        command.args(base_args);
        command.arg("test").arg("--no-run").arg("--message-format=json");
        if let Some(ref pn) = pre_pkg_for_cwd {
            command.arg("-p").arg(pn);
        }
        if need_lib {
            command.arg("--lib");
        }
        if need_bins {
            command.arg("--bins");
        }
        for bin_name in &specific_bins {
            command.arg("--bin").arg(bin_name);
        }
        for test_name in &specific_tests {
            command.arg("--test").arg(test_name);
        }
        let mut ea_idx = 0usize;
        while ea_idx < extra_args.len() {
            let arg = &extra_args[ea_idx];
            if arg == "--" {
                break;
            }
            if arg == "--no-run" || arg.starts_with("--message-format=") {
                ea_idx += 1;
                continue;
            }
            if arg == "--message-format" {
                ea_idx += 2;
                continue;
            }
            command.arg(arg);
            ea_idx += 1;
        }
        let output = run_command_with_timeout_tracked(
            &mut command,
            compile_timeout,
            4 * 1024 * 1024,
            active_pgid,
            active_pgids,
        )?;
        if output.timed_out {
            return Err(invalid(format!(
                "cargo test compilation timed out after {}s",
                compile_timeout.as_secs()
            ))
            .into());
        }
        if output.cancelled {
            return Err(
                invalid("TEST_CANCELLED: cargo test child process group was terminated").into(),
            );
        }
        if !output.status.success() {
            let combined_out =
                extract_cargo_json_compile_errors(&output.stdout, &output.stderr);
            let fail_code = output.status.code().filter(|&c| c != 0).unwrap_or(101);
            precompiled_failed_crates
                .insert(crate_dir.clone(), (combined_out, output.duration_ms, fail_code));
        } else {
            precompiled_duration_ms.insert(crate_dir.clone(), output.duration_ms);
            for (kind, exe_path) in parse_cargo_test_executables_json(&output.stdout) {
                precompiled_executables.insert((crate_dir.clone(), kind), exe_path);
            }
        }
    }

    let mut listed_tests_cache: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();

    for (crate_dir, group_files) in lib_groups {
        if group_files.len() <= 1 {
            individual_files.extend(group_files.into_iter().map(|(tf, _)| tf));
            continue;
        }
        if precompiled_failed_crates.contains_key(&crate_dir) {
            individual_files.extend(group_files.into_iter().map(|(tf, _)| tf));
            continue;
        }
        let run_started_unix_ms = now_unix_ms();
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(&crate_dir)
        };
        let (grp_cargo_extra, grp_harness_extra): (&[String], &[String]) =
            match extra_args.iter().position(|a| a == "--") {
                Some(sep_idx) => (&extra_args[..sep_idx], &extra_args[sep_idx + 1..]),
                None => (extra_args, &[]),
            };
        let grp_extra_has_pkg = grp_cargo_extra.iter().any(|a| {
            a == "-p"
                || a == "--package"
                || a.starts_with("-p=")
                || a.starts_with("--package=")
        });
        let (grp_cwd, grp_pkg_for_cwd): (&Path, Option<String>) =
            if let Some(ref ecwd) = explicit_cargo_cwd
                && ecwd != &workdir
                && !grp_extra_has_pkg
                && let Some(pn) = cargo_manifest_package_name(&workdir)
            {
                (ecwd.as_path(), Some(pn))
            } else if !grp_extra_has_pkg
                && ((is_cargo_workspace_root(&spec.root)
                    && crate_is_root_workspace_member(&spec.root, &crate_dir))
                    || has_enclosing_cargo_workspace(&workdir))
                && let Some(pn) = cargo_manifest_package_name(&workdir)
            {
                (workdir.as_path(), Some(pn))
            } else {
                (workdir.as_path(), None)
            };
        let mut harness_args = Vec::new();
        if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
            harness_args.push("--ignored".to_string());
        }
        let has_lib_root = group_files.iter().any(|(_, pfx)| pfx.is_empty());
        let module_filters: Vec<&str> = group_files
            .iter()
            .map(|(_, pfx)| pfx.as_str())
            .filter(|pfx| !pfx.is_empty())
            .collect();
        let selected_prefix_set: BTreeSet<&str> = module_filters.iter().copied().collect();
        let mut exact_chunks: Option<Vec<Vec<String>>> = None;
        let mut compile_fail_outcome: Option<(String, u64, i32)> = None;
        if k_expr.is_none_or(|k| k.trim().is_empty())
            && grp_harness_extra.is_empty()
            && (has_lib_root || !module_filters.is_empty())
        {
            // Enumerate `-- --list` ONCE (via the precompiled test binary when available) and pass
            // `-- --exact` with exact prefix-matched test names so libtest substring matching
            // (e.g. `a::` matching `qa::test`) can never execute or fail on unrelated modules.
            // When 100% of listed tests are selected, run WITHOUT `--exact` to avoid passing
            // thousands of test names on the command line (eliminating `ARG_MAX` / `E2BIG`!).
            let lib_flag = vec!["--lib".to_string()];
            match list_rust_target_tests(
                &mut listed_tests_cache,
                spec,
                &crate_dir,
                "lib",
                Some(&RustArtifactKind::Lib),
                &precompiled_executables,
                precompiled_duration_ms.contains_key(&crate_dir),
                program,
                base_args,
                grp_cwd,
                grp_pkg_for_cwd.as_deref(),
                &lib_flag,
                grp_cargo_extra,
                source_label,
                timeout,
                active_pgid,
                active_pgids,
                "grouped lib modules",
            )? {
                RustTargetListOutcome::Listed(listed_names) => {
                    let mut excluded_child_prefixes: Vec<String> = Vec::new();
                    let mut group_ambiguous_prefixes: Vec<(String, String)> = Vec::new();
                    for (tf, mod_pfx) in &group_files {
                        let (child_pfxs, amb_pfxs) =
                            sibling_module_prefixes_and_ambiguity_for_root(
                                &spec.root,
                                &crate_dir,
                                tf,
                            );
                        for cp in child_pfxs {
                            let full_cp = format!("{mod_pfx}{cp}");
                            if !selected_prefix_set.contains(full_cp.as_str()) {
                                excluded_child_prefixes.push(full_cp);
                            }
                        }
                        for ap in amb_pfxs {
                            group_ambiguous_prefixes.push((format!("{mod_pfx}{ap}"), tf.clone()));
                        }
                    }
                    let mut exact_names: Vec<String> = Vec::new();
                    for name in &listed_names {
                        let best_mod_len = module_filters
                            .iter()
                            .filter(|pfx| name.starts_with(**pfx))
                            .map(|pfx| pfx.len())
                            .max()
                            .unwrap_or(0);
                        let best_selected_len = if best_mod_len > 0 {
                            best_mod_len
                        } else if has_lib_root {
                            1
                        } else {
                            0
                        };
                        if best_selected_len == 0 {
                            continue;
                        }
                        if let Some((_, owner_file)) = group_ambiguous_prefixes
                            .iter()
                            .filter(|(ap, _)| {
                                name.starts_with(ap.as_str()) && ap.len() > best_selected_len
                            })
                            .max_by_key(|(ap, _)| ap.len())
                        {
                            return Err(invalid(format!(
                                "AMBIGUOUS_CONDITIONAL_MODULE: test '{name}' in {owner_file} belongs to a module declared both externally and inline under conditional compilation; cannot safely scope."
                            ))
                            .into());
                        }
                        let best_excluded_len = excluded_child_prefixes
                            .iter()
                            .filter(|ex| name.starts_with(ex.as_str()))
                            .map(String::len)
                            .max()
                            .unwrap_or(0);
                        if best_selected_len > best_excluded_len {
                            exact_names.push(name.clone());
                        }
                    }
                    let all_tests_selected =
                        !listed_names.is_empty() && exact_names.len() == listed_names.len();
                    if all_tests_selected {
                        // Every test in the `--lib` binary is selected: run unfiltered!
                        exact_chunks = None;
                    } else if exact_names.is_empty() {
                        exact_chunks = Some(vec![vec!["__tctx_no_matching_lib_tests__".to_string()]]);
                    } else {
                        const MAX_EXACT_ARGV_BYTES: usize = 64 * 1024;
                        exact_chunks =
                            Some(chunk_exact_test_names(&exact_names, MAX_EXACT_ARGV_BYTES));
                    }
                }
                RustTargetListOutcome::CompileFailed {
                    excerpt,
                    duration_ms,
                    exit_code,
                } => {
                    compile_fail_outcome = Some((excerpt, duration_ms, exit_code));
                }
            }
        }
        if let Some((excerpt, dur_ms, fail_code)) = compile_fail_outcome {
            let now = now_unix_ms();
            let snippet = truncate_str(&excerpt, 8192);
            if !snippet.trim().is_empty() {
                all_outputs.push(snippet.clone());
            }
            for (idx, (tf, _)) in group_files.into_iter().enumerate() {
                let Some(dep_hash) = dep_hashes.get(&tf) else {
                    continue;
                };
                records.push(CachedTestRecord {
                    test_file: tf.clone(),
                    dep_hash: dep_hash.clone(),
                    outcome: TestOutcome::Error,
                    passed: 0,
                    failed: 0,
                    skipped: 0,
                    errors: if idx == 0 { 1 } else { 0 },
                    duration_ms: if idx == 0 { dur_ms.max(1) } else { 1 },
                    failed_nodeids: vec![format!("compile:{tf}")],
                    output_snippet: snippet.clone(),
                    updated_unix_ms: now,
                    source: source_label.to_string(),
                    environment_hash: environment_hash.to_string(),
                    tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                    runner_mode: "cargo_test_batch".to_string(),
                    started_unix_ms: run_started_unix_ms,
                    completed_unix_ms: now,
                    dynamic_dependencies: Vec::new(),
                    dynamic_dependencies_complete: false,
                    node_results: BTreeMap::new(),
                    external_module_stamps: BTreeMap::new(),
                    exit_code: Some(fail_code),
                });
            }
            continue;
        }
        harness_args.extend(grp_harness_extra.iter().cloned());

        let group_file_refs: Vec<&str> = group_files.iter().map(|(tf, _)| tf.as_str()).collect();
        let direct_lib_exe: Option<PathBuf> = if grp_cargo_extra.is_empty()
            && can_use_direct_rust_exe(&spec.root, &crate_dir, &workdir, &group_file_refs)
        {
            precompiled_executables
                .get(&(crate_dir.clone(), RustArtifactKind::Lib))
                .filter(|p| p.is_file())
                .cloned()
        } else {
            None
        };
        // Once `--no-run` precompilation has already succeeded for this crate, enforce the
        // test execution `timeout` (not the 600s `compile_timeout`) so a hanging Rust test
        // terminates promptly at the configured deadline.
        let group_timeout = if direct_lib_exe.is_some()
            || precompiled_duration_ms.contains_key(&crate_dir)
        {
            timeout
        } else {
            compile_timeout
        };
        const CARGO_TEST_MAX_BYTES: usize = 2 * 1024 * 1024;
        let run_chunks: Vec<Option<Vec<String>>> = match exact_chunks {
            Some(chunks) => chunks.into_iter().map(Some).collect(),
            None => vec![None],
        };
        let mut combined_out = String::new();
        let mut total_group_dur_ms = 0u64;
        let mut overall_success = true;
        let mut output_truncated = false;
        let mut group_exit_code = 101i32;
        let grp_k_terms: Vec<&str> = k_expr
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(crate::runner::k_pruner::split_rust_k_or_terms)
            .unwrap_or_default();
        for chunk_opt in run_chunks {
            let mut chunk_harness = harness_args.clone();
            if let Some(ref names) = chunk_opt {
                chunk_harness.push("--exact".to_string());
                chunk_harness.extend(names.iter().cloned());
            }
            let mut command = if let Some(ref exe_path) = direct_lib_exe {
                let mut cmd = Command::new(exe_path);
                cmd.current_dir(&workdir);
                apply_direct_rust_exe_env(&mut cmd, &workdir, source_label);
                for term in &grp_k_terms {
                    cmd.arg(term);
                }
                cmd.args(&chunk_harness);
                cmd
            } else {
                let mut cmd = Command::new(program);
                cmd.current_dir(grp_cwd);
                apply_cargo_exec_env(&mut cmd, source_label);
                cmd.args(base_args);
                cmd.arg("test").arg("--lib");
                if let Some(ref pn) = grp_pkg_for_cwd {
                    cmd.arg("-p").arg(pn);
                }
                if grp_k_terms.len() == 1 {
                    cmd.arg(grp_k_terms[0]);
                }
                for arg in grp_cargo_extra {
                    cmd.arg(arg);
                }
                if grp_k_terms.len() > 1 || !chunk_harness.is_empty() {
                    cmd.arg("--");
                    if grp_k_terms.len() > 1 {
                        for term in &grp_k_terms {
                            cmd.arg(term);
                        }
                    }
                    cmd.args(&chunk_harness);
                }
                cmd
            };
            let output = run_command_with_timeout_tracked(
                &mut command,
                group_timeout,
                CARGO_TEST_MAX_BYTES,
                active_pgid,
                active_pgids,
            )?;
            if output.timed_out {
                return Err(invalid(format!(
                    "cargo test execution timed out after {}s",
                    group_timeout.as_secs()
                ))
                .into());
            }
            if output.cancelled {
                return Err(
                    invalid("TEST_CANCELLED: cargo test child process group was terminated").into(),
                );
            }
            total_group_dur_ms = total_group_dur_ms.saturating_add(output.duration_ms);
            if output.stdout.len() >= CARGO_TEST_MAX_BYTES
                || output.stderr.len() >= CARGO_TEST_MAX_BYTES
            {
                output_truncated = true;
            }
            if !output.status.success() {
                overall_success = false;
                group_exit_code = output.status.code().filter(|&c| c != 0).unwrap_or(101);
            }
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let stderr_str = String::from_utf8_lossy(&output.stderr);
            let piece = match (stdout_str.trim().is_empty(), stderr_str.trim().is_empty()) {
                (true, _) => stderr_str.to_string(),
                (_, true) => stdout_str.to_string(),
                (false, false) => format!("{}\n{}", stdout_str.trim(), stderr_str.trim()),
            };
            if !piece.trim().is_empty() {
                if !combined_out.is_empty() {
                    combined_out.push('\n');
                }
                combined_out.push_str(&piece);
            }
        }
        let wants_full_stdout = grp_harness_extra
            .iter()
            .any(|a| matches!(a.as_str(), "--nocapture" | "--show-output"));
        let snippet_cap = if wants_full_stdout { 32768 } else { 8192 };
        let snippet = truncate_str(&combined_out, snippet_cap);
        if !snippet.trim().is_empty() {
            all_outputs.push(snippet.clone());
        }
        let mut demuxed = demux_cargo_lib_output_with_prefixes(
            &combined_out,
            &group_files,
            total_group_dur_ms,
            overall_success,
        );
        let crate_total_files = files_by_crate
            .get(&crate_dir)
            .map_or(group_files.len(), Vec::len)
            .max(1) as u64;
        // Attribute precompiled `cargo test --no-run` wall time across ALL grouped `--lib` runs
        // (both direct-binary AND `cargo test --lib` fallback) so `saved_ms` reflects actual
        // compile + run wall-clock savings rather than post-build execution milliseconds alone.
        let compile_share_ms = precompiled_duration_ms
            .get(&crate_dir)
            .copied()
            .unwrap_or(0)
            / crate_total_files;
        let now = now_unix_ms();
        let mut group_recorded_failure = false;
        let mut first_unreported_group_file: Option<(String, String)> = None;
        let mut first_group_file: Option<(String, String)> = None;
        for (test_file, mod_pfx) in group_files {
            let Some(dep_hash) = dep_hashes.get(&test_file) else {
                continue;
            };
            if first_group_file.is_none() {
                first_group_file = Some((test_file.clone(), dep_hash.clone()));
            }
            let mut stats = demuxed.remove(&test_file).unwrap_or_default();
            if output_truncated {
                stats.node_results.clear();
            }
            // Clear per-node cache entries on ANY file in the grouped `--lib` run that declares
            // external child modules (e.g. `src/lib.rs` OR parent module `src/a.rs` declaring `mod b;`)
            // so a child module's test can never be cached under its parent file's node cache.
            if !sibling_module_prefixes_for_crate_root(&spec.root, &crate_dir, &test_file)
                .is_empty()
            {
                stats.node_results.clear();
            }
            if stats.passed == 0
                && stats.failed == 0
                && stats.skipped == 0
                && stats.errors == 0
                && !overall_success
            {
                if first_unreported_group_file.is_none() {
                    first_unreported_group_file = Some((test_file.clone(), dep_hash.clone()));
                }
                continue;
            }
            let zero_test_filtered = stats.passed == 0
                && stats.failed == 0
                && stats.skipped == 0
                && stats.errors == 0
                && !mod_pfx.is_empty();
            let k_filtered_out =
                k_expr.is_some_and(|k| !k.trim().is_empty()) && zero_test_filtered;
            let outcome = if stats.failed > 0 {
                TestOutcome::Failed
            } else if stats.errors > 0 {
                TestOutcome::Error
            } else if (stats.passed > 0 && stats.skipped == 0)
                || (k_filtered_out && overall_success)
            {
                TestOutcome::Passed
            } else if (stats.skipped > 0 || zero_test_filtered) && overall_success {
                TestOutcome::Skipped
            } else if overall_success {
                TestOutcome::Passed
            } else {
                TestOutcome::Failed
            };
            if !outcome.is_green() && outcome != TestOutcome::Skipped {
                group_recorded_failure = true;
            }
            records.push(CachedTestRecord {
                test_file: test_file.clone(),
                dep_hash: dep_hash.clone(),
                outcome,
                passed: stats.passed,
                failed: stats.failed,
                skipped: stats.skipped,
                errors: stats.errors,
                duration_ms: stats.duration_ms.max(1).saturating_add(compile_share_ms),
                failed_nodeids: stats.failed_nodeids,
                output_snippet: if outcome.is_green() {
                    String::new()
                } else {
                    snippet.clone()
                },
                updated_unix_ms: now,
                source: source_label.to_string(),
                environment_hash: environment_hash.to_string(),
                tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                runner_mode: "cargo_test_batch".to_string(),
                started_unix_ms: run_started_unix_ms,
                completed_unix_ms: now,
                dynamic_dependencies: Vec::new(),
                dynamic_dependencies_complete: overall_success
                    && !output_truncated
                    && (!zero_test_filtered || k_filtered_out),
                node_results: stats.node_results,
                external_module_stamps: BTreeMap::new(),
                exit_code: if outcome.is_green() || outcome == TestOutcome::Skipped {
                    None
                } else {
                    Some(group_exit_code)
                },
            });
        }
        // If the grouped Cargo process exited nonzero (e.g. panicked/aborted after one test
        // printed `ok` and before another reported), NEVER let the batch aggregate as `"passed"`:
        // record an explicit uncacheable Error for the unreported (or first) group file!
        if !overall_success
            && !group_recorded_failure
            && let Some((err_tf, err_dh)) = first_unreported_group_file.or(first_group_file)
        {
            records.push(CachedTestRecord {
                test_file: err_tf.clone(),
                dep_hash: err_dh,
                outcome: TestOutcome::Error,
                passed: 0,
                failed: 0,
                skipped: 0,
                errors: 1,
                duration_ms: total_group_dur_ms.max(1),
                failed_nodeids: vec![format!("cargo_process_exit:{err_tf}")],
                output_snippet: snippet.clone(),
                updated_unix_ms: now,
                source: source_label.to_string(),
                environment_hash: environment_hash.to_string(),
                tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                runner_mode: "cargo_test_batch".to_string(),
                started_unix_ms: run_started_unix_ms,
                completed_unix_ms: now,
                dynamic_dependencies: Vec::new(),
                dynamic_dependencies_complete: false,
                node_results: BTreeMap::new(),
                external_module_stamps: BTreeMap::new(),
                exit_code: Some(group_exit_code),
            });
        }
    }

    let mut direct_parallel_tasks: Vec<(String, String, PathBuf, PathBuf, Option<String>, u64)> =
        Vec::new();
    let mut sequential_files: Vec<String> = Vec::new();

    let mut seen_outputs: std::collections::HashSet<String> =
        all_outputs.iter().cloned().collect();
    for test_file in &individual_files {
        let Some(dep_hash) = dep_hashes.get(test_file) else {
            continue;
        };
        let run_started_unix_ms = now_unix_ms();
        let crate_dir = rust_crate_dir_on_disk(&spec.root, test_file);
        if let Some((combined_out, dur_ms, fail_code)) = precompiled_failed_crates.get(&crate_dir) {
            let snippet = truncate_str(combined_out, 8192);
            if !snippet.trim().is_empty() && seen_outputs.insert(snippet.clone()) {
                all_outputs.push(snippet.clone());
            }
            let stats = parse_cargo_test_output(combined_out, test_file, *dur_ms, false);
            let now = now_unix_ms();
            records.push(CachedTestRecord {
                test_file: test_file.clone(),
                dep_hash: dep_hash.clone(),
                outcome: if stats.errors > 0 {
                    TestOutcome::Error
                } else {
                    TestOutcome::Failed
                },
                passed: stats.passed,
                failed: stats.failed,
                skipped: stats.skipped,
                errors: stats.errors,
                duration_ms: stats.duration_ms.max(1),
                failed_nodeids: stats.failed_nodeids,
                output_snippet: snippet,
                updated_unix_ms: now,
                source: source_label.to_string(),
                environment_hash: environment_hash.to_string(),
                tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                runner_mode: "cargo_test".to_string(),
                started_unix_ms: run_started_unix_ms,
                completed_unix_ms: now,
                dynamic_dependencies: Vec::new(),
                dynamic_dependencies_complete: true,
                node_results: stats.node_results,
                external_module_stamps: BTreeMap::new(),
                exit_code: Some(*fail_code),
            });
            continue;
        }
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(&crate_dir)
        };
        let explicit_node_filter: Option<String> = invocation_targets.iter().find_map(|t| {
            let (f, node) = t.split_once("::")?;
            let norm_f = f.trim().trim_start_matches("./").replace('\\', "/");
            if &norm_f == test_file {
                Some(node.to_string())
            } else {
                None
            }
        });
        let main_bin_opt = crate_manifest_info
            .get(&crate_dir)
            .and_then(|m| m.main_bin.clone());
        let has_lib = crate_manifest_info
            .get(&crate_dir)
            .is_some_and(|m| m.lib_path.is_some());
        let direct_exe = if extra_args.is_empty() {
            let kind_opt = if crate::ast_graph::is_rust_integration_test_path(test_file) {
                crate::ast_graph::rust_integration_test_target_name(test_file)
                    .map(RustArtifactKind::IntegrationTest)
            } else if let Some((_, bin_rel)) = test_file.rsplit_once("src/bin/") {
                Path::new(bin_rel)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|stem| RustArtifactKind::Bin(stem.to_string()))
            } else if test_file.ends_with("src/main.rs") || test_file == "src/main.rs" {
                main_bin_opt.map(RustArtifactKind::Bin)
            } else if has_lib {
                Some(RustArtifactKind::Lib)
            } else {
                main_bin_opt.map(RustArtifactKind::Bin)
            };
            // Always execute via `cargo test` rather than invoking the precompiled binary directly
            // so Cargo provides `CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, `LD_LIBRARY_PATH`, `[env]`, etc.
            let _ = (&kind_opt, &precompiled_executables);
            None::<PathBuf>
        } else {
            None
        };
        if let Some(exe_path) = direct_exe {
            let filter_arg = explicit_node_filter
                .or_else(|| k_expr.map(ToOwned::to_owned))
                .or_else(|| rust_module_filter_for_file(test_file));
            let crate_total_files = files_by_crate
                .get(&crate_dir)
                .map_or(1, Vec::len)
                .max(1) as u64;
            let compile_share_ms = precompiled_duration_ms
                .get(&crate_dir)
                .copied()
                .unwrap_or(0)
                / crate_total_files;
            direct_parallel_tasks.push((
                test_file.clone(),
                dep_hash.clone(),
                workdir,
                exe_path,
                filter_arg,
                compile_share_ms,
            ));
        } else {
            sequential_files.push(test_file.clone());
        }
    }

    if !direct_parallel_tasks.is_empty() {
        let workers = crate::pressure::effective_parallel_workers(4)
            .min(direct_parallel_tasks.len());
        let chunk_size = direct_parallel_tasks.len().div_ceil(workers).max(1);
        let ignore_flag = mark_expr.is_some_and(|m| m == "ignore" || m == "ignored");
        let active_lane = crate::runner::cargo_lanes::current_cargo_lane();
        let chunk_results: Vec<Result<Vec<(CachedTestRecord, String)>>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = direct_parallel_tasks
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || -> Result<Vec<(CachedTestRecord, String)>> {
                            let _lane_guard =
                                crate::runner::cargo_lanes::CargoLaneGuard::enter(active_lane);
                            let mut local_out = Vec::with_capacity(chunk.len());
                            for (
                                test_file,
                                dep_hash,
                                workdir,
                                exe_path,
                                filter_arg,
                                compile_share_ms,
                            ) in chunk
                            {
                                let run_started_unix_ms = now_unix_ms();
                                let mut cmd = Command::new(exe_path);
                                cmd.current_dir(workdir);
                                apply_cargo_exec_env(&mut cmd, source_label);
                                if ignore_flag {
                                    cmd.arg("--ignored");
                                }
                                if let Some(f) = filter_arg
                                    && !f.trim().is_empty()
                                {
                                    cmd.arg(f);
                                }
                                const CARGO_DIRECT_MAX_BYTES: usize = 2 * 1024 * 1024;
                                let output = run_command_with_timeout_tracked(
                                    &mut cmd,
                                    timeout,
                                    CARGO_DIRECT_MAX_BYTES,
                                    None,
                                    active_pgids,
                                )?;
                                if output.timed_out {
                                    return Err(invalid(format!(
                                        "cargo test execution timed out after {}s",
                                        spec.policy.pytest_timeout_secs
                                    ))
                                    .into());
                                }
                                if output.cancelled {
                                    return Err(invalid(
                                        "TEST_CANCELLED: cargo test child process group was terminated",
                                    )
                                    .into());
                                }
                                let output_truncated = output.stdout.len() >= CARGO_DIRECT_MAX_BYTES
                                    || output.stderr.len() >= CARGO_DIRECT_MAX_BYTES;
                                let stdout_str = String::from_utf8_lossy(&output.stdout);
                                let stderr_str = String::from_utf8_lossy(&output.stderr);
                                let combined_out =
                                    match (stdout_str.trim().is_empty(), stderr_str.trim().is_empty())
                                    {
                                        (true, _) => stderr_str.to_string(),
                                        (_, true) => stdout_str.to_string(),
                                        (false, false) => {
                                            format!("{}\n{}", stdout_str.trim(), stderr_str.trim())
                                        }
                                    };
                                let snippet = truncate_str(&combined_out, 8192);
                                let overall_success = output.status.success();
                                let mut stats = parse_cargo_test_output(
                                    &combined_out,
                                    test_file,
                                    output.duration_ms,
                                    overall_success,
                                );
                                if output_truncated {
                                    stats.node_results.clear();
                                }
                                let outcome = if stats.failed > 0 {
                                    TestOutcome::Failed
                                } else if stats.errors > 0 {
                                    TestOutcome::Error
                                } else if stats.passed > 0 && stats.skipped == 0 {
                                    TestOutcome::Passed
                                } else if stats.skipped > 0 && overall_success {
                                    TestOutcome::Skipped
                                } else if overall_success {
                                    TestOutcome::Passed
                                } else {
                                    TestOutcome::Failed
                                };
                                let now = now_unix_ms();
                                local_out.push((
                                    CachedTestRecord {
                                        test_file: test_file.clone(),
                                        dep_hash: dep_hash.clone(),
                                        outcome,
                                        passed: stats.passed,
                                        failed: stats.failed,
                                        skipped: stats.skipped,
                                        errors: stats.errors,
                                        duration_ms: stats.duration_ms.saturating_add(*compile_share_ms),
                                        failed_nodeids: stats.failed_nodeids,
                                        output_snippet: if outcome.is_green() {
                                            String::new()
                                        } else {
                                            snippet.clone()
                                        },
                                        updated_unix_ms: now,
                                        source: source_label.to_string(),
                                        environment_hash: environment_hash.to_string(),
                                        tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                                        runner_mode: "cargo_test_direct".to_string(),
                                        started_unix_ms: run_started_unix_ms,
                                        completed_unix_ms: now,
                                        dynamic_dependencies: Vec::new(),
                                        dynamic_dependencies_complete: !output_truncated
                                            && !(stats.passed == 0
                                                && stats.failed == 0
                                                && stats.skipped == 0
                                                && stats.errors == 0
                                                && rust_module_filter_for_file(test_file).is_some()),
                                        node_results: stats.node_results,
                                        external_module_stamps: BTreeMap::new(),
                                        exit_code: if outcome.is_green()
                                            || outcome == TestOutcome::Skipped
                                        {
                                            None
                                        } else {
                                            Some(
                                                output
                                                    .status
                                                    .code()
                                                    .filter(|&c| c != 0)
                                                    .unwrap_or(101),
                                            )
                                        },
                                    },
                                    snippet,
                                ));
                            }
                            Ok(local_out)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err(invalid("parallel cargo test runner panicked").into())
                        })
                    })
                    .collect()
            });
        for chunk_res in chunk_results {
            for (rec, snippet) in chunk_res? {
                if !snippet.trim().is_empty() {
                    all_outputs.push(snippet);
                }
                records.push(rec);
            }
        }
    }

    let nextest_cmd = if extra_args.is_empty()
        && mark_expr.is_none_or(|m| m != "ignore" && m != "ignored")
    {
        crate::catalog::detect_nextest_cmd(&spec.root)
    } else {
        None
    };

    struct PendingDirectExecJob {
        test_file: String,
        dep_hash: String,
        workdir: PathBuf,
        exe_path: PathBuf,
        args: Vec<String>,
        seq_timeout: Duration,
        compile_share_ms: u64,
        wants_full_stdout: bool,
        clear_node_results: bool,
        has_filter_for_zero_check: bool,
        k_filtered_eligible: bool,
    }
    let mut pending_direct_jobs: Vec<PendingDirectExecJob> = Vec::new();

    for test_file in &sequential_files {
        let Some(dep_hash) = dep_hashes.get(test_file) else {
            continue;
        };
        let run_started_unix_ms = now_unix_ms();
        let crate_dir = rust_crate_dir_on_disk(&spec.root, test_file);
        let workdir = if crate_dir.is_empty() {
            spec.root.clone()
        } else {
            spec.root.join(&crate_dir)
        };
        let explicit_node_filters: Vec<String> = invocation_targets
            .iter()
            .filter_map(|t| {
                let (f, node_opt) = split_target_file_and_node_on_disk(&spec.root, t);
                let node = node_opt?;
                let norm_f = f.trim().trim_start_matches("./").replace('\\', "/");
                if &norm_f == test_file {
                    let trimmed = node.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                } else {
                    None
                }
            })
            .collect();

        let (cargo_extra_args, harness_extra_args): (&[String], &[String]) =
            match extra_args.iter().position(|a| a == "--") {
                Some(sep_idx) => (&extra_args[..sep_idx], &extra_args[sep_idx + 1..]),
                None => (extra_args, &[]),
            };

        let manifest = crate_manifest_info.get(&crate_dir);
        let rel_in = rel_path_in_crate(&crate_dir, test_file);
        let main_bin_opt = manifest.and_then(|m| m.main_bin.clone());
        let has_lib = manifest.is_some_and(|m| m.lib_path.is_some());
        let is_lib_root = manifest
            .and_then(|m| m.lib_path.as_deref())
            .is_some_and(|lp| lp == rel_in);
        let custom_bin_names: Vec<String> = manifest
            .and_then(|m| m.custom_bins.get(rel_in))
            .cloned()
            .unwrap_or_default();
        let custom_bin_opt = if let Some(wanted_bin) =
            explicit_cargo_target.and_then(|ct| ct.strip_prefix("bin:"))
        {
            custom_bin_names
                .iter()
                .find(|bn| bn.as_str() == wanted_bin)
                .cloned()
        } else if custom_bin_names.len() == 1 {
            custom_bin_names.first().cloned()
        } else {
            None
        };
        let custom_test_names: Vec<String> = manifest
            .and_then(|m| m.custom_tests.get(rel_in))
            .cloned()
            .unwrap_or_default();
        let eligible_tests: Vec<&String> = custom_test_names
            .iter()
            .filter(|tn| {
                manifest.is_none_or(|m| !m.test_disabled.contains(*tn))
                    && manifest
                        .and_then(|m| m.custom_test_required_features.get(*tn))
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
            })
            .collect();
        let custom_test_opt = if let Some(wanted_test) =
            explicit_cargo_target.and_then(|ct| ct.strip_prefix("test:"))
        {
            custom_test_names
                .iter()
                .find(|tn| tn.as_str() == wanted_test)
                .cloned()
        } else if eligible_tests.len() == 1 {
            eligible_tests.first().map(|s| (*s).clone())
        } else {
            None
        };
        let child_owner = manifest
            .map(|m| {
                resolve_child_owner_cached(&crate_dir, &workdir, m, rel_in, explicit_cargo_target)
            })
            .unwrap_or(RustTargetChildOwnership::None);
        let autotests = manifest.is_none_or(|m| m.autotests);
        let autobins = manifest.is_none_or(|m| m.autobins);
        let allow_integration_root = explicit_cargo_target.is_none()
            || explicit_cargo_target.is_some_and(|ct| ct.starts_with("test:"));
        let is_auto_integration_root = allow_integration_root
            && autotests
            && crate::ast_graph::rust_integration_test_target_name(test_file).is_some();
        if child_owner == RustTargetChildOwnership::Ambiguous
            && !is_lib_root
            && custom_bin_opt.is_none()
            && custom_test_opt.is_none()
            && !is_auto_integration_root
        {
            return Err(invalid(format!(
                "AMBIGUOUS_RUST_TARGET_OWNER: {test_file} is mounted as a child module by multiple Cargo targets or module paths; target the owning Cargo test/bin/lib root explicitly."
            ))
            .into());
        }
        let seq_custom_mod_path = crate_custom_path_flags
            .get(&crate_dir)
            .copied()
            .unwrap_or(false);
        // Resolve integration test ownership preferring explicit `[[test]]` / `autotests`-gated
        // auto-discovered roots and the actual `mod` tree (which handles `[[test]] path = "..."`
        // children AND `#[path = "real.rs"] mod renamed;` inside `tests/<name>/main.rs`).
        let integration_owner: Option<(String, Option<String>)> = if !allow_integration_root {
            None
        } else if let Some(tn) = custom_test_opt {
            Some((tn, None))
        } else if autotests
            && let Some(tn) = crate::ast_graph::rust_integration_test_target_name(test_file)
        {
            Some((tn, None))
        } else if let RustTargetChildOwnership::UniqueTest(tn, pfx) = &child_owner {
            Some((tn.clone(), Some(pfx.clone())))
        } else if autotests && !seq_custom_mod_path {
            rust_integration_test_owner(&spec.root, &crate_dir, test_file)
        } else {
            if autotests && rust_integration_test_owner(&spec.root, &crate_dir, test_file).is_some()
            {
                return Err(invalid(format!(
                    "AMBIGUOUS_INTEGRATION_MOD_PATH: {test_file} lives under an integration test using #[path = \"...\"] and its module name could not be uniquely resolved; target the integration test root explicitly."
                ))
                .into());
            }
            None
        };
        let resolved_bin_child: Option<(String, String)> =
            if let RustTargetChildOwnership::UniqueBin(bn, pfx) = &child_owner {
                Some((bn.clone(), pfx.clone()))
            } else {
                None
            };
        let resolved_lib_child: Option<String> =
            if let RustTargetChildOwnership::UniqueLib(pfx) = &child_owner {
                Some(pfx.clone())
            } else {
                None
            };
        // Collect ALL enabled target identities when a source file is shared across multiple
        // Cargo targets (e.g. `MultipleBins` under `--bins`, OR default-run `src/lib.rs` shared
        // with an enabled `[[test]]` or `[[bin]]`, OR multiple `[[test]]`/`[[bin]]` on one path),
        // filtering every binary by `required-features` (and `test = false` on default runs) so
        // ineligible binaries are NEVER explicitly invoked!
        let bin_exec_eligible = |bn: &str, enforce_test_enabled: bool| -> bool {
            (!enforce_test_enabled || manifest.is_none_or(|m| !m.bin_test_disabled.contains(bn)))
                && manifest
                    .and_then(|m| m.custom_bin_required_features.get(bn))
                    .is_none_or(|rf| cargo_required_features_satisfied(&workdir, rf, extra_args))
        };
        let multi_targets: Option<Vec<(Vec<String>, Option<String>)>> =
            if let RustTargetChildOwnership::MultipleBins(ref list) = child_owner {
                let enforce_test = explicit_cargo_target.is_none();
                Some(
                    list.iter()
                        .filter(|(bn, _)| bn.is_empty() || bin_exec_eligible(bn, enforce_test))
                        .map(|(bn, pfx)| {
                            let targs = if !bn.is_empty() {
                                vec!["--bin".to_string(), bn.clone()]
                            } else {
                                vec!["--bins".to_string()]
                            };
                            (targs, Some(pfx.clone()))
                        })
                        .collect(),
                )
            } else if explicit_cargo_target == Some("bins") && custom_bin_names.len() > 1 {
                Some(
                    custom_bin_names
                        .iter()
                        .filter(|bn| bin_exec_eligible(bn, false))
                        .map(|bn| (vec!["--bin".to_string(), bn.clone()], None))
                        .collect(),
                )
            } else if explicit_cargo_target.is_none() {
                let mut shared_id_targets: Vec<(Vec<String>, Option<String>)> = Vec::new();
                if is_lib_root && manifest.is_none_or(|m| m.lib_test_enabled) {
                    shared_id_targets.push((vec!["--lib".to_string()], None));
                }
                for tn in &eligible_tests {
                    shared_id_targets.push((vec!["--test".to_string(), (*tn).clone()], None));
                }
                for bn in &custom_bin_names {
                    if bin_exec_eligible(bn, true) {
                        shared_id_targets.push((vec!["--bin".to_string(), bn.clone()], None));
                    }
                }
                // Also include enabled auto-discovered binary owners (`src/main.rs` or
                // `src/bin/*`) so `[lib] path = "src/main.rs"` runs BOTH `--lib` and `--bin`!
                if rel_in == "src/main.rs"
                    && let Some(ref mb) = main_bin_opt
                    && !custom_bin_names.contains(mb)
                    && manifest.is_none_or(|m| !m.bin_test_disabled.contains(mb))
                    && manifest
                        .and_then(|m| m.custom_bin_required_features.get(mb))
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
                {
                    shared_id_targets.push((vec!["--bin".to_string(), mb.clone()], None));
                } else if autobins
                    && let Some(bn) = rel_in
                        .strip_prefix("src/bin/")
                        .and_then(rust_bin_name_from_bin_rel)
                    && !custom_bin_names.contains(&bn)
                    && manifest.is_none_or(|m| !m.bin_test_disabled.contains(&bn))
                    && manifest
                        .and_then(|m| m.custom_bin_required_features.get(&bn))
                        .is_none_or(|rf| {
                            cargo_required_features_satisfied(&workdir, rf, extra_args)
                        })
                {
                    shared_id_targets.push((vec!["--bin".to_string(), bn], None));
                }
                if shared_id_targets.len() > 1 {
                    Some(shared_id_targets)
                } else {
                    None
                }
            } else {
                None
            };
        // Fail closed for files outside `src/` that are not owned by ANY declared Cargo target
        // (prevents custom-target helpers like `suites/helper.rs` from silently running `--lib`
        // and caching a false-green pass!).
        let is_standard_src_file = rel_in.starts_with("src/");
        if !is_standard_src_file
            && !is_lib_root
            && custom_bin_opt.is_none()
            && integration_owner.is_none()
            && resolved_bin_child.is_none()
            && resolved_lib_child.is_none()
            && multi_targets.is_none()
        {
            return Err(invalid(format!(
                "UNKNOWN_RUST_TARGET_OWNER: {test_file} is outside src/ and does not match any Cargo [[test]]/[[bin]]/[lib] target in {}; refusing to fall back to --lib.",
                if crate_dir.is_empty() { "Cargo.toml" } else { crate_dir.as_str() }
            ))
            .into());
        }
        // Handle multi-target shared files (multiple binaries under `--bins`, or `[lib]` + `[[test]]`
        // / `[[bin]]` sharing `src/lib.rs`): run EVERY owning target identity with full selector
        // semantics (`explicit_node_filters`, `--exact`, child-module exclusions) and merge results.
        if let Some(ref targets_to_run) = multi_targets {
            let multi_k_trimmed = k_expr.map(str::trim).filter(|k| !k.is_empty());
            let multi_user_exact = harness_extra_args.iter().any(|a| a == "--exact");
            let (raw_child_pfxs, raw_amb_pfxs) =
                sibling_module_prefixes_and_ambiguity_for_root(&spec.root, &crate_dir, test_file);
            let mut matched_selectors: BTreeSet<&str> = BTreeSet::new();
            let mut merged_passed = 0usize;
            let mut merged_failed = 0usize;
            let mut merged_skipped = 0usize;
            let mut merged_errors = 0usize;
            let mut merged_duration = 0u64;
            let mut merged_failed_ids: Vec<String> = Vec::new();
            let mut merged_snips: Vec<String> = Vec::new();
            let mut all_ok = true;
            for (target_flag_args, mod_pfx_opt) in targets_to_run {
                let target_id_key: String = match target_flag_args.as_slice() {
                    [a] if a == "--lib" => "lib".to_string(),
                    [a, b] if a == "--bin" => format!("bin:{b}"),
                    [a, b] if a == "--test" => format!("test:{b}"),
                    _ => String::new(),
                };
                let is_custom_harness = !target_id_key.is_empty()
                    && manifest.is_some_and(|m| m.harness_false_targets.contains(&target_id_key));
                if is_custom_harness && !explicit_node_filters.is_empty() {
                    return Err(invalid(format!(
                        "UNSUPPORTED_HARNESS_SELECTOR: Cannot apply per-test node selectors ({}) to harness = false target `{target_id_key}` in {test_file}.",
                        explicit_node_filters.join(", ")
                    ))
                    .into());
                }
                let multi_extra_has_pkg = cargo_extra_args
                    .iter()
                    .any(|a| a == "-p" || a == "--package" || a.starts_with("-p=") || a.starts_with("--package="));
                let (multi_cwd, multi_pkg_for_cwd): (&Path, Option<String>) =
                    if let Some(ref ecwd) = explicit_cargo_cwd
                        && ecwd != &workdir
                        && !multi_extra_has_pkg
                        && let Some(pn) = cargo_manifest_package_name(&workdir)
                    {
                        (ecwd.as_path(), Some(pn))
                    } else if !multi_extra_has_pkg
                        && ((is_cargo_workspace_root(&spec.root)
                            && crate_is_root_workspace_member(&spec.root, &crate_dir))
                            || has_enclosing_cargo_workspace(&workdir))
                        && let Some(pn) = cargo_manifest_package_name(&workdir)
                    {
                        (workdir.as_path(), Some(pn))
                    } else {
                        (workdir.as_path(), None)
                    };
                let multi_artifact_kind = match target_flag_args.as_slice() {
                    [a] if a == "--lib" => Some(RustArtifactKind::Lib),
                    [a, b] if a == "--bin" => Some(RustArtifactKind::Bin(b.clone())),
                    [a, b] if a == "--test" => Some(RustArtifactKind::IntegrationTest(b.clone())),
                    _ => None,
                };
                let multi_list_cache_key = if !target_id_key.is_empty() {
                    target_id_key.clone()
                } else {
                    target_flag_args.join(" ")
                };
                let matched_names: Option<Vec<String>> = if is_custom_harness {
                    // `harness = false` targets do not emit standard libtest `: test` lines under
                    // `-- --list`: delegate direct execution rather than skipping!
                    None
                } else {
                    let listed_names = match list_rust_target_tests(
                        &mut listed_tests_cache,
                        spec,
                        &crate_dir,
                        &multi_list_cache_key,
                        multi_artifact_kind.as_ref(),
                        &precompiled_executables,
                        precompiled_duration_ms.contains_key(&crate_dir),
                        program,
                        base_args,
                        multi_cwd,
                        multi_pkg_for_cwd.as_deref(),
                        target_flag_args,
                        cargo_extra_args,
                        source_label,
                        timeout,
                        active_pgid,
                        active_pgids,
                        &format!("{} ({test_file})", target_flag_args.join(" ")),
                    )? {
                        RustTargetListOutcome::Listed(names) => names,
                        RustTargetListOutcome::CompileFailed {
                            excerpt,
                            duration_ms,
                            exit_code: _,
                        } => {
                            all_ok = false;
                            merged_errors += 1;
                            merged_duration = merged_duration.saturating_add(duration_ms);
                            merged_failed_ids.push(format!("compile:{test_file}"));
                            merged_snips.push(excerpt);
                            continue;
                        }
                    };
                    let qual_child_pfxs: Vec<String> = raw_child_pfxs
                        .iter()
                        .map(|p| match mod_pfx_opt.as_deref() {
                            Some(pfx) => format!("{pfx}{p}"),
                            None => p.clone(),
                        })
                        .collect();
                    let qual_amb_pfxs: Vec<String> = raw_amb_pfxs
                        .iter()
                        .map(|p| match mod_pfx_opt.as_deref() {
                            Some(pfx) => format!("{pfx}{p}"),
                            None => p.clone(),
                        })
                        .collect();
                    let mut names_vec: Vec<String> = Vec::new();
                    for name in &listed_names {
                        if let Some(mod_pfx) = mod_pfx_opt
                            && !name.starts_with(mod_pfx.as_str())
                        {
                            continue;
                        }
                        if qual_child_pfxs
                            .iter()
                            .any(|sib| name.starts_with(sib.as_str()))
                        {
                            continue;
                        }
                        if qual_amb_pfxs
                            .iter()
                            .any(|amb| name.starts_with(amb.as_str()))
                        {
                            return Err(invalid(format!(
                                "AMBIGUOUS_CONDITIONAL_MODULE: test '{name}' in {test_file} belongs to a module declared both externally and inline under conditional compilation; cannot safely scope."
                            ))
                            .into());
                        }
                        if !explicit_node_filters.is_empty() {
                            let short = name.rsplit("::").next().unwrap_or(name);
                            let mut hit_any = false;
                            for sel in &explicit_node_filters {
                                if name == sel
                                    || short == sel
                                    || (name.ends_with(sel.as_str())
                                        && name
                                            .len()
                                            .checked_sub(sel.len() + 2)
                                            .and_then(|idx| name.as_bytes().get(idx..idx + 2))
                                            == Some(b"::"))
                                {
                                    matched_selectors.insert(sel.as_str());
                                    hit_any = true;
                                }
                            }
                            if !hit_any {
                                continue;
                            }
                        }
                        if let Some(k) = multi_k_trimmed
                            && !crate::runner::k_pruner::rust_test_name_matches_k(
                                name,
                                k,
                                multi_user_exact,
                            )
                        {
                            continue;
                        }
                        names_vec.push(name.clone());
                    }
                    if names_vec.is_empty() {
                        continue;
                    }
                    Some(names_vec)
                };
                let mut bin_cmd = Command::new(program);
                bin_cmd.current_dir(multi_cwd);
                apply_cargo_exec_env(&mut bin_cmd, source_label);
                bin_cmd.args(base_args);
                bin_cmd.arg("test");
                if let Some(ref pn) = multi_pkg_for_cwd {
                    bin_cmd.arg("-p").arg(pn);
                }
                for tfa in target_flag_args {
                    bin_cmd.arg(tfa);
                }
                for arg in cargo_extra_args {
                    bin_cmd.arg(arg);
                }
                if let Some(ref names_vec) = matched_names {
                    bin_cmd.arg("--").arg("--exact");
                    for name in names_vec {
                        bin_cmd.arg(name);
                    }
                    if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
                        bin_cmd.arg("--ignored");
                    }
                    for arg in harness_extra_args {
                        if arg != "--exact" {
                            bin_cmd.arg(arg);
                        }
                    }
                } else {
                    let has_ign = mark_expr.is_some_and(|m| m == "ignore" || m == "ignored");
                    if multi_k_trimmed.is_some() || has_ign || !harness_extra_args.is_empty() {
                        bin_cmd.arg("--");
                        if let Some(k) = multi_k_trimmed {
                            for term in crate::runner::k_pruner::split_rust_k_or_terms(k) {
                                bin_cmd.arg(term);
                            }
                        }
                        if has_ign {
                            bin_cmd.arg("--ignored");
                        }
                        for arg in harness_extra_args {
                            bin_cmd.arg(arg);
                        }
                    }
                }
                let seq_timeout = if precompiled_duration_ms.contains_key(&crate_dir) {
                    timeout
                } else {
                    compile_timeout
                };
                const CARGO_MULTI_MAX_BYTES: usize = 2 * 1024 * 1024;
                let out = run_command_with_timeout_tracked(
                    &mut bin_cmd,
                    seq_timeout,
                    CARGO_MULTI_MAX_BYTES,
                    active_pgid,
                    active_pgids,
                )?;
                if out.timed_out {
                    return Err(invalid(format!(
                        "cargo test execution timed out after {}s",
                        seq_timeout.as_secs()
                    ))
                    .into());
                }
                if out.cancelled {
                    return Err(invalid(
                        "TEST_CANCELLED: cargo test child process group was terminated",
                    )
                    .into());
                }
                let stdout_s = String::from_utf8_lossy(&out.stdout);
                let stderr_s = String::from_utf8_lossy(&out.stderr);
                let combined = match (stdout_s.trim().is_empty(), stderr_s.trim().is_empty()) {
                    (true, _) => stderr_s.to_string(),
                    (_, true) => stdout_s.to_string(),
                    (false, false) => format!("{}\n{}", stdout_s.trim(), stderr_s.trim()),
                };
                let multi_wants_full_stdout = harness_extra_args
                    .iter()
                    .any(|a| matches!(a.as_str(), "--nocapture" | "--show-output"));
                let snip = truncate_str(&combined, if multi_wants_full_stdout { 32768 } else { 4096 });
                if !snip.trim().is_empty() {
                    all_outputs.push(snip.clone());
                    merged_snips.push(snip);
                }
                let ok = out.status.success();
                all_ok &= ok;
                let st = parse_cargo_test_output(&combined, test_file, out.duration_ms, ok);
                merged_passed = merged_passed.saturating_add(st.passed);
                merged_failed = merged_failed.saturating_add(st.failed);
                merged_skipped = merged_skipped.saturating_add(st.skipped);
                merged_errors = merged_errors.saturating_add(st.errors);
                merged_duration = merged_duration.saturating_add(st.duration_ms);
                for fid in st.failed_nodeids {
                    if !merged_failed_ids.contains(&fid) {
                        merged_failed_ids.push(fid);
                    }
                }
            }
            if !explicit_node_filters.is_empty() {
                let missing: Vec<&str> = explicit_node_filters
                    .iter()
                    .filter(|sel| !matched_selectors.contains(sel.as_str()))
                    .map(String::as_str)
                    .collect();
                if !missing.is_empty() {
                    return Err(invalid(format!(
                        "MISSING_TEST_SELECTOR: No Rust test matched selector(s) in {test_file}: {}",
                        missing.join(", ")
                    ))
                    .into());
                }
            }
            let outcome = if merged_failed > 0 {
                TestOutcome::Failed
            } else if merged_errors > 0 {
                TestOutcome::Error
            } else if merged_passed > 0 && merged_skipped == 0 && all_ok {
                TestOutcome::Passed
            } else if all_ok {
                TestOutcome::Skipped
            } else {
                TestOutcome::Failed
            };
            let now = now_unix_ms();
            records.push(CachedTestRecord {
                test_file: test_file.clone(),
                dep_hash: dep_hash.clone(),
                outcome,
                passed: merged_passed,
                failed: merged_failed,
                skipped: merged_skipped,
                errors: merged_errors,
                duration_ms: merged_duration.max(1),
                failed_nodeids: merged_failed_ids,
                output_snippet: if outcome.is_green() {
                    String::new()
                } else {
                    truncate_str(&merged_snips.join("\n"), 8192)
                },
                updated_unix_ms: now,
                source: source_label.to_string(),
                environment_hash: environment_hash.to_string(),
                tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                runner_mode: "cargo_test".to_string(),
                started_unix_ms: run_started_unix_ms,
                completed_unix_ms: now,
                dynamic_dependencies: Vec::new(),
                dynamic_dependencies_complete: false,
                node_results: BTreeMap::new(),
                external_module_stamps: BTreeMap::new(),
                exit_code: if outcome.is_green() || outcome == TestOutcome::Skipped {
                    None
                } else {
                    Some(101)
                },
            });
            continue;
        }
        let apply_target_args = |cmd: &mut Command| {
            // Honor explicit Cargo target selection FIRST (e.g. `--lib` or `--bins` when `[lib]`
            // and `[[bin]]` share the same source path!) before inferring target kind from filenames.
            if explicit_cargo_target == Some("lib") {
                cmd.arg("--lib");
            } else if explicit_cargo_target == Some("bins") {
                if let Some(ref custom_bin) = custom_bin_opt {
                    cmd.arg("--bin").arg(custom_bin);
                } else if let Some((ref bin_name, _)) = resolved_bin_child {
                    if !bin_name.is_empty() {
                        cmd.arg("--bin").arg(bin_name);
                    } else {
                        cmd.arg("--bins");
                    }
                } else if (test_file.ends_with("src/main.rs") || test_file == "src/main.rs")
                    && let Some(ref main_bin) = main_bin_opt
                {
                    cmd.arg("--bin").arg(main_bin);
                } else if let Some((_, bin_rel)) = test_file.rsplit_once("src/bin/")
                    && let Some(bin_name) = rust_bin_name_from_bin_rel(bin_rel)
                {
                    cmd.arg("--bin").arg(bin_name);
                } else {
                    cmd.arg("--bins");
                }
            } else if let Some(wanted_bin) =
                explicit_cargo_target.and_then(|ct| ct.strip_prefix("bin:"))
            {
                cmd.arg("--bin").arg(wanted_bin);
            } else if let Some(wanted_test) =
                explicit_cargo_target.and_then(|ct| ct.strip_prefix("test:"))
            {
                cmd.arg("--test").arg(wanted_test);
            } else if let Some((ref target_name, _)) = integration_owner {
                cmd.arg("--test").arg(target_name);
            } else if let Some(ref custom_bin) = custom_bin_opt {
                cmd.arg("--bin").arg(custom_bin);
            } else if let Some((ref bin_name, _)) = resolved_bin_child {
                if !bin_name.is_empty() {
                    cmd.arg("--bin").arg(bin_name);
                } else {
                    cmd.arg("--bins");
                }
            } else if resolved_lib_child.is_some()
                || (is_lib_root && manifest.is_none_or(|m| m.lib_test_enabled))
            {
                cmd.arg("--lib");
            } else if test_file.ends_with("src/main.rs") || test_file == "src/main.rs" {
                if let Some(ref main_bin) = main_bin_opt {
                    cmd.arg("--bin").arg(main_bin);
                } else {
                    cmd.arg("--bins");
                }
            } else if let Some((_, bin_rel)) = test_file.rsplit_once("src/bin/")
                && let Some(bin_name) = rust_bin_name_from_bin_rel(bin_rel)
            {
                cmd.arg("--bin").arg(bin_name);
            } else if has_lib {
                cmd.arg("--lib");
            } else if let Some(ref main_bin) = main_bin_opt {
                cmd.arg("--bin").arg(main_bin);
            } else {
                cmd.arg("--bins");
            }
        };

        let is_integration_test = integration_owner.is_some();
        let file_mod_prefix = if let Some((_, ref sub_pfx)) = integration_owner {
            sub_pfx.clone()
        } else if is_lib_root || custom_bin_opt.is_some() {
            None
        } else if let Some((_, ref pfx)) = resolved_bin_child {
            Some(pfx.clone())
        } else if let Some(ref pfx) = resolved_lib_child {
            Some(pfx.clone())
        } else if seq_custom_mod_path {
            manifest.and_then(|m| custom_mod_prefix_cached(&crate_dir, &workdir, m, rel_in))
        } else {
            rust_module_filter_for_file(test_file)
        };
        let is_auto_bin_root = autobins
            && rel_in.strip_prefix("src/bin/").is_some_and(|bin_rel| {
                !bin_rel.contains('/')
                    || bin_rel
                        .strip_suffix("/main.rs")
                        .is_some_and(|d| !d.is_empty() && !d.contains('/'))
            });
        let is_crate_root_file = !is_integration_test
            && (is_lib_root
                || custom_bin_opt.is_some()
                || (rel_in == "src/main.rs" && main_bin_opt.is_some())
                || is_auto_bin_root);
        if seq_custom_mod_path
            && !is_integration_test
            && !is_crate_root_file
            && file_mod_prefix.is_none()
        {
            // Fail closed: in a crate using `#[path = "..."]`, module ownership could not be
            // uniquely determined for this non-root file (e.g. an unmounted `src/orphan.rs`);
            // never run an unscoped `--lib` suite that could cache unrelated passing tests for it!
            return Err(invalid(format!(
                "UNRESOLVED_RUST_MOD_PATH: Cannot safely determine module ownership for {test_file} because the crate uses custom #[path] modules; target the owning crate root or mounted module explicitly."
            ))
            .into());
        }
        // Resolve declared external child `mod foo;` prefixes AND ambiguous conditional external+inline
        // module overlaps for EVERY module file (crate roots, integration roots, AND intermediate
        // parent modules like `src/a.rs` declaring `mod b;`) by prepending `file_mod_prefix`, so
        // child tests never satisfy parent selectors or pollute parent node caches.
        let (raw_child_prefixes, raw_ambiguous_prefixes) =
            sibling_module_prefixes_and_ambiguity_for_root(&spec.root, &crate_dir, test_file);
        let qualify_child_pfx = |p: String| -> String {
            match file_mod_prefix.as_deref() {
                Some(pfx) => format!("{pfx}{p}"),
                None => p,
            }
        };
        let root_sibling_prefixes: Vec<String> = raw_child_prefixes
            .into_iter()
            .map(&qualify_child_pfx)
            .collect();
        let ambiguous_mod_prefixes: Vec<String> = raw_ambiguous_prefixes
            .into_iter()
            .map(&qualify_child_pfx)
            .collect();
        let single_target_id_key: String = if explicit_cargo_target == Some("lib") {
            "lib".to_string()
        } else if let Some(b) = explicit_cargo_target.and_then(|ct| ct.strip_prefix("bin:")) {
            format!("bin:{b}")
        } else if let Some(t) = explicit_cargo_target.and_then(|ct| ct.strip_prefix("test:")) {
            format!("test:{t}")
        } else if let Some((ref tn, _)) = integration_owner {
            format!("test:{tn}")
        } else if let Some(ref bn) = custom_bin_opt {
            format!("bin:{bn}")
        } else if let Some((ref bn, _)) = resolved_bin_child {
            format!("bin:{bn}")
        } else if resolved_lib_child.is_some()
            || (is_lib_root && manifest.is_none_or(|m| m.lib_test_enabled))
        {
            "lib".to_string()
        } else if (test_file.ends_with("src/main.rs") || test_file == "src/main.rs")
            && let Some(ref mb) = main_bin_opt
        {
            format!("bin:{mb}")
        } else if let Some((_, bin_rel)) = test_file.rsplit_once("src/bin/")
            && let Some(bn) = rust_bin_name_from_bin_rel(bin_rel)
        {
            format!("bin:{bn}")
        } else if has_lib && manifest.is_none_or(|m| m.lib_test_enabled) {
            "lib".to_string()
        } else {
            String::new()
        };
        let is_single_custom_harness = !single_target_id_key.is_empty()
            && manifest.is_some_and(|m| m.harness_false_targets.contains(&single_target_id_key));
        if is_single_custom_harness && !explicit_node_filters.is_empty() {
            return Err(invalid(format!(
                "UNSUPPORTED_HARNESS_SELECTOR: Cannot apply per-test node selectors ({}) to harness = false target `{single_target_id_key}` in {test_file}.",
                explicit_node_filters.join(", ")
            ))
            .into());
        }
        let k_trimmed = k_expr.map(str::trim).filter(|k| !k.is_empty());
        let user_exact_flag = harness_extra_args.iter().any(|a| a == "--exact");
        // Never use `cargo nextest` when `.config/nextest.toml` exists, when explicit node/filter
        // selectors are active, when a module prefix is needed (nextest matches substrings like
        // `a::` -> `qa::test`), when a root file has external child modules to exclude, OR when
        // the target declares `harness = false` (custom harness)!
        let using_nextest = nextest_cmd.is_some()
            && explicit_node_filters.is_empty()
            && k_trimmed.is_none()
            && !user_exact_flag
            && file_mod_prefix.is_none()
            && root_sibling_prefixes.is_empty()
            && ambiguous_mod_prefixes.is_empty()
            && !is_single_custom_harness
            && !has_nextest_config(&spec.root, &crate_dir);
        let ind_extra_has_pkg = cargo_extra_args
            .iter()
            .any(|a| a == "-p" || a == "--package" || a.starts_with("-p=") || a.starts_with("--package="));
        let (cmd_cwd, cmd_pkg_for_cwd): (&Path, Option<String>) =
            if let Some(ref ecwd) = explicit_cargo_cwd
                && ecwd != &workdir
                && !ind_extra_has_pkg
                && let Some(pn) = cargo_manifest_package_name(&workdir)
            {
                (ecwd.as_path(), Some(pn))
            } else if !ind_extra_has_pkg
                && ((is_cargo_workspace_root(&spec.root)
                    && crate_is_root_workspace_member(&spec.root, &crate_dir))
                    || has_enclosing_cargo_workspace(&workdir))
                && let Some(pn) = cargo_manifest_package_name(&workdir)
            {
                (workdir.as_path(), Some(pn))
            } else {
                (workdir.as_path(), None)
            };
        let single_artifact_kind: Option<RustArtifactKind> = if single_target_id_key == "lib" {
            Some(RustArtifactKind::Lib)
        } else if let Some(b) = single_target_id_key.strip_prefix("bin:") {
            Some(RustArtifactKind::Bin(b.to_string()))
        } else {
            single_target_id_key
                .strip_prefix("test:")
                .map(|t| RustArtifactKind::IntegrationTest(t.to_string()))
        };
        let single_target_flag_args: Vec<String> = {
            let mut probe = Command::new("probe");
            apply_target_args(&mut probe);
            probe
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let single_list_cache_key = if !single_target_id_key.is_empty() {
            single_target_id_key.clone()
        } else {
            single_target_flag_args.join(" ")
        };

        // Scope explicit per-file node selectors, `-k` filters, standalone `--exact`, module-
        // prefixed files (`file_mod_prefix.is_some()`), AND target roots with declared external
        // child modules strictly to tests owned by `test_file` via `-- --list` + `-- --exact`.
        // Uses the precompiled test binary directly (~5ms, cached per target) whenever available.
        // Skip `-- --list` for `harness = false` targets (which do not emit `: test` lines).
        let mut exact_node_matches: Option<Vec<String>> = None;
        if (!explicit_node_filters.is_empty()
            || k_trimmed.is_some()
            || user_exact_flag
            || file_mod_prefix.is_some()
            || !root_sibling_prefixes.is_empty()
            || !ambiguous_mod_prefixes.is_empty())
            && !using_nextest
            && !is_single_custom_harness
            && (!seq_custom_mod_path
                || file_mod_prefix.is_some()
                || is_crate_root_file
                || is_integration_test)
        {
            let listed_names = match list_rust_target_tests(
                &mut listed_tests_cache,
                spec,
                &crate_dir,
                &single_list_cache_key,
                single_artifact_kind.as_ref(),
                &precompiled_executables,
                precompiled_duration_ms.contains_key(&crate_dir),
                program,
                base_args,
                cmd_cwd,
                cmd_pkg_for_cwd.as_deref(),
                &single_target_flag_args,
                cargo_extra_args,
                source_label,
                timeout,
                active_pgid,
                active_pgids,
                &format!("selectors for {test_file}"),
            )? {
                RustTargetListOutcome::Listed(names) => names,
                RustTargetListOutcome::CompileFailed {
                    excerpt,
                    duration_ms,
                    exit_code,
                } => {
                    let now = now_unix_ms();
                    let snippet = truncate_str(&excerpt, 8192);
                    if !snippet.trim().is_empty() {
                        all_outputs.push(snippet.clone());
                    }
                    records.push(CachedTestRecord {
                        test_file: test_file.clone(),
                        dep_hash: dep_hash.clone(),
                        outcome: TestOutcome::Error,
                        passed: 0,
                        failed: 0,
                        skipped: 0,
                        errors: 1,
                        duration_ms: duration_ms.max(1),
                        failed_nodeids: vec![format!("compile:{test_file}")],
                        output_snippet: snippet,
                        updated_unix_ms: now,
                        source: source_label.to_string(),
                        environment_hash: environment_hash.to_string(),
                        tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                        runner_mode: "cargo_test".to_string(),
                        started_unix_ms: run_started_unix_ms,
                        completed_unix_ms: now,
                        dynamic_dependencies: Vec::new(),
                        dynamic_dependencies_complete: false,
                        node_results: BTreeMap::new(),
                        external_module_stamps: BTreeMap::new(),
                        exit_code: Some(exit_code),
                    });
                    continue;
                }
            };
            let mut matched = Vec::new();
            let mut matched_selectors: BTreeSet<&str> = BTreeSet::new();
            for name in &listed_names {
                if let Some(ref mod_pfx) = file_mod_prefix
                    && !name.starts_with(mod_pfx.as_str())
                {
                    continue;
                }
                if root_sibling_prefixes
                    .iter()
                    .any(|sib| name.starts_with(sib.as_str()))
                {
                    continue;
                }
                if ambiguous_mod_prefixes
                    .iter()
                    .any(|amb| name.starts_with(amb.as_str()))
                {
                    let hits_req = if !explicit_node_filters.is_empty() {
                        let short = name.rsplit("::").next().unwrap_or(name);
                        explicit_node_filters.iter().any(|sel| {
                            name == sel
                                || short == sel
                                || (name.ends_with(sel.as_str())
                                    && name
                                        .len()
                                        .checked_sub(sel.len() + 2)
                                        .and_then(|idx| name.as_bytes().get(idx..idx + 2))
                                        == Some(b"::"))
                        })
                    } else if let Some(k) = k_trimmed {
                        crate::runner::k_pruner::rust_test_name_matches_k(
                            name,
                            k,
                            user_exact_flag,
                        )
                    } else {
                        true
                    };
                    if hits_req {
                        return Err(invalid(format!(
                            "AMBIGUOUS_CONDITIONAL_MODULE: test '{name}' in {test_file} belongs to a module declared both externally and inline under conditional compilation; cannot safely scope to {test_file}."
                        ))
                        .into());
                    }
                    continue;
                }
                if !explicit_node_filters.is_empty() {
                    let short = name.rsplit("::").next().unwrap_or(name);
                    let mut hit_any = false;
                    for sel in &explicit_node_filters {
                        if name == sel
                            || short == sel
                            || (name.ends_with(sel.as_str())
                                && name
                                    .len()
                                    .checked_sub(sel.len() + 2)
                                    .and_then(|idx| name.as_bytes().get(idx..idx + 2))
                                    == Some(b"::"))
                        {
                            matched_selectors.insert(sel.as_str());
                            hit_any = true;
                        }
                    }
                    if !hit_any {
                        continue;
                    }
                }
                if let Some(k) = k_trimmed
                    && !crate::runner::k_pruner::rust_test_name_matches_k(
                        name,
                        k,
                        user_exact_flag,
                    )
                {
                    continue;
                }
                matched.push(name.clone());
            }
            if !explicit_node_filters.is_empty() {
                let missing: Vec<&str> = explicit_node_filters
                    .iter()
                    .filter(|sel| !matched_selectors.contains(sel.as_str()))
                    .map(String::as_str)
                    .collect();
                if !missing.is_empty() {
                    return Err(invalid(format!(
                        "MISSING_TEST_SELECTOR: No Rust test matched selector(s) in {test_file}: {}",
                        missing.join(", ")
                    ))
                    .into());
                }
            }
            exact_node_matches = Some(matched);
        }
        if let Some(ref matched) = exact_node_matches
            && matched.is_empty()
        {
            // Explicit file-scoped `::node` selector matched 0 tests: fail explicitly rather than
            // aggregating a Skipped record as overall "passed"; `-k` pattern mismatch stays Skipped.
            let is_explicit_node_missing = !explicit_node_filters.is_empty();
            let now = now_unix_ms();
            let msg = format!(
                "No tests matched file-scoped selector(s) in {test_file}: {}",
                if is_explicit_node_missing {
                    explicit_node_filters.join(", ")
                } else {
                    k_trimmed.unwrap_or("").to_string()
                }
            );
            if is_explicit_node_missing {
                return Err(invalid(format!("MISSING_TEST_SELECTOR: {msg}")).into());
            }
            records.push(CachedTestRecord {
                test_file: test_file.clone(),
                dep_hash: dep_hash.clone(),
                outcome: TestOutcome::Skipped,
                passed: 0,
                failed: 0,
                skipped: 1,
                errors: 0,
                duration_ms: 1,
                failed_nodeids: Vec::new(),
                output_snippet: msg,
                updated_unix_ms: now,
                source: source_label.to_string(),
                environment_hash: environment_hash.to_string(),
                tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                runner_mode: "cargo_test".to_string(),
                started_unix_ms: run_started_unix_ms,
                completed_unix_ms: now,
                dynamic_dependencies: Vec::new(),
                dynamic_dependencies_complete: false,
                node_results: BTreeMap::new(),
                external_module_stamps: BTreeMap::new(),
                exit_code: None,
            });
            continue;
        }

        let single_fallback_filters: Vec<String> = if explicit_node_filters.is_empty() {
            if let Some(k) = k_trimmed {
                crate::runner::k_pruner::split_rust_k_or_terms(k)
                    .into_iter()
                    .map(ToOwned::to_owned)
                    .collect()
            } else if let Some(ref mp) = file_mod_prefix {
                vec![mp.clone()]
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let direct_seq_exe: Option<PathBuf> = if !using_nextest
            && !is_single_custom_harness
            && cargo_extra_args.is_empty()
            && let Some(ref kind) = single_artifact_kind
            && can_use_direct_rust_exe(&spec.root, &crate_dir, &workdir, &[test_file.as_str()])
        {
            precompiled_executables
                .get(&(crate_dir.clone(), kind.clone()))
                .filter(|p| p.is_file())
                .cloned()
        } else {
            None
        };
        if let Some(ref exe_path) = direct_seq_exe {
            let mut direct_args: Vec<String> = Vec::new();
            if let Some(ref exact_names) = exact_node_matches {
                direct_args.push("--exact".to_string());
                direct_args.extend(exact_names.iter().cloned());
                if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
                    direct_args.push("--ignored".to_string());
                }
                for arg in harness_extra_args {
                    if arg != "--exact" {
                        direct_args.push(arg.clone());
                    }
                }
            } else {
                if !explicit_node_filters.is_empty() {
                    direct_args.extend(explicit_node_filters.iter().cloned());
                } else if !single_fallback_filters.is_empty() {
                    direct_args.extend(single_fallback_filters.iter().cloned());
                }
                if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
                    direct_args.push("--ignored".to_string());
                }
                direct_args.extend(harness_extra_args.iter().cloned());
            }
            let seq_timeout = if precompiled_duration_ms.contains_key(&crate_dir) {
                timeout
            } else {
                compile_timeout
            };
            let clear_node_results = (seq_custom_mod_path
                && explicit_node_filters.is_empty()
                && file_mod_prefix.is_none())
                || (explicit_node_filters.is_empty()
                    && exact_node_matches.is_none()
                    && (!root_sibling_prefixes.is_empty() || !ambiguous_mod_prefixes.is_empty()));
            let has_filter_for_zero_check = file_mod_prefix.is_some()
                || rust_module_filter_for_file(test_file).is_some()
                || !explicit_node_filters.is_empty()
                || k_expr.is_some_and(|k| !k.trim().is_empty());
            let k_filtered_eligible =
                k_expr.is_some_and(|k| !k.trim().is_empty()) && explicit_node_filters.is_empty();
            let crate_total_files = files_by_crate
                .get(&crate_dir)
                .map_or(1, Vec::len)
                .max(1) as u64;
            let compile_share_ms = precompiled_duration_ms
                .get(&crate_dir)
                .copied()
                .unwrap_or(0)
                / crate_total_files;
            let wants_full_stdout = harness_extra_args
                .iter()
                .any(|a| matches!(a.as_str(), "--nocapture" | "--show-output"));
            pending_direct_jobs.push(PendingDirectExecJob {
                test_file: test_file.clone(),
                dep_hash: dep_hash.clone(),
                workdir,
                exe_path: exe_path.clone(),
                args: direct_args,
                seq_timeout,
                compile_share_ms,
                wants_full_stdout,
                clear_node_results,
                has_filter_for_zero_check,
                k_filtered_eligible,
            });
            continue;
        }
        let mut command = {
            let mut cmd = if using_nextest
                && let Some(ref nx) = nextest_cmd
                && let Some((nx_prog, nx_base)) = nx.split_first()
            {
                let mut c = Command::new(nx_prog);
                c.current_dir(cmd_cwd);
                apply_cargo_exec_env(&mut c, source_label);
                c.args(nx_base);
                c.arg("run").arg("--no-fail-fast");
                if let Some(ref pn) = cmd_pkg_for_cwd {
                    c.arg("-p").arg(pn);
                }
                c
            } else {
                let mut c = Command::new(program);
                c.current_dir(cmd_cwd);
                apply_cargo_exec_env(&mut c, source_label);
                c.args(base_args);
                c.arg("test");
                if let Some(ref pn) = cmd_pkg_for_cwd {
                    c.arg("-p").arg(pn);
                }
                c
            };
            apply_target_args(&mut cmd);
            if using_nextest {
                for f in &single_fallback_filters {
                    if !f.trim().is_empty() {
                        cmd.arg(f);
                    }
                }
                for arg in extra_args {
                    cmd.arg(arg);
                }
                if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
                    cmd.arg("--run-ignored").arg("ignored-only");
                }
            } else if let Some(ref exact_names) = exact_node_matches {
                for arg in cargo_extra_args {
                    cmd.arg(arg);
                }
                cmd.arg("--").arg("--exact");
                for name in exact_names {
                    cmd.arg(name);
                }
                if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
                    cmd.arg("--ignored");
                }
                for arg in harness_extra_args {
                    if arg == "--exact" {
                        continue;
                    }
                    cmd.arg(arg);
                }
            } else {
                if explicit_node_filters.len() == 1 {
                    cmd.arg(&explicit_node_filters[0]);
                } else if single_fallback_filters.len() == 1
                    && !single_fallback_filters[0].trim().is_empty()
                {
                    cmd.arg(&single_fallback_filters[0]);
                }
                for arg in cargo_extra_args {
                    cmd.arg(arg);
                }
                let needs_harness_sep = explicit_node_filters.len() > 1
                    || single_fallback_filters.len() > 1
                    || mark_expr.is_some_and(|m| m == "ignore" || m == "ignored")
                    || !harness_extra_args.is_empty();
                if needs_harness_sep {
                    cmd.arg("--");
                    if explicit_node_filters.len() > 1 {
                        for f in &explicit_node_filters {
                            cmd.arg(f);
                        }
                    } else if single_fallback_filters.len() > 1 {
                        for f in &single_fallback_filters {
                            cmd.arg(f);
                        }
                    }
                    if mark_expr.is_some_and(|m| m == "ignore" || m == "ignored") {
                        cmd.arg("--ignored");
                    }
                    for arg in harness_extra_args {
                        cmd.arg(arg);
                    }
                }
            }
            cmd
        };

        let seq_timeout = if precompiled_duration_ms.contains_key(&crate_dir) {
            timeout
        } else {
            compile_timeout
        };
        const CARGO_SEQ_MAX_BYTES: usize = 2 * 1024 * 1024;
        let output = run_command_with_timeout_tracked(
            &mut command,
            seq_timeout,
            CARGO_SEQ_MAX_BYTES,
            active_pgid,
            active_pgids,
        )?;
        if output.timed_out {
            return Err(invalid(format!(
                "cargo test execution timed out after {}s",
                seq_timeout.as_secs()
            ))
            .into());
        }
        if output.cancelled {
            return Err(
                invalid("TEST_CANCELLED: cargo test child process group was terminated").into(),
            );
        }

        let output_truncated = output.stdout.len() >= CARGO_SEQ_MAX_BYTES
            || output.stderr.len() >= CARGO_SEQ_MAX_BYTES;
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        let combined_out = match (stdout_str.trim().is_empty(), stderr_str.trim().is_empty()) {
            (true, _) => stderr_str.to_string(),
            (_, true) => stdout_str.to_string(),
            (false, false) => format!("{}\n{}", stdout_str.trim(), stderr_str.trim()),
        };
        let seq_wants_full_stdout = harness_extra_args
            .iter()
            .any(|a| matches!(a.as_str(), "--nocapture" | "--show-output"));
        let snippet = truncate_str(&combined_out, if seq_wants_full_stdout { 32768 } else { 8192 });
        if !snippet.trim().is_empty() {
            all_outputs.push(snippet.clone());
        }
        let overall_success = output.status.success();
        let mut stats =
            parse_cargo_test_output(&combined_out, test_file, output.duration_ms, overall_success);
        // Never cache per-node entries on truncated output (a later failing duplicate-name test
        // may have been omitted), nor on any module file (root OR intermediate parent like `src/a.rs`)
        // that declares external child modules when running without exact node scoping, nor when
        // `#[path]` ownership is uncertain.
        if output_truncated
            || (seq_custom_mod_path && explicit_node_filters.is_empty() && file_mod_prefix.is_none())
            || (explicit_node_filters.is_empty()
                && exact_node_matches.is_none()
                && (!root_sibling_prefixes.is_empty() || !ambiguous_mod_prefixes.is_empty()))
        {
            stats.node_results.clear();
        }
        let zero_test_filtered = stats.passed == 0
            && stats.failed == 0
            && stats.skipped == 0
            && stats.errors == 0
            && (file_mod_prefix.is_some()
                || rust_module_filter_for_file(test_file).is_some()
                || !explicit_node_filters.is_empty()
                || k_expr.is_some_and(|k| !k.trim().is_empty()));
        let k_filtered_out = k_expr.is_some_and(|k| !k.trim().is_empty())
            && explicit_node_filters.is_empty()
            && zero_test_filtered;
        let outcome = if stats.failed > 0 {
            TestOutcome::Failed
        } else if stats.errors > 0 {
            TestOutcome::Error
        } else if (stats.passed > 0 && stats.skipped == 0) || (k_filtered_out && overall_success) {
            TestOutcome::Passed
        } else if (stats.skipped > 0 || zero_test_filtered) && overall_success {
            // Unmatched path-derived module filter (e.g. `#[path = "real.rs"] mod renamed;`)
            // executed 0 tests; never report a false "passed" green result!
            TestOutcome::Skipped
        } else if overall_success {
            TestOutcome::Passed
        } else {
            TestOutcome::Failed
        };
        let crate_total_files = files_by_crate
            .get(&crate_dir)
            .map_or(1, Vec::len)
            .max(1) as u64;
        let seq_compile_share_ms = precompiled_duration_ms
            .get(&crate_dir)
            .copied()
            .unwrap_or(0)
            / crate_total_files;
        let now = now_unix_ms();
        records.push(CachedTestRecord {
            test_file: test_file.clone(),
            dep_hash: dep_hash.clone(),
            outcome,
            passed: stats.passed,
            failed: stats.failed,
            skipped: stats.skipped,
            errors: stats.errors,
            duration_ms: stats.duration_ms.max(1).saturating_add(seq_compile_share_ms),
            failed_nodeids: stats.failed_nodeids,
            output_snippet: if outcome.is_green() {
                String::new()
            } else {
                snippet
            },
            updated_unix_ms: now,
            source: source_label.to_string(),
            environment_hash: environment_hash.to_string(),
            tctx_version: env!("CARGO_PKG_VERSION").to_string(),
            runner_mode: "cargo_test".to_string(),
            started_unix_ms: run_started_unix_ms,
            completed_unix_ms: now,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: !zero_test_filtered && !output_truncated,
            node_results: stats.node_results,
            external_module_stamps: BTreeMap::new(),
            exit_code: if outcome.is_green() || outcome == TestOutcome::Skipped {
                None
            } else {
                Some(output.status.code().filter(|&c| c != 0).unwrap_or(101))
            },
        });
    }

    if !pending_direct_jobs.is_empty() {
        let is_bg = source_label == "background";
        let active_fg = ACTIVE_FOREGROUND_RUNS.load(Ordering::Acquire);
        let thread_budget = crate::pressure::effective_cargo_build_jobs(is_bg, active_fg)
            .unwrap_or_else(|| crate::pressure::effective_parallel_workers(4))
            .max(1);
        let workers = crate::pressure::effective_parallel_workers(4)
            .min(thread_budget)
            .min(pending_direct_jobs.len())
            .max(1);
        let threads_per_worker = (thread_budget / workers).max(1);
        let chunk_size = pending_direct_jobs.len().div_ceil(workers).max(1);
        let run_one_job = |job: &PendingDirectExecJob| -> Result<(CachedTestRecord, String)> {
            let started_ms = now_unix_ms();
            let mut cmd = Command::new(&job.exe_path);
            cmd.current_dir(&job.workdir);
            apply_direct_rust_exe_env(&mut cmd, &job.workdir, source_label);
            if workers > 1 {
                let per_str = threads_per_worker.to_string();
                if std::env::var_os("RUST_TEST_THREADS").is_none() {
                    cmd.env("RUST_TEST_THREADS", &per_str);
                }
                if std::env::var_os("RAYON_NUM_THREADS").is_none() {
                    cmd.env("RAYON_NUM_THREADS", &per_str);
                }
            }
            cmd.args(&job.args);
            const CARGO_DIRECT_MAX_BYTES: usize = 2 * 1024 * 1024;
            let output = run_command_with_timeout_tracked(
                &mut cmd,
                job.seq_timeout,
                CARGO_DIRECT_MAX_BYTES,
                if workers == 1 { active_pgid } else { None },
                active_pgids,
            )?;
            if output.timed_out {
                return Err(invalid(format!(
                    "cargo test execution timed out after {}s",
                    job.seq_timeout.as_secs()
                ))
                .into());
            }
            if output.cancelled {
                return Err(invalid(
                    "TEST_CANCELLED: cargo test child process group was terminated",
                )
                .into());
            }
            let output_truncated = output.stdout.len() >= CARGO_DIRECT_MAX_BYTES
                || output.stderr.len() >= CARGO_DIRECT_MAX_BYTES;
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let stderr_str = String::from_utf8_lossy(&output.stderr);
            let combined_out = match (stdout_str.trim().is_empty(), stderr_str.trim().is_empty()) {
                (true, _) => stderr_str.to_string(),
                (_, true) => stdout_str.to_string(),
                (false, false) => format!("{}\n{}", stdout_str.trim(), stderr_str.trim()),
            };
            let snippet = truncate_str(&combined_out, if job.wants_full_stdout { 32768 } else { 8192 });
            let overall_success = output.status.success();
            let mut stats = parse_cargo_test_output(
                &combined_out,
                &job.test_file,
                output.duration_ms,
                overall_success,
            );
            if output_truncated || job.clear_node_results {
                stats.node_results.clear();
            }
            let zero_test_filtered = stats.passed == 0
                && stats.failed == 0
                && stats.skipped == 0
                && stats.errors == 0
                && job.has_filter_for_zero_check;
            let k_filtered_out = job.k_filtered_eligible && zero_test_filtered;
            let outcome = if stats.failed > 0 {
                TestOutcome::Failed
            } else if stats.errors > 0 {
                TestOutcome::Error
            } else if (stats.passed > 0 && stats.skipped == 0)
                || (k_filtered_out && overall_success)
            {
                TestOutcome::Passed
            } else if (stats.skipped > 0 || zero_test_filtered) && overall_success {
                TestOutcome::Skipped
            } else if overall_success {
                TestOutcome::Passed
            } else {
                TestOutcome::Failed
            };
            let now = now_unix_ms();
            Ok((
                CachedTestRecord {
                    test_file: job.test_file.clone(),
                    dep_hash: job.dep_hash.clone(),
                    outcome,
                    passed: stats.passed,
                    failed: stats.failed,
                    skipped: stats.skipped,
                    errors: stats.errors,
                    duration_ms: stats.duration_ms.max(1).saturating_add(job.compile_share_ms),
                    failed_nodeids: stats.failed_nodeids,
                    output_snippet: if outcome.is_green() {
                        String::new()
                    } else {
                        snippet.clone()
                    },
                    updated_unix_ms: now,
                    source: source_label.to_string(),
                    environment_hash: environment_hash.to_string(),
                    tctx_version: env!("CARGO_PKG_VERSION").to_string(),
                    runner_mode: "cargo_test".to_string(),
                    started_unix_ms: started_ms,
                    completed_unix_ms: now,
                    dynamic_dependencies: Vec::new(),
                    dynamic_dependencies_complete: (!zero_test_filtered || k_filtered_out) && !output_truncated,
                    node_results: stats.node_results,
                    external_module_stamps: BTreeMap::new(),
                    exit_code: if outcome.is_green() || outcome == TestOutcome::Skipped {
                        None
                    } else {
                        Some(output.status.code().filter(|&c| c != 0).unwrap_or(101))
                    },
                },
                snippet,
            ))
        };
        if workers <= 1 {
            for job in &pending_direct_jobs {
                let (rec, snippet) = run_one_job(job)?;
                if !snippet.trim().is_empty() {
                    all_outputs.push(snippet);
                }
                records.push(rec);
            }
        } else {
            let run_one_job_ref = &run_one_job;
            let active_lane = crate::runner::cargo_lanes::current_cargo_lane();
            let chunk_results: Vec<Result<Vec<(CachedTestRecord, String)>>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = pending_direct_jobs
                        .chunks(chunk_size)
                        .map(|chunk| {
                            scope.spawn(move || -> Result<Vec<(CachedTestRecord, String)>> {
                                let _lane_guard =
                                    crate::runner::cargo_lanes::CargoLaneGuard::enter(active_lane);
                                let mut out = Vec::with_capacity(chunk.len());
                                for job in chunk {
                                    out.push(run_one_job_ref(job)?);
                                }
                                Ok(out)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .map_err(|_| invalid("direct rust test worker panicked").into())
                                .and_then(|r| r)
                        })
                        .collect()
                });
            for chunk_res in chunk_results {
                for (rec, snippet) in chunk_res? {
                    if !snippet.trim().is_empty() {
                        all_outputs.push(snippet);
                    }
                    records.push(rec);
                }
            }
        }
    }

    Ok((records, all_outputs.join("\n")))
}


