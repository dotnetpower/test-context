use crate::Result;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct RootAgg {
    runs: u64,
    errors: u64,
    duration_ms: u64,
    error_duration_ms: u64,
    saved_ms: u64,
    cached_files: u64,
    executed_files: u64,
}

#[derive(Default)]
struct MissAgg {
    count: u64,
    duration_ms: u64,
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn normalize_error_code(raw: &str) -> String {
    let line = raw.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return "unknown_error".to_string();
    }
    if let Some((prefix, _)) = line.split_once(':') {
        let p = prefix.trim();
        if !p.is_empty()
            && p.len() <= 48
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
        {
            return p.to_string();
        }
    }
    line.chars().take(48).collect()
}

/// Aggregates `metrics.jsonl.1` + `metrics.jsonl` inside `state_dir` over the trailing `hours`
/// window (or all records when `hours == 0`).
pub fn summarize_usage(state_dir: &Path, hours: u64) -> Result<Value> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let cutoff_ms = if hours == 0 {
        0
    } else {
        now_ms.saturating_sub(hours.saturating_mul(3_600_000))
    };

    let mut total_requests = 0u64;
    let mut error_requests = 0u64;
    let mut error_duration_ms = 0u64;
    let mut test_runs = 0u64;
    let mut total_duration_ms = 0u64;
    let mut total_saved_ms = 0u64;
    let mut total_cached_files = 0u64;
    let mut total_executed_files = 0u64;
    let mut mode_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut instant_hit_latencies: Vec<u64> = Vec::new();
    let mut singleflight_joins = 0u64;
    let mut singleflight_join_latencies: Vec<u64> = Vec::new();
    let mut miss_reasons: BTreeMap<String, MissAgg> = BTreeMap::new();
    let mut error_codes: BTreeMap<String, MissAgg> = BTreeMap::new();
    let mut by_root: BTreeMap<String, RootAgg> = BTreeMap::new();

    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    const MAX_USAGE_BYTES: u64 = 4 * 1024 * 1024;
    const MAX_METRIC_LINE_BYTES: usize = 64 * 1024;
    for name in ["metrics.jsonl.1", "metrics.jsonl"] {
        let path = state_dir.join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW);
        let Ok(file) = opts.open(&path) else {
            continue;
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        let mut reader = BufReader::with_capacity(64 * 1024, file.take(MAX_USAGE_BYTES));
        let mut line = String::with_capacity(512);
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if line.len() > MAX_METRIC_LINE_BYTES {
                continue;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let unix_ms = entry.get("unix_ms").and_then(Value::as_u64).unwrap_or(0);
            if cutoff_ms > 0 && unix_ms < cutoff_ms {
                continue;
            }
            total_requests = total_requests.saturating_add(1);
            let dur_ms = entry
                .get("duration_ms")
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
                .unwrap_or(0);
            let root_key = entry
                .get("root")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let ok = entry.get("ok").and_then(Value::as_bool);
            if ok == Some(false) {
                error_requests = error_requests.saturating_add(1);
                error_duration_ms = error_duration_ms.saturating_add(dur_ms);
                let code = entry
                    .get("error")
                    .and_then(Value::as_str)
                    .map(normalize_error_code)
                    .unwrap_or_else(|| "unknown_error".to_string());
                let ec = error_codes.entry(code).or_default();
                ec.count = ec.count.saturating_add(1);
                ec.duration_ms = ec.duration_ms.saturating_add(dur_ms);
                let agg = by_root.entry(root_key).or_default();
                agg.errors = agg.errors.saturating_add(1);
                agg.error_duration_ms = agg.error_duration_ms.saturating_add(dur_ms);
                continue;
            }
            if entry.get("op").and_then(Value::as_str) == Some("test_run") {
                test_runs = test_runs.saturating_add(1);
                let saved = entry.get("saved_ms").and_then(Value::as_u64).unwrap_or(0);
                let cached = entry
                    .get("cached_files")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let executed = entry
                    .get("executed_files")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                total_duration_ms = total_duration_ms.saturating_add(dur_ms);
                total_saved_ms = total_saved_ms.saturating_add(saved);
                total_cached_files = total_cached_files.saturating_add(cached);
                total_executed_files = total_executed_files.saturating_add(executed);

                let mode = entry
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                *mode_counts.entry(mode.to_string()).or_insert(0) += 1;
                let joined_bg = entry.get("joined_bg").and_then(Value::as_u64).unwrap_or(0);
                if mode == "instant_cache_hit" {
                    if joined_bg > 0 {
                        singleflight_joins = singleflight_joins.saturating_add(1);
                        singleflight_join_latencies.push(dur_ms);
                    } else {
                        instant_hit_latencies.push(dur_ms);
                    }
                }
                if let Some(reason) = entry.get("cache_miss_reason").and_then(Value::as_str)
                    && !reason.is_empty()
                    && reason != "none"
                    && reason != "hit"
                {
                    let m = miss_reasons.entry(reason.to_string()).or_default();
                    m.count = m.count.saturating_add(1);
                    m.duration_ms = m.duration_ms.saturating_add(dur_ms);
                }
                let agg = by_root.entry(root_key).or_default();
                agg.runs = agg.runs.saturating_add(1);
                agg.duration_ms = agg.duration_ms.saturating_add(dur_ms);
                agg.saved_ms = agg.saved_ms.saturating_add(saved);
                agg.cached_files = agg.cached_files.saturating_add(cached);
                agg.executed_files = agg.executed_files.saturating_add(executed);
            }
        }
    }

    instant_hit_latencies.sort_unstable();
    singleflight_join_latencies.sort_unstable();
    let total_time_with_errors = total_duration_ms.saturating_add(error_duration_ms);
    let denom_time = total_time_with_errors.saturating_add(total_saved_ms);
    let time_eff_pct = if denom_time == 0 {
        0.0
    } else {
        (total_saved_ms as f64 / denom_time as f64) * 100.0
    };
    let denom_files = total_cached_files.saturating_add(total_executed_files);
    let file_hit_pct = if denom_files == 0 {
        0.0
    } else {
        (total_cached_files as f64 / denom_files as f64) * 100.0
    };
    let error_rate_pct = if total_requests == 0 {
        0.0
    } else {
        (error_requests as f64 / total_requests as f64) * 100.0
    };

    let miss_json: BTreeMap<String, Value> = miss_reasons
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                json!({
                    "count": v.count,
                    "duration_ms": v.duration_ms,
                }),
            )
        })
        .collect();
    let error_codes_json: BTreeMap<String, Value> = error_codes
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                json!({
                    "count": v.count,
                    "duration_ms": v.duration_ms,
                }),
            )
        })
        .collect();

    let roots_json: BTreeMap<String, Value> = by_root
        .into_iter()
        .map(|(k, v)| {
            let r_denom = v
                .duration_ms
                .saturating_add(v.error_duration_ms)
                .saturating_add(v.saved_ms);
            let r_eff = if r_denom == 0 {
                0.0
            } else {
                (v.saved_ms as f64 / r_denom as f64) * 100.0
            };
            let r_fdenom = v.cached_files.saturating_add(v.executed_files);
            let r_fhit = if r_fdenom == 0 {
                0.0
            } else {
                (v.cached_files as f64 / r_fdenom as f64) * 100.0
            };
            (
                k,
                json!({
                    "runs": v.runs,
                    "errors": v.errors,
                    "duration_ms": v.duration_ms,
                    "error_duration_ms": v.error_duration_ms,
                    "saved_ms": v.saved_ms,
                    "efficiency_percent": round2(r_eff),
                    "cached_files": v.cached_files,
                    "executed_files": v.executed_files,
                    "file_cache_hit_rate_percent": round2(r_fhit),
                }),
            )
        })
        .collect();

    Ok(json!({
        "window_hours": hours,
        "total_requests": total_requests,
        "test_runs": test_runs,
        "error_requests": error_requests,
        "error_rate_percent": round2(error_rate_pct),
        "total_duration_ms": total_duration_ms,
        "error_duration_ms": error_duration_ms,
        "total_duration_with_errors_ms": total_time_with_errors,
        "total_saved_ms": total_saved_ms,
        "time_efficiency_percent": round2(time_eff_pct),
        "total_cached_files": total_cached_files,
        "total_executed_files": total_executed_files,
        "file_cache_hit_rate_percent": round2(file_hit_pct),
        "modes": mode_counts,
        "instant_cache_hit_p50_ms": percentile_u64(&instant_hit_latencies, 0.50),
        "instant_cache_hit_p95_ms": percentile_u64(&instant_hit_latencies, 0.95),
        "singleflight_joins": singleflight_joins,
        "singleflight_join_p50_ms": percentile_u64(&singleflight_join_latencies, 0.50),
        "cache_miss_reasons": miss_json,
        "error_codes": error_codes_json,
        "by_root": roots_json,
    }))
}

