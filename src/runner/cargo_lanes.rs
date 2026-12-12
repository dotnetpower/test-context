use super::*;
use std::cell::Cell;

pub const DEFAULT_CARGO_LANES: usize = 3;
pub const MAX_CARGO_LANES: usize = 4;

thread_local! {
    static CURRENT_CARGO_LANE: Cell<Option<usize>> = const { Cell::new(None) };
}

#[must_use]
pub fn configured_cargo_lanes() -> usize {
    std::env::var("TCTX_CARGO_LANES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, MAX_CARGO_LANES))
        .unwrap_or(DEFAULT_CARGO_LANES)
}

#[must_use]
pub(crate) fn current_cargo_lane() -> Option<usize> {
    CURRENT_CARGO_LANE.with(Cell::get)
}

pub(crate) struct CargoLaneGuard {
    prev: Option<usize>,
}

impl CargoLaneGuard {
    #[must_use]
    pub(crate) fn enter(lane: Option<usize>) -> Self {
        let prev = CURRENT_CARGO_LANE.with(|c| {
            let old = c.get();
            c.set(lane);
            old
        });
        Self { prev }
    }
}

impl Drop for CargoLaneGuard {
    fn drop(&mut self) {
        let prev = self.prev;
        CURRENT_CARGO_LANE.with(|c| c.set(prev));
    }
}

#[must_use]
pub(super) fn is_cargo_build_resource_key(key: &str) -> bool {
    key == "cargo_build" || key.starts_with("cargo_build:") || key.starts_with("cargo_build#")
}

#[must_use]
pub(super) fn lane_resource_key(base_key: &str, lane_idx: usize) -> String {
    if lane_idx == 0 {
        base_key.to_string()
    } else {
        format!("{base_key}#lane-{lane_idx}")
    }
}

/// Attempts to acquire all `needed` resources without waiting.
///
/// For `cargo_build` / `cargo_build:<crate>` keys, checks lanes `0..max_lanes` in order so
/// `lane-0` (warm incremental lane) is always preferred while concurrent Rust runs spill cleanly
/// onto free overflow lanes (`lane-1..N`) with zero wait instead of hitting `TEST_RESOURCE_BUSY`.
#[must_use]
pub(super) fn select_available_resources(
    needed: &BTreeSet<String>,
    bg: &BTreeSet<String>,
    fg: &BTreeMap<String, usize>,
    max_lanes: usize,
) -> Option<(BTreeSet<String>, Option<usize>)> {
    let mut non_cargo: Vec<&String> = Vec::new();
    let mut cargo_keys: Vec<&String> = Vec::new();
    for key in needed {
        if is_cargo_build_resource_key(key) {
            cargo_keys.push(key);
        } else {
            non_cargo.push(key);
        }
    }

    if non_cargo
        .iter()
        .any(|r| bg.contains(*r) || fg.contains_key(*r))
    {
        return None;
    }

    if cargo_keys.is_empty() {
        return Some((needed.clone(), None));
    }

    let lanes = max_lanes.clamp(1, MAX_CARGO_LANES);
    for lane_idx in 0..lanes {
        let mapped_cargo: Vec<String> = cargo_keys
            .iter()
            .map(|k| lane_resource_key(k, lane_idx))
            .collect();
        if mapped_cargo
            .iter()
            .all(|k| !bg.contains(k) && !fg.contains_key(k))
        {
            let mut acquired: BTreeSet<String> = non_cargo.into_iter().cloned().collect();
            acquired.extend(mapped_cargo);
            return Some((acquired, Some(lane_idx)));
        }
    }
    None
}

/// Returns the deterministic per-workspace Cargo target directory for `lane_idx`.
///
/// - `lane-0`: `state_dir/cargo-targets/<root_hash>` (preserves existing warm incremental cache).
/// - `lane-k` (`k >= 1`) with `sccache`: `<root_hash>.lane-{k}.sccache` (`CARGO_INCREMENTAL=0` + `RUSTC_WRAPPER=sccache`).
/// - `lane-k` (`k >= 1`) without `sccache`: `<root_hash>.lane-{k}` (`CARGO_INCREMENTAL=0`, never mixed with `sccache` dir).
#[must_use]
pub(super) fn cargo_target_dir_for_lane(
    state_dir: &Path,
    project_root: &Path,
    lane_idx: usize,
    use_sccache: bool,
) -> PathBuf {
    let canonical = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let root_hash = sha256_hex(canonical.as_os_str().as_encoded_bytes());
    let dir_name = if lane_idx == 0 {
        return cargo_target_lane_for_project(state_dir, project_root);
    } else if use_sccache {
        format!("{root_hash}.lane-{lane_idx}.sccache")
    } else {
        format!("{root_hash}.lane-{lane_idx}")
    };
    state_dir.join("cargo-targets").join(dir_name)
}

fn parse_proc_net_tcp_listening_port(contents: &str, port_hex_upper: &str) -> bool {
    let needle = format!(":{port_hex_upper}");
    for line in contents.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let _slot = fields.next();
        let Some(local_addr) = fields.next() else {
            continue;
        };
        let _rem_addr = fields.next();
        let Some(state) = fields.next() else {
            continue;
        };
        // Linux TCP_LISTEN == 0x0A
        if state.eq_ignore_ascii_case("0A") && local_addr.to_ascii_uppercase().ends_with(&needle) {
            return true;
        }
    }
    false
}

