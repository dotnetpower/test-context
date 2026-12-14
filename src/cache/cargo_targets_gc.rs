use crate::Result;
use crate::ast_graph::sha256_hex;
use crate::catalog;
use fs2::FileExt;
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const LANE_ORIGIN_FILE: &str = ".tctx-lane-origin";
pub const DEFAULT_CARGO_TARGETS_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const DEFAULT_CARGO_TARGETS_PER_ROOT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const DEFAULT_CARGO_TARGETS_ADAPTIVE_CAP_BYTES: u64 = 32 * 1024 * 1024 * 1024;
pub const DEFAULT_CARGO_TARGET_RECENT_IDLE_SECS: u64 = 2 * 60 * 60;
pub const DEFAULT_CARGO_TARGET_STALE_LANE_SECS: u64 = 7 * 24 * 60 * 60;

#[must_use]
pub fn configured_cargo_targets_max_bytes() -> u64 {
    configured_cargo_targets_max_bytes_for_roots(1)
}

#[must_use]
pub fn configured_cargo_targets_max_bytes_for_roots(active_rust_roots: usize) -> u64 {
    if let Ok(raw) = std::env::var("TCTX_MAX_CARGO_TARGETS_BYTES")
        && let Ok(bytes) = raw.trim().parse::<u64>()
        && bytes > 0
    {
        return bytes;
    }
    if let Ok(raw) = std::env::var("TCTX_MAX_CARGO_TARGETS_MB")
        && let Ok(mb) = raw.trim().parse::<u64>()
        && mb > 0
    {
        return mb.saturating_mul(1024 * 1024);
    }
    let scaled = (active_rust_roots.max(1) as u64)
        .saturating_mul(DEFAULT_CARGO_TARGETS_PER_ROOT_BYTES);
    scaled.clamp(
        DEFAULT_CARGO_TARGETS_MAX_BYTES,
        DEFAULT_CARGO_TARGETS_ADAPTIVE_CAP_BYTES,
    )
}

#[must_use]
pub fn configured_cargo_target_idle_age() -> Duration {
    let secs = std::env::var("TCTX_CARGO_TARGET_IDLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CARGO_TARGET_RECENT_IDLE_SECS);
    Duration::from_secs(secs)
}

#[must_use]
pub fn configured_cargo_target_stale_lane_age() -> Duration {
    let secs = std::env::var("TCTX_CARGO_TARGET_MAX_AGE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s >= 60)
        .unwrap_or(DEFAULT_CARGO_TARGET_STALE_LANE_SECS);
    Duration::from_secs(secs)
}

/// Best-effort breadcrumb recording the canonical project root that owns a `cargo-targets/<hash>` lane.
/// Avoids unnecessary writes when the recorded origin already matches.
pub fn record_cargo_target_lane_origin(lane_dir: &Path, project_root: &Path) {
    let canonical = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let expected = format!("{}\n", canonical.display());
    let origin_path = lane_dir.join(LANE_ORIGIN_FILE);

    if let Ok(meta) = std::fs::symlink_metadata(&origin_path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return;
        }
        if meta.len() == expected.len() as u64
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&origin_path)
        {
            let mut buf = String::with_capacity(expected.len());
            if f.read_to_string(&mut buf).is_ok() && buf == expected {
                return;
            }
        }
    }

    if !lane_dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        if builder.create(lane_dir).is_err() {
            return;
        }
    }
    let tmp_path = lane_dir.join(format!("{LANE_ORIGIN_FILE}.tmp.{}", std::process::id()));
    let write_ok = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)
        .and_then(|mut f| {
            f.write_all(expected.as_bytes())?;
            f.flush()
        })
        .is_ok();
    if write_ok {
        if std::fs::rename(&tmp_path, &origin_path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
    } else {
        let _ = std::fs::remove_file(&tmp_path);
    }
}

#[derive(Default)]
struct GcStats {
    removed_lanes: usize,
    removed_orphan_lanes: usize,
    removed_incremental_entries: usize,
    removed_build_entries: usize,
    removed_deps_files: usize,
    removed_temp_entries: usize,
    budget_evicted_entries: usize,
    reclaimed_bytes: u64,
    skipped_active_lanes: usize,
}

#[derive(Clone, Debug)]
struct DirStat {
    bytes: u64,
    newest: Option<SystemTime>,
}

