//! Dependency-free snapshot history compaction and passing-snippet trimming.
//!
//! Bounds on-disk snapshot size without introducing external compression dependencies by:
//! 1. Capping per-file retained history depth (`MAX_WHOLE_HISTORY_PER_FILE = 3` for whole-file
//!    entries, `MAX_SUBK_HISTORY_PER_FILE = 4` for `subk:` entries) while NEVER evicting active
//!    `latest_by_file` records or `quarantined_keys`.
//! 2. Retroactively trimming bloated passing (`outcome.is_green()`) `output_snippet` payloads
//!    to `<= MAX_GREEN_SNIPPET_BYTES` (1 KiB) on active records and stripping stdout text on
//!    superseded passing history records while preserving `node_results` and failure diagnostics.
use std::collections::{BTreeSet, HashMap};

use super::*;

pub(super) const MAX_WHOLE_HISTORY_PER_FILE: usize = 3;
pub(super) const MAX_SUBK_HISTORY_PER_FILE: usize = 4;
pub(super) const MAX_GREEN_SNIPPET_BYTES: usize = 1024;

type HistoryGroupKey = (String, bool);
type HistoryGroupEntry = (u64, String, bool);

fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) -> bool {
    if s.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    true
}

/// Read-only check returning `true` when `compact_cache_history` would evict excess
/// non-protected history entries or trim/strip bloated passing `output_snippet` payloads.
/// Used after WAL replay so durable history remains intact during rebase reconciliation.
pub(super) fn needs_compaction(cache: &RootCache) -> bool {
    let mut latest_keys: BTreeSet<String> = BTreeSet::new();
    for rec in cache.latest_by_file.values() {
        if rec.outcome.is_green() && rec.output_snippet.len() > MAX_GREEN_SNIPPET_BYTES {
            return true;
        }
        latest_keys.insert(RootCache::key(&rec.test_file, &rec.dep_hash));
    }

    let mut counts: HashMap<HistoryGroupKey, (usize, usize)> = HashMap::new();
    for (k, rec) in &cache.history_by_key {
        let is_latest = latest_keys.contains(k);
        if rec.outcome.is_green() {
            if is_latest && rec.output_snippet.len() > MAX_GREEN_SNIPPET_BYTES {
                return true;
            }
            if !is_latest && !rec.output_snippet.is_empty() {
                return true;
            }
        }
        if rec.dep_hash.starts_with("subk:") && !rec.node_results.is_empty() {
            return true;
        }
        if !is_latest
            && rec
                .node_results
                .values()
                .any(|nr| nr.outcome.is_green() && !nr.output_snippet.is_empty())
        {
            return true;
        }
        let is_subk = rec.dep_hash.starts_with("subk:");
        let protected = is_latest || cache.quarantined_keys.contains(k);
        let entry = counts
            .entry((rec.test_file.clone(), is_subk))
            .or_insert((0, 0));
        entry.0 += 1;
        if !protected {
            entry.1 += 1;
        }
    }

    for ((_, is_subk), (total, evictable)) in counts {
        let cap = if is_subk {
            MAX_SUBK_HISTORY_PER_FILE
        } else {
            MAX_WHOLE_HISTORY_PER_FILE
        };
        if total > cap && evictable > 0 {
            return true;
        }
    }
    false
}

