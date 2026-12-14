use serde::Serialize;
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PressureLevel {
    Normal = 0,
    Elevated = 1,
    High = 2,
    Critical = 3,
}

impl PressureLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Elevated => "elevated",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PressureSnapshot {
    pub adaptive_enabled: bool,
    pub level: PressureLevel,
    pub cpus: usize,
    pub load_1m: f64,
    pub load_ratio_percent: f64,
    pub cpu_psi_avg10: f64,
    pub io_psi_avg10: f64,
    pub mem_psi_avg10: f64,
    pub mem_available_percent: f64,
    pub fg_cargo_jobs: usize,
    pub bg_cargo_jobs: usize,
    pub parallel_workers: usize,
    pub watcher_debounce_ms: u64,
    pub safety_scan_interval_secs: u64,
    pub resource_wait_cargo_secs: u64,
    pub background_allowed: bool,
}

#[derive(Clone, Copy, Debug)]
struct RawSystemMetrics {
    cpus: usize,
    quota_cpus: usize,
    load_1m: f64,
    load_ratio_percent: f64,
    cpu_psi_avg10: f64,
    cpu_psi_full_avg10: f64,
    io_psi_avg10: f64,
    mem_psi_avg10: f64,
    mem_psi_avg60: f64,
    mem_available_percent: f64,
    self_rss_ratio_percent: f64,
}

#[must_use]
pub fn adaptive_enabled() -> bool {
    !std::env::var_os("TCTX_ADAPTIVE").is_some_and(|v| v == "0" || v == "false" || v == "off")
}

#[must_use]
pub fn parse_loadavg_1m(raw: &str) -> Option<f64> {
    raw.split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}

#[must_use]
pub fn parse_psi_some_field(raw: &str, prefix: &str) -> Option<f64> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("some ") {
            continue;
        }
        for token in trimmed.split_whitespace() {
            if let Some(val) = token.strip_prefix(prefix)
                && let Ok(parsed) = val.parse::<f64>()
                && parsed.is_finite()
                && parsed >= 0.0
            {
                return Some(parsed);
            }
        }
    }
    None
}

#[must_use]
pub fn parse_psi_some_avg10(raw: &str) -> Option<f64> {
    parse_psi_some_field(raw, "avg10=")
}

#[must_use]
pub fn parse_psi_some_avg60(raw: &str) -> Option<f64> {
    parse_psi_some_field(raw, "avg60=")
}

#[must_use]
pub fn parse_psi_full_avg10(raw: &str) -> Option<f64> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("full ") {
            continue;
        }
        for token in trimmed.split_whitespace() {
            if let Some(val) = token.strip_prefix("avg10=")
                && let Ok(parsed) = val.parse::<f64>()
                && parsed.is_finite()
                && parsed >= 0.0
            {
                return Some(parsed);
            }
        }
    }
    None
}

#[must_use]
pub fn parse_meminfo_available_percent(raw: &str) -> Option<f64> {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        }
        if total_kb.is_some() && avail_kb.is_some() {
            break;
        }
    }
    let total = total_kb.filter(|&t| t > 0)?;
    let avail = avail_kb?;
    Some(((avail as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
}

fn read_small_file_into<'a>(path: &str, buf: &'a mut [u8; 4096]) -> Option<&'a str> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut len = 0usize;
    while len < buf.len() {
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    std::str::from_utf8(&buf[..len]).ok()
}

fn read_cgroup_memory_available_percent(buf: &mut [u8; 4096]) -> Option<f64> {
    // Cgroup v2 unified hierarchy
    if let Some(max_raw) = read_small_file_into("/sys/fs/cgroup/memory.max", buf)
        && let Ok(max_bytes) = max_raw.trim().parse::<u64>()
        && max_bytes > 0
        && max_bytes < (1u64 << 50)
        && let Some(cur_raw) = read_small_file_into("/sys/fs/cgroup/memory.current", buf)
        && let Ok(cur_bytes) = cur_raw.trim().parse::<u64>()
    {
        let avail = max_bytes.saturating_sub(cur_bytes);
        return Some(((avail as f64 / max_bytes as f64) * 100.0).clamp(0.0, 100.0));
    }
    // Cgroup v1 fallback
    if let Some(limit_raw) = read_small_file_into("/sys/fs/cgroup/memory/memory.limit_in_bytes", buf)
        && let Ok(limit_bytes) = limit_raw.trim().parse::<u64>()
        && limit_bytes > 0
        && limit_bytes < (1u64 << 50)
        && let Some(usage_raw) =
            read_small_file_into("/sys/fs/cgroup/memory/memory.usage_in_bytes", buf)
        && let Ok(usage_bytes) = usage_raw.trim().parse::<u64>()
    {
        let avail = limit_bytes.saturating_sub(usage_bytes);
        return Some(((avail as f64 / limit_bytes as f64) * 100.0).clamp(0.0, 100.0));
    }
    None
}

fn read_cgroup_memory_limit_bytes(buf: &mut [u8; 4096]) -> Option<u64> {
    if let Some(max_raw) = read_small_file_into("/sys/fs/cgroup/memory.max", buf)
        && let Ok(max_bytes) = max_raw.trim().parse::<u64>()
        && max_bytes > 0
        && max_bytes < (1u64 << 50)
    {
        return Some(max_bytes);
    }
    if let Some(limit_raw) =
        read_small_file_into("/sys/fs/cgroup/memory/memory.limit_in_bytes", buf)
        && let Ok(limit_bytes) = limit_raw.trim().parse::<u64>()
        && limit_bytes > 0
        && limit_bytes < (1u64 << 50)
    {
        return Some(limit_bytes);
    }
    None
}

fn read_host_total_memory_bytes(buf: &mut [u8; 4096]) -> Option<u64> {
    let raw = read_small_file_into("/proc/meminfo", buf)?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&k| k > 0)?;
            return kb.checked_mul(1024);
        }
    }
    None
}