fn dir_stat_owned(root: &Path, current_uid: u32) -> DirStat {
    let mut bytes = 0u64;
    let mut newest: Option<SystemTime> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || meta.uid() != current_uid {
                continue;
            }
            if let Ok(mtime) = meta.modified() {
                newest = Some(match newest {
                    Some(prev) if prev >= mtime => prev,
                    _ => mtime,
                });
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    DirStat { bytes, newest }
}

fn elapsed_since(mtime: Option<SystemTime>) -> Duration {
    mtime
        .and_then(|t| t.elapsed().ok())
        .unwrap_or(Duration::ZERO)
}

fn is_older_than(mtime: Option<SystemTime>, min_age: Duration) -> bool {
    if min_age.is_zero() {
        return true;
    }
    match mtime {
        Some(t) => t.elapsed().is_ok_and(|age| age >= min_age),
        None => true,
    }
}

fn read_lane_origin(lane_dir: &Path, current_uid: u32) -> Option<PathBuf> {
    let origin_path = lane_dir.join(LANE_ORIGIN_FILE);
    let meta = std::fs::symlink_metadata(&origin_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != current_uid {
        return None;
    }
    if meta.len() == 0 || meta.len() > 4096 {
        return None;
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&origin_path)
        .ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    let first = buf.lines().next()?.trim();
    if first.is_empty() {
        None
    } else {
        Some(PathBuf::from(first))
    }
}

/// Checks Cargo lock files inside a lane; returns `true` if any lock is held by an active build.
fn lane_has_active_cargo_lock(lane_dir: &Path, current_uid: u32) -> bool {
    let lock_candidates = [
        lane_dir.join(".cargo-lock"),
        lane_dir.join("debug/.cargo-lock"),
        lane_dir.join("debug/.cargo-build-lock"),
        lane_dir.join("debug/.cargo-artifact-lock"),
        lane_dir.join("release/.cargo-lock"),
        lane_dir.join("release/.cargo-build-lock"),
        lane_dir.join("release/.cargo-artifact-lock"),
    ];
    for lock_path in &lock_candidates {
        let Ok(meta) = std::fs::symlink_metadata(lock_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != current_uid {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)
        else {
            return true;
        };
        if file.try_lock_exclusive().is_err() {
            return true;
        }
        let _ = file.unlock();
    }
    false
}

fn is_16_hex(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Extracts the 64-hex workspace hash prefix from either `<64hex>`, `<64hex>.lane-<N>`,
/// or `<64hex>.lane-<N>.sccache`. Returns `None` for any unrecognized directory name.
fn parse_cargo_lane_root_hash(lane_name: &str) -> Option<&str> {
    let (hash, suffix) = match lane_name.split_once('.') {
        Some((h, rest)) => (h, Some(rest)),
        None => (lane_name, None),
    };
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if let Some(rest) = suffix {
        let rest_no_sc = rest.strip_suffix(".sccache").unwrap_or(rest);
        let digits = rest_no_sc.strip_prefix("lane-")?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(hash)
}

fn incremental_crate_stem(dir_name: &str) -> &str {
    if let Some((stem, suffix)) = dir_name.rsplit_once('-')
        && !stem.is_empty()
        && suffix.len() >= 6
        && suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return stem;
    }
    dir_name
}

fn remove_dir_checked(
    path: &Path,
    min_age: Duration,
    current_uid: u32,
    apply: bool,
) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != current_uid {
        return None;
    }
    let stat = dir_stat_owned(path, current_uid);
    let effective_mtime = stat.newest.or_else(|| meta.modified().ok());
    if !is_older_than(effective_mtime, min_age) {
        return None;
    }
    if apply && std::fs::remove_dir_all(path).is_err() {
        return None;
    }
    Some(stat.bytes)
}

fn remove_file_checked(
    path: &Path,
    min_age: Duration,
    current_uid: u32,
    apply: bool,
) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != current_uid {
        return None;
    }
    if !is_older_than(meta.modified().ok(), min_age) {
        return None;
    }
    let size = meta.len();
    if apply && std::fs::remove_file(path).is_err() {
        return None;
    }
    Some(size)
}

fn prune_incremental_dir(
    inc_dir: &Path,
    recent_idle_age: Duration,
    current_uid: u32,
    apply: bool,
    stats: &mut GcStats,
) -> u64 {
    let Ok(entries) = std::fs::read_dir(inc_dir) else {
        return 0;
    };
    let mut reclaimed = 0u64;
    let mut by_crate: BTreeMap<String, Vec<(PathBuf, Option<SystemTime>)>> = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != current_uid {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let stat = dir_stat_owned(&path, current_uid);
        let newest = stat.newest.or_else(|| meta.modified().ok());
        by_crate
            .entry(incremental_crate_stem(name).to_string())
            .or_default()
            .push((path, newest));
    }

    for (_, mut list) in by_crate {
        list.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (old_dir, _) in list.iter().skip(1) {
            if let Some(bytes) = remove_dir_checked(old_dir, recent_idle_age, current_uid, apply) {
                reclaimed = reclaimed.saturating_add(bytes);
                stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                stats.removed_incremental_entries += 1;
            }
        }
        if let Some((active_crate_dir, _)) = list.first()
            && let Ok(children) = std::fs::read_dir(active_crate_dir)
        {
            let mut sessions: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();
            for child in children.flatten() {
                let cpath = child.path();
                let Ok(cmeta) = std::fs::symlink_metadata(&cpath) else {
                    continue;
                };
                if cmeta.file_type().is_symlink() || !cmeta.is_dir() || cmeta.uid() != current_uid {
                    continue;
                }
                let Some(cname) = cpath.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if cname.ends_with("-working") {
                    if let Some(bytes) =
                        remove_dir_checked(&cpath, recent_idle_age, current_uid, apply)
                    {
                        reclaimed = reclaimed.saturating_add(bytes);
                        stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                        stats.removed_incremental_entries += 1;
                    }
                    continue;
                }
                if cname.starts_with("s-") {
                    let cstat = dir_stat_owned(&cpath, current_uid);
                    sessions.push((cpath, cstat.newest.or_else(|| cmeta.modified().ok())));
                }
            }
            sessions.sort_by_key(|a| std::cmp::Reverse(a.1));
            for (old_session, _) in sessions.iter().skip(1) {
                if let Some(bytes) =
                    remove_dir_checked(old_session, recent_idle_age, current_uid, apply)
                {
                    reclaimed = reclaimed.saturating_add(bytes);
                    stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                    stats.removed_incremental_entries += 1;
                }
            }
        }
    }
    reclaimed
}

fn prune_build_dir(
    build_dir: &Path,
    recent_idle_age: Duration,
    current_uid: u32,
    apply: bool,
    stats: &mut GcStats,
) -> u64 {
    let Ok(entries) = std::fs::read_dir(build_dir) else {
        return 0;
    };
    let mut reclaimed = 0u64;
    let mut classic_by_crate: BTreeMap<String, Vec<(PathBuf, Option<SystemTime>)>> =
        BTreeMap::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != current_uid {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some((crate_name, suffix)) = name.rsplit_once('-')
            && !crate_name.is_empty()
            && is_16_hex(suffix)
        {
            let stat = dir_stat_owned(&path, current_uid);
            let newest = stat.newest.or_else(|| meta.modified().ok());
            classic_by_crate
                .entry(crate_name.to_string())
                .or_default()
                .push((path, newest));
            continue;
        }

        // Modern Cargo build-dir layout: build/<crate>/<16hex>/{out,fingerprint}
        if let Ok(sub_entries) = std::fs::read_dir(&path) {
            let mut hash_children: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();
            for sub in sub_entries.flatten() {
                let spath = sub.path();
                let Ok(smeta) = std::fs::symlink_metadata(&spath) else {
                    continue;
                };
                if smeta.file_type().is_symlink() || !smeta.is_dir() || smeta.uid() != current_uid {
                    continue;
                }
                if spath
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_16_hex)
                {
                    let sstat = dir_stat_owned(&spath, current_uid);
                    hash_children.push((spath, sstat.newest.or_else(|| smeta.modified().ok())));
                }
            }
            if hash_children.len() > 1 {
                hash_children.sort_by_key(|a| std::cmp::Reverse(a.1));
                for (old_sub, _) in hash_children.iter().skip(1) {
                    if let Some(bytes) =
                        remove_dir_checked(old_sub, recent_idle_age, current_uid, apply)
                    {
                        reclaimed = reclaimed.saturating_add(bytes);
                        stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                        stats.removed_build_entries += 1;
                    }
                }
            }
        }
    }

    for (_, mut list) in classic_by_crate {
        if list.len() <= 1 {
            continue;
        }
        list.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (old_dir, _) in list.iter().skip(1) {
            if let Some(bytes) = remove_dir_checked(old_dir, recent_idle_age, current_uid, apply) {
                reclaimed = reclaimed.saturating_add(bytes);
                stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                stats.removed_build_entries += 1;
            }
        }
    }
    reclaimed
}

fn prune_deps_dir(
    deps_dir: &Path,
    recent_idle_age: Duration,
    current_uid: u32,
    apply: bool,
    stats: &mut GcStats,
) -> u64 {
    let Ok(entries) = std::fs::read_dir(deps_dir) else {
        return 0;
    };
    let mut reclaimed = 0u64;
    let mut by_stem: BTreeMap<String, Vec<(PathBuf, Option<SystemTime>)>> = BTreeMap::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != current_uid {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Only prune superseded hashed executables (`<stem>-<16hex>`, no extension),
        // preserving `.rlib`, `.rmeta`, `.so`, `.a`, and `build_script_*`.
        if name.contains('.') {
            continue;
        }
        let Some((stem, suffix)) = name.rsplit_once('-') else {
            continue;
        };
        if stem.is_empty()
            || !is_16_hex(suffix)
            || stem.starts_with("build_script_")
            || stem.starts_with("build-script-")
        {
            continue;
        }
        by_stem
            .entry(stem.to_string())
            .or_default()
            .push((path, meta.modified().ok()));
    }

    for (_, mut list) in by_stem {
        if list.len() <= 1 {
            continue;
        }
        list.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (old_exe, _) in list.iter().skip(1) {
            if let Some(bytes) = remove_file_checked(old_exe, recent_idle_age, current_uid, apply) {
                reclaimed = reclaimed.saturating_add(bytes);
                stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                stats.removed_deps_files += 1;
                let dep_info = PathBuf::from(format!("{}.d", old_exe.display()));
                if let Some(dbytes) =
                    remove_file_checked(&dep_info, recent_idle_age, current_uid, apply)
                {
                    reclaimed = reclaimed.saturating_add(dbytes);
                    stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(dbytes);
                    stats.removed_deps_files += 1;
                }
            }
        }
    }
    reclaimed
}

fn lane_profile_dirs(lane_dir: &Path, current_uid: u32) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    let Ok(entries) = std::fs::read_dir(lane_dir) else {
        return profiles;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != current_uid {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(name, "debug" | "release")
            || path.join("incremental").is_dir()
            || path.join("build").is_dir()
            || path.join("deps").is_dir()
        {
            profiles.push(path);
        }
    }
    profiles
}

struct SurvivingLane {
    path: PathBuf,
    bytes: u64,
    newest: Option<SystemTime>,
    idle_enough: bool,
    is_aux_lane: bool,
}

fn is_auxiliary_cargo_lane(lane_name: &str) -> bool {
    lane_name.contains(".lane-")
}

/// Garbage-collects `state_dir/cargo-targets/` safely:
/// 1. Removes orphan lanes whose recorded `.tctx-lane-origin` no longer exists or is unregistered,
///    plus legacy lanes without an active root hash older than `stale_lane_max_age`.
/// 2. Prunes superseded `incremental/` crate hashes & `s-*` sessions, `build/` duplicate hashes,
///    `deps/` superseded test executables, and stale `tmp/` / `flycheck*` directories.
/// 3. Enforces a hard total disk budget (`max_total_bytes`) by evicting oldest idle lanes'
///    `incremental/` caches first, then oldest idle lanes completely if still over budget.
///
/// Active lanes (holding a Cargo lock or modified within `recent_idle_age`) are never disrupted.
pub fn gc_cargo_targets_dir(
    registered_roots: &[PathBuf],
    recent_idle_age: Duration,
    stale_lane_max_age: Duration,
    max_total_bytes: u64,
    apply: bool,
) -> Result<serde_json::Value> {
    let targets_dir = catalog::state_dir()?.join("cargo-targets");
    gc_cargo_targets_in_dir(
        &targets_dir,
        registered_roots,
        recent_idle_age,
        stale_lane_max_age,
        max_total_bytes,
        apply,
    )
}

pub fn gc_cargo_targets_in_dir(
    targets_dir: &Path,
    registered_roots: &[PathBuf],
    recent_idle_age: Duration,
    stale_lane_max_age: Duration,
    max_total_bytes: u64,
    apply: bool,
) -> Result<serde_json::Value> {
    if !targets_dir.exists() {
        return Ok(serde_json::json!({
            "applied": apply,
            "max_total_bytes": max_total_bytes,
            "removed_lanes": 0,
            "removed_orphan_lanes": 0,
            "removed_incremental_entries": 0,
            "removed_build_entries": 0,
            "removed_deps_files": 0,
            "removed_temp_entries": 0,
            "budget_evicted_entries": 0,
            "skipped_active_lanes": 0,
            "reclaimed_bytes": 0,
            "remaining_lanes": 0,
            "remaining_bytes": 0,
        }));
    }

    let current_uid = unsafe { libc::geteuid() };
    let mut existing_roots: Vec<PathBuf> = Vec::with_capacity(registered_roots.len());
    let mut active_hashes: HashSet<String> = HashSet::with_capacity(registered_roots.len());
    for root in registered_roots {
        if root.exists() {
            let canon = root.canonicalize().unwrap_or_else(|_| root.clone());
            active_hashes.insert(sha256_hex(canon.as_os_str().as_encoded_bytes()));
            existing_roots.push(canon);
        }
    }

    let mut stats = GcStats::default();
    let mut surviving: Vec<SurvivingLane> = Vec::new();

    let targets_dir = targets_dir.to_path_buf();
    for entry in std::fs::read_dir(&targets_dir)?.flatten() {
        let lane_dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&lane_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != current_uid {
            continue;
        }
        let Some(lane_name) = lane_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(lane_root_hash) = parse_cargo_lane_root_hash(lane_name) else {
            continue;
        };

        let is_aux_lane = is_auxiliary_cargo_lane(lane_name);
        if lane_has_active_cargo_lock(&lane_dir, current_uid) {
            let stat = dir_stat_owned(&lane_dir, current_uid);
            stats.skipped_active_lanes += 1;
            surviving.push(SurvivingLane {
                path: lane_dir,
                bytes: stat.bytes,
                newest: stat.newest.or_else(|| meta.modified().ok()),
                idle_enough: false,
                is_aux_lane,
            });
            continue;
        }

        let initial_stat = dir_stat_owned(&lane_dir, current_uid);
        let initial_newest = initial_stat.newest.or_else(|| meta.modified().ok());
        let idle_enough = is_older_than(initial_newest, recent_idle_age);

        // Phase 1: Orphan or long-stale unowned lane removal
        let origin = read_lane_origin(&lane_dir, current_uid);
        let is_orphan_origin = origin.as_ref().is_some_and(|orig| {
            !orig.exists()
                || !existing_roots
                    .iter()
                    .any(|reg| orig == reg || orig.starts_with(reg))
        });
        let is_stale_legacy = origin.is_none()
            && !active_hashes.contains(lane_root_hash)
            && is_older_than(initial_newest, stale_lane_max_age);

        if (is_orphan_origin || is_stale_legacy)
            && idle_enough
            && let Some(bytes) =
                remove_dir_checked(&lane_dir, recent_idle_age, current_uid, apply)
        {
            stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
            stats.removed_lanes += 1;
            stats.removed_orphan_lanes += 1;
            continue;
        }

        // Phase 2: In-lane hygiene (`tmp/`, `flycheck*`, `incremental/`, `build/`, `deps/`)
        let mut lane_reclaimed = 0u64;
        if let Ok(top_entries) = std::fs::read_dir(&lane_dir) {
            for top in top_entries.flatten() {
                let tpath = top.path();
                let Some(tname) = tpath.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if (tname == "tmp" || tname.starts_with("flycheck"))
                    && let Some(bytes) =
                        remove_dir_checked(&tpath, recent_idle_age, current_uid, apply)
                {
                    lane_reclaimed = lane_reclaimed.saturating_add(bytes);
                    stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(bytes);
                    stats.removed_temp_entries += 1;
                }
            }
        }

        for profile_dir in lane_profile_dirs(&lane_dir, current_uid) {
            let inc_dir = profile_dir.join("incremental");
            if inc_dir.is_dir() {
                lane_reclaimed = lane_reclaimed.saturating_add(prune_incremental_dir(
                    &inc_dir,
                    recent_idle_age,
                    current_uid,
                    apply,
                    &mut stats,
                ));
            }
            let build_dir = profile_dir.join("build");
            if build_dir.is_dir() {
                lane_reclaimed = lane_reclaimed.saturating_add(prune_build_dir(
                    &build_dir,
                    recent_idle_age,
                    current_uid,
                    apply,
                    &mut stats,
                ));
            }
            let deps_dir = profile_dir.join("deps");
            if deps_dir.is_dir() {
                lane_reclaimed = lane_reclaimed.saturating_add(prune_deps_dir(
                    &deps_dir,
                    recent_idle_age,
                    current_uid,
                    apply,
                    &mut stats,
                ));
            }
        }

        let remaining_bytes = if apply {
            dir_stat_owned(&lane_dir, current_uid).bytes
        } else {
            initial_stat.bytes.saturating_sub(lane_reclaimed)
        };
        surviving.push(SurvivingLane {
            path: lane_dir,
            bytes: remaining_bytes,
            newest: initial_newest,
            idle_enough,
            is_aux_lane,
        });
    }

    // Phase 3: Enforce hard total disk budget across lanes (evict auxiliary `.lane-N` overflow
    // lanes before primary workspace lanes, oldest idle first within each tier).
    let mut total_bytes: u64 = surviving.iter().map(|l| l.bytes).sum();
    if total_bytes > max_total_bytes {
        surviving.sort_by_key(|a| (!a.is_aux_lane, std::cmp::Reverse(elapsed_since(a.newest))));

        // Pass 3a: Evict `incremental/` directories from oldest idle lanes first (preserves `.rlib`s).
        for lane in &mut surviving {
            if total_bytes <= max_total_bytes {
                break;
            }
            if !lane.idle_enough || lane_has_active_cargo_lock(&lane.path, current_uid) {
                continue;
            }
            for profile_dir in lane_profile_dirs(&lane.path, current_uid) {
                if total_bytes <= max_total_bytes {
                    break;
                }
                let inc_dir = profile_dir.join("incremental");
                // Lane idle status was verified before Phase 2 mutated directory mtimes;
                // use Duration::ZERO here (still guarded by `lane_has_active_cargo_lock`).
                if let Some(bytes) = remove_dir_checked(&inc_dir, Duration::ZERO, current_uid, apply)
                {
                    let deducted = bytes.min(lane.bytes);
                    lane.bytes = lane.bytes.saturating_sub(deducted);
                    total_bytes = total_bytes.saturating_sub(deducted);
                    stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(deducted);
                    stats.budget_evicted_entries += 1;
                }
            }
        }

        // Pass 3b: If idle lanes alone still exceed `max_total_bytes`, evict oldest idle lanes
        // completely (so one temporarily locked build never wipes warm `.rlib` caches of other repos).
        let mut idle_bytes: u64 = surviving
            .iter()
            .filter(|l| l.idle_enough)
            .map(|l| l.bytes)
            .sum();
        let mut kept: Vec<SurvivingLane> = Vec::with_capacity(surviving.len());
        for lane in surviving {
            if idle_bytes > max_total_bytes
                && lane.idle_enough
                && !lane_has_active_cargo_lock(&lane.path, current_uid)
                && remove_dir_checked(&lane.path, Duration::ZERO, current_uid, apply).is_some()
            {
                let deducted = lane.bytes;
                idle_bytes = idle_bytes.saturating_sub(deducted);
                stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(deducted);
                stats.removed_lanes += 1;
                stats.budget_evicted_entries += 1;
                continue;
            }
            kept.push(lane);
        }
        surviving = kept;
    }

    let remaining_bytes: u64 = surviving.iter().map(|l| l.bytes).sum();
    Ok(serde_json::json!({
        "applied": apply,
        "max_total_bytes": max_total_bytes,
        "removed_lanes": stats.removed_lanes,
        "removed_orphan_lanes": stats.removed_orphan_lanes,
        "removed_incremental_entries": stats.removed_incremental_entries,
        "removed_build_entries": stats.removed_build_entries,
        "removed_deps_files": stats.removed_deps_files,
        "removed_temp_entries": stats.removed_temp_entries,
        "budget_evicted_entries": stats.budget_evicted_entries,
        "skipped_active_lanes": stats.skipped_active_lanes,
        "reclaimed_bytes": stats.reclaimed_bytes,
        "remaining_lanes": surviving.len(),
        "remaining_bytes": remaining_bytes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn gc_cargo_targets_prunes_orphan_lanes_and_duplicate_incremental_build_deps() {
        let state = tempfile::tempdir().unwrap();
        let active_repo = tempfile::tempdir().unwrap();
        let deleted_repo = state.path().join("deleted-worktree");

        let targets = state.path().join("cargo-targets");
        let active_hash = sha256_hex(
            active_repo
                .path()
                .canonicalize()
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        );
        let orphan_hash = sha256_hex(deleted_repo.as_os_str().as_encoded_bytes());
        let active_lane = targets.join(&active_hash);
        let orphan_lane = targets.join(&orphan_hash);

        record_cargo_target_lane_origin(&active_lane, active_repo.path());
        record_cargo_target_lane_origin(&orphan_lane, &deleted_repo);
        std::fs::create_dir_all(orphan_lane.join("debug/incremental")).unwrap();
        std::fs::write(orphan_lane.join("debug/incremental/blob.bin"), vec![1u8; 4096]).unwrap();

        // Superseded incremental crate hashes + old s-* session + crashed -working dir
        let inc_old = active_lane.join("debug/incremental/my_crate-111111aaaa/s-old-1");
        let inc_new_old_sess = active_lane.join("debug/incremental/my_crate-222222bbbb/s-old-2");
        let inc_new_working = active_lane.join("debug/incremental/my_crate-222222bbbb/s-crash-working");
        let inc_new_live_sess = active_lane.join("debug/incremental/my_crate-222222bbbb/s-live-3");
        std::fs::create_dir_all(&inc_old).unwrap();
        std::fs::write(inc_old.join("dep-graph.bin"), vec![2u8; 2048]).unwrap();
        thread::sleep(Duration::from_millis(20));
        std::fs::create_dir_all(&inc_new_old_sess).unwrap();
        std::fs::write(inc_new_old_sess.join("dep-graph.bin"), vec![3u8; 1024]).unwrap();
        std::fs::create_dir_all(&inc_new_working).unwrap();
        std::fs::write(inc_new_working.join("tmp.bin"), vec![4u8; 512]).unwrap();
        thread::sleep(Duration::from_millis(20));
        std::fs::create_dir_all(&inc_new_live_sess).unwrap();
        std::fs::write(inc_new_live_sess.join("dep-graph.bin"), vec![5u8; 256]).unwrap();

        // Duplicate build/ hashes (classic layout)
        let build_old = active_lane.join("debug/build/serde-0000000000000001");
        let build_new = active_lane.join("debug/build/serde-0000000000000002");
        std::fs::create_dir_all(&build_old).unwrap();
        std::fs::write(build_old.join("out.bin"), vec![6u8; 1024]).unwrap();
        thread::sleep(Duration::from_millis(20));
        std::fs::create_dir_all(&build_new).unwrap();
        std::fs::write(build_new.join("out.bin"), vec![7u8; 256]).unwrap();

        // Superseded test executable in deps/ + preserved .rlib
        let deps = active_lane.join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let old_exe = deps.join("unit_tests-0000000000000001");
        let old_exe_d = deps.join("unit_tests-0000000000000001.d");
        let new_exe = deps.join("unit_tests-0000000000000002");
        let rlib = deps.join("libmy_crate-0000000000000001.rlib");
        std::fs::write(&old_exe, vec![8u8; 2048]).unwrap();
        std::fs::write(&old_exe_d, b"dep").unwrap();
        std::fs::write(&rlib, vec![9u8; 512]).unwrap();
        thread::sleep(Duration::from_millis(20));
        std::fs::write(&new_exe, vec![10u8; 512]).unwrap();

        // Dry run removes nothing on disk
        let dry = gc_cargo_targets_in_dir(
            &targets,
            &[active_repo.path().to_path_buf()],
            Duration::ZERO,
            Duration::from_secs(3600),
            1024 * 1024,
            false,
        )
        .unwrap();
        assert_eq!(dry["applied"], false);
        assert_eq!(dry["removed_orphan_lanes"], 1);
        assert!(orphan_lane.exists());

        // Apply removes orphan + superseded artifacts while preserving newest session, build, exe, and rlib
        let applied = gc_cargo_targets_in_dir(
            &targets,
            &[active_repo.path().to_path_buf()],
            Duration::ZERO,
            Duration::from_secs(3600),
            1024 * 1024,
            true,
        )
        .unwrap();
        assert_eq!(applied["applied"], true);
        assert_eq!(applied["removed_orphan_lanes"], 1);
        assert_eq!(applied["removed_incremental_entries"], 3);
        assert_eq!(applied["removed_build_entries"], 1);
        assert_eq!(applied["removed_deps_files"], 2);
        assert!(!orphan_lane.exists());
        assert!(!inc_old.exists());
        assert!(!inc_new_old_sess.exists());
        assert!(!inc_new_working.exists());
        assert!(inc_new_live_sess.exists());
        assert!(!build_old.exists());
        assert!(build_new.exists());
        assert!(!old_exe.exists());
        assert!(!old_exe_d.exists());
        assert!(new_exe.exists());
        assert!(rlib.exists());
    }

    #[test]
    fn gc_cargo_targets_enforces_hard_byte_budget_and_skips_locked_lanes() {
        let state = tempfile::tempdir().unwrap();
        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        let targets = state.path().join("cargo-targets");

        let lane_a = targets.join(sha256_hex(
            repo_a.path().canonicalize().unwrap().as_os_str().as_encoded_bytes(),
        ));
        let lane_b = targets.join(sha256_hex(
            repo_b.path().canonicalize().unwrap().as_os_str().as_encoded_bytes(),
        ));
        record_cargo_target_lane_origin(&lane_a, repo_a.path());
        record_cargo_target_lane_origin(&lane_b, repo_b.path());

        std::fs::create_dir_all(lane_a.join("debug/incremental/c-111111aaaa/s-1")).unwrap();
        std::fs::write(lane_a.join("debug/incremental/c-111111aaaa/s-1/big.bin"), vec![1u8; 8192]).unwrap();
        std::fs::create_dir_all(lane_a.join("debug/deps")).unwrap();
        std::fs::write(lane_a.join("debug/deps/liba.rlib"), vec![2u8; 512]).unwrap();

        thread::sleep(Duration::from_millis(20));
        std::fs::create_dir_all(lane_b.join("debug/incremental/c-222222bbbb/s-1")).unwrap();
        std::fs::write(lane_b.join("debug/incremental/c-222222bbbb/s-1/big.bin"), vec![3u8; 8192]).unwrap();

        // Hold an active Cargo lock on lane_b so GC must not touch it
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lane_b.join("debug/.cargo-lock"))
            .unwrap();
        lock_file.lock_exclusive().unwrap();

        // Budget of 9 KiB forces lane_a's incremental dir to be evicted while keeping lane_a's rlib and skipping locked lane_b
        let dry = gc_cargo_targets_in_dir(
            &targets,
            &[repo_a.path().to_path_buf(), repo_b.path().to_path_buf()],
            Duration::ZERO,
            Duration::from_secs(3600),
            9 * 1024,
            false,
        )
        .unwrap();
        let dry_reclaimed = dry["reclaimed_bytes"].as_u64().unwrap_or(0);
        let dry_remaining = dry["remaining_bytes"].as_u64().unwrap_or(0);
        assert!(
            dry_reclaimed <= 16_384 + 1024 && dry_remaining >= 8192,
            "dry-run reclaimed bytes must never exceed actual disk usage: {dry}"
        );

        let res = gc_cargo_targets_in_dir(
            &targets,
            &[repo_a.path().to_path_buf(), repo_b.path().to_path_buf()],
            Duration::ZERO,
            Duration::from_secs(3600),
            9 * 1024,
            true,
        )
        .unwrap();
        assert_eq!(res["skipped_active_lanes"], 1);
        assert!(res["budget_evicted_entries"].as_u64().unwrap_or(0) >= 1);
        assert!(!lane_a.join("debug/incremental").exists());
        assert!(lane_a.join("debug/deps/liba.rlib").exists());
        assert!(lane_b.join("debug/incremental/c-222222bbbb/s-1/big.bin").exists());
    }

    #[test]
    fn parse_cargo_lane_root_hash_accepts_base_and_overflow_sccache_lanes() {
        let h = "a".repeat(64);
        assert_eq!(parse_cargo_lane_root_hash(&h), Some(h.as_str()));
        assert_eq!(
            parse_cargo_lane_root_hash(&format!("{h}.lane-1")),
            Some(h.as_str())
        );
        assert_eq!(
            parse_cargo_lane_root_hash(&format!("{h}.lane-2.sccache")),
            Some(h.as_str())
        );
        assert_eq!(parse_cargo_lane_root_hash(&format!("{h}.unknown")), None);
        assert_eq!(parse_cargo_lane_root_hash("short.lane-1"), None);
    }

    #[test]
    fn gc_cargo_targets_evicts_auxiliary_overflow_lanes_before_primary_lanes() {
        let state = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let targets = state.path().join("cargo-targets");
        let h = sha256_hex(
            repo.path()
                .canonicalize()
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        );
        let primary = targets.join(&h);
        let aux = targets.join(format!("{h}.lane-1.sccache"));
        record_cargo_target_lane_origin(&primary, repo.path());
        record_cargo_target_lane_origin(&aux, repo.path());

        std::fs::create_dir_all(primary.join("debug/deps")).unwrap();
        std::fs::write(primary.join("debug/deps/libprimary.rlib"), vec![1u8; 8192]).unwrap();
        thread::sleep(Duration::from_millis(20));
        // Aux lane is NEWER than primary, yet must still be evicted first under budget pressure
        std::fs::create_dir_all(aux.join("debug/deps")).unwrap();
        std::fs::write(aux.join("debug/deps/libaux.rlib"), vec![2u8; 8192]).unwrap();

        let res = gc_cargo_targets_in_dir(
            &targets,
            &[repo.path().to_path_buf()],
            Duration::ZERO,
            Duration::from_secs(3600),
            10 * 1024,
            true,
        )
        .unwrap();
        assert_eq!(res["removed_lanes"], 1);
        assert!(!aux.exists(), "overflow aux lane must be evicted first");
        assert!(
            primary.join("debug/deps/libprimary.rlib").exists(),
            "primary lane must survive when evicting aux lane restores budget"
        );
    }

    #[test]
    fn adaptive_cargo_targets_budget_scales_with_active_roots_and_respects_bounds() {
        if std::env::var_os("TCTX_MAX_CARGO_TARGETS_BYTES").is_none()
            && std::env::var_os("TCTX_MAX_CARGO_TARGETS_MB").is_none()
        {
            assert_eq!(
                configured_cargo_targets_max_bytes_for_roots(1),
                16 * 1024 * 1024 * 1024
            );
            assert_eq!(
                configured_cargo_targets_max_bytes_for_roots(3),
                24 * 1024 * 1024 * 1024
            );
            assert_eq!(
                configured_cargo_targets_max_bytes_for_roots(10),
                32 * 1024 * 1024 * 1024
            );
        }
    }
}
