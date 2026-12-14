use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;
use super::*;

pub(super) const SNAPSHOT_BIN_MAGIC: &[u8; 8] = b"TCTXBIN1";
pub(super) const SNAPSHOT_BIN_MAGIC_V2: &[u8; 8] = b"TCTXBIN2";
pub(super) const WAL_COMPACT_THRESHOLD_BYTES: u64 = 1024 * 1024;
pub(super) const WAL_COMPACT_NO_SNAPSHOT_BYTES: u64 = 512 * 1024;

pub(super) enum SnapshotDecodeOutcome {
    Fresh,
    Loaded {
        cache: Box<RootCache>,
        from_legacy_json: bool,
    },
    Corrupt,
}

#[derive(Serialize)]
struct CompactRootCacheRef<'a> {
    schema: u32,
    root: &'a Path,
    latest_keys: BTreeMap<&'a str, String>,
    latest_only: BTreeMap<&'a str, &'a CachedTestRecord>,
    history_by_key: &'a BTreeMap<String, CachedTestRecord>,
    total_saved_ms: u64,
    total_cache_hits: u64,
    total_delta_runs: u64,
    total_background_runs: u64,
    quarantined_keys: &'a BTreeSet<String>,
    persistence_error: &'a Option<String>,
    invocation_patterns: &'a BTreeMap<String, InvocationPattern>,
    wal_sequence: u64,
    last_reset_seq: u64,
    last_file_invalidation_seq: &'a BTreeMap<String, u64>,
}

#[derive(Deserialize)]
struct CompactRootCacheOwned {
    schema: u32,
    root: PathBuf,
    latest_keys: BTreeMap<String, String>,
    latest_only: BTreeMap<String, CachedTestRecord>,
    history_by_key: BTreeMap<String, CachedTestRecord>,
    total_saved_ms: u64,
    total_cache_hits: u64,
    total_delta_runs: u64,
    total_background_runs: u64,
    quarantined_keys: BTreeSet<String>,
    persistence_error: Option<String>,
    invocation_patterns: BTreeMap<String, InvocationPattern>,
    wal_sequence: u64,
    last_reset_seq: u64,
    last_file_invalidation_seq: BTreeMap<String, u64>,
}

impl CompactRootCacheOwned {
    fn try_into_root_cache(self) -> Option<RootCache> {
        let mut latest_by_file = self.latest_only;
        for (tf, hist_key) in self.latest_keys {
            if latest_by_file.contains_key(&tf) {
                return None;
            }
            let rec = self.history_by_key.get(&hist_key)?;
            latest_by_file.insert(tf, rec.clone());
        }
        let mut cache = RootCache::new(self.root);
        cache.schema = self.schema;
        cache.latest_by_file = latest_by_file;
        cache.history_by_key = self.history_by_key;
        cache.total_saved_ms = self.total_saved_ms;
        cache.total_cache_hits = self.total_cache_hits;
        cache.total_delta_runs = self.total_delta_runs;
        cache.total_background_runs = self.total_background_runs;
        cache.quarantined_keys = self.quarantined_keys;
        cache.persistence_error = self.persistence_error;
        cache.invocation_patterns = self.invocation_patterns;
        cache.wal_sequence = self.wal_sequence;
        cache.last_reset_seq = self.last_reset_seq;
        cache.last_file_invalidation_seq = self.last_file_invalidation_seq;
        Some(cache)
    }
}

/// Decides whether a durable WAL flush should compact into a binary `TCTXBIN1` snapshot:
/// - Always compact when a legacy JSON snapshot was loaded and awaits binary migration,
/// - Compact at 512 KiB when no snapshot exists on disk yet,
/// - Otherwise compact at 1 MiB (halving WAL replay overhead vs the prior 2-4 MiB threshold).
pub(super) fn should_compact_snapshot(
    wal_bytes: u64,
    has_snapshot: bool,
    needs_binary_migration: bool,
) -> bool {
    if needs_binary_migration {
        return true;
    }
    let threshold = if has_snapshot {
        WAL_COMPACT_THRESHOLD_BYTES
    } else {
        WAL_COMPACT_NO_SNAPSHOT_BYTES
    };
    wal_bytes > threshold
}

