use super::*;

pub(super) fn parse_cargo_test_output(
    combined_out: &str,
    test_file: &str,
    duration_ms: u64,
    overall_success: bool,
) -> FileXmlStats {
    let mut stats = FileXmlStats {
        duration_ms: duration_ms.max(1),
        ..FileXmlStats::default()
    };
    const MAX_PARSED_CASES: usize = 100_000;
    let mut cases: Vec<(&str, TestOutcome)> = Vec::new();
    let mut saw_compile_error = false;
    for raw_line in combined_out.lines() {
        if !saw_compile_error
            && (raw_line.contains("error[E") || raw_line.contains("could not compile"))
        {
            saw_compile_error = true;
        }
        if cases.len() >= MAX_PARSED_CASES {
            continue;
        }
        let line = raw_line.trim();
        let nextest_parsed = if let Some(after_pass) = line.strip_prefix("PASS [") {
            after_pass
                .split_once(']')
                .map(|(_, name)| (name.trim(), TestOutcome::Passed))
        } else if let Some(after_fail) = line.strip_prefix("FAIL [") {
            after_fail
                .split_once(']')
                .map(|(_, name)| (name.trim(), TestOutcome::Failed))
        } else if let Some(after_skip) = line.strip_prefix("SKIP [") {
            after_skip
                .split_once(']')
                .map(|(_, name)| (name.trim(), TestOutcome::Skipped))
        } else {
            None
        };
        if let Some((raw_nx_name, nx_outcome)) = nextest_parsed {
            let clean_nx = raw_nx_name
                .rsplit(' ')
                .next()
                .unwrap_or(raw_nx_name)
                .trim();
            if !clean_nx.is_empty() {
                match nx_outcome {
                    TestOutcome::Passed => stats.passed += 1,
                    TestOutcome::Failed => stats.failed += 1,
                    TestOutcome::Skipped => stats.skipped += 1,
                    TestOutcome::Error => stats.errors += 1,
                }
                cases.push((clean_nx, nx_outcome));
                continue;
            }
        }
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        let Some((name_part, status_part)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        let test_name = name_part.trim();
        if test_name.is_empty() || test_name.contains(' ') {
            continue;
        }
        let status = status_part.trim();
        let outcome = if status == "ok" {
            stats.passed += 1;
            TestOutcome::Passed
        } else if status == "FAILED" {
            stats.failed += 1;
            TestOutcome::Failed
        } else if status == "ignored" || status.starts_with("ignored,") {
            stats.skipped += 1;
            TestOutcome::Skipped
        } else {
            continue;
        };
        cases.push((test_name, outcome));
    }

    let case_count = cases.len().max(1) as u64;
    let per_case_ms = (duration_ms / case_count).max(1);
    let mut snippet_cache: Option<String> = None;
    let mut failed_seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Count short-name collisions within the file (`one::same` + `two::same`) so a passing
    // duplicate can never overwrite a failing short-name alias in `stats.node_results`.
    let mut short_counts: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(cases.len().min(256));
    for &(full_name, _) in &cases {
        let short_name = full_name.rsplit("::").next().unwrap_or(full_name);
        *short_counts.entry(short_name).or_insert(0) += 1;
    }

    for (full_name, outcome) in cases {
        let short_name = full_name.rsplit("::").next().unwrap_or(full_name);
        let primary_nodeid = format!("{test_file}::{short_name}");
        let full_nodeid = format!("{test_file}::{full_name}");
        let is_unique_short = short_counts.get(short_name).copied().unwrap_or(0) == 1;
        if outcome == TestOutcome::Failed {
            let fail_id = if is_unique_short {
                &primary_nodeid
            } else {
                &full_nodeid
            };
            if !failed_seen.contains(fail_id.as_str()) {
                failed_seen.insert(fail_id.clone());
                stats.failed_nodeids.push(fail_id.clone());
            }
        }
        let out_snip = if outcome.is_green() {
            String::new()
        } else {
            snippet_cache
                .get_or_insert_with(|| truncate_str(combined_out, 2048))
                .clone()
        };
        if is_unique_short {
            stats.node_results.insert(
                primary_nodeid.clone(),
                CachedNodeResult {
                    nodeid: primary_nodeid.clone(),
                    outcome,
                    duration_ms: per_case_ms,
                    output_snippet: out_snip.clone(),
                },
            );
        }
        if !is_unique_short || full_nodeid != primary_nodeid {
            stats.node_results.insert(
                full_nodeid.clone(),
                CachedNodeResult {
                    nodeid: full_nodeid,
                    outcome,
                    duration_ms: per_case_ms,
                    output_snippet: out_snip,
                },
            );
        }
    }

    // If `cargo test` exited nonzero without any parsed `FAILED` line (e.g. a later test aborted
    // or segfaulted the test binary after an earlier test passed), record an explicit error so
    // the file can NEVER report or cache as passed.
    if stats.failed == 0 && stats.errors == 0 && !overall_success {
        if saw_compile_error {
            stats.errors = 1;
        } else {
            stats.failed = 1;
        }
        stats.failed_nodeids.push(test_file.to_string());
    }

    stats
}

/// Extracts the most actionable diagnostic excerpt from Cargo output (`error[E...]`, `error:`,
/// `could not compile`, or `aborting due to`) so leading `Compiling ...` / `warning: profiles ...`
/// lines never truncate away the actual compiler error!
pub(super) fn extract_cargo_error_excerpt(combined_out: &str, max_bytes: usize) -> String {
    let trimmed = combined_out.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    if let Some(err_idx) = lines.iter().position(|l| {
        let t = l.trim_start();
        t.starts_with("error[")
            || t.starts_with("error:")
            || t.contains("could not compile")
            || t.contains("aborting due to")
    }) {
        let start = err_idx.saturating_sub(2);
        let slice = lines[start..].join("\n");
        if slice.len() <= max_bytes {
            return slice;
        }
        return truncate_str(&slice, max_bytes);
    }
    // No explicit error marker found: prefer the tail (where failure/lock diagnostics appear)
    // instead of the leading `Compiling ...` lines.
    let mut start_byte = trimmed.len().saturating_sub(max_bytes);
    while start_byte < trimmed.len() && !trimmed.is_char_boundary(start_byte) {
        start_byte += 1;
    }
    if start_byte > 0 {
        format!("...{}", &trimmed[start_byte..])
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
pub(super) fn demux_cargo_lib_output(
    combined_out: &str,
    lib_files: &[String],
    duration_ms: u64,
    overall_success: bool,
) -> BTreeMap<String, FileXmlStats> {
    let pairs: Vec<(String, String)> = lib_files
        .iter()
        .map(|tf| {
            let pfx = rust_module_filter_for_file(tf).unwrap_or_default();
            (tf.clone(), pfx)
        })
        .collect();
    demux_cargo_lib_output_with_prefixes(combined_out, &pairs, duration_ms, overall_success)
}

pub(super) fn demux_cargo_lib_output_with_prefixes(
    combined_out: &str,
    lib_file_prefixes: &[(String, String)],
    duration_ms: u64,
    overall_success: bool,
) -> BTreeMap<String, FileXmlStats> {
    const MAX_PARSED_CASES: usize = 100_000;
    let mut prefixes: Vec<(&str, &str)> = lib_file_prefixes
        .iter()
        .filter(|(_, pfx)| !pfx.is_empty())
        .map(|(tf, pfx)| (pfx.as_str(), tf.as_str()))
        .collect();
    // Longest module prefix first so nested submodules (`engine::parser::`) match before parent (`engine::`)
    prefixes.sort_unstable_by_key(|(pfx, _)| std::cmp::Reverse(pfx.len()));
    // Bucket prefixes by their first `::` segment for O(1) lookup per test case instead of
    // O(cases * lib_files) linear scanning across large crates.
    let mut by_first_seg: std::collections::HashMap<&str, Vec<(&str, &str)>> =
        std::collections::HashMap::with_capacity(prefixes.len());
    let mut unbucketed: Vec<(&str, &str)> = Vec::new();
    for &(pfx, tf) in &prefixes {
        if let Some((first_seg, _)) = pfx.split_once("::") {
            by_first_seg
                .entry(first_seg)
                .or_default()
                .push((pfx, tf));
        } else {
            unbucketed.push((pfx, tf));
        }
    }
    let fallback_lib: Option<&str> = lib_file_prefixes
        .iter()
        .find(|(tf, pfx)| pfx.is_empty() || tf.ends_with("src/lib.rs"))
        .map(|(tf, _)| tf.as_str());

    let mut raw_cases_by_file: std::collections::HashMap<&str, Vec<(&str, TestOutcome)>> =
        std::collections::HashMap::with_capacity(lib_file_prefixes.len());
    for (tf, _) in lib_file_prefixes {
        raw_cases_by_file.insert(tf.as_str(), Vec::new());
    }

    let mut total_cases = 0usize;
    for raw_line in combined_out.lines() {
        if total_cases >= MAX_PARSED_CASES {
            break;
        }
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        let Some((name_part, status_part)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        let test_name = name_part.trim();
        if test_name.is_empty() || test_name.contains(' ') {
            continue;
        }
        let status = status_part.trim();
        let outcome = if status == "ok" {
            TestOutcome::Passed
        } else if status == "FAILED" {
            TestOutcome::Failed
        } else if status == "ignored" || status.starts_with("ignored,") {
            TestOutcome::Skipped
        } else {
            continue;
        };
        let matched_file = test_name
            .split_once("::")
            .and_then(|(first_seg, _)| by_first_seg.get(first_seg))
            .and_then(|bucket| {
                bucket
                    .iter()
                    .find(|(pfx, _)| test_name.starts_with(*pfx))
                    .map(|(_, tf)| *tf)
            })
            .or_else(|| {
                unbucketed
                    .iter()
                    .find(|(pfx, _)| test_name.starts_with(*pfx))
                    .map(|(_, tf)| *tf)
            })
            .or(fallback_lib);
        if let Some(tf) = matched_file
            && let Some(bucket) = raw_cases_by_file.get_mut(tf)
        {
            bucket.push((test_name, outcome));
            total_cases += 1;
        }
    }

    let per_case_ms = (duration_ms / (total_cases.max(1) as u64)).max(1);
    let mut snippet_cache: Option<String> = None;
    let mut result = BTreeMap::new();

    for (tf, _) in lib_file_prefixes {
        let cases = raw_cases_by_file.remove(tf.as_str()).unwrap_or_default();
        let file_dur = (per_case_ms * (cases.len().max(1) as u64)).max(1);
        let mut stats = FileXmlStats {
            duration_ms: file_dur,
            ..FileXmlStats::default()
        };
        let mut failed_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut short_counts: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(cases.len().min(256));
        for &(full_name, _) in &cases {
            let short_name = full_name.rsplit("::").next().unwrap_or(full_name);
            *short_counts.entry(short_name).or_insert(0) += 1;
        }
        for (full_name, outcome) in cases {
            match outcome {
                TestOutcome::Passed => stats.passed += 1,
                TestOutcome::Failed => stats.failed += 1,
                TestOutcome::Skipped => stats.skipped += 1,
                TestOutcome::Error => stats.errors += 1,
            }
            let short_name = full_name.rsplit("::").next().unwrap_or(full_name);
            let primary_nodeid = format!("{tf}::{short_name}");
            let full_nodeid = format!("{tf}::{full_name}");
            let is_unique_short = short_counts.get(short_name).copied().unwrap_or(0) == 1;
            if outcome == TestOutcome::Failed {
                let fail_id = if is_unique_short {
                    &primary_nodeid
                } else {
                    &full_nodeid
                };
                if !failed_seen.contains(fail_id.as_str()) {
                    failed_seen.insert(fail_id.clone());
                    stats.failed_nodeids.push(fail_id.clone());
                }
            }
            let out_snip = if outcome.is_green() {
                String::new()
            } else {
                snippet_cache
                    .get_or_insert_with(|| truncate_str(combined_out, 2048))
                    .clone()
            };
            if is_unique_short {
                stats.node_results.insert(
                    primary_nodeid.clone(),
                    CachedNodeResult {
                        nodeid: primary_nodeid.clone(),
                        outcome,
                        duration_ms: per_case_ms,
                        output_snippet: out_snip.clone(),
                    },
                );
            }
            if !is_unique_short || full_nodeid != primary_nodeid {
                stats.node_results.insert(
                    full_nodeid.clone(),
                    CachedNodeResult {
                        nodeid: full_nodeid,
                        outcome,
                        duration_ms: per_case_ms,
                        output_snippet: out_snip,
                    },
                );
            }
        }
        let crate_dir = crate::ast_graph::rust_crate_dir(tf);
        let crate_rel = if crate_dir.is_empty() {
            tf.as_str()
        } else {
            tf.strip_prefix(&format!("{crate_dir}/")).unwrap_or(tf.as_str())
        };
        if stats.passed == 0
            && stats.failed == 0
            && stats.skipped == 0
            && !overall_success
            && (lib_file_prefixes.len() == 1
                || combined_out.contains(tf.as_str())
                || combined_out.contains(crate_rel))
        {
            if combined_out.contains("error[E") || combined_out.contains("could not compile") {
                stats.errors = 1;
            } else {
                stats.failed = 1;
            }
            stats.failed_nodeids.push(tf.clone());
        }
        result.insert(tf.clone(), stats);
    }
    // Detect abnormal test binary termination (abort/segfault/SIGKILL) INDEPENDENTLY of whether
    // another module already reported a normal failure, because `cargo test` omits the
    // `test result:` summary line or prints `(signal: ...)` when the binary aborts mid-run.
    let abnormal_binary_termination = !overall_success
        && (!combined_out.contains("test result:")
            || combined_out.contains("(signal:")
            || combined_out.contains("SIGABRT")
            || combined_out.contains("SIGSEGV")
            || combined_out.contains("SIGBUS")
            || combined_out.contains("SIGILL"));
    if !overall_success
        && !lib_file_prefixes.is_empty()
        && (abnormal_binary_termination
            || result
                .values()
                .all(|s| s.failed == 0 && s.errors == 0))
    {
        let is_compile_err =
            combined_out.contains("error[E") || combined_out.contains("could not compile");
        for (tf, _) in lib_file_prefixes {
            if let Some(stats) = result.get_mut(tf)
                && stats.failed == 0
                && stats.errors == 0
            {
                if is_compile_err || abnormal_binary_termination {
                    stats.errors = stats.errors.max(1);
                } else {
                    stats.failed = stats.failed.max(1);
                }
                if !stats.failed_nodeids.contains(tf) {
                    stats.failed_nodeids.push(tf.clone());
                }
            }
        }
    }

    result
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RustArtifactKind {
    Lib,
    Bin(String),
    IntegrationTest(String),
}

pub(super) fn parse_cargo_test_executables_json(
    stdout: &[u8],
) -> BTreeMap<RustArtifactKind, PathBuf> {
    let mut map = BTreeMap::new();
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let is_test_profile = val
            .get("profile")
            .and_then(|p| p.get("test"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if !is_test_profile {
            continue;
        }
        let Some(exe_str) = val.get("executable").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let exe_path = PathBuf::from(exe_str);
        if !exe_path.is_file() {
            continue;
        }
        let Some(target) = val.get("target") else {
            continue;
        };
        let name = target
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let kinds: Vec<&str> = target
            .get("kind")
            .and_then(serde_json::Value::as_array)
            .map(|arr| arr.iter().filter_map(serde_json::Value::as_str).collect())
            .unwrap_or_default();
        if kinds.contains(&"test") {
            map.insert(RustArtifactKind::IntegrationTest(name.to_string()), exe_path);
        } else if kinds.contains(&"bin") {
            map.insert(RustArtifactKind::Bin(name.to_string()), exe_path);
        } else if kinds.iter().any(|k| matches!(*k, "lib" | "rlib" | "cdylib" | "dylib" | "proc-macro")) {
            map.insert(RustArtifactKind::Lib, exe_path);
        }
    }
    map
}

pub fn cargo_compile_timeout_for_policy(policy: &crate::policy::MemoryPolicy) -> Duration {
    let configured = std::env::var("TCTX_CARGO_COMPILE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| (10..=7_200).contains(&s))
        .unwrap_or_else(|| policy.pytest_timeout_secs.max(600));
    Duration::from_secs(configured)
}

pub(super) fn cargo_compile_timeout_for(spec: &Spec) -> Duration {
    cargo_compile_timeout_for_policy(&spec.policy)
}

pub(super) fn cargo_target_lane_for_project(state_dir: &Path, project_root: &Path) -> PathBuf {
    let canonical = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let root_hash = sha256_hex(canonical.as_os_str().as_encoded_bytes());
    state_dir.join("cargo-targets").join(root_hash)
}

fn cargo_manifest_path(cmd: &Command) -> Option<PathBuf> {
    let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
    for (index, arg) in args.iter().enumerate() {
        if *arg == std::ffi::OsStr::new("--") {
            break;
        }
        if *arg == std::ffi::OsStr::new("--manifest-path")
            || *arg == std::ffi::OsStr::new("-m")
        {
            return args.get(index + 1).map(PathBuf::from);
        }
        let text = arg.to_string_lossy();
        if let Some(path) = text
            .strip_prefix("--manifest-path=")
            .or_else(|| text.strip_prefix("-m="))
            .or_else(|| text.strip_prefix("-m"))
        {
            return Some(PathBuf::from(path));
        }
    }
    None
}

pub(super) fn cargo_target_dir_arg(cmd: &Command) -> Option<PathBuf> {
    let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
    for (index, arg) in args.iter().enumerate() {
        if *arg == std::ffi::OsStr::new("--") {
            break;
        }
        if *arg == std::ffi::OsStr::new("--target-dir") {
            return args.get(index + 1).map(PathBuf::from);
        }
        let text = arg.to_string_lossy();
        if let Some(path) = text.strip_prefix("--target-dir=") {
            return Some(PathBuf::from(path));
        }
    }
    None
}

fn command_workdir(cmd: &Command) -> Option<PathBuf> {
    cmd.get_current_dir().map(Path::to_path_buf).or_else(|| {
        std::env::current_dir().ok()
    })
}

pub(super) fn cargo_project_root_for_command(cmd: &Command) -> Option<PathBuf> {
    let current_dir = command_workdir(cmd)?;
    let project_path = cargo_manifest_path(cmd)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                current_dir.join(path)
            }
        })
        .unwrap_or(current_dir);
    Some(enclosing_cargo_project_root(&project_path))
}

pub(crate) fn finalize_cargo_exec_env(cmd: &mut Command) {
    let auto_lane_requested = cmd
        .get_envs()
        .any(|(key, value)| key == "TCTX_AUTO_CARGO_TARGET" && value.is_some());
    if !auto_lane_requested {
        return;
    }
    cmd.env_remove("TCTX_AUTO_CARGO_TARGET");

    if let Some(target_dir) = cargo_target_dir_arg(cmd) {
        let target_dir = if target_dir.is_absolute() {
            target_dir
        } else if let Some(current_dir) = command_workdir(cmd) {
            current_dir.join(target_dir)
        } else {
            target_dir
        };
        cmd.env("CARGO_TARGET_DIR", target_dir);
        return;
    }

    if std::env::var_os("TCTX_SHARE_CARGO_TARGET").is_some_and(|v| v == "1")
        || std::env::var_os("CARGO_TARGET_DIR").is_some()
        || cmd
            .get_envs()
            .any(|(key, value)| key == "CARGO_TARGET_DIR" && value.is_some())
    {
        return;
    }
    if let Some(target_dir) = std::env::var_os("TCTX_CARGO_TARGET_DIR")
        && !target_dir.is_empty()
    {
        cmd.env("CARGO_TARGET_DIR", target_dir);
        return;
    }
    let Ok(state_dir) = crate::catalog::state_dir() else {
        return;
    };
    let Some(project_root) = cargo_project_root_for_command(cmd) else {
        return;
    };
    let lane_idx = crate::runner::cargo_lanes::current_cargo_lane().unwrap_or(0);
    let mut use_sccache = false;
    if lane_idx > 0 {
        let caller_set_wrapper = std::env::var_os("RUSTC_WRAPPER").is_some()
            || cmd
                .get_envs()
                .any(|(key, value)| key == "RUSTC_WRAPPER" && value.is_some());
        if !caller_set_wrapper
            && let Some(sccache_bin) = crate::runner::cargo_lanes::sccache_ready_binary()
        {
            cmd.env("RUSTC_WRAPPER", sccache_bin);
            use_sccache = true;
        }
        // Overflow lanes always keep `CARGO_INCREMENTAL=0` in their dedicated lane directory so
        // sccache hits stay 100% cacheable and incremental blobs never bloat disk.
        let caller_set_inc = std::env::var_os("CARGO_INCREMENTAL").is_some()
            || cmd
                .get_envs()
                .any(|(key, value)| key == "CARGO_INCREMENTAL" && value.is_some());
        if !caller_set_inc {
            cmd.env("CARGO_INCREMENTAL", "0");
        }
    }
    let lane_dir = crate::runner::cargo_lanes::cargo_target_dir_for_lane(
        &state_dir,
        &project_root,
        lane_idx,
        use_sccache,
    );
    crate::cache::record_cargo_target_lane_origin(&lane_dir, &project_root);
    cmd.env("CARGO_TARGET_DIR", lane_dir);
}

pub(super) fn apply_cargo_exec_env(cmd: &mut Command, source_label: &str) {
    cmd.env_remove("TCTX_IDLE_TIMEOUT_SECS")
        .env_remove("TCTX_LARGE_ROOT_IDLE_TIMEOUT_SECS")
        .env_remove("TCTX_MAX_RESIDENT_ROOTS")
        .env_remove("TCTX_MAX_RSS_MB")
        .env_remove("TCTX_PAUSE_BACKGROUND")
        .env_remove("TCTX_PAUSE_RUST_BACKGROUND");
    let is_bg = source_label == "background";
    let active_fg = ACTIVE_FOREGROUND_RUNS.load(Ordering::Acquire);
    let jobs = crate::pressure::effective_cargo_build_jobs(is_bg, active_fg);
    if let Some(j) = jobs {
        cmd.env("CARGO_BUILD_JOBS", j.to_string());
    }
    // Always bound compiled Rust test-harness & Rayon thread pools to the host-relative job budget
    // (unless explicitly overridden by the caller) so a single test binary never spawns `nproc`
    // threads and starves primary workloads.
    if let Some(cap) = jobs {
        let thread_str = cap.max(1).to_string();
        if std::env::var_os("RUST_TEST_THREADS").is_none() {
            cmd.env("RUST_TEST_THREADS", &thread_str);
        }
        if std::env::var_os("RAYON_NUM_THREADS").is_none() {
            cmd.env("RAYON_NUM_THREADS", &thread_str);
        }
    }
    if std::env::var_os("CARGO_TERM_PROGRESS_WHEN").is_none() {
        cmd.env("CARGO_TERM_PROGRESS_WHEN", "never");
    }
    cmd.env("TCTX_AUTO_CARGO_TARGET", "1");
}

pub fn apply_cargo_dropin_env(cmd: &mut Command) {
    apply_cargo_exec_env(cmd, "on_demand");
}


