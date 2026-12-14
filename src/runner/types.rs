use super::*;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TestRunRequest {
    pub targets: Vec<String>,
    pub k: Option<String>,
    pub mark: Option<String>,
    #[serde(default = "default_true")]
    pub rerun_failed: bool,
    pub no_cache: bool,
    /// Internal flag set by CLI caller-env mismatch fallback so an isolated execution neither
    /// reads from nor writes back to the shared cache.
    #[serde(default)]
    pub skip_cache_write: bool,
    /// Optional caller-environment partition digest set by local oneshot fallback so CLI runs in
    /// shells differing from the systemd daemon still use isolated incremental caching safely.
    #[serde(default)]
    pub env_partition: Option<String>,
    pub ruff_fix: bool,
    /// When true (set by CLI `tctx run`, `tctx pytest`, `tctx cargo-test`, `tctx vitest`,
    /// `tctx jest`, `tctx node-test`), targetless runs always execute the full workspace suite
    /// instead of scoping large (>64 test) workspaces to dirty/recent-commit files.
    #[serde(default)]
    pub full_suite: bool,
    /// Optional language / runner scope set by CLI drop-ins (`"python"`, `"rust"`, `"vitest"`,
    /// `"jest"`) so `tctx cargo-test`, `tctx pytest`, `tctx vitest`, and `tctx jest` only select
    /// and execute matching language tests (and honor explicit Vitest vs Jest runner selection).
    #[serde(default)]
    pub language_filter: Option<String>,
    /// Optional explicit Cargo target selector set by `tctx cargo-test` (`"lib"`, `"bins"`,
    /// `"bin:<name>"`, `"test:<name>"`) so target ownership resolution and filtering honor
    /// explicit Cargo target flags even for modules shared across multiple targets.
    #[serde(default)]
    pub cargo_target: Option<String>,
    pub pytest_args: Vec<String>,
    #[serde(default, alias = "_tctx_cancel_id")]
    pub cancel_id: Option<String>,
}