fn sccache_server_port_listening() -> bool {
    let port: u16 = std::env::var("SCCACHE_SERVER_PORT")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .unwrap_or(4226);
    let port_hex = format!("{port:04X}");
    for proc_path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(contents) = std::fs::read_to_string(proc_path)
            && parse_proc_net_tcp_listening_port(&contents, &port_hex)
        {
            return true;
        }
    }
    false
}

fn resolve_sccache_binary() -> Option<PathBuf> {
    let resolved = resolve_executable_on_path(Path::new("sccache"));
    if resolved.is_absolute() && resolved.is_file() {
        return Some(resolved);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".cargo/bin/sccache");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Checks (with a 15s TTL cache) whether a live local `sccache` daemon is listening and usable.
#[must_use]
pub(super) fn sccache_ready_binary() -> Option<PathBuf> {
    if std::env::var_os("TCTX_SCCACHE_DISABLE").is_some_and(|v| v == "1") {
        return None;
    }
    type SccacheProbeEntry = (Instant, Option<PathBuf>);
    static CACHE: OnceLock<Mutex<Option<SccacheProbeEntry>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((checked_at, ref cached)) = *guard
        && checked_at.elapsed() < Duration::from_secs(15)
    {
        return cached.clone();
    }
    let resolved = if sccache_server_port_listening() {
        resolve_sccache_binary()
    } else {
        None
    };
    *guard = Some((Instant::now(), resolved.clone()));
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_available_resources_spills_cargo_build_across_bounded_lanes() {
        let needed: BTreeSet<String> = ["cargo_build".to_string()].into_iter().collect();
        let bg = BTreeSet::new();
        let mut fg = BTreeMap::new();

        // First caller gets lane-0 ("cargo_build")
        let (k0, l0) = select_available_resources(&needed, &bg, &fg, 3).unwrap();
        assert_eq!(l0, Some(0));
        assert!(k0.contains("cargo_build"));
        fg.insert("cargo_build".to_string(), 1);

        // Second concurrent caller spills to lane-1 immediately
        let (k1, l1) = select_available_resources(&needed, &bg, &fg, 3).unwrap();
        assert_eq!(l1, Some(1));
        assert!(k1.contains("cargo_build#lane-1"));
        fg.insert("cargo_build#lane-1".to_string(), 1);

        // Third concurrent caller spills to lane-2 immediately
        let (k2, l2) = select_available_resources(&needed, &bg, &fg, 3).unwrap();
        assert_eq!(l2, Some(2));
        assert!(k2.contains("cargo_build#lane-2"));
        fg.insert("cargo_build#lane-2".to_string(), 1);

        // Fourth caller must wait when all 3 lanes are saturated
        assert!(select_available_resources(&needed, &bg, &fg, 3).is_none());

        // Releasing lane-0 makes lane-0 preferred again for the next caller
        fg.remove("cargo_build");
        let (k_reuse, l_reuse) = select_available_resources(&needed, &bg, &fg, 3).unwrap();
        assert_eq!(l_reuse, Some(0));
        assert!(k_reuse.contains("cargo_build"));
    }

    #[test]
    fn select_available_resources_still_blocks_on_non_cargo_resource_conflict() {
        let needed: BTreeSet<String> = ["cargo_build".to_string(), "database".to_string()]
            .into_iter()
            .collect();
        let bg = BTreeSet::new();
        let mut fg = BTreeMap::new();
        fg.insert("database".to_string(), 1);
        assert!(select_available_resources(&needed, &bg, &fg, 3).is_none());
    }

    #[test]
    fn cargo_lane_guard_restores_previous_lane_on_drop() {
        assert_eq!(current_cargo_lane(), None);
        {
            let _g1 = CargoLaneGuard::enter(Some(1));
            assert_eq!(current_cargo_lane(), Some(1));
            {
                let _g2 = CargoLaneGuard::enter(Some(2));
                assert_eq!(current_cargo_lane(), Some(2));
            }
            assert_eq!(current_cargo_lane(), Some(1));
        }
        assert_eq!(current_cargo_lane(), None);
    }

    #[test]
    fn cargo_target_dir_for_lane_separates_incremental_and_sccache_lanes() {
        let state = Path::new("/tmp/tctx-state-test");
        let root = Path::new("/tmp/tctx-repo-test");
        let l0 = cargo_target_dir_for_lane(state, root, 0, true);
        let l1_sc = cargo_target_dir_for_lane(state, root, 1, true);
        let l1_no = cargo_target_dir_for_lane(state, root, 1, false);
        assert!(!l0.to_string_lossy().contains(".lane-"));
        assert!(l1_sc.to_string_lossy().ends_with(".lane-1.sccache"));
        assert!(l1_no.to_string_lossy().ends_with(".lane-1"));
        assert_ne!(l0, l1_sc);
        assert_ne!(l1_sc, l1_no);
    }

    #[test]
    fn proc_net_tcp_parser_detects_only_listening_sccache_port() {
        let sample = concat!(
            "  sl  local_address rem_address   st tx_queue rx_queue\n",
            "   0: 0100007F:1082 00000000:0000 0A 00000000:00000000\n",
            "   1: 0100007F:1082 0100007F:C123 01 00000000:00000000\n",
        );
        assert!(parse_proc_net_tcp_listening_port(sample, "1082"));
        assert!(!parse_proc_net_tcp_listening_port(sample, "1083"));

        let established_only = concat!(
            "  sl  local_address rem_address   st tx_queue rx_queue\n",
            "   0: 0100007F:1082 0100007F:C123 01 00000000:00000000\n",
        );
        assert!(!parse_proc_net_tcp_listening_port(established_only, "1082"));
    }
}