/// Compacts `cache.history_by_key` and trims passing `output_snippet` payloads in-place.
/// Returns the number of records removed or trimmed (0 when already compact).
pub(super) fn compact_cache_history(cache: &mut RootCache) -> usize {
    let mut latest_keys: BTreeSet<String> = BTreeSet::new();
    for rec in cache.latest_by_file.values() {
        latest_keys.insert(RootCache::key(&rec.test_file, &rec.dep_hash));
    }

    // Group history keys by `(test_file, is_subk)` so whole-file and subfile-k histories
    // have independent per-file retention budgets.
    let mut groups: HashMap<HistoryGroupKey, Vec<HistoryGroupEntry>> = HashMap::new();
    for (k, rec) in &cache.history_by_key {
        let is_subk = rec.dep_hash.starts_with("subk:");
        let protected = latest_keys.contains(k) || cache.quarantined_keys.contains(k);
        groups
            .entry((rec.test_file.clone(), is_subk))
            .or_default()
            .push((rec.updated_unix_ms, k.clone(), protected));
    }

    let mut keys_to_remove: Vec<String> = Vec::new();
    for ((_, is_subk), mut entries) in groups {
        let cap = if is_subk {
            MAX_SUBK_HISTORY_PER_FILE
        } else {
            MAX_WHOLE_HISTORY_PER_FILE
        };
        if entries.len() <= cap {
            continue;
        }
        // Keep protected entries first, then newest `updated_unix_ms` descending.
        entries.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| b.0.cmp(&a.0))
                .then_with(|| b.1.cmp(&a.1))
        });
        for (_, k, protected) in entries.into_iter().skip(cap) {
            if !protected {
                keys_to_remove.push(k);
            }
        }
    }

    let mut touched = 0usize;
    for k in keys_to_remove {
        if cache.history_by_key.remove(&k).is_some() {
            touched += 1;
        }
    }

    for rec in cache.latest_by_file.values_mut() {
        if rec.outcome.is_green()
            && truncate_utf8_in_place(&mut rec.output_snippet, MAX_GREEN_SNIPPET_BYTES)
        {
            touched += 1;
        }
    }

    for (k, rec) in &mut cache.history_by_key {
        let is_latest = latest_keys.contains(k);
        if rec.outcome.is_green() {
            if is_latest {
                if truncate_utf8_in_place(&mut rec.output_snippet, MAX_GREEN_SNIPPET_BYTES) {
                    touched += 1;
                }
            } else if !rec.output_snippet.is_empty() {
                rec.output_snippet.clear();
                rec.output_snippet.shrink_to_fit();
                touched += 1;
            }
        }
        if rec.dep_hash.starts_with("subk:") && !rec.node_results.is_empty() {
            rec.node_results.clear();
            touched += 1;
        } else if !is_latest {
            for nr in rec.node_results.values_mut() {
                if nr.outcome.is_green() && !nr.output_snippet.is_empty() {
                    nr.output_snippet.clear();
                    nr.output_snippet.shrink_to_fit();
                    touched += 1;
                }
            }
        }
    }

    if touched > 0 {
        cache.cached_memory_bytes = None;
    }
    touched
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn mk_rec(
        tf: &str,
        dh: &str,
        ts: u64,
        outcome: TestOutcome,
        snippet: &str,
    ) -> CachedTestRecord {
        let mut node_results = BTreeMap::new();
        node_results.insert(
            format!("{tf}::t1"),
            CachedNodeResult {
                nodeid: format!("{tf}::t1"),
                outcome,
                duration_ms: 5,
                output_snippet: String::new(),
            },
        );
        CachedTestRecord {
            test_file: tf.to_string(),
            dep_hash: dh.to_string(),
            outcome,
            passed: usize::from(outcome == TestOutcome::Passed),
            failed: usize::from(outcome == TestOutcome::Failed),
            skipped: 0,
            errors: 0,
            duration_ms: 5,
            failed_nodeids: Vec::new(),
            output_snippet: snippet.to_string(),
            updated_unix_ms: ts,
            source: "foreground".to_string(),
            environment_hash: "env".to_string(),
            tctx_version: env!("CARGO_PKG_VERSION").to_string(),
            runner_mode: "cargo".to_string(),
            started_unix_ms: ts,
            completed_unix_ms: ts + 5,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: true,
            node_results,
            external_module_stamps: BTreeMap::new(),
            exit_code: Some(if outcome == TestOutcome::Passed { 0 } else { 1 }),
        }
    }

    #[test]
    fn prunes_excess_history_while_preserving_latest_quarantined_and_node_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = RootCache::new(dir.path().to_path_buf());
        let big = "x".repeat(4096);
        for i in 1..=6u64 {
            let dh = format!("dh{i}");
            let rec = mk_rec("src/lib.rs", &dh, i * 100, TestOutcome::Passed, &big);
            cache
                .history_by_key
                .insert(RootCache::key("src/lib.rs", &dh), rec.clone());
            if i == 6 {
                cache.latest_by_file.insert("src/lib.rs".to_string(), rec);
            }
        }
        let qkey = RootCache::key("src/lib.rs", "dh1");
        cache.quarantined_keys.insert(qkey.clone());

        assert!(
            needs_compaction(&cache),
            "read-only needs_compaction must detect uncompacted history and bloated green snippets"
        );
        let touched = compact_cache_history(&mut cache);
        assert!(
            !needs_compaction(&cache),
            "needs_compaction must return false immediately after compact_cache_history"
        );
        assert!(touched > 0);
        assert!(cache.history_by_key.contains_key(&qkey), "quarantined key must never be evicted");
        assert!(
            cache.history_by_key.contains_key(&RootCache::key("src/lib.rs", "dh6")),
            "latest key must be retained"
        );
        assert!(
            cache.history_by_key.len() <= MAX_WHOLE_HISTORY_PER_FILE + 1,
            "excess old whole-file history must be pruned, got {}",
            cache.history_by_key.len()
        );
        let latest = cache.latest_by_file.get("src/lib.rs").unwrap();
        assert!(latest.output_snippet.len() <= MAX_GREEN_SNIPPET_BYTES);
        assert_eq!(latest.node_results.len(), 1);
        let superseded = cache
            .history_by_key
            .get(&RootCache::key("src/lib.rs", "dh5"))
            .unwrap();
        assert!(superseded.output_snippet.is_empty());
        assert_eq!(superseded.node_results.len(), 1);
    }

    #[test]
    fn needs_compaction_triggers_empty_event_flush() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = RootCache::new(dir.path().to_path_buf());
        assert!(!cache.needs_compaction_flush());
        let policy = crate::policy::MemoryPolicy::default();
        assert!(cache.take_pending_events_for_flush(&policy).is_none());

        cache.needs_binary_migration = true;
        assert!(cache.needs_compaction_flush());
        let pending = cache.take_pending_events_for_flush(&policy);
        assert!(
            pending.is_some(),
            "idle cache needing compaction must produce a PendingWalFlush even with 0 new events"
        );
    }

    #[test]
    fn preserves_failed_output_snippets_and_subk_budget_independently() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = RootCache::new(dir.path().to_path_buf());
        let fail_log = "ASSERTION FAILED\n".repeat(200);
        let fail_rec = mk_rec("tests/t.py", "dh_fail", 10, TestOutcome::Failed, &fail_log);
        let fail_key = RootCache::key("tests/t.py", "dh_fail");
        cache.history_by_key.insert(fail_key.clone(), fail_rec);

        for i in 1..=6u64 {
            let dh = format!("subk:{i}");
            let rec = mk_rec("tests/t.py", &dh, i * 10, TestOutcome::Passed, "ok");
            cache
                .history_by_key
                .insert(RootCache::key("tests/t.py", &dh), rec);
        }

        compact_cache_history(&mut cache);
        assert_eq!(
            cache.history_by_key.get(&fail_key).unwrap().output_snippet,
            fail_log,
            "failure diagnostics must never be stripped"
        );
        let subk_remaining = cache
            .history_by_key
            .values()
            .filter(|r| r.dep_hash.starts_with("subk:"))
            .count();
        assert_eq!(subk_remaining, MAX_SUBK_HISTORY_PER_FILE);

        // Superseded whole-file history preserves node_results entries (for branch-revert reuse)
        // while clearing bloated green node.output_snippet payloads, and subk: records clear node_results.
        let mut latest = mk_rec("src/lib.rs", "dh_latest", 200, TestOutcome::Passed, "ok");
        latest.node_results.insert(
            "test_active".to_string(),
            CachedNodeResult {
                nodeid: "test_active".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 1,
                output_snippet: "keep_latest".to_string(),
            },
        );
        let mut old = mk_rec("src/lib.rs", "dh_old", 100, TestOutcome::Passed, "");
        old.node_results.insert(
            "test_old".to_string(),
            CachedNodeResult {
                nodeid: "test_old".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 1,
                output_snippet: "bloated_old_stdout".repeat(64),
            },
        );
        let mut subk_rec = mk_rec("src/lib.rs", "subk:99", 150, TestOutcome::Passed, "");
        subk_rec.node_results.insert(
            "test_subk".to_string(),
            CachedNodeResult {
                nodeid: "test_subk".to_string(),
                outcome: TestOutcome::Passed,
                duration_ms: 1,
                output_snippet: String::new(),
            },
        );
        cache
            .latest_by_file
            .insert("src/lib.rs".to_string(), latest.clone());
        cache
            .history_by_key
            .insert(RootCache::key("src/lib.rs", "dh_latest"), latest);
        cache
            .history_by_key
            .insert(RootCache::key("src/lib.rs", "dh_old"), old);
        cache
            .history_by_key
            .insert(RootCache::key("src/lib.rs", "subk:99"), subk_rec);
        assert!(needs_compaction(&cache));
        assert!(compact_cache_history(&mut cache) > 0);
        let old_after = cache
            .history_by_key
            .get(&RootCache::key("src/lib.rs", "dh_old"))
            .unwrap();
        assert!(old_after.node_results.contains_key("test_old"));
        assert!(old_after.node_results["test_old"].output_snippet.is_empty());
        assert!(
            cache
                .history_by_key
                .get(&RootCache::key("src/lib.rs", "subk:99"))
                .unwrap()
                .node_results
                .is_empty()
        );
        assert_eq!(
            cache.latest_by_file["src/lib.rs"].node_results["test_active"].output_snippet,
            "keep_latest"
        );
    }
}