/// Decodes `TCTXBIN2` (compact deduplicated varint), legacy `TCTXBIN1` (auto-migrated to v2),
/// or legacy JSON snapshots, failing closed (`Corrupt`) on truncation, root mismatch, or decode
/// errors, and returning `Fresh` cleanly on an explicit schema version bump.
pub(super) fn decode_snapshot_bytes(root: &Path, bytes: &[u8]) -> SnapshotDecodeOutcome {
    if bytes.is_empty() {
        return SnapshotDecodeOutcome::Corrupt;
    }
    if bytes.starts_with(SNAPSHOT_BIN_MAGIC_V2) {
        if bytes.len() < 12 {
            return SnapshotDecodeOutcome::Corrupt;
        }
        let hdr_schema = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if hdr_schema != current_cache_schema() {
            return SnapshotDecodeOutcome::Fresh;
        }
        use bincode::Options;
        let bincode_opts = bincode::DefaultOptions::new()
            .with_varint_encoding()
            .reject_trailing_bytes();
        match bincode_opts.deserialize::<CompactRootCacheOwned>(&bytes[12..]) {
            Ok(parsed) => {
                if parsed.schema != current_cache_schema() {
                    SnapshotDecodeOutcome::Fresh
                } else if parsed.root == root {
                    match parsed.try_into_root_cache() {
                        Some(cache) => SnapshotDecodeOutcome::Loaded {
                            cache: Box::new(cache),
                            from_legacy_json: false,
                        },
                        None => SnapshotDecodeOutcome::Corrupt,
                    }
                } else {
                    SnapshotDecodeOutcome::Corrupt
                }
            }
            Err(_) => SnapshotDecodeOutcome::Corrupt,
        }
    } else if bytes.starts_with(SNAPSHOT_BIN_MAGIC) {
        if bytes.len() < 12 {
            return SnapshotDecodeOutcome::Corrupt;
        }
        let hdr_schema = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if hdr_schema != current_cache_schema() {
            return SnapshotDecodeOutcome::Fresh;
        }
        use bincode::Options;
        let bincode_opts = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .reject_trailing_bytes();
        match bincode_opts.deserialize::<RootCache>(&bytes[12..]) {
            Ok(parsed) => {
                if parsed.schema != current_cache_schema() {
                    SnapshotDecodeOutcome::Fresh
                } else if parsed.root == root {
                    SnapshotDecodeOutcome::Loaded {
                        cache: Box::new(parsed),
                        from_legacy_json: true,
                    }
                } else {
                    SnapshotDecodeOutcome::Corrupt
                }
            }
            Err(_) => SnapshotDecodeOutcome::Corrupt,
        }
    } else if let Ok(parsed) = serde_json::from_slice::<RootCache>(bytes) {
        if parsed.schema != current_cache_schema() {
            SnapshotDecodeOutcome::Fresh
        } else if parsed.root == root {
            SnapshotDecodeOutcome::Loaded {
                cache: Box::new(parsed),
                from_legacy_json: true,
            }
        } else {
            SnapshotDecodeOutcome::Corrupt
        }
    } else {
        SnapshotDecodeOutcome::Corrupt
    }
}

