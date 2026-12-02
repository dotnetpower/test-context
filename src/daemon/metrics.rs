use super::*;

pub(super) struct DaemonMetrics {
    pub(super) total_requests: u64,
    pub(super) error_requests: u64,
    pub(super) test_runs: u64,
    pub(super) total_saved_ms: u64,
    pub(super) total_cached_files: u64,
    pub(super) total_executed_files: u64,
}

impl DaemonMetrics {
    pub(super) fn zero() -> Self {
        Self {
            total_requests: 0,
            error_requests: 0,
            test_runs: 0,
            total_saved_ms: 0,
            total_cached_files: 0,
            total_executed_files: 0,
        }
    }

    pub(super) fn hydrate_from_state_dir() -> Self {
        let Ok(dir) = catalog::state_dir() else {
            return Self::zero();
        };
        Self::hydrate_from_dir(&dir)
    }

    pub(super) fn hydrate_from_dir(dir: &Path) -> Self {
        use std::io::BufRead;
        #[derive(serde::Deserialize)]
        struct MetricLine<'a> {
            ok: Option<bool>,
            #[serde(borrow)]
            op: Option<std::borrow::Cow<'a, str>>,
            saved_ms: Option<u64>,
            cached_files: Option<u64>,
            executed_files: Option<u64>,
        }
        let mut metrics = Self::zero();
        if !dir.is_dir() {
            return metrics;
        }
        const MAX_HYDRATE_BYTES: usize = 4 * 1024 * 1024;
        const MAX_METRIC_LINE_BYTES: usize = 64 * 1024;
        for name in ["metrics.jsonl.1", "metrics.jsonl"] {
            let path = dir.join(name);
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
            else {
                continue;
            };
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                continue;
            }
            // Stream bounded lines incrementally into a typed borrowed struct so we avoid
            // dynamic serde_json::Value allocations and preserve all valid preceding entries.
            let mut reader = BufReader::with_capacity(
                32 * 1024,
                std::io::Read::take(file, MAX_HYDRATE_BYTES as u64),
            );
            let mut line = String::with_capacity(512);
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if line.len() > MAX_METRIC_LINE_BYTES {
                            continue;
                        }
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(entry) = serde_json::from_str::<MetricLine<'_>>(trimmed) else {
                            continue;
                        };
                        metrics.total_requests = metrics.total_requests.saturating_add(1);
                        if entry.ok == Some(false) {
                            metrics.error_requests = metrics.error_requests.saturating_add(1);
                        } else if entry.op.as_deref() == Some("test_run") {
                            metrics.test_runs = metrics.test_runs.saturating_add(1);
                            metrics.total_saved_ms = metrics
                                .total_saved_ms
                                .saturating_add(entry.saved_ms.unwrap_or(0));
                            metrics.total_cached_files = metrics
                                .total_cached_files
                                .saturating_add(entry.cached_files.unwrap_or(0));
                            metrics.total_executed_files = metrics
                                .total_executed_files
                                .saturating_add(entry.executed_files.unwrap_or(0));
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        metrics
    }

    pub(super) fn to_json(&self) -> Value {
        json!({
            "total_requests": self.total_requests,
            "error_requests": self.error_requests,
            "test_runs": self.test_runs,
            "total_saved_ms": self.total_saved_ms,
            "total_cached_files": self.total_cached_files,
            "total_executed_files": self.total_executed_files,
        })
    }
}

pub(super) struct MetricsWriter {
    pub(super) path: PathBuf,
    pub(super) file: Option<std::fs::File>,
    pub(super) written_bytes: u64,
}

impl MetricsWriter {
    pub(super) fn open_for(dir: &Path) -> Option<Self> {
        let path = dir.join("metrics.jsonl");
        let mut writer = Self {
            path,
            file: None,
            written_bytes: 0,
        };
        writer.ensure_open(dir)?;
        Some(writer)
    }

    pub(super) fn ensure_open(&mut self, dir: &Path) -> Option<()> {
        if self.file.is_some() && self.written_bytes < 2 * 1024 * 1024 {
            return Some(());
        }
        self.file = None;
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return None;
            }
            if meta.len() >= 2 * 1024 * 1024 {
                let rotated = dir.join("metrics.jsonl.1");
                if let Ok(rm) = std::fs::symlink_metadata(&rotated)
                    && rm.file_type().is_symlink()
                {
                    return None;
                }
                // If rotation fails, refuse to keep appending unboundedly past the 2 MiB cap.
                if std::fs::rename(&self.path, &rotated).is_err() {
                    return None;
                }
                self.written_bytes = 0;
            } else {
                self.written_bytes = meta.len();
            }
        } else {
            self.written_bytes = 0;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)
            .ok()?;
        self.file = Some(file);
        Some(())
    }
}

pub(super) fn append_metrics_jsonl(entry: &Value) {
    static METRICS_WRITER: OnceLock<Mutex<Option<MetricsWriter>>> = OnceLock::new();
    let Ok(dir) = catalog::state_dir() else {
        return;
    };
    let expected_path = dir.join("metrics.jsonl");
    let Ok(mut line) = serde_json::to_vec(entry) else {
        return;
    };
    const MAX_METRIC_LINE_BYTES: usize = 64 * 1024;
    if line.len() >= MAX_METRIC_LINE_BYTES {
        return;
    }
    line.push(b'\n');
    let slot = METRICS_WRITER.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    let needs_reinit = guard
        .as_ref()
        .is_none_or(|writer| writer.path != expected_path);
    if needs_reinit {
        *guard = MetricsWriter::open_for(&dir);
    }
    if let Some(writer) = guard.as_mut() {
        if writer.ensure_open(&dir).is_none() {
            return;
        }
        if let Some(file) = writer.file.as_mut() {
            if file.write_all(&line).is_ok() {
                writer.written_bytes = writer.written_bytes.saturating_add(line.len() as u64);
            } else {
                writer.file = None;
            }
        }
    }
}