/// Extracts concise live cacheability and snapshot storage diagnostics from a `test_status`
/// JSON response for `tctx usage --diagnose`.
#[must_use]
pub fn extract_workspace_diagnostics(status_val: &Value) -> Option<Value> {
    let ws = status_val.get("workspace")?;
    let total = ws.get("total_test_files").and_then(Value::as_u64).unwrap_or(0);
    let cacheable = ws
        .get("cacheable_test_files")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let untrackable = ws
        .get("untrackable_test_files")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_passed = ws
        .get("cached_passed_files")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let pred_enq = ws
        .get("prediction_enqueues")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let snap_bytes = ws
        .get("cache_storage")
        .and_then(|s| s.get("snapshot_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let wal_bytes = ws
        .get("cache_storage")
        .and_then(|s| s.get("wal_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let top_taint = ws
        .get("top_untrackable_reasons")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let cacheable_pct = if total > 0 {
        round2((cacheable as f64 / total as f64) * 100.0)
    } else {
        100.0
    };
    Some(json!({
        "total_test_files": total,
        "cacheable_test_files": cacheable,
        "untrackable_test_files": untrackable,
        "cacheable_percent": cacheable_pct,
        "cached_passed_files": cached_passed,
        "prediction_enqueues": pred_enq,
        "snapshot_bytes": snap_bytes,
        "wal_bytes": wal_bytes,
        "top_untrackable_reasons": top_taint,
    }))
}

/// Renders a concise human-readable usage table matching `cctx usage` ergonomics.
#[must_use]
pub fn format_usage_table(summary: &Value) -> String {
    let hours = summary.get("window_hours").and_then(Value::as_u64).unwrap_or(24);
    let reqs = summary.get("total_requests").and_then(Value::as_u64).unwrap_or(0);
    let runs = summary.get("test_runs").and_then(Value::as_u64).unwrap_or(0);
    let errs = summary.get("error_requests").and_then(Value::as_u64).unwrap_or(0);
    let err_pct = summary.get("error_rate_percent").and_then(Value::as_f64).unwrap_or(0.0);
    let eff = summary.get("time_efficiency_percent").and_then(Value::as_f64).unwrap_or(0.0);
    let hit = summary.get("file_cache_hit_rate_percent").and_then(Value::as_f64).unwrap_or(0.0);
    let dur_s = summary.get("total_duration_ms").and_then(Value::as_u64).unwrap_or(0) as f64 / 1000.0;
    let saved_s = summary.get("total_saved_ms").and_then(Value::as_u64).unwrap_or(0) as f64 / 1000.0;
    let p50 = summary.get("instant_cache_hit_p50_ms").and_then(Value::as_u64).unwrap_or(0);
    let p95 = summary.get("instant_cache_hit_p95_ms").and_then(Value::as_u64).unwrap_or(0);
    let sf_joins = summary
        .get("singleflight_joins")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sf_suffix = if sf_joins > 0 {
        let sf_p50 = summary
            .get("singleflight_join_p50_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        format!(", sf_joins={sf_joins} (p50={sf_p50}ms)")
    } else {
        String::new()
    };
    let mut out = format!(
        "tctx usage (last {hours}h): reqs={reqs}, runs={runs}, errors={errs} ({err_pct:.1}%), time_efficiency={eff:.1}%, file_cache_hit={hit:.1}%, spent={dur_s:.1}s, saved={saved_s:.1}s, instant_hit_p50={p50}ms, instant_hit_p95={p95}ms{sf_suffix}\n"
    );
    if let Some(misses) = summary.get("cache_miss_reasons").and_then(Value::as_object)
        && !misses.is_empty()
    {
        let mut items: Vec<(&str, u64)> = misses
            .iter()
            .map(|(k, v)| (k.as_str(), v.get("count").and_then(Value::as_u64).unwrap_or(0)))
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let parts: Vec<String> = items
            .into_iter()
            .take(4)
            .map(|(k, c)| format!("{k}({c})"))
            .collect();
        out.push_str(&format!("  top_miss: [{}]\n", parts.join(", ")));
    }
    if let Some(errs_map) = summary.get("error_codes").and_then(Value::as_object)
        && !errs_map.is_empty()
    {
        let mut items: Vec<(&str, u64)> = errs_map
            .iter()
            .map(|(k, v)| (k.as_str(), v.get("count").and_then(Value::as_u64).unwrap_or(0)))
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let parts: Vec<String> = items
            .into_iter()
            .take(4)
            .map(|(k, c)| format!("{k}({c})"))
            .collect();
        out.push_str(&format!("  top_errs: [{}]\n", parts.join(", ")));
    }
    if let Some(roots) = summary.get("by_root").and_then(Value::as_object)
        && !roots.is_empty()
    {
        out.push_str("  by_root:\n");
        for (root, info) in roots {
            let r_runs = info.get("runs").and_then(Value::as_u64).unwrap_or(0);
            let r_errs = info.get("errors").and_then(Value::as_u64).unwrap_or(0);
            let r_eff = info.get("efficiency_percent").and_then(Value::as_f64).unwrap_or(0.0);
            let r_hit = info.get("file_cache_hit_rate_percent").and_then(Value::as_f64).unwrap_or(0.0);
            let r_saved = info.get("saved_ms").and_then(Value::as_u64).unwrap_or(0) as f64 / 1000.0;
            out.push_str(&format!(
                "    - {root}: runs={r_runs}, errs={r_errs}, eff={r_eff:.1}%, hit={r_hit:.1}%, saved={r_saved:.1}s\n"
            ));
        }
    }
    if let Some(diags) = summary.get("diagnose").and_then(Value::as_object)
        && !diags.is_empty()
    {
        out.push_str("  diagnose:\n");
        for (root, d) in diags {
            let total = d.get("total_test_files").and_then(Value::as_u64).unwrap_or(0);
            let cacheable = d
                .get("cacheable_test_files")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let untrackable = d
                .get("untrackable_test_files")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let pct = d
                .get("cacheable_percent")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let snap_kb = d.get("snapshot_bytes").and_then(Value::as_u64).unwrap_or(0) / 1024;
            let wal_kb = d.get("wal_bytes").and_then(Value::as_u64).unwrap_or(0) / 1024;
            let prewarm = d
                .get("prediction_enqueues")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let top_taint_str = d
                .get("top_untrackable_reasons")
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty())
                .map(|arr| {
                    let parts: Vec<String> = arr
                        .iter()
                        .take(3)
                        .filter_map(|item| {
                            let r = item.get("reason").and_then(Value::as_str)?;
                            let c = item.get("count").and_then(Value::as_u64)?;
                            Some(format!("{r}({c})"))
                        })
                        .collect();
                    if parts.is_empty() {
                        String::new()
                    } else {
                        format!(", top_taint=[{}]", parts.join(", "))
                    }
                })
                .unwrap_or_default();
            out.push_str(&format!(
                "    - {root}: cacheable={cacheable}/{total} ({pct:.1}%), untrackable={untrackable}{top_taint_str}, snapshot={snap_kb}KiB, wal={wal_kb}KiB, prewarm={prewarm}\n"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_metrics_jsonl_efficiency_hit_rate_and_percentiles() {
        let dir = tempfile::tempdir().unwrap();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let lines = [
            json!({
                "unix_ms": now_ms - 1_000,
                "op": "test_run",
                "root": "/repo/a",
                "mode": "instant_cache_hit",
                "cached_files": 10,
                "executed_files": 0,
                "saved_ms": 9_000,
                "duration_ms": 3,
                "cache_miss_reason": "hit"
            }),
            json!({
                "unix_ms": now_ms - 2_000,
                "op": "test_run",
                "root": "/repo/a",
                "mode": "full_run",
                "cached_files": 0,
                "executed_files": 10,
                "saved_ms": 0,
                "duration_ms": 1_000,
                "cache_miss_reason": "cold_or_stale"
            }),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("metrics.jsonl"), body).unwrap();

        let summary = summarize_usage(dir.path(), 24).unwrap();
        assert_eq!(summary["test_runs"], 2);
        assert_eq!(summary["file_cache_hit_rate_percent"], 50.0);
        assert_eq!(summary["instant_cache_hit_p50_ms"], 3);
        let eff = summary["time_efficiency_percent"].as_f64().unwrap();
        assert!(eff > 89.0 && eff < 91.0, "expected ~89.97% efficiency, got {eff}");
        let table = format_usage_table(&summary);
        assert!(table.contains("tctx usage (last 24h)"));
        assert!(table.contains("/repo/a"));
        assert!(
            summary["cache_miss_reasons"]
                .as_object()
                .is_some_and(|m| !m.contains_key("hit")),
            "daemon 'hit' entries must not be counted as cache_miss_reasons"
        );
    }

    #[test]
    fn root_and_total_error_duration_accounting_stays_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let lines = [
            json!({
                "unix_ms": now_ms - 1_000,
                "op": "test_run",
                "root": "/repo/a",
                "mode": "full_run",
                "cached_files": 0,
                "executed_files": 1,
                "saved_ms": 0,
                "duration_ms": 1_500,
                "cache_miss_reason": "cold_or_stale"
            }),
            json!({
                "unix_ms": now_ms - 2_000,
                "op": "test_run",
                "root": "/repo/a",
                "ok": false,
                "duration_ms": 4_000
            }),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("metrics.jsonl"), body).unwrap();

        let summary = summarize_usage(dir.path(), 24).unwrap();
        assert_eq!(summary["total_duration_ms"], 1_500);
        assert_eq!(summary["error_duration_ms"], 4_000);
        assert_eq!(summary["total_duration_with_errors_ms"], 5_500);
        assert_eq!(summary["by_root"]["/repo/a"]["duration_ms"], 1_500);
        assert_eq!(summary["by_root"]["/repo/a"]["error_duration_ms"], 4_000);
        let diag = extract_workspace_diagnostics(&json!({
            "workspace": {
                "total_test_files": 10,
                "cacheable_test_files": 8,
                "untrackable_test_files": 2,
                "top_untrackable_reasons": [{"reason": "src/a.ts:fe_dynamic_import", "count": 2}],
                "cache_storage": {"snapshot_bytes": 2048, "wal_bytes": 1024}
            }
        }))
        .unwrap();
        let mut with_diag = summary;
        with_diag["diagnose"] = json!({"/repo/a": diag});
        let table = format_usage_table(&with_diag);
        assert!(table.contains("reqs=2, runs=1"), "{table}");
        assert!(
            table.contains("top_taint=[src/a.ts:fe_dynamic_import(2)]"),
            "{table}"
        );
    }

    #[test]
    fn singleflight_joins_do_not_distort_instant_cache_hit_percentiles() {
        let dir = tempfile::tempdir().unwrap();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let lines = [
            json!({
                "unix_ms": now_ms - 1_000,
                "op": "test_run",
                "root": "/repo/a",
                "mode": "instant_cache_hit",
                "cached_files": 2,
                "executed_files": 0,
                "joined_bg": 0,
                "saved_ms": 500,
                "duration_ms": 4,
                "cache_miss_reason": "hit"
            }),
            json!({
                "unix_ms": now_ms - 2_000,
                "op": "test_run",
                "root": "/repo/a",
                "mode": "instant_cache_hit",
                "cached_files": 2,
                "executed_files": 0,
                "joined_bg": 2,
                "saved_ms": 500,
                "duration_ms": 42_000,
                "cache_miss_reason": "hit"
            }),
            json!({
                "unix_ms": now_ms - 3_000,
                "op": "test_run",
                "root": "/repo/a",
                "mode": "hybrid_delta",
                "cached_files": 2,
                "executed_files": 3,
                "joined_bg": 2,
                "saved_ms": 500,
                "duration_ms": 18_000,
                "cache_miss_reason": "partial_hit"
            }),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("metrics.jsonl"), body).unwrap();

        let summary = summarize_usage(dir.path(), 24).unwrap();
        assert_eq!(summary["instant_cache_hit_p50_ms"], 4);
        assert_eq!(summary["instant_cache_hit_p95_ms"], 4);
        assert_eq!(summary["singleflight_joins"], 1);
        assert_eq!(summary["singleflight_join_p50_ms"], 42_000);
        let table = format_usage_table(&summary);
        assert!(table.contains("instant_hit_p50=4ms"), "{table}");
        assert!(table.contains("sf_joins=1 (p50=42000ms)"), "{table}");
    }
}
