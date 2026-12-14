use super::*;

pub(super) fn canonical_rust_k_key(k_pat: &str) -> String {
    let terms = super::k_pruner::split_rust_k_or_terms(k_pat);
    if terms.len() <= 1 {
        return k_pat.trim().to_string();
    }
    let mut uniq: BTreeSet<&str> = BTreeSet::new();
    for term in terms {
        uniq.insert(term);
    }
    uniq.into_iter().collect::<Vec<_>>().join("|")
}

pub(super) fn effective_subfile_k_dep_hash(
    base_effective_dep_hash: &str,
    k_pat: &str,
) -> String {
    let canonical = canonical_rust_k_key(k_pat);
    format!(
        "subk:{}",
        sha256_hex(
            format!("tctx-subfile-k-v1\0{base_effective_dep_hash}\0{canonical}").as_bytes()
        )
    )
}

pub(super) fn effective_subfile_k_dep_hash_for_file(
    test_file: &str,
    base_effective_dep_hash: &str,
    k_pat: &str,
) -> String {
    if test_file.ends_with(".rs") {
        effective_subfile_k_dep_hash(base_effective_dep_hash, k_pat)
    } else {
        let trimmed = k_pat.trim();
        format!(
            "subk:{}",
            sha256_hex(
                format!("tctx-subfile-k-v1\0{base_effective_dep_hash}\0{trimmed}").as_bytes()
            )
        )
    }
}

pub(super) fn cached_whole_for_k_record_matches(
    rec: &CachedTestRecord,
    summary: &FileRunSummary,
) -> bool {
    rec.outcome == TestOutcome::Passed
        && rec.failed == 0
        && rec.errors == 0
        && rec.skipped == 0
        && rec.dynamic_dependencies_complete
        && !rec.node_results.is_empty()
        && summary.outcome == TestOutcome::Passed
        && summary.failed == 0
        && summary.errors == 0
        && summary.skipped == 0
        && summary.passed > 0
        && summary.passed <= rec.passed
}

