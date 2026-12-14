use crate::cache::{CachedTestRecord, TestOutcome};

/// Minimum Rust run duration (ms) before preserving concurrent-edit passing results as
/// `passed_stale_uncached` instead of discarding multi-minute builds with a hard error.
pub(super) const LONG_RUST_STALE_PRESERVE_MIN_MS: u64 = 15_000;

/// Decides whether passing Rust records that became stale due to a concurrent edit during a
/// long compilation/execution should be returned with `passed_stale_uncached` (never written to
/// cache, with background re-verification queued) instead of throwing away the whole run.
///
/// Safety invariants:
/// - `no_cache` explicit verification runs ALWAYS fail closed with `SOURCE_CHANGED_DURING_TEST`.
/// - `TCTX_STRICT_STALE_ERROR=1` forces hard errors unconditionally.
/// - Non-Rust tests (Python/Frontend) and fast runs (`< 15s`) keep strict error behavior.
/// - Callers MUST NEVER insert preserved stale records into `RootCache`.
#[must_use]
pub(super) fn should_preserve_stale_rust_passes(
    unstable_passes: &[CachedTestRecord],
    wall_elapsed_ms: u64,
    no_cache: bool,
) -> bool {
    if no_cache || unstable_passes.is_empty() {
        return false;
    }
    if std::env::var("TCTX_STRICT_STALE_ERROR")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return false;
    }
    let all_rust_clean = unstable_passes.iter().all(|rec| {
        rec.test_file.ends_with(".rs")
            && (rec.outcome.is_green() || rec.outcome == TestOutcome::Skipped)
    });
    if !all_rust_clean {
        return false;
    }
    let total_rust_ms: u64 = unstable_passes
        .iter()
        .fold(0u64, |acc, rec| acc.saturating_add(rec.duration_ms));
    wall_elapsed_ms.max(total_rust_ms) >= LONG_RUST_STALE_PRESERVE_MIN_MS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn make_record(test_file: &str, duration_ms: u64, outcome: TestOutcome) -> CachedTestRecord {
        CachedTestRecord {
            test_file: test_file.to_string(),
            dep_hash: "dh".to_string(),
            outcome,
            passed: usize::from(outcome.is_green()),
            failed: usize::from(outcome == TestOutcome::Failed),
            skipped: 0,
            errors: 0,
            duration_ms,
            failed_nodeids: Vec::new(),
            output_snippet: String::new(),
            updated_unix_ms: 0,
            source: "foreground".to_string(),
            environment_hash: "env".to_string(),
            tctx_version: env!("CARGO_PKG_VERSION").to_string(),
            runner_mode: "cargo".to_string(),
            started_unix_ms: 0,
            completed_unix_ms: duration_ms,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: true,
            node_results: BTreeMap::new(),
            external_module_stamps: BTreeMap::new(),
            exit_code: Some(0),
        }
    }

    #[test]
    fn preserves_long_rust_passes_only_when_cache_enabled_and_all_rust() {
        let long_rs = vec![make_record("crates/a/src/lib.rs", 25_000, TestOutcome::Passed)];
        assert!(should_preserve_stale_rust_passes(&long_rs, 25_000, false));
        assert!(
            !should_preserve_stale_rust_passes(&long_rs, 25_000, true),
            "no_cache strict runs must fail closed"
        );

        // Fast test binary (20ms) behind a long Rust compilation (45s wall-clock) must be preserved
        let slow_compile_fast_test =
            vec![make_record("crates/a/src/lib.rs", 20, TestOutcome::Passed)];
        assert!(should_preserve_stale_rust_passes(
            &slow_compile_fast_test,
            45_000,
            false
        ));
        assert!(!should_preserve_stale_rust_passes(
            &slow_compile_fast_test,
            45_000,
            true
        ));

        let fast_rs = vec![make_record("crates/a/src/lib.rs", 2_000, TestOutcome::Passed)];
        assert!(!should_preserve_stale_rust_passes(&fast_rs, 2_000, false));

        let long_py = vec![make_record("tests/test_slow.py", 30_000, TestOutcome::Passed)];
        assert!(!should_preserve_stale_rust_passes(&long_py, 30_000, false));
    }
}