#[must_use]
pub fn read_effective_total_memory_bytes() -> Option<u64> {
    let mut buf = [0u8; 4096];
    let host = read_host_total_memory_bytes(&mut buf);
    let cgroup = read_cgroup_memory_limit_bytes(&mut buf);
    match (host, cgroup) {
        (Some(h), Some(c)) => Some(h.min(c)),
        (Some(h), None) => Some(h),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

/// Computes a host-relative daemon RSS budget (~8% of effective total RAM, clamped to
/// 512 MiB..=4096 MiB) so small laptops and large workstations each get an appropriate ceiling.
#[must_use]
pub fn compute_relative_max_rss_bytes(total_mem_bytes: Option<u64>) -> u64 {
    const MIN_RSS: u64 = 512 * 1024 * 1024;
    const MAX_RSS: u64 = 4096 * 1024 * 1024;
    const FALLBACK_RSS: u64 = 1024 * 1024 * 1024;
    match total_mem_bytes {
        Some(total) if total > 0 => ((total / 100) * 8).clamp(MIN_RSS, MAX_RSS),
        _ => FALLBACK_RSS,
    }
}

#[must_use]
pub fn effective_max_daemon_rss_bytes() -> u64 {
    if let Some(configured) = std::env::var("TCTX_MAX_RSS_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|mb| (128..=16_384).contains(mb))
        .and_then(|mb| mb.checked_mul(1024 * 1024))
    {
        return configured;
    }
    static RELATIVE_RSS: OnceLock<u64> = OnceLock::new();
    *RELATIVE_RSS.get_or_init(|| compute_relative_max_rss_bytes(read_effective_total_memory_bytes()))
}

fn read_self_rss_ratio_percent_with_buf(buf: &mut [u8; 4096]) -> Option<f64> {
    let max_rss_kb = effective_max_daemon_rss_bytes() / 1024;
    let status = read_small_file_into("/proc/self/status", buf)?;
    let rss_kb = status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))?
        .split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()?;
    if max_rss_kb == 0 {
        Some(0.0)
    } else {
        Some(((rss_kb as f64 / max_rss_kb as f64) * 100.0).clamp(0.0, 200.0))
    }
}

fn read_host_online_cpus(fallback: usize) -> usize {
    #[cfg(unix)]
    {
        let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        if let Ok(u) = usize::try_from(n)
            && u > 0
        {
            return u;
        }
    }
    fallback.max(1)
}

fn read_raw_system_metrics_uncached() -> RawSystemMetrics {
    // `available_parallelism()` reflects cgroup `CPUQuota` (e.g. 8 cores under `CPUQuota=800%`),
    // while `/proc/loadavg` reports system-wide load across ALL host online CPUs (`host_cpus`).
    // Separating them prevents double-penalizing both `load_ratio_percent` and relative job budgets!
    let quota_cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .max(1);
    let cpus = read_host_online_cpus(quota_cpus).max(quota_cpus);
    let mut stack_buf = [0u8; 4096];
    let load_1m = read_small_file_into("/proc/loadavg", &mut stack_buf)
        .and_then(parse_loadavg_1m)
        .unwrap_or(0.0);
    let load_ratio_percent = (load_1m / cpus as f64) * 100.0;
    let cpu_psi_raw = read_small_file_into("/proc/pressure/cpu", &mut stack_buf);
    let cpu_psi_avg10 = cpu_psi_raw
        .and_then(parse_psi_some_avg10)
        .unwrap_or(0.0);
    let cpu_psi_full_avg10 = cpu_psi_raw
        .and_then(parse_psi_full_avg10)
        .unwrap_or(0.0);
    let io_psi_avg10 = read_small_file_into("/proc/pressure/io", &mut stack_buf)
        .and_then(parse_psi_some_avg10)
        .unwrap_or(0.0);
    let mem_psi_raw = read_small_file_into("/proc/pressure/memory", &mut stack_buf);
    let mem_psi_avg10 = mem_psi_raw
        .and_then(parse_psi_some_avg10)
        .unwrap_or(0.0);
    let mem_psi_avg60 = mem_psi_raw
        .and_then(parse_psi_some_avg60)
        .unwrap_or(mem_psi_avg10);
    let procfs_mounted = std::path::Path::new("/proc").is_dir();
    let host_mem_avail = read_small_file_into("/proc/meminfo", &mut stack_buf)
        .and_then(parse_meminfo_available_percent);
    let cgroup_mem_avail = read_cgroup_memory_available_percent(&mut stack_buf);
    let mem_available_percent = if procfs_mounted {
        match (host_mem_avail, cgroup_mem_avail) {
            (Some(h), Some(c)) => h.min(c),
            (Some(h), None) => h,
            (None, Some(c)) => c,
            (None, None) => 25.0,
        }
    } else {
        host_mem_avail.unwrap_or(100.0)
    };
    let self_rss_ratio_percent = if procfs_mounted {
        read_self_rss_ratio_percent_with_buf(&mut stack_buf).unwrap_or(60.0)
    } else {
        read_self_rss_ratio_percent_with_buf(&mut stack_buf).unwrap_or(0.0)
    };
    RawSystemMetrics {
        cpus,
        quota_cpus,
        load_1m,
        load_ratio_percent,
        cpu_psi_avg10,
        cpu_psi_full_avg10,
        io_psi_avg10,
        mem_psi_avg10,
        mem_psi_avg60,
        mem_available_percent,
        self_rss_ratio_percent,
    }
}

fn refresh_sampled_metrics_locked(
    cache: &Mutex<Option<(Instant, RawSystemMetrics)>>,
) -> RawSystemMetrics {
    const CACHE_TTL: Duration = Duration::from_millis(1500);
    if let Some((captured, metrics)) = *cache.lock().unwrap_or_else(|p| p.into_inner())
        && captured.elapsed() < CACHE_TTL
    {
        return metrics;
    }
    let fresh = read_raw_system_metrics_uncached();
    *cache.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), fresh));
    fresh
}