pub(super) fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuffDiagnostic {
    pub file: String,
    pub row: usize,
    pub column: usize,
    pub code: String,
    pub message: String,
    pub fixable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredFailure {
    pub test_file: String,
    pub nodeid: String,
    pub file: String,
    pub line: usize,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_frames: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileRunSummary {
    pub test_file: String,
    pub dep_hash: String,
    pub outcome: TestOutcome,
    pub source: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: usize,
    pub duration_ms: u64,
    pub failed_nodeids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestRunResponse {
    pub root: PathBuf,
    pub status: String,
    pub mode: String,
    pub total_test_files: usize,
    pub cached_files_count: usize,
    pub joined_background_files_count: usize,
    pub executed_files_count: usize,
    #[serde(default)]
    pub untrackable_files_count: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: usize,
    pub duration_ms: u64,
    pub saved_ms: u64,
    pub cached_files: Vec<FileRunSummary>,
    pub executed_files: Vec<FileRunSummary>,
    pub failed_nodeids: Vec<String>,
    #[serde(default)]
    pub ruff_diagnostics: Vec<RuffDiagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub structured_failures: Vec<StructuredFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suspected_culprit_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untested_modified_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flaky_tests: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_prerequisites: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings_summary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_exit_code: Option<i32>,
    pub stdout_summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AffectedTestStatus {
    pub test_file: String,
    pub dep_hash: String,
    pub cache_state: String,
    pub last_duration_ms: Option<u64>,
    pub test_symbols: Vec<String>,
    pub reason_chain: Vec<String>,
}

pub(super) const BACKGROUND_DENY_MARKERS: &[&str] = &[
    "live",
    "integration",
    "destructive",
    "serial",
    "network",
    "external",
    "azure",
    "docker",
];

pub(super) fn rust_background_paused() -> bool {
    std::env::var_os("TCTX_PAUSE_RUST_BACKGROUND").is_some_and(|v| v == "1")
}

pub(super) fn rust_background_idle_deferred() -> bool {
    std::env::var_os("TCTX_PAUSE_RUST_BACKGROUND").is_some_and(|v| v == "idle_only")
        && (active_foreground_runs() > 0
            || crate::pressure::current_pressure_level() != crate::pressure::PressureLevel::Normal)
}

pub(super) fn background_eligible(spec: &Spec, graph: &DependencyGraph, test_file: &str) -> bool {
    if test_file.ends_with(".rs") && rust_background_paused() {
        return false;
    }
    let Some(node) = graph.files.get(test_file) else {
        return false;
    };
    if node
        .parsed
        .markers
        .iter()
        .chain(node.parsed.module_markers.iter())
        .any(|marker| BACKGROUND_DENY_MARKERS.contains(&marker.as_str()))
    {
        return false;
    }
    if !spec.policy.background_safe_only
        || node
            .parsed
            .module_markers
            .iter()
            .any(|marker| marker == "background_safe")
    {
        return true;
    }
    test_file.ends_with(".rs") && !crate::ast_graph::is_rust_integration_test_path(test_file)
}

pub(super) fn background_eligible_with_cache(guard: &RootState, test_file: &str) -> bool {
    background_eligible_from_parts(&guard.spec, &guard.graph, &guard.cache, test_file)
}

pub(super) fn background_eligible_from_parts(
    spec: &Spec,
    graph: &DependencyGraph,
    _cache: &RootCache,
    test_file: &str,
) -> bool {
    background_eligible(spec, graph, test_file)
}

pub(super) fn test_resource_keys(graph: &DependencyGraph, test_file: &str) -> BTreeSet<String> {
    let Some(node) = graph.files.get(test_file) else {
        return BTreeSet::new();
    };
    let mut keys: BTreeSet<String> = node
        .parsed
        .markers
        .iter()
        .chain(node.parsed.module_markers.iter())
        .filter_map(|marker| {
            marker
                .strip_prefix("resource_")
                .map(ToOwned::to_owned)
                .or_else(|| {
                    matches!(
                        marker.as_str(),
                        "database" | "docker" | "network" | "serial" | "port"
                    )
                    .then(|| marker.clone())
                })
        })
        .collect();
    if test_file.ends_with(".rs") {
        let lock_key = if let Some(ws_root) = graph.workspace_root.as_deref() {
            let crate_dir = rust_crate_dir_on_disk(ws_root, test_file);
            if crate_dir.is_empty() || crate_is_root_workspace_member(ws_root, &crate_dir) {
                "cargo_build".to_string()
            } else {
                format!("cargo_build:{crate_dir}")
            }
        } else {
            "cargo_build".to_string()
        };
        keys.insert(lock_key);
    } else if crate::ast_graph::is_frontend_source_path(test_file)
        && node
            .parsed
            .markers
            .iter()
            .any(|m| matches!(m.as_str(), "e2e" | "playwright" | "browser"))
    {
        keys.insert("playwright".to_string());
    }
    keys
}

pub(super) static ACTIVE_FOREGROUND_RUNS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[must_use]
pub fn active_foreground_runs() -> usize {
    ACTIVE_FOREGROUND_RUNS.load(Ordering::Acquire)
}

pub(super) struct ForegroundRunGuard<'a> {
    counter: &'a std::sync::atomic::AtomicUsize,
    active: bool,
}

impl ForegroundRunGuard<'static> {
    pub(super) fn enter() -> Self {
        Self::enter_with(&ACTIVE_FOREGROUND_RUNS)
    }
}

impl<'a> ForegroundRunGuard<'a> {
    fn enter_with(counter: &'a std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self {
            counter,
            active: true,
        }
    }

    #[cfg(test)]
    pub(super) fn enter_for_test(counter: &'a std::sync::atomic::AtomicUsize) -> Self {
        Self::enter_with(counter)
    }

    pub(super) fn pause(&mut self) {
        if self.active {
            self.counter.fetch_sub(1, Ordering::AcqRel);
            self.active = false;
        }
    }

    pub(super) fn resume(&mut self) {
        if !self.active {
            self.counter.fetch_add(1, Ordering::AcqRel);
            self.active = true;
        }
    }
}

pub(super) fn resource_wait_deadline(wait_secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(wait_secs)
}

pub(super) fn resource_wait_expired(deadline: &Instant) -> bool {
    Instant::now() >= *deadline
}

impl Drop for ForegroundRunGuard<'_> {
    fn drop(&mut self) {
        self.pause();
    }
}

