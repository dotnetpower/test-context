//! Bounded error and file-list formatting helpers for diagnostics and metrics telemetry.
//!
//! Prevents massive multi-hundred-file `SOURCE_CHANGED_DURING_TEST` lists from writing
//! tens of kilobytes per event into the rotating `metrics.jsonl` log.

pub(crate) const MAX_ERROR_FILE_PREVIEW: usize = 5;
pub(crate) const MAX_METRICS_ERROR_BYTES: usize = 512;

/// Formats a list of changed file paths capped at `max_items` preview entries, appending
/// `,...(+N more)` when truncated.
#[must_use]
pub(crate) fn format_bounded_file_list(files: &[String], max_items: usize) -> String {
    let cap = max_items.max(1);
    if files.len() <= cap {
        return files.join(",");
    }
    let head = files[..cap].join(",");
    let remaining = files.len() - cap;
    format!("{head},...(+{remaining} more)")
}

/// Extracts the first non-empty line of an error string and UTF-8 safely bounds it to
/// `max_bytes` (plus `"..."` when truncated) for structured `metrics.jsonl` logging.
#[must_use]
pub(crate) fn truncate_metric_error_line(raw: &str, max_bytes: usize) -> String {
    let first = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| raw.trim());
    if first.len() <= max_bytes {
        return first.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !first.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &first[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_large_file_lists_concisely() {
        let small: Vec<String> = vec!["a.rs".into(), "b.rs".into()];
        assert_eq!(format_bounded_file_list(&small, 5), "a.rs,b.rs");

        let large: Vec<String> = (1..=12).map(|i| format!("crates/c{i}/src/lib.rs")).collect();
        let formatted = format_bounded_file_list(&large, 5);
        assert!(formatted.starts_with("crates/c1/src/lib.rs,"));
        assert!(formatted.ends_with(",...(+7 more)"));
        assert!(!formatted.contains("crates/c6/"));
    }

    #[test]
    fn truncates_metric_errors_safely_on_utf8_boundaries() {
        let long_ascii = "SOURCE_CHANGED_DURING_TEST ".repeat(40);
        let out = truncate_metric_error_line(&long_ascii, 64);
        assert!(out.len() <= 67);
        assert!(out.ends_with("..."));

        let unicode = "오류발생_".repeat(40);
        let u_out = truncate_metric_error_line(&unicode, 25);
        assert!(u_out.ends_with("..."));
        assert!(u_out.len() <= 28);
    }
}