fn sampled_metrics() -> RawSystemMetrics {
    const CACHE_TTL: Duration = Duration::from_millis(1500);
    static CACHE: OnceLock<Mutex<Option<(Instant, RawSystemMetrics)>>> = OnceLock::new();
    static REFRESH_GATE: OnceLock<Mutex<()>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some((captured, metrics)) = *cache.lock().unwrap_or_else(|p| p.into_inner())
        && captured.elapsed() < CACHE_TTL
    {
        return metrics;
    }
    // Singleflight `/proc` + cgroup reads under REFRESH_GATE outside the CACHE mutex so fast
    // TTL readers never stall behind filesystem I/O while preventing concurrent procfs stampedes.
    let _refresh_guard = REFRESH_GATE
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    refresh_sampled_metrics_locked(cache)
}

#[must_use]
fn sanitize_pressure_inputs(
    load_ratio_percent: f64,
    cpu_psi_avg10: f64,
    io_psi_avg10: f64,
    mem_psi_avg10: f64,
    mem_available_percent: f64,
) -> (f64, f64, f64, f64, f64) {
    let load = if load_ratio_percent.is_finite() {
        load_ratio_percent.max(0.0)
    } else {
        75.0
    };
    let cpu = if cpu_psi_avg10.is_finite() {
        cpu_psi_avg10.max(0.0)
    } else {
        25.0
    };
    let io = if io_psi_avg10.is_finite() {
        io_psi_avg10.max(0.0)
    } else {
        30.0
    };
    let mem_psi = if mem_psi_avg10.is_finite() {
        mem_psi_avg10.max(0.0)
    } else {
        15.0
    };
    let mem_avail = if mem_available_percent.is_finite() {
        mem_available_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    (load, cpu, io, mem_psi, mem_avail)
}

#[must_use]
pub fn classify_pressure_level(
    load_ratio_percent: f64,
    cpu_psi_avg10: f64,
    io_psi_avg10: f64,
    mem_psi_avg10: f64,
    mem_available_percent: f64,
) -> PressureLevel {
    let (load, cpu, io, mem_psi, mem_avail) = sanitize_pressure_inputs(
        load_ratio_percent,
        cpu_psi_avg10,
        io_psi_avg10,
        mem_psi_avg10,
        mem_available_percent,
    );
    // Composite memory gate: transient PSI spikes while ample RAM (>50%) is free must not
    // trigger false-positive Critical/High pressure throttling or root evictions.
    let mem_critical = mem_avail < 10.0
        || (mem_avail < 20.0 && mem_psi >= 30.0)
        || (mem_avail < 35.0 && mem_psi >= 60.0);
    let mem_high = mem_avail < 15.0
        || (mem_avail < 30.0 && mem_psi >= 15.0)
        || (mem_avail < 50.0 && mem_psi >= 40.0);
    let mem_elevated = mem_avail < 25.0
        || (mem_avail < 45.0 && mem_psi >= 5.0)
        || mem_psi >= 25.0;
    // Composite CPU gate: on multi-core Linux/WSL2 hosts with many runnable threads,
    // `/proc/pressure/cpu` `some avg10` can stay elevated (60–90%) even when host CPU load is
    // moderate (<60%) and ample cores are idle. Require corroborating host load before escalating
    // `some` CPU PSI spikes to High or Critical (full-CPU stalls are handled separately).
    let cpu_critical = (load >= 80.0 && cpu >= 50.0) || (load >= 70.0 && cpu >= 85.0);
    let cpu_high = (load >= 65.0 && cpu >= 35.0) || (load >= 60.0 && cpu >= 75.0);
    let cpu_elevated = cpu >= 10.0;
    if load >= 90.0 || cpu_critical || io >= 50.0 || mem_critical {
        PressureLevel::Critical
    } else if load >= 70.0 || cpu_high || io >= 30.0 || mem_high {
        PressureLevel::High
    } else if load >= 45.0 || cpu_elevated || io >= 15.0 || mem_elevated {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    }
}

const DOWNGRADE_HOLD: Duration = Duration::from_secs(10);

#[must_use]
pub fn apply_pressure_hysteresis(
    prev: PressureLevel,
    raw: PressureLevel,
    last_upgrade_elapsed: Duration,
) -> PressureLevel {
    if raw >= prev {
        raw
    } else if last_upgrade_elapsed < DOWNGRADE_HOLD {
        prev
    } else {
        raw
    }
}

/// Instantiable hysteresis state tracker for isolated daemon contexts and tests.
pub struct PressureTracker {
    state: Mutex<Option<(PressureLevel, Instant)>>,
}

impl Default for PressureTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PressureTracker {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn stabilize(&self, raw: PressureLevel) -> PressureLevel {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let (prev, last_change) = match *guard {
            Some(entry) => entry,
            None => {
                *guard = Some((raw, now));
                return raw;
            }
        };
        let next = apply_pressure_hysteresis(prev, raw, now.saturating_duration_since(last_change));
        if next != prev || raw > prev {
            *guard = Some((next, now));
        }
        next
    }
}

fn stabilized_pressure_level(raw: PressureLevel) -> PressureLevel {
    static TRACKER: OnceLock<PressureTracker> = OnceLock::new();
    TRACKER.get_or_init(PressureTracker::new).stabilize(raw)
}

#[must_use]
pub fn classify_pressure_level_with_rss(
    load_ratio_percent: f64,
    cpu_psi_avg10: f64,
    io_psi_avg10: f64,
    mem_psi_avg10: f64,
    mem_available_percent: f64,
    self_rss_ratio_percent: f64,
) -> PressureLevel {
    let base = classify_pressure_level(
        load_ratio_percent,
        cpu_psi_avg10,
        io_psi_avg10,
        mem_psi_avg10,
        mem_available_percent,
    );
    let rss_level = if !self_rss_ratio_percent.is_finite() || self_rss_ratio_percent >= 90.0 {
        PressureLevel::Critical
    } else if self_rss_ratio_percent >= 75.0 {
        PressureLevel::High
    } else if self_rss_ratio_percent >= 60.0 {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    };
    base.max(rss_level)
}

#[must_use]
pub fn cpu_full_pressure_level(cpu_psi_full_avg10: f64) -> PressureLevel {
    if !cpu_psi_full_avg10.is_finite() {
        return PressureLevel::High;
    }
    let full = cpu_psi_full_avg10.max(0.0);
    if full >= 40.0 {
        PressureLevel::Critical
    } else if full >= 20.0 {
        PressureLevel::High
    } else if full >= 8.0 {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    }
}

#[must_use]
pub fn current_pressure_level() -> PressureLevel {
    if !adaptive_enabled() {
        return PressureLevel::Normal;
    }
    let m = sampled_metrics();
    let raw = classify_pressure_level_with_rss(
        m.load_ratio_percent,
        m.cpu_psi_avg10,
        m.io_psi_avg10,
        m.mem_psi_avg10,
        m.mem_available_percent,
        m.self_rss_ratio_percent,
    )
    .max(cpu_full_pressure_level(m.cpu_psi_full_avg10));
    stabilized_pressure_level(raw)
}

#[must_use]
pub fn effective_zygote_idle_secs(configured_secs: u64) -> u64 {
    let base = configured_secs.max(1);
    if !adaptive_enabled() {
        return base;
    }
    match current_pressure_level() {
        PressureLevel::Normal | PressureLevel::Elevated => base,
        PressureLevel::High => base.min(15),
        PressureLevel::Critical => base.min(5),
    }
}

#[must_use]
pub fn effective_frontend_max_workers() -> Option<usize> {
    if !adaptive_enabled() {
        return None;
    }
    let m = sampled_metrics();
    let level = current_pressure_level();
    match level {
        PressureLevel::Normal => None,
        PressureLevel::Elevated => Some((m.cpus / 4).clamp(1, 4)),
        PressureLevel::High | PressureLevel::Critical => Some(1),
    }
}

#[must_use]
pub fn classify_memory_pressure_level(
    mem_available_percent: f64,
    mem_psi_avg10: f64,
    self_rss_ratio_percent: f64,
) -> PressureLevel {
    let mem_avail = if mem_available_percent.is_finite() {
        mem_available_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let mem_psi = if mem_psi_avg10.is_finite() {
        mem_psi_avg10.max(0.0)
    } else {
        15.0
    };
    let host_mem = if mem_avail < 10.0
        || (mem_avail < 20.0 && mem_psi >= 30.0)
        || (mem_avail < 35.0 && mem_psi >= 60.0)
    {
        PressureLevel::Critical
    } else if mem_avail < 15.0
        || (mem_avail < 30.0 && mem_psi >= 15.0)
        || (mem_avail < 50.0 && mem_psi >= 40.0)
    {
        PressureLevel::High
    } else if mem_avail < 25.0
        || (mem_avail < 45.0 && mem_psi >= 5.0)
        || mem_psi >= 25.0
    {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    };
    let rss_level = if !self_rss_ratio_percent.is_finite() || self_rss_ratio_percent >= 90.0 {
        PressureLevel::Critical
    } else if self_rss_ratio_percent >= 75.0 {
        PressureLevel::High
    } else if self_rss_ratio_percent >= 60.0 {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    };
    host_mem.max(rss_level)
}

#[must_use]
pub fn host_memory_available_percent() -> f64 {
    sampled_metrics().mem_available_percent
}

#[must_use]
pub fn current_memory_pressure_level() -> PressureLevel {
    if !adaptive_enabled() {
        return PressureLevel::Normal;
    }
    let m = sampled_metrics();
    // Use 60s sustained memory PSI so brief 10s host spikes do not evict warm resident roots.
    classify_memory_pressure_level(
        m.mem_available_percent,
        m.mem_psi_avg60,
        m.self_rss_ratio_percent,
    )
}

#[must_use]
pub fn effective_max_resident_roots(configured: usize) -> usize {
    let base = configured.max(1);
    if !adaptive_enabled() {
        return base;
    }
    // Scale resident root slots strictly by MEMORY pressure (never CPU spikes), preventing
    // 8–9s full-workspace reload thrashing when ample RAM is available during active builds.
    match current_memory_pressure_level() {
        PressureLevel::Normal | PressureLevel::Elevated => base,
        PressureLevel::High => (base / 2).max(2).min(base),
        PressureLevel::Critical => (base / 4).max(2).min(base),
    }
}

#[must_use]
pub fn compute_cargo_build_jobs(
    cpus: usize,
    level: PressureLevel,
    is_background: bool,
    active_fg_runs: usize,
) -> usize {
    let cpus = cpus.max(1);
    let base = if is_background {
        match level {
            PressureLevel::Normal => ((cpus * 15) / 100).clamp(1, 4),
            PressureLevel::Elevated => ((cpus * 10) / 100).clamp(1, 2),
            PressureLevel::High | PressureLevel::Critical => 1,
        }
    } else {
        // Host-relative CPU budget: cap tctx to ~40% of host cores at Normal (leaving ~60% for
        // interactive/primary workloads), scaling smoothly down to ~30% / ~20% / ~15%.
        let tier_jobs = match level {
            PressureLevel::Normal => ((cpus * 40 + 50) / 100).clamp(1, 16),
            PressureLevel::Elevated => ((cpus * 30 + 50) / 100).clamp(1, 12),
            PressureLevel::High => ((cpus * 20 + 50) / 100).clamp(1, 8),
            PressureLevel::Critical => ((cpus * 15 + 50) / 100).clamp(1, 4),
        };
        if active_fg_runs > 1 {
            (tier_jobs / active_fg_runs).max(1)
        } else {
            tier_jobs
        }
    };
    base.max(1)
}

#[must_use]
pub fn compute_indexer_workers(cpus: usize, level: PressureLevel) -> usize {
    let cpus = cpus.max(1);
    match level {
        PressureLevel::Normal => (cpus / 4).clamp(1, 6),
        PressureLevel::Elevated => (cpus / 5).clamp(1, 4),
        PressureLevel::High => (cpus / 8).clamp(1, 2),
        PressureLevel::Critical => 1,
    }
}

#[must_use]
pub fn effective_indexer_workers() -> usize {
    let m = sampled_metrics();
    if !adaptive_enabled() {
        return (m.cpus / 4).clamp(1, 6).min(m.quota_cpus).max(1);
    }
    compute_indexer_workers(m.cpus, current_pressure_level())
        .min(m.quota_cpus)
        .max(1)
}

#[must_use]
pub fn effective_cargo_build_jobs(is_background: bool, active_fg_runs: usize) -> Option<usize> {
    if std::env::var_os("CARGO_BUILD_JOBS").is_some() {
        return None;
    }
    if !is_background
        && let Some(fg_override) = std::env::var("TCTX_FG_CARGO_JOBS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n >= 1)
    {
        return Some(fg_override);
    }
    let env_cap = std::env::var("TCTX_MAX_CARGO_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1);
    if !adaptive_enabled() {
        return if is_background {
            Some(env_cap.map_or(4, |c| c.min(4)))
        } else {
            env_cap
        };
    }
    let m = sampled_metrics();
    let level = current_pressure_level();
    let mut jobs = compute_cargo_build_jobs(m.cpus, level, is_background, active_fg_runs)
        .min(m.quota_cpus)
        .max(1);
    if let Some(cap) = env_cap {
        jobs = jobs.min(cap).max(1);
    }
    Some(jobs)
}

#[must_use]
pub fn compute_parallel_workers(cpus: usize, level: PressureLevel, max_cap: usize) -> usize {
    let cap = max_cap.max(1);
    let cpus = cpus.max(1);
    match level {
        PressureLevel::Normal => cpus.clamp(1, cap),
        PressureLevel::Elevated => (cpus / 2).clamp(1, (cap / 2).max(1)),
        PressureLevel::High | PressureLevel::Critical => 1,
    }
}

#[must_use]
pub fn effective_parallel_workers(max_cap: usize) -> usize {
    let cap = max_cap.max(1);
    let m = sampled_metrics();
    if !adaptive_enabled() {
        return m.cpus.clamp(1, cap);
    }
    let level = current_pressure_level();
    compute_parallel_workers(m.cpus, level, cap)
}

#[must_use]
pub const fn compute_watcher_debounce_ms(
    level: PressureLevel,
    events_per_sec: u64,
    bg_paused: bool,
) -> u64 {
    let base: u64 = match level {
        PressureLevel::Normal => 50,
        PressureLevel::Elevated => 250,
        PressureLevel::High => 1_000,
        PressureLevel::Critical => 2_000,
    };
    let burst_floor: u64 = if events_per_sec >= 50 {
        1_500
    } else if events_per_sec >= 15 {
        500
    } else if events_per_sec >= 5 {
        200
    } else {
        0
    };
    let mut ms = if burst_floor > base {
        burst_floor
    } else {
        base
    };
    if bg_paused && ms < 1_500 {
        ms = 1_500;
    }
    if ms > 2_000 { 2_000 } else { ms }
}

#[must_use]
pub fn effective_watcher_debounce_ms(events_per_sec: u64, bg_paused: bool) -> u64 {
    let level = current_pressure_level();
    compute_watcher_debounce_ms(level, events_per_sec, bg_paused)
}

#[must_use]
pub const fn compute_safety_scan_interval_secs(level: PressureLevel, indexed_files: usize) -> u64 {
    if indexed_files < 512 {
        return 300;
    }
    let base: u64 = if indexed_files >= 5_000 { 600 } else { 300 };
    let mult: u64 = match level {
        PressureLevel::Normal => 1,
        PressureLevel::Elevated => 2,
        PressureLevel::High => 3,
        PressureLevel::Critical => 4,
    };
    let secs = base.saturating_mul(mult);
    if secs > 3_600 { 3_600 } else { secs }
}

#[must_use]
pub fn effective_safety_scan_interval_secs(indexed_files: usize) -> u64 {
    if !adaptive_enabled() {
        return 300;
    }
    compute_safety_scan_interval_secs(current_pressure_level(), indexed_files)
}

#[must_use]
pub fn allow_background_execution(
    level: PressureLevel,
    load_ratio_percent: f64,
    max_load_ratio_percent: usize,
    active_fg_runs: usize,
    env_paused: bool,
) -> bool {
    if env_paused || active_fg_runs > 0 {
        return false;
    }
    if max_load_ratio_percent >= 200 {
        return true;
    }
    if matches!(level, PressureLevel::High | PressureLevel::Critical) {
        return false;
    }
    load_ratio_percent <= (max_load_ratio_percent as f64).max(1.0)
}

#[must_use]
pub const fn adaptive_global_bg_limit(level: PressureLevel) -> usize {
    match level {
        PressureLevel::Normal => 2,
        PressureLevel::Elevated => 1,
        PressureLevel::High | PressureLevel::Critical => 0,
    }
}

#[must_use]
pub const fn compute_resource_wait_secs(
    _level: PressureLevel,
    is_cargo_build: bool,
    owner_timeout_secs: u64,
) -> u64 {
    if !is_cargo_build {
        return 30;
    }
    // A blocked request consumes no Cargo worker and may only outlive its owner if this timeout is
    // longer than the owner's configured compile timeout. Pressure affects worker counts, not the
    // validity of an existing foreground reservation.
    if owner_timeout_secs > 30 {
        owner_timeout_secs
    } else {
        30
    }
}

#[must_use]
pub fn configured_resource_wait_secs() -> Option<u64> {
    std::env::var("TCTX_RESOURCE_WAIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| (5..=600).contains(&s))
}

#[must_use]
pub fn effective_resource_wait_secs(is_cargo_build: bool, base_timeout_secs: u64) -> u64 {
    if let Some(configured) = configured_resource_wait_secs() {
        return configured;
    }
    compute_resource_wait_secs(current_pressure_level(), is_cargo_build, base_timeout_secs)
}

#[must_use]
pub const fn compute_edit_quiescence_ms(level: PressureLevel, recent_fs_events: u64) -> u64 {
    if recent_fs_events == 0 {
        return 0;
    }
    if recent_fs_events < 3 {
        match level {
            PressureLevel::Normal => 150,
            PressureLevel::Elevated => 250,
            PressureLevel::High | PressureLevel::Critical => 400,
        }
    } else {
        match level {
            PressureLevel::Normal => 350,
            PressureLevel::Elevated => 500,
            PressureLevel::High | PressureLevel::Critical => 800,
        }
    }
}

#[must_use]
pub fn effective_edit_quiescence_ms(recent_fs_events: u64) -> u64 {
    if !adaptive_enabled() {
        return 0;
    }
    compute_edit_quiescence_ms(current_pressure_level(), recent_fs_events)
}

#[must_use]
pub fn effective_child_nice_increment() -> i32 {
    if !adaptive_enabled() {
        return 4;
    }
    match current_pressure_level() {
        PressureLevel::Normal => 4,
        PressureLevel::Elevated => 6,
        PressureLevel::High => 10,
        PressureLevel::Critical => 12,
    }
}

#[must_use]
pub fn background_defer_backoff_ms(level: PressureLevel) -> u64 {
    match level {
        PressureLevel::Normal => 200,
        PressureLevel::Elevated => 500,
        PressureLevel::High => 1_000,
        PressureLevel::Critical => 2_000,
    }
}

#[must_use]
pub fn current_snapshot(
    active_fg_runs: usize,
    max_load_ratio_percent: usize,
    indexed_files: usize,
    events_per_sec: u64,
    env_paused: bool,
    base_timeout_secs: u64,
) -> PressureSnapshot {
    let enabled = adaptive_enabled();
    let m = sampled_metrics();
    let level = if enabled {
        current_pressure_level()
    } else {
        PressureLevel::Normal
    };
    let bg_allowed = if enabled {
        allow_background_execution(
            level,
            m.load_ratio_percent,
            max_load_ratio_percent,
            active_fg_runs,
            env_paused,
        )
    } else {
        !env_paused
            && active_fg_runs == 0
            && (max_load_ratio_percent >= 200
                || m.load_ratio_percent <= (max_load_ratio_percent as f64).max(1.0))
    };
    PressureSnapshot {
        adaptive_enabled: enabled,
        level,
        cpus: m.cpus,
        load_1m: (m.load_1m * 100.0).round() / 100.0,
        load_ratio_percent: (m.load_ratio_percent * 10.0).round() / 10.0,
        cpu_psi_avg10: (m.cpu_psi_avg10 * 100.0).round() / 100.0,
        io_psi_avg10: (m.io_psi_avg10 * 100.0).round() / 100.0,
        mem_psi_avg10: (m.mem_psi_avg10 * 100.0).round() / 100.0,
        mem_available_percent: (m.mem_available_percent * 10.0).round() / 10.0,
        fg_cargo_jobs: compute_cargo_build_jobs(m.cpus, level, false, active_fg_runs.max(1)),
        bg_cargo_jobs: compute_cargo_build_jobs(m.cpus, level, true, active_fg_runs),
        parallel_workers: compute_parallel_workers(m.cpus, level, 4),
        watcher_debounce_ms: compute_watcher_debounce_ms(level, events_per_sec, !bg_allowed),
        safety_scan_interval_secs: if enabled {
            compute_safety_scan_interval_secs(level, indexed_files)
        } else {
            300
        },
        resource_wait_cargo_secs: compute_resource_wait_secs(level, true, base_timeout_secs),
        background_allowed: bg_allowed,
    }
}

#[must_use]
pub fn daemon_pressure_json(active_fg_runs: usize) -> Value {
    let env_paused =
        std::env::var_os("TCTX_PAUSE_BACKGROUND").is_some_and(|value| value == "1");
    let snap = current_snapshot(active_fg_runs, 75, 0, 0, env_paused, 300);
    json!({
        "adaptive_enabled": snap.adaptive_enabled,
        "level": snap.level.as_str(),
        "cpus": snap.cpus,
        "load_1m": snap.load_1m,
        "load_ratio_percent": snap.load_ratio_percent,
        "cpu_psi_avg10": snap.cpu_psi_avg10,
        "io_psi_avg10": snap.io_psi_avg10,
        "mem_psi_avg10": snap.mem_psi_avg10,
        "mem_available_percent": snap.mem_available_percent,
        "fg_cargo_jobs": snap.fg_cargo_jobs,
        "bg_cargo_jobs": snap.bg_cargo_jobs,
        "parallel_workers": snap.parallel_workers,
        "watcher_debounce_ms": snap.watcher_debounce_ms,
        "background_allowed": snap.background_allowed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_procfs_loadavg_psi_and_meminfo() {
        assert_eq!(parse_loadavg_1m("4.25 3.10 2.05 2/512 12345\n"), Some(4.25));
        assert_eq!(parse_loadavg_1m("bad"), None);

        let psi = "some avg10=14.75 avg60=8.20 avg300=4.10 total=12345\nfull avg10=2.00 avg60=1.00 avg300=0.50 total=999\n";
        assert_eq!(parse_psi_some_avg10(psi), Some(14.75));
        assert_eq!(parse_psi_full_avg10(psi), Some(2.00));
        assert_eq!(parse_psi_some_avg10("full avg10=99.0\n"), None);
        assert_eq!(parse_psi_full_avg10("some avg10=14.75\n"), None);

        let mem = "MemTotal:       100000000 kB\nMemFree:        10000000 kB\nMemAvailable:   25000000 kB\n";
        let avail = parse_meminfo_available_percent(mem).expect("meminfo percent");
        assert!((avail - 25.0).abs() < 0.01);
    }

    #[test]
    fn classifies_four_pressure_tiers_monotonically() {
        assert_eq!(
            classify_pressure_level(20.0, 2.0, 1.0, 0.0, 60.0),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_pressure_level(50.0, 2.0, 1.0, 0.0, 60.0),
            PressureLevel::Elevated
        );
        assert_eq!(
            classify_pressure_level(20.0, 12.0, 1.0, 0.0, 60.0),
            PressureLevel::Elevated
        );
        assert_eq!(
            classify_pressure_level(75.0, 5.0, 5.0, 0.0, 40.0),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure_level(20.0, 5.0, 35.0, 0.0, 40.0),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure_level(95.0, 5.0, 5.0, 0.0, 40.0),
            PressureLevel::Critical
        );
        assert_eq!(
            classify_pressure_level(10.0, 0.0, 0.0, 0.0, 8.5),
            PressureLevel::Critical
        );
        // Non-finite inputs must fail closed rather than misclassifying as Normal.
        assert_eq!(
            classify_pressure_level(f64::NAN, 0.0, 0.0, 0.0, 50.0),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure_level(10.0, 0.0, 0.0, 0.0, f64::NAN),
            PressureLevel::Critical
        );
        // Hysteresis upgrades immediately and holds downgrades for DOWNGRADE_HOLD.
        assert_eq!(
            apply_pressure_hysteresis(
                PressureLevel::Normal,
                PressureLevel::High,
                Duration::from_secs(0),
            ),
            PressureLevel::High
        );
        assert_eq!(
            apply_pressure_hysteresis(
                PressureLevel::High,
                PressureLevel::Normal,
                Duration::from_secs(3),
            ),
            PressureLevel::High
        );
        assert_eq!(
            apply_pressure_hysteresis(
                PressureLevel::High,
                PressureLevel::Normal,
                Duration::from_secs(12),
            ),
            PressureLevel::Normal
        );
        // Daemon self-RSS ratio escalates pressure even when host RAM is plentiful.
        assert_eq!(
            classify_pressure_level_with_rss(15.0, 0.0, 0.0, 0.0, 70.0, 65.0),
            PressureLevel::Elevated
        );
        assert_eq!(
            classify_pressure_level_with_rss(15.0, 0.0, 0.0, 0.0, 70.0, 80.0),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure_level_with_rss(15.0, 0.0, 0.0, 0.0, 70.0, 92.0),
            PressureLevel::Critical
        );

        let tracker = PressureTracker::new();
        assert_eq!(tracker.stabilize(PressureLevel::Normal), PressureLevel::Normal);
        assert_eq!(tracker.stabilize(PressureLevel::High), PressureLevel::High);
        // Immediate downgrade is held by hysteresis anti-flapping window.
        assert_eq!(tracker.stabilize(PressureLevel::Normal), PressureLevel::High);

        // Composite CPU PSI gate: noisy `some avg10` on moderate-load multi-core hosts caps at
        // Elevated so foreground cargo jobs & background pre-warming are not falsely starved,
        // while corroborated saturation or `full` CPU stalls still escalate promptly.
        assert_eq!(
            classify_pressure_level(42.1, 88.0, 4.9, 0.0, 72.8),
            PressureLevel::Elevated
        );
        assert_eq!(
            classify_pressure_level(55.4, 84.8, 1.2, 0.0, 72.8),
            PressureLevel::Elevated
        );
        assert_eq!(
            classify_pressure_level(65.0, 40.0, 1.0, 0.0, 70.0),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure_level(82.0, 55.0, 1.0, 0.0, 70.0),
            PressureLevel::Critical
        );
        assert_eq!(cpu_full_pressure_level(0.0), PressureLevel::Normal);
        assert_eq!(cpu_full_pressure_level(25.0), PressureLevel::High);
        assert_eq!(cpu_full_pressure_level(45.0), PressureLevel::Critical);
        assert_eq!(cpu_full_pressure_level(f64::NAN), PressureLevel::High);
    }

    #[test]
    fn scales_cargo_jobs_workers_debounce_and_waits_adaptively() {
        let fg_norm = compute_cargo_build_jobs(20, PressureLevel::Normal, false, 1);
        let fg_elev = compute_cargo_build_jobs(20, PressureLevel::Elevated, false, 1);
        let fg_high = compute_cargo_build_jobs(20, PressureLevel::High, false, 1);
        let fg_crit = compute_cargo_build_jobs(20, PressureLevel::Critical, false, 1);
        assert!(fg_norm > fg_elev && fg_elev > fg_high && fg_high > fg_crit && fg_crit >= 1);

        let fg_shared = compute_cargo_build_jobs(20, PressureLevel::Normal, false, 3);
        assert!(fg_shared < fg_norm && fg_shared >= 1);

        assert!(compute_cargo_build_jobs(20, PressureLevel::Normal, true, 0) <= 4);
        assert!(compute_cargo_build_jobs(20, PressureLevel::Elevated, true, 0) <= 2);
        assert_eq!(compute_cargo_build_jobs(20, PressureLevel::High, true, 0), 1);

        assert_eq!(compute_parallel_workers(20, PressureLevel::Normal, 4), 4);
        assert_eq!(compute_parallel_workers(20, PressureLevel::Elevated, 4), 2);
        assert_eq!(compute_parallel_workers(20, PressureLevel::High, 4), 1);
        assert_eq!(compute_parallel_workers(20, PressureLevel::Critical, 4), 1);

        assert_eq!(compute_watcher_debounce_ms(PressureLevel::Normal, 0, false), 50);
        assert!(compute_watcher_debounce_ms(PressureLevel::Normal, 60, false) >= 1_500);
        assert!(compute_watcher_debounce_ms(PressureLevel::Normal, 0, true) >= 1_500);
        assert_eq!(compute_watcher_debounce_ms(PressureLevel::Critical, 0, false), 2_000);

        assert!(!allow_background_execution(PressureLevel::High, 40.0, 75, 0, false));
        assert!(!allow_background_execution(PressureLevel::Normal, 20.0, 75, 1, false));
        assert!(!allow_background_execution(PressureLevel::Normal, 20.0, 75, 0, true));
        assert!(allow_background_execution(PressureLevel::Normal, 20.0, 75, 0, false));
        assert!(allow_background_execution(PressureLevel::Critical, 150.0, 200, 0, false));

        assert_eq!(compute_resource_wait_secs(PressureLevel::Normal, false, 300), 30);
        assert_eq!(compute_resource_wait_secs(PressureLevel::Normal, true, 300), 300);
        assert_eq!(compute_resource_wait_secs(PressureLevel::Elevated, true, 600), 600);
        assert_eq!(compute_resource_wait_secs(PressureLevel::High, true, 300), 300);
        assert_eq!(compute_resource_wait_secs(PressureLevel::High, true, 90), 90);

        assert_eq!(compute_edit_quiescence_ms(PressureLevel::Normal, 0), 0);
        assert!(compute_edit_quiescence_ms(PressureLevel::Normal, 5) >= 350);
        assert!(compute_edit_quiescence_ms(PressureLevel::Critical, 5) <= 800);

        assert_eq!(compute_safety_scan_interval_secs(PressureLevel::High, 10), 300);
        assert_eq!(compute_safety_scan_interval_secs(PressureLevel::Normal, 14_000), 600);
        assert_eq!(compute_safety_scan_interval_secs(PressureLevel::Elevated, 14_000), 1_200);
        assert_eq!(compute_safety_scan_interval_secs(PressureLevel::High, 14_000), 1_800);
        assert_eq!(compute_safety_scan_interval_secs(PressureLevel::Critical, 14_000), 2_400);

        // Relative host scaling across diverse machine profiles (4-core 8GB laptop vs 20-core 64GB workstation)
        assert_eq!(compute_cargo_build_jobs(4, PressureLevel::Normal, false, 1), 2);
        assert_eq!(compute_cargo_build_jobs(8, PressureLevel::Normal, false, 1), 3);
        assert_eq!(compute_cargo_build_jobs(20, PressureLevel::Normal, false, 1), 8);
        assert_eq!(compute_cargo_build_jobs(20, PressureLevel::Critical, false, 1), 3);
        assert_eq!(compute_indexer_workers(4, PressureLevel::Normal), 1);
        assert_eq!(compute_indexer_workers(20, PressureLevel::Normal), 5);
        assert_eq!(compute_indexer_workers(20, PressureLevel::Critical), 1);
        assert_eq!(
            compute_relative_max_rss_bytes(Some(8 * 1024 * 1024 * 1024)),
            (8 * 1024 * 1024 * 1024 / 100) * 8
        );
        assert_eq!(
            compute_relative_max_rss_bytes(Some(2 * 1024 * 1024 * 1024)),
            512 * 1024 * 1024
        );
        assert_eq!(
            compute_relative_max_rss_bytes(Some(128 * 1024 * 1024 * 1024)),
            4096 * 1024 * 1024
        );
        // Memory pressure stays Normal when RAM is ample regardless of CPU spikes
        assert_eq!(
            classify_memory_pressure_level(64.0, 0.0, 20.0),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_memory_pressure_level(8.0, 0.0, 20.0),
            PressureLevel::Critical
        );
        // Transient host PSI spikes with ample available RAM (e.g. 83% free) must not falsely
        // escalate to Critical or High and evict resident roots.
        assert_eq!(
            classify_memory_pressure_level(83.0, 35.0, 1.0),
            PressureLevel::Elevated
        );
        assert_eq!(
            classify_memory_pressure_level(83.0, 20.0, 1.0),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_memory_pressure_level(18.0, 35.0, 1.0),
            PressureLevel::Critical
        );
        assert_eq!(
            parse_psi_some_avg60("some avg10=38.50 avg60=4.25 avg300=1.00 total=12345\n"),
            Some(4.25)
        );
    }
}