/// Atomically writes `cache` as a schema-headered `TCTXBIN1` binary snapshot using
/// `O_NOFOLLOW`, `0o600` permissions, size-cap enforcement, `sync_all`, and atomic rename.
pub(super) fn write_binary_snapshot_atomic(
    cache: &RootCache,
    path: &Path,
    max_snapshot_bytes: u64,
) -> Result<()> {
    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    struct TempGuard(Option<PathBuf>);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let mut tmp_guard = TempGuard(Some(tmp_path.clone()));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)?;
    let mut latest_keys: BTreeMap<&str, String> = BTreeMap::new();
    let mut latest_only: BTreeMap<&str, &CachedTestRecord> = BTreeMap::new();
    for (tf, rec) in &cache.latest_by_file {
        let hkey = RootCache::key(&rec.test_file, &rec.dep_hash);
        if cache.history_by_key.get(&hkey) == Some(rec) {
            latest_keys.insert(tf.as_str(), hkey);
        } else {
            latest_only.insert(tf.as_str(), rec);
        }
    }
    let compact = CompactRootCacheRef {
        schema: cache.schema,
        root: cache.root.as_path(),
        latest_keys,
        latest_only,
        history_by_key: &cache.history_by_key,
        total_saved_ms: cache.total_saved_ms,
        total_cache_hits: cache.total_cache_hits,
        total_delta_runs: cache.total_delta_runs,
        total_background_runs: cache.total_background_runs,
        quarantined_keys: &cache.quarantined_keys,
        persistence_error: &cache.persistence_error,
        invocation_patterns: &cache.invocation_patterns,
        wal_sequence: cache.wal_sequence,
        last_reset_seq: cache.last_reset_seq,
        last_file_invalidation_seq: &cache.last_file_invalidation_seq,
    };
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    writer.write_all(SNAPSHOT_BIN_MAGIC_V2)?;
    writer.write_all(&current_cache_schema().to_le_bytes())?;
    use bincode::Options;
    bincode::DefaultOptions::new()
        .with_varint_encoding()
        .serialize_into(&mut writer, &compact)
        .map_err(|e| crate::invalid(format!("CACHE_SNAPSHOT_ENCODE_ERROR: {e}")))?;
    writer.flush()?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;
    let written_len = file.metadata()?.len();
    if written_len > max_snapshot_bytes {
        return Err(crate::invalid(format!(
            "CACHE_SNAPSHOT_WRITE_OVERSIZE: {written_len} > {max_snapshot_bytes}"
        ))
        .into());
    }
    file.sync_all()?;
    std::fs::rename(&tmp_path, path)?;
    tmp_guard.0 = None;
    Ok(())
}