pub(super) struct GlobalBackgroundPermit;

impl GlobalBackgroundPermit {
    pub(super) fn try_acquire(max_load_ratio_percent: usize) -> Option<Self> {
        if ACTIVE_FOREGROUND_RUNS.load(Ordering::Acquire) > 0 {
            return None;
        }
        let max_global_bg_runs = if max_load_ratio_percent >= 200 || !crate::pressure::adaptive_enabled() {
            2
        } else {
            crate::pressure::adaptive_global_bg_limit(crate::pressure::current_pressure_level())
        };
        if max_global_bg_runs == 0 {
            return None;
        }
        let counter = global_bg_active_counter();
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= max_global_bg_runs {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for GlobalBackgroundPermit {
    fn drop(&mut self) {
        // Mirror static counter in a helper so try_acquire & Drop share the exact same atomic
        global_bg_active_counter().fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn global_bg_active_counter() -> &'static std::sync::atomic::AtomicUsize {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    &COUNTER
}

pub(super) struct RuffCacheEntry {
    pub(super) sha256: String,
    pub(super) diagnostics: Vec<RuffDiagnostic>,
    pub(super) access_tick: u64,
}

pub(super) fn background_capacity_available(max_ratio_percent: usize) -> bool {
    let env_paused = std::env::var_os("TCTX_PAUSE_BACKGROUND").is_some_and(|value| value == "1");
    let active_fg = ACTIVE_FOREGROUND_RUNS.load(Ordering::Acquire);
    let snap = crate::pressure::current_snapshot(active_fg, max_ratio_percent, 0, 0, env_paused, 300);
    snap.background_allowed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProbeScope {
    pub(super) python: bool,
    pub(super) rust: bool,
    pub(super) frontend: bool,
}

impl ProbeScope {
    pub(super) const fn all() -> Self {
        Self {
            python: true,
            rust: true,
            frontend: true,
        }
    }

    pub(super) const fn none() -> Self {
        Self {
            python: false,
            rust: false,
            frontend: false,
        }
    }

    pub(super) const fn rust_only() -> Self {
        Self {
            python: false,
            rust: true,
            frontend: false,
        }
    }

    pub(super) const fn is_empty(self) -> bool {
        !self.python && !self.rust && !self.frontend
    }

    pub(super) fn for_language_filter(lang: &str) -> Self {
        match lang {
            "python" => Self {
                python: true,
                rust: false,
                frontend: false,
            },
            "rust" => Self::rust_only(),
            "frontend" | "vitest" | "jest" | "node" => Self {
                python: false,
                rust: false,
                frontend: true,
            },
            _ => Self::all(),
        }
    }

    pub(super) fn for_concrete_files(files: &[String]) -> Self {
        if files.is_empty() {
            return Self::none();
        }
        let mut scope = Self::none();
        for raw in files {
            let f = raw
                .split("::")
                .next()
                .unwrap_or(raw)
                .trim()
                .trim_start_matches("./")
                .replace('\\', "/");
            if f.ends_with(".rs") {
                scope.rust = true;
            } else if crate::ast_graph::is_frontend_source_path(&f)
                || crate::ast_graph::is_stylesheet_path(&f)
            {
                scope.frontend = true;
            } else if f.ends_with(".py") {
                scope.python = true;
            } else {
                return Self::all();
            }
        }
        scope
    }

    pub(super) fn for_request(
        root: &Path,
        graph: &DependencyGraph,
        targets: &[String],
        language_filter: Option<&str>,
        cargo_target: Option<&str>,
    ) -> Self {
        if cargo_target.is_some() {
            return Self::rust_only();
        }
        if let Some(lang) = language_filter {
            return Self::for_language_filter(lang);
        }
        if targets.is_empty() {
            return Self::all();
        }
        let mut scope = Self::none();
        for raw in targets {
            let clean = raw
                .split("::")
                .next()
                .unwrap_or(raw)
                .trim()
                .trim_start_matches("./")
                .trim_end_matches('/')
                .replace('\\', "/");
            if clean.is_empty() || clean == "." {
                return Self::all();
            }
            if root.join(&clean).is_dir() {
                let prefix = format!("{clean}/");
                let mut found_any = false;
                for (path, _) in graph
                    .files
                    .range(prefix.clone()..)
                    .take_while(|(k, _)| k.starts_with(&prefix))
                {
                    found_any = true;
                    if path.ends_with(".rs")
                        || path == "Cargo.toml"
                        || path.ends_with("/Cargo.toml")
                    {
                        scope.rust = true;
                    } else if crate::ast_graph::is_frontend_source_path(path)
                        || crate::ast_graph::is_stylesheet_path(path)
                    {
                        scope.frontend = true;
                    } else if path.ends_with(".py") {
                        scope.python = true;
                    }
                }
                if !found_any {
                    return Self::all();
                }
                continue;
            }
            let file_name = Path::new(&clean)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if clean.ends_with(".rs")
                || matches!(
                    file_name,
                    "Cargo.toml" | "Cargo.lock" | "clippy.toml" | ".clippy.toml"
                )
            {
                scope.rust = true;
            } else if crate::ast_graph::is_frontend_source_path(&clean)
                || crate::ast_graph::is_stylesheet_path(&clean)
                || crate::workspace::is_frontend_config_filename(file_name)
                || matches!(
                    file_name,
                    "package.json"
                        | "package-lock.json"
                        | "pnpm-lock.yaml"
                        | "yarn.lock"
                        | "tsconfig.json"
                        | "biome.json"
                        | "biome.jsonc"
                )
            {
                scope.frontend = true;
            } else if clean.ends_with(".py")
                || crate::workspace::PYTEST_CONFIG_FILES.contains(&file_name)
                || matches!(file_name, "ruff.toml" | ".ruff.toml")
            {
                scope.python = true;
            } else {
                // Unknown or cross-language data/config file: inspect affected tests if indexed.
                let affected = graph.affected_tests(std::slice::from_ref(&clean));
                if affected.is_empty() {
                    return Self::all();
                }
                for item in affected {
                    if item.test_file.ends_with(".rs") {
                        scope.rust = true;
                    } else if crate::ast_graph::is_frontend_source_path(&item.test_file) {
                        scope.frontend = true;
                    } else if item.test_file.ends_with(".py") {
                        scope.python = true;
                    }
                }
            }
        }
        // Account for cross-language bridges (e.g. PyO3 Rust -> Python, WASM Rust -> Frontend,
        // API routes) by inspecting tests affected by the explicit targets.
        for item in graph.affected_tests(targets) {
            if item.test_file.ends_with(".rs") {
                scope.rust = true;
            } else if crate::ast_graph::is_frontend_source_path(&item.test_file) {
                scope.frontend = true;
            } else if item.test_file.ends_with(".py") {
                scope.python = true;
            }
        }
        scope
    }
}

pub(super) struct RootState {
    pub(super) spec: Spec,
    pub(super) workspace: Workspace,
    pub(super) graph: DependencyGraph,
    pub(super) cache: RootCache,
    pub(super) pending_queue: VecDeque<String>,
    pub(super) in_flight: BTreeSet<String>,
    pub(super) watched_dirs: BTreeSet<PathBuf>,
    pub(super) background_running: bool,
    pub(super) last_background_error: Option<String>,
    pub(super) last_watcher_error: Option<String>,
    pub(super) background_resources: BTreeSet<String>,
    pub(super) foreground_resources: BTreeMap<String, usize>,
    pub(super) background_runs_deferred_load: u64,
    pub(super) last_safety_scan: Instant,
    pub(super) generation: u64,
    pub(super) watch_events_drained: u64,
    pub(super) watcher_overflows_total: u64,
    pub(super) background_batches: u64,
    pub(super) last_environment_check: Instant,
    pub(super) last_py_env_check: Option<Instant>,
    pub(super) last_rs_env_check: Option<Instant>,
    pub(super) last_fe_env_check: Option<Instant>,
    pub(super) env_partition: Option<String>,
    pub(super) had_external_cargo_cfg: bool,
    pub(super) prediction_enqueues: u64,
    pub(super) ruff_cache: std::collections::HashMap<String, RuffCacheEntry>,
    pub(super) ruff_cache_tick: u64,
    pub(super) ruff_py_config_gen: u64,
    pub(super) ruff_rs_config_gen: u64,
    pub(super) ruff_fe_config_gen: u64,
    pub(super) ruff_crate_generations: std::collections::HashMap<String, u64>,
    pub(super) clippy_target_cache: super::clippy_cache::ClippyTargetCache,
    pub(super) pending_ruff_files: BTreeSet<String>,
    /// True whenever a required Go embed/cgo directory OR an ordinary workspace directory watch
    /// could not be installed (e.g. `max_watch_dirs` budget exhausted or `notify` watch error).
    pub(super) required_watches_incomplete: bool,
    /// Directories that could not be watched due to `max_watch_dirs` or watcher errors; preserved
    /// even if another watched directory is deleted until they are watched or deleted themselves.
    pub(super) unwatched_dirs: BTreeSet<PathBuf>,
    /// True when overflow inventory (`files_limited`) failed due to policy limits or skipped
    /// oversized eligible files; kept separate from `graph.discovery_budget_exceeded`.
    pub(super) inventory_incomplete: bool,
    /// Workspace-relative paths of files that could not be read (oversized, unreadable, or
    /// replaced with a symlink); cleared per-file as soon as the file is cleanly read or deleted.
    pub(super) unreadable_files: BTreeSet<String>,
    /// Shared monotonic counter incremented on EVERY local invalidation (global or per-file)
    /// so a subsequent global invalidation ALWAYS strictly exceeds any prior per-file counter.
    pub(super) next_invalidation_seq: u64,
    /// Value of `next_invalidation_seq` at the latest full `invalidate([])`.
    pub(super) invalidation_generation: u64,
    /// Per-file `next_invalidation_seq` at the latest targeted `invalidate([file])`.
    pub(super) file_invalidation_generations: BTreeMap<String, u64>,
    /// Last observed `.gitignore` file stamp so `reload_gitignore_and_prune_locked` always bumps
    /// `generation` on matcher change (preventing concurrent `sync()` from restoring an old matcher).
    pub(super) gitignore_stamp: Option<crate::ast_graph::FileStamp>,
    /// True when frontend environment has untracked external dependencies (e.g. `npm link` outside
    /// workspace or `NODE_OPTIONS` `--require`/`--import`/`--loader`): execute uncached without
    /// rotating `dep_hash` mid-run (preventing false `SOURCE_CHANGED_DURING_TEST`).
    pub(super) fe_env_uncacheable: bool,
    /// True when Python editable plugin/package discovery hit symlinks, read errors, or scan caps:
    /// execute uncached without embedding timestamps in `dep_hash`.
    pub(super) py_env_uncacheable: bool,
    /// True when the effective Rust toolchain could not be probed within its bounded timeout:
    /// execute uncached while still keeping the diagnostic fingerprint deterministic.
    pub(super) rs_env_uncacheable: bool,
    /// Tracks `(test_file -> dep_hash)` already attempted by idle hot-test pre-warming so
    /// uncacheable/failing hot tests are never re-queued in an infinite background loop.
    pub(super) prewarm_attempted: BTreeMap<String, String>,
}

pub struct RootLease {
    pub(super) root: Arc<ManagedRoot>,
}

impl std::ops::Deref for RootLease {
    type Target = ManagedRoot;

    fn deref(&self) -> &Self::Target {
        &self.root
    }
}

impl Drop for RootLease {
    fn drop(&mut self) {
        self.root.active_requests.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
pub(super) struct ScopedRunHandle {
    pub(super) pgids: Arc<Mutex<BTreeSet<i32>>>,
    pub(super) cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct ScopedCancelState {
    pub(super) active: BTreeMap<String, ScopedRunHandle>,
    pub(super) unscoped_active: BTreeMap<u64, ScopedRunHandle>,
    pub(super) next_unscoped_id: u64,
    pub(super) pre_cancelled: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StatusCacheKey {
    pub(super) generation: u64,
    pub(super) wal_sequence: u64,
    pub(super) cache_latest_len: usize,
    pub(super) total_cache_hits: u64,
    pub(super) total_delta_runs: u64,
    pub(super) total_background_runs: u64,
    pub(super) ruff_cache_len: usize,
    pub(super) bg_running: bool,
    pub(super) pending_len: usize,
    pub(super) in_flight_len: usize,
    pub(super) env_paused: bool,
    pub(super) watcher_overflow: bool,
}

pub struct ManagedRoot {
    pub(super) state: Mutex<RootState>,
    pub(super) cache_io_lock: Mutex<()>,
    pub(super) env_probe_lock: Mutex<()>,
    pub(super) condvar: Condvar,
    pub(super) stopped: AtomicBool,
    pub(super) active_requests: std::sync::atomic::AtomicUsize,
    pub(super) last_activity_unix_ms: std::sync::atomic::AtomicU64,
    pub(super) indexed_file_count_atomic: std::sync::atomic::AtomicUsize,
    pub(super) bg_running_atomic: AtomicBool,
    pub(super) bg_pending_atomic: std::sync::atomic::AtomicUsize,
    pub(super) bg_in_flight_atomic: std::sync::atomic::AtomicUsize,
    pub(super) policy_max_load_ratio_percent: usize,
    pub(super) policy_bg_enabled: bool,
    pub(super) policy_timeout_secs: u64,
    pub(super) fs_events_rx: Mutex<Receiver<Event>>,
    pub(super) fs_overflow: Arc<AtomicBool>,
    pub(super) fs_wake_pending: Arc<AtomicBool>,
    pub(super) fs_last_event_unix_ms: Arc<std::sync::atomic::AtomicU64>,
    pub(super) fs_recent_events_per_sec: Arc<std::sync::atomic::AtomicU64>,
    pub(super) has_raw_or_data_watches: Arc<AtomicBool>,
    pub(super) watcher: Mutex<Option<notify::RecommendedWatcher>>,
    pub(super) watcher_filter_dirs: Arc<Mutex<BTreeSet<PathBuf>>>,
    pub(super) watcher_workspace: Arc<Mutex<Workspace>>,
    pub(super) watcher_testpaths: Arc<Mutex<Vec<String>>>,
    pub(super) watcher_required_dirs: Arc<Mutex<BTreeSet<String>>>,
    pub(super) watcher_pinned_files: Arc<Mutex<BTreeSet<String>>>,
    pub(super) watcher_referenced_dirs: Arc<Mutex<BTreeSet<String>>>,
    pub(super) cached_status_snapshot: Mutex<Option<(Instant, StatusCacheKey, serde_json::Value)>>,
    pub(super) background_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) ast_save_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) zygote: Mutex<ZygoteManager>,
    pub(super) bg_zygote: Mutex<ZygoteManager>,
    pub(super) active_pgid: Arc<AtomicI32>,
    pub(super) bg_active_pgid: Arc<AtomicI32>,
    pub(super) active_pgids: Mutex<BTreeSet<i32>>,
    pub(super) scoped_cancels: Mutex<ScopedCancelState>,
    pub(super) cancel_requested: AtomicBool,
}