fn is_simple_polyglot_k_substring(k_pat: &str) -> bool {
    let trimmed = k_pat.trim();
    if trimmed.is_empty() {
        return false;
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "and" | "or" | "not"
    ) {
        return false;
    }
    // Strict ASCII identifier allowlist eliminates pytest expression syntax errors
    // (`=`, `~`, `,`, `:`, `-`) and JS RegExp metacharacters (`.`, `*`, `+`, `?`, etc.).
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn try_match_whole_file_cache_for_non_rust_k(
    whole_rec: &CachedTestRecord,
    k_pat: &str,
    explicit_fe_runner: Option<&str>,
) -> Option<FileRunSummary> {
    let trimmed = k_pat.trim();
    if !is_simple_polyglot_k_substring(trimmed)
        || whole_rec.test_file.ends_with(".rs")
        || whole_rec.outcome != TestOutcome::Passed
        || whole_rec.failed > 0
        || whole_rec.errors > 0
        || whole_rec.skipped > 0
        || !whole_rec.dynamic_dependencies_complete
        || whole_rec.node_results.is_empty()
        // Require a 1-to-1 complete node table so nested Vitest/Jest describe dual-keys
        // (`title` + `full_name`) never double-count and ambiguous-title drops never undercount.
        || whole_rec.node_results.len() != whole_rec.passed
        || !explicit_fe_runner.is_none_or(|r| whole_rec.runner_mode == r)
    {
        return None;
    }
    let is_python = whole_rec.test_file.ends_with(".py");
    let needle_lower = trimmed.to_ascii_lowercase();
    if is_python && whole_rec.test_file.to_ascii_lowercase().contains(&needle_lower) {
        // Pytest `-k` also matches module/file path components; bail out to runner so the
        // exact runner-observed result is cached under `subk:`.
        return None;
    }
    let tf_prefix = format!("{}::", whole_rec.test_file);
    let mut matched = 0usize;
    let mut matched_duration_ms = 0u64;
    for (name, node) in &whole_rec.node_results {
        let name_sel = name.strip_prefix(tf_prefix.as_str()).unwrap_or(name.as_str());
        let nid_sel = node
            .nodeid
            .strip_prefix(tf_prefix.as_str())
            .unwrap_or(node.nodeid.as_str());
        let is_match = if is_python {
            name_sel.to_ascii_lowercase().contains(&needle_lower)
                || nid_sel.to_ascii_lowercase().contains(&needle_lower)
        } else {
            // Vitest `-t`, Jest `-t`, and `node --test --test-name-pattern` compile case-sensitive RegExp.
            name_sel.contains(trimmed) || nid_sel.contains(trimmed)
        };
        if is_match {
            if node.outcome != TestOutcome::Passed {
                return None;
            }
            matched += 1;
            matched_duration_ms = matched_duration_ms.saturating_add(node.duration_ms);
        }
    }
    if matched == 0 {
        return None;
    }
    if is_python && matched < whole_rec.passed {
        // A partial pytest `-k` match could still select additional tests via `@pytest.mark.<k>`
        // or conftest collection hooks; only reuse whole-file cache directly when every test in
        // the file already matches by nodeid, otherwise defer once to populate exact `subk:` cache.
        return None;
    }
    Some(FileRunSummary {
        test_file: whole_rec.test_file.clone(),
        dep_hash: whole_rec.dep_hash.clone(),
        outcome: TestOutcome::Passed,
        source: format!("cached_whole_for_k({})", whole_rec.source),
        passed: matched,
        failed: 0,
        skipped: 0,
        errors: 0,
        duration_ms: matched_duration_ms.max(whole_rec.duration_ms).max(1),
        failed_nodeids: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_lookup_polyglot_subfile_k_cache(
    guard: &RootState,
    tf: &str,
    dep_hash: &str,
    k_pat: &str,
    explicit_fe_runner: Option<&str>,
    allow_whole_file_node_reuse: bool,
    rerun_failed: bool,
    saved_ms: &mut u64,
    observed_runner_exit_code: &mut Option<i32>,
    cached_failure_outputs: &mut Vec<String>,
) -> Option<FileRunSummary> {
    if tf.ends_with(".rs") {
        return try_lookup_rust_subfile_k_cache(
            guard,
            tf,
            dep_hash,
            k_pat,
            allow_whole_file_node_reuse,
            rerun_failed,
            saved_ms,
            observed_runner_exit_code,
            cached_failure_outputs,
        );
    }
    let subk_hash = effective_subfile_k_dep_hash_for_file(tf, dep_hash, k_pat);
    if let Some(rec) = guard.cache.get_matching(tf, &subk_hash) {
        if !rec.dynamic_dependencies_complete
            || !explicit_fe_runner.is_none_or(|r| rec.runner_mode == r)
            || (!rec.outcome.is_green() && rerun_failed)
        {
            return None;
        }
        *saved_ms = saved_ms.saturating_add(rec.duration_ms.max(1));
        if !rec.outcome.is_green() {
            if let Some(code) = rec.exit_code
                && code != 0
            {
                observed_runner_exit_code.get_or_insert(code);
            } else {
                observed_runner_exit_code.get_or_insert(1);
            }
            if !rec.output_snippet.trim().is_empty() {
                cached_failure_outputs.push(rec.output_snippet.clone());
            }
        }
        return Some(FileRunSummary {
            test_file: tf.to_string(),
            dep_hash: rec.dep_hash.clone(),
            outcome: rec.outcome,
            source: format!("cached_subfile_k({})", rec.source),
            passed: rec.passed,
            failed: rec.failed,
            skipped: rec.skipped,
            errors: rec.errors,
            duration_ms: rec.duration_ms.max(1),
            failed_nodeids: rec.failed_nodeids.clone(),
        });
    }
    if !allow_whole_file_node_reuse {
        return None;
    }
    let whole_rec = guard.cache.get_matching(tf, dep_hash)?;
    let summary = try_match_whole_file_cache_for_non_rust_k(whole_rec, k_pat, explicit_fe_runner)?;
    *saved_ms = saved_ms.saturating_add(summary.duration_ms.max(1));
    Some(summary)
}

pub(super) fn try_match_whole_file_cache_for_rust_k(
    whole_rec: &CachedTestRecord,
    k_pat: &str,
) -> Option<FileRunSummary> {
    let trimmed = k_pat.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.chars().any(char::is_whitespace)
        || !whole_rec.test_file.ends_with(".rs")
        || whole_rec.outcome != TestOutcome::Passed
        || whole_rec.failed > 0
        || whole_rec.errors > 0
        || whole_rec.skipped > 0
        || !whole_rec.dynamic_dependencies_complete
        || whole_rec.node_results.is_empty()
    {
        return None;
    }
    let mut matched = 0usize;
    let mut matched_duration_ms = 0u64;
    for (name, node) in &whole_rec.node_results {
        if super::k_pruner::rust_test_name_matches_k(name, trimmed, false)
            || super::k_pruner::rust_test_name_matches_k(&node.nodeid, trimmed, false)
        {
            if node.outcome != TestOutcome::Passed {
                return None;
            }
            matched += 1;
            matched_duration_ms = matched_duration_ms.saturating_add(node.duration_ms);
        }
    }
    if matched == 0 {
        return None;
    }
    Some(FileRunSummary {
        test_file: whole_rec.test_file.clone(),
        dep_hash: whole_rec.dep_hash.clone(),
        outcome: TestOutcome::Passed,
        source: format!("cached_whole_for_k({})", whole_rec.source),
        passed: matched,
        failed: 0,
        skipped: 0,
        errors: 0,
        duration_ms: matched_duration_ms.max(whole_rec.duration_ms).max(1),
        failed_nodeids: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_lookup_rust_subfile_k_cache(
    guard: &RootState,
    tf: &str,
    dep_hash: &str,
    k_pat: &str,
    allow_whole_file_node_reuse: bool,
    rerun_failed: bool,
    saved_ms: &mut u64,
    observed_runner_exit_code: &mut Option<i32>,
    cached_failure_outputs: &mut Vec<String>,
) -> Option<FileRunSummary> {
    let subk_hash = effective_subfile_k_dep_hash(dep_hash, k_pat);
    if let Some(rec) = guard.cache.get_matching(tf, &subk_hash) {
        if !rec.dynamic_dependencies_complete || (!rec.outcome.is_green() && rerun_failed) {
            return None;
        }
        *saved_ms = saved_ms.saturating_add(rec.duration_ms.max(1));
        if !rec.outcome.is_green() {
            if let Some(code) = rec.exit_code
                && code != 0
            {
                observed_runner_exit_code.get_or_insert(code);
            } else {
                observed_runner_exit_code.get_or_insert(101);
            }
            if !rec.output_snippet.trim().is_empty() {
                cached_failure_outputs.push(rec.output_snippet.clone());
            }
        }
        return Some(FileRunSummary {
            test_file: tf.to_string(),
            dep_hash: rec.dep_hash.clone(),
            outcome: rec.outcome,
            source: format!("cached_subfile_k({})", rec.source),
            passed: rec.passed,
            failed: rec.failed,
            skipped: rec.skipped,
            errors: rec.errors,
            duration_ms: rec.duration_ms.max(1),
            failed_nodeids: rec.failed_nodeids.clone(),
        });
    }
    if !allow_whole_file_node_reuse {
        return None;
    }
    // Reuse a verified clean whole-file pass at the exact current `dep_hash` when `node_results`
    // proves >= 1 matching test already passed, eliminating cold `-k` cache misses (`subfile_k_cold`).
    let whole_rec = guard.cache.get_matching(tf, dep_hash)?;
    let summary = try_match_whole_file_cache_for_rust_k(whole_rec, k_pat)?;
    *saved_ms = saved_ms.saturating_add(summary.duration_ms.max(1));
    Some(summary)
}

pub(super) fn expected_live_summary_dep_hash(
    guard: &RootState,
    summary: &FileRunSummary,
    rust_args_cache_key: Option<&str>,
    k_pat: Option<&str>,
) -> Option<String> {
    let base_dh = guard
        .graph
        .dep_hash_for_test_or_explicit(&summary.test_file)?;
    let eff =
        super::orchestrator::effective_cache_dep_hash(&summary.test_file, &base_dh, rust_args_cache_key);
    if summary.source.starts_with("cached_subfile_k(") {
        let pat = k_pat.map(str::trim).filter(|k| !k.is_empty())?;
        return Some(effective_subfile_k_dep_hash_for_file(&summary.test_file, &eff, pat));
    }
    Some(eff)
}

pub(super) fn should_store_rust_subfile_k(
    req: &TestRunRequest,
    rec: &CachedTestRecord,
    rust_shared_target_files: &BTreeSet<String>,
    runtime_dep_untrackable: &BTreeSet<String>,
    rec_args_cacheable: bool,
    batch_has_rust_subk_match: bool,
) -> Option<String> {
    let k_pat = req.k.as_deref().map(str::trim).filter(|k| !k.is_empty())?;
    if req.mark.is_some()
        || req.targets.iter().any(|t| t.contains("::"))
        || !rec.test_file.ends_with(".rs")
        || req.skip_cache_write
        || rust_shared_target_files.contains(&rec.test_file)
        || !rec_args_cacheable
        || !rec.dynamic_dependencies_complete
        || runtime_dep_untrackable.contains(&rec.test_file)
        || rec.outcome == TestOutcome::Skipped
        || rec.skipped > 0
        || (rec.passed == 0 && rec.outcome.is_green() && !batch_has_rust_subk_match)
    {
        return None;
    }
    Some(k_pat.to_string())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn should_store_polyglot_subfile_k(
    req: &TestRunRequest,
    rec: &CachedTestRecord,
    rust_shared_target_files: &BTreeSet<String>,
    fe_runner_overridden_files: &BTreeSet<String>,
    runtime_dep_untrackable: &BTreeSet<String>,
    rec_args_cacheable: bool,
    batch_has_rust_subk_match: bool,
) -> Option<String> {
    if rec.test_file.ends_with(".rs") {
        return should_store_rust_subfile_k(
            req,
            rec,
            rust_shared_target_files,
            runtime_dep_untrackable,
            rec_args_cacheable,
            batch_has_rust_subk_match,
        );
    }
    let k_pat = req.k.as_deref().map(str::trim).filter(|k| !k.is_empty())?;
    let supported_lang = rec.test_file.ends_with(".py")
        || crate::ast_graph::is_frontend_source_path(&rec.test_file);
    if !supported_lang
        || req.mark.is_some()
        || req.targets.iter().any(|t| t.contains("::"))
        || req.skip_cache_write
        || !req.pytest_args.is_empty()
        || fe_runner_overridden_files.contains(&rec.test_file)
        || !rec.dynamic_dependencies_complete
        || runtime_dep_untrackable.contains(&rec.test_file)
        || rec.outcome == TestOutcome::Skipped
        || rec.skipped > 0
        || (rec.passed == 0 && rec.outcome.is_green())
    {
        return None;
    }
    Some(k_pat.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::MemoryPolicy;

    fn sample_record(test_file: &str, dep_hash: &str) -> CachedTestRecord {
        CachedTestRecord {
            test_file: test_file.to_string(),
            dep_hash: dep_hash.to_string(),
            outcome: TestOutcome::Passed,
            passed: 3,
            failed: 0,
            skipped: 0,
            errors: 0,
            duration_ms: 42,
            failed_nodeids: Vec::new(),
            output_snippet: String::new(),
            updated_unix_ms: now_unix_ms(),
            source: "foreground".to_string(),
            environment_hash: "env".to_string(),
            tctx_version: env!("CARGO_PKG_VERSION").to_string(),
            runner_mode: "cargo".to_string(),
            started_unix_ms: 0,
            completed_unix_ms: 42,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: true,
            node_results: BTreeMap::new(),
            external_module_stamps: BTreeMap::new(),
            exit_code: Some(0),
        }
    }

    #[test]
    fn subfile_k_records_stay_isolated_from_whole_file_latest_and_invalidate_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let mut cache = RootCache::new(root.path().to_path_buf());
        let policy = MemoryPolicy::default();

        cache.insert(sample_record("src/lib.rs", "whole-dep-hash"), &policy);
        let subk = effective_subfile_k_dep_hash("whole-dep-hash", "my_test");
        cache.insert(sample_record("src/lib.rs", &subk), &policy);

        assert_eq!(
            cache.latest_by_file.get("src/lib.rs").map(|r| r.dep_hash.as_str()),
            Some("whole-dep-hash"),
            "subk: records must never clobber whole-file latest_by_file"
        );
        assert!(cache.get_matching("src/lib.rs", "whole-dep-hash").is_some());
        assert!(cache.get_matching("src/lib.rs", &subk).is_some());
        let other = effective_subfile_k_dep_hash("whole-dep-hash", "other_test");
        assert!(cache.get_matching("src/lib.rs", &other).is_none());

        let removed = cache.invalidate_file("src/lib.rs");
        assert!(removed >= 2);
        assert!(cache.get_matching("src/lib.rs", &subk).is_none());
        assert!(cache.get_matching("src/lib.rs", "whole-dep-hash").is_none());
    }

    #[test]
    fn subfile_k_dep_hash_separates_patterns_and_base_hashes() {
        let h1 = effective_subfile_k_dep_hash("dep_a", "alpha");
        let h2 = effective_subfile_k_dep_hash("dep_a", " alpha ");
        let h3 = effective_subfile_k_dep_hash("dep_a", "beta");
        let h4 = effective_subfile_k_dep_hash("dep_b", "alpha");
        assert!(h1.starts_with("subk:"));
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
        assert_ne!(h1, h4);
    }

    #[test]
    fn extract_cargo_json_compile_errors_prioritizes_compiler_messages_over_artifact_spam() {
        let stdout = concat!(
            "{\"reason\":\"compiler-artifact\",\"package_id\":\"dep 0.1.0\"}\n",
            "{\"reason\":\"compiler-artifact\",\"package_id\":\"dep2 0.1.0\"}\n",
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"rendered\":\"error[E0433]: failed to resolve: use of undeclared crate\\n --> src/lib.rs:10:5\\n\"}}\n",
        );
        let out = extract_cargo_json_compile_errors(
            stdout.as_bytes(),
            b"error: could not compile `demo`",
        );
        assert!(!out.contains("compiler-artifact"), "must strip artifact JSON spam: {out}");
        assert!(out.contains("error[E0433]"), "must preserve real compiler error: {out}");
        assert!(out.contains("could not compile"), "must preserve stderr summary: {out}");
    }

    #[test]
    fn extract_cargo_json_compile_errors_keeps_stderr_ahead_of_warnings_and_bounds_fallback() {
        let mut noisy = String::new();
        for i in 0..120 {
            noisy.push_str(&format!(
                "{{\"reason\":\"compiler-message\",\"message\":{{\"level\":\"warning\",\"rendered\":\"warning: unused var {i} padding_padding_padding_padding_padding_padding_padding_padding\\n\"}}}}\n"
            ));
        }
        let out = extract_cargo_json_compile_errors(
            noisy.as_bytes(),
            b"error: linking with `cc` failed: exit status: 1",
        );
        assert!(
            out.contains("linking with `cc` failed"),
            "stderr linker error must not be truncated behind warnings: {out}"
        );

        let huge_artifacts = "{\"reason\":\"compiler-artifact\",\"package_id\":\"x\"}\n".repeat(400);
        let fallback = extract_cargo_json_compile_errors(huge_artifacts.as_bytes(), b"");
        assert!(fallback.len() <= 8192, "fallback must stay bounded <= 8192 bytes");
    }

    #[test]
    fn should_store_rust_subfile_k_guards_skipped_and_zero_match_batches() {
        let req = TestRunRequest {
            k: Some("target_fn".to_string()),
            ..Default::default()
        };
        let empty = BTreeSet::new();

        let mut skipped = sample_record("src/skipped.rs", "dep-skip");
        skipped.outcome = TestOutcome::Skipped;
        skipped.passed = 0;
        skipped.skipped = 1;
        assert_eq!(
            should_store_rust_subfile_k(&req, &skipped, &empty, &empty, true, true),
            None,
            "skipped records must never be cached even when batch matched"
        );

        let mut zero_passed = sample_record("src/sibling.rs", "dep-sib");
        zero_passed.outcome = TestOutcome::Passed;
        zero_passed.passed = 0;
        assert_eq!(
            should_store_rust_subfile_k(&req, &zero_passed, &empty, &empty, true, false),
            None,
            "zero-match typo batch must never cache green 0-test records"
        );
        assert_eq!(
            should_store_rust_subfile_k(&req, &zero_passed, &empty, &empty, true, true),
            Some("target_fn".to_string()),
            "crate-level -k batch with >=1 real match may cache non-skipped 0-test sibling under subk:"
        );
    }

    #[test]
    fn whole_file_pass_reuses_node_results_for_rust_k_filter_safely() {
        let mut whole = sample_record("src/lib.rs", "whole-dep-hash");
        whole.node_results.insert(
            "auth::tests::token_refresh_ok".to_string(),
            CachedNodeResult {
                nodeid: "auth::tests::token_refresh_ok".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 12,
                output_snippet: String::new(),
            },
        );
        whole.node_results.insert(
            "auth::tests::token_expiry_rejected".to_string(),
            CachedNodeResult {
                nodeid: "auth::tests::token_expiry_rejected".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 9,
                output_snippet: String::new(),
            },
        );
        whole.node_results.insert(
            "cache::tests::evict_lru".to_string(),
            CachedNodeResult {
                nodeid: "cache::tests::evict_lru".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 5,
                output_snippet: String::new(),
            },
        );

        let hit = try_match_whole_file_cache_for_rust_k(&whole, "token_").expect("matching -k must hit");
        assert_eq!(hit.outcome, TestOutcome::Passed);
        assert_eq!(hit.passed, 2);
        assert_eq!(hit.dep_hash, "whole-dep-hash");
        assert!(hit.source.starts_with("cached_whole_for_k("));

        assert!(
            try_match_whole_file_cache_for_rust_k(&whole, "nonexistent_test").is_none(),
            "zero-match -k must never fabricate a cache hit"
        );
        assert!(
            try_match_whole_file_cache_for_rust_k(&whole, "token_ expiry").is_none(),
            "multi-token -k expressions must fall back to cargo"
        );

        // Unrelated `#[ignore]` skipped sibling tests in the same file must NOT prevent reusing
        // verified Passed nodes for `-k token_`, while a Skipped matching node MUST miss cache.
        let mut with_skip = whole.clone();
        with_skip.skipped = 1;
        with_skip.outcome = TestOutcome::Skipped;
        with_skip.node_results.insert(
            "tests::ignored_gamma".to_string(),
            CachedNodeResult {
                nodeid: "src/lib.rs::tests::ignored_gamma".to_string(),
                outcome: TestOutcome::Skipped,
                duration_ms: 0,
                output_snippet: String::new(),
            },
        );
        assert!(
            try_match_whole_file_cache_for_rust_k(&with_skip, "token_").is_none(),
            "whole-file record with skipped tests must not serve -k hits"
        );
        assert!(
            try_match_whole_file_cache_for_rust_k(&with_skip, "ignored_gamma").is_none(),
            "matching skipped node must miss cache"
        );
    }

    #[test]
    fn polyglot_subfile_k_reuses_simple_whole_file_nodes_and_guards_expressions_and_runner() {
        let mut py = sample_record("tests/test_auth.py", "py-dep-hash");
        py.runner_mode = "pytest".to_string();
        py.passed = 2;
        py.node_results.insert(
            "tests/test_auth.py::test_login_success".to_string(),
            CachedNodeResult {
                nodeid: "tests/test_auth.py::test_login_success".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 14,
                output_snippet: String::new(),
            },
        );
        py.node_results.insert(
            "tests/test_auth.py::test_logout_clears_cookie".to_string(),
            CachedNodeResult {
                nodeid: "tests/test_auth.py::test_logout_clears_cookie".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 8,
                output_snippet: String::new(),
            },
        );

        // Partial Python -k must bail out on whole-file reuse (could also match @pytest.mark),
        // while a pattern matching all tests in the file safely reuses whole-file cache.
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&py, "login", None).is_none(),
            "partial pytest -k must defer to runner once to populate exact marker-aware subk cache"
        );
        let py_all_hit = try_match_whole_file_cache_for_non_rust_k(&py, "log", None)
            .expect("when every pytest nodeid matches simple token, whole-file reuse is exact");
        assert_eq!(py_all_hit.outcome, TestOutcome::Passed);
        assert_eq!(py_all_hit.passed, 2);
        assert!(
            cached_whole_for_k_record_matches(&py, &py_all_hit),
            "cached_whole_for_k revalidation helper must accept valid whole-file subset summary"
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&py, "auth", None).is_none(),
            "pytest -k matching file/module stem must defer to runner"
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&py, "login and not logout", None).is_none(),
            "boolean pytest -k expression must not be evaluated as a plain substring"
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&py, "not", None).is_none(),
            "boolean keyword -k must fall back to runner"
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&py, "login|logout", None).is_none(),
            "regex/boolean alternation must fall back to runner"
        );
        for invalid_k in ["foo=bar", "foo~bar", "a,b", "a.b"] {
            assert!(
                try_match_whole_file_cache_for_non_rust_k(&py, invalid_k, None).is_none(),
                "invalid pytest expression or regex dot '{invalid_k}' must fail closed"
            );
        }

        let mut fe = sample_record("console/src/access.test.ts", "fe-dep-hash");
        fe.runner_mode = "vitest".to_string();
        fe.passed = 2;
        fe.node_results.insert(
            "grants Admin role".to_string(),
            CachedNodeResult {
                nodeid: "console/src/access.test.ts::grants Admin role".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 6,
                output_snippet: String::new(),
            },
        );
        fe.node_results.insert(
            "denies guest role".to_string(),
            CachedNodeResult {
                nodeid: "console/src/access.test.ts::denies guest role".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 4,
                output_snippet: String::new(),
            },
        );
        let fe_hit = try_match_whole_file_cache_for_non_rust_k(&fe, "Admin", Some("vitest"))
            .expect("case-sensitive matching explicit frontend runner must hit");
        assert_eq!(fe_hit.passed, 1);
        assert!(
            cached_whole_for_k_record_matches(&fe, &fe_hit),
            "cached_whole_for_k subset pass (1 <= 2) must pass revalidation without false SOURCE_CHANGED_DURING_TEST"
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&fe, "admin", Some("vitest")).is_none(),
            "frontend -t is case-sensitive so mismatched case must not fabricate a cached pass"
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&fe, "Admin", Some("jest")).is_none(),
            "mismatched explicit frontend runner must never reuse vitest cache"
        );
        let mut fe_nested = fe.clone();
        fe_nested.node_results.insert(
            "Suite grants Admin role".to_string(),
            CachedNodeResult {
                nodeid: "console/src/access.test.ts::Suite grants Admin role".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 6,
                output_snippet: String::new(),
            },
        );
        assert!(
            try_match_whole_file_cache_for_non_rust_k(&fe_nested, "Admin", Some("vitest"))
                .is_none(),
            "nested describe dual-key node_results (len != passed) must bail out to prevent 2x double-counting"
        );

        let mut req = TestRunRequest {
            targets: vec!["console/src/access.test.ts".to_string()],
            k: Some("admin".to_string()),
            ..TestRunRequest::default()
        };
        let empty = BTreeSet::new();
        assert_eq!(
            should_store_polyglot_subfile_k(&req, &fe, &empty, &empty, &empty, true, false)
                .as_deref(),
            Some("admin")
        );
        let mut zero_pass = fe.clone();
        zero_pass.passed = 0;
        assert!(
            should_store_polyglot_subfile_k(&req, &zero_pass, &empty, &empty, &empty, true, false)
                .is_none(),
            "zero-match green non-Rust -k run must never be cached as a fake pass"
        );
        req.pytest_args = vec!["--bail".to_string()];
        assert!(
            should_store_polyglot_subfile_k(&req, &fe, &empty, &empty, &empty, true, false)
                .is_none(),
            "extra non-Rust runner args must disable subfile -k caching"
        );
    }
}