pub(super) fn gc_cache_dir_with_uid(
    registered_roots: &[PathBuf],
    orphan_min_age: Duration,
    apply: bool,
    current_uid: u32,
) -> Result<serde_json::Value> {
    let cache_dir = catalog::cache_dir()?;
    if !cache_dir.exists() {
        return Ok(serde_json::json!({
            "applied": apply,
            "removed_files": 0,
            "reclaimed_bytes": 0,
            "removed_legacy_files": 0,
            "removed_orphan_files": 0,
        }));
    }
    let mut active_hashes: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(registered_roots.len());
    for root in registered_roots {
        if root.exists() {
            active_hashes.insert(sha256_hex(root.as_os_str().as_encoded_bytes()));
        }
    }
    let active_wal_suffix = format!(".v{}.wal.jsonl", current_cache_schema());
    let active_ast_suffix = format!(".v{}.ast.bin", crate::ast_graph::AST_SNAPSHOT_SCHEMA);
    let mut removed_files = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut removed_legacy_files = 0usize;
    let mut removed_orphan_files = 0usize;
    let mut candidate_orphan_hashes = BTreeSet::new();

    for entry in std::fs::read_dir(&cache_dir)?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() || meta.uid() != current_uid {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .unwrap_or(Duration::ZERO);

        if name.contains(".tmp.") && age >= Duration::from_secs(60) {
            reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
            removed_files += 1;
            removed_legacy_files += 1;
            if apply {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }

        if name.ends_with(".wal.jsonl") && !name.ends_with(&active_wal_suffix) {
            reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
            removed_files += 1;
            removed_legacy_files += 1;
            if apply {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }

        if name.ends_with(".ast.bin") && !name.ends_with(&active_ast_suffix) {
            reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
            removed_files += 1;
            removed_legacy_files += 1;
            if apply {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }

        let Some((hash, rest)) = name.split_once('.') else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }

        if active_hashes.contains(hash) {
            if rest == "json"
                && let Ok(mut f) = std::fs::File::open(&path)
            {
                let mut head = vec![0u8; 512];
                if let Ok(n) = f.read(&mut head) {
                    let is_stale_schema = if n >= 12
                        && (head[..8] == SNAPSHOT_BIN_MAGIC_V2[..]
                            || head[..8] == SNAPSHOT_BIN_MAGIC[..])
                    {
                        let hdr_schema =
                            u32::from_le_bytes([head[8], head[9], head[10], head[11]]);
                        hdr_schema != current_cache_schema()
                    } else {
                        let prefix = String::from_utf8_lossy(&head[..n]);
                        let current_tag = format!("\"schema\":{}", current_cache_schema());
                        let current_tag_sp = format!("\"schema\": {}", current_cache_schema());
                        prefix.contains("\"schema\"")
                            && !prefix.contains(&current_tag)
                            && !prefix.contains(&current_tag_sp)
                    };
                    if is_stale_schema {
                        let lock_path = cache_dir.join(format!("{hash}.lock"));
                        let lock_ok = std::fs::OpenOptions::new()
                            .create(true)
                            .read(true)
                            .write(true)
                            .truncate(false)
                            .mode(0o600)
                            .open(&lock_path)
                            .ok()
                            .and_then(|lf| lf.try_lock_exclusive().ok().map(|()| lf));
                        if lock_ok.is_some() {
                            reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
                            removed_files += 1;
                            removed_legacy_files += 1;
                            if apply {
                                let _ = std::fs::remove_file(&path);
                            }
                        }
                    }
                }
            }
            continue;
        }

        if age >= orphan_min_age {
            candidate_orphan_hashes.insert(hash.to_string());
        }
    }

    for hash in candidate_orphan_hashes {
        let wal_file = cache_dir.join(format!("{hash}{active_wal_suffix}"));
        let ast_file = cache_dir.join(format!("{hash}{active_ast_suffix}"));
        let json_file = cache_dir.join(format!("{hash}.json"));
        let lock_file = cache_dir.join(format!("{hash}.lock"));
        let lock_guard = match std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_file)
        {
            Ok(lf) => {
                if lf.try_lock_exclusive().is_err() {
                    continue;
                }
                lf
            }
            Err(_) => continue,
        };
        let recent_sibling = [&wal_file, &ast_file, &json_file].iter().any(|p| {
            std::fs::symlink_metadata(p)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age < orphan_min_age)
        });
        if recent_sibling {
            drop(lock_guard);
            continue;
        }
        for target in [&wal_file, &ast_file, &json_file] {
            if let Ok(meta) = std::fs::symlink_metadata(target)
                && meta.is_file()
                && !meta.file_type().is_symlink()
                && meta.uid() == current_uid
            {
                reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
                removed_files += 1;
                removed_orphan_files += 1;
                if apply {
                    let _ = std::fs::remove_file(target);
                }
            }
        }
        drop(lock_guard);
    }

    Ok(serde_json::json!({
        "applied": apply,
        "removed_files": removed_files,
        "reclaimed_bytes": reclaimed_bytes,
        "removed_legacy_files": removed_legacy_files,
        "removed_orphan_files": removed_orphan_files,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_snapshot_roundtrips_and_detects_legacy_json_migration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let snap_path = dir.path().join("snap.json");
        let cache = RootCache::new(root.clone());

        let mut cache = cache;
        let rec = CachedTestRecord {
            test_file: "tests/test_a.py".to_string(),
            dep_hash: "a".repeat(64),
            outcome: TestOutcome::Passed,
            passed: 3,
            failed: 0,
            skipped: 0,
            errors: 0,
            duration_ms: 42,
            failed_nodeids: Vec::new(),
            output_snippet: "3 passed".to_string(),
            updated_unix_ms: 1_700_000_000_000,
            source: "foreground".to_string(),
            environment_hash: "env".to_string(),
            tctx_version: "0.1.8".to_string(),
            runner_mode: "pytest".to_string(),
            started_unix_ms: 1_700_000_000_000,
            completed_unix_ms: 1_700_000_000_042,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: true,
            node_results: BTreeMap::new(),
            external_module_stamps: BTreeMap::new(),
            exit_code: Some(0),
        };
        cache.insert(rec.clone(), &MemoryPolicy::default());

        write_binary_snapshot_atomic(&cache, &snap_path, 8 * 1024 * 1024).unwrap();
        let bin_bytes = std::fs::read(&snap_path).unwrap();
        assert!(bin_bytes.starts_with(SNAPSHOT_BIN_MAGIC_V2));
        match decode_snapshot_bytes(&root, &bin_bytes) {
            SnapshotDecodeOutcome::Loaded {
                cache: loaded,
                from_legacy_json,
            } => {
                assert!(!from_legacy_json);
                assert_eq!(loaded.latest_by_file.get("tests/test_a.py"), Some(&rec));
                assert_eq!(loaded.history_by_key.len(), 1);
            }
            _ => panic!("expected TCTXBIN2 load"),
        }

        let mut v1_bytes = Vec::from(&SNAPSHOT_BIN_MAGIC[..]);
        v1_bytes.extend_from_slice(&current_cache_schema().to_le_bytes());
        v1_bytes.extend_from_slice(&bincode::serialize(&cache).unwrap());
        assert!(
            bin_bytes.len() < v1_bytes.len(),
            "TCTXBIN2 ({}) must be strictly smaller than duplicated TCTXBIN1 ({})",
            bin_bytes.len(),
            v1_bytes.len()
        );
        match decode_snapshot_bytes(&root, &v1_bytes) {
            SnapshotDecodeOutcome::Loaded {
                from_legacy_json, ..
            } => assert!(from_legacy_json, "TCTXBIN1 should trigger auto-migration to TCTXBIN2"),
            _ => panic!("expected TCTXBIN1 load"),
        }

        let json_bytes = serde_json::to_vec(&cache).unwrap();
        match decode_snapshot_bytes(&root, &json_bytes) {
            SnapshotDecodeOutcome::Loaded {
                from_legacy_json, ..
            } => assert!(from_legacy_json),
            _ => panic!("expected legacy json load"),
        }
    }

    #[test]
    fn corrupt_header_trailing_bytes_fail_closed_and_schema_bump_starts_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let snap_path = dir.path().join("snap.json");
        let cache = RootCache::new(root.clone());
        write_binary_snapshot_atomic(&cache, &snap_path, 8 * 1024 * 1024).unwrap();
        let mut corrupted = std::fs::read(&snap_path).unwrap();
        corrupted.extend_from_slice(b"TRAILING_GARBAGE");
        assert!(matches!(
            decode_snapshot_bytes(&root, &corrupted),
            SnapshotDecodeOutcome::Corrupt
        ));
        assert!(matches!(
            decode_snapshot_bytes(&root, b"TCTXBIN2\x01"),
            SnapshotDecodeOutcome::Corrupt
        ));
        assert!(matches!(
            decode_snapshot_bytes(&root, b"TCTXBIN1\x01"),
            SnapshotDecodeOutcome::Corrupt
        ));
        let mut bumped = Vec::from(&SNAPSHOT_BIN_MAGIC_V2[..]);
        bumped.extend_from_slice(&(current_cache_schema() + 99).to_le_bytes());
        assert!(matches!(
            decode_snapshot_bytes(&root, &bumped),
            SnapshotDecodeOutcome::Fresh
        ));
    }

    #[test]
    fn compaction_policy_triggers_on_migration_and_lowered_wal_thresholds() {
        assert!(should_compact_snapshot(0, true, true));
        assert!(should_compact_snapshot(
            WAL_COMPACT_NO_SNAPSHOT_BYTES + 1,
            false,
            false
        ));
        assert!(!should_compact_snapshot(
            WAL_COMPACT_NO_SNAPSHOT_BYTES,
            false,
            false
        ));
        assert!(should_compact_snapshot(
            WAL_COMPACT_THRESHOLD_BYTES + 1,
            true,
            false
        ));
        assert!(!should_compact_snapshot(
            WAL_COMPACT_THRESHOLD_BYTES,
            true,
            false
        ));
    }
}
