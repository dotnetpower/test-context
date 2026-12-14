use std::collections::BTreeSet;
use std::collections::VecDeque;
use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub(super) const MAX_CLIPPY_TARGET_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Debug)]
struct ClippyTargetCacheEntry {
    fingerprint: String,
    diagnostics_by_file: BTreeMap<String, Vec<RuffDiagnostic>>,
    access_tick: u64,
}

/// Bounded per-(crate_dir, cargo_target_args) clippy verification cache keyed by the exact
/// byte fingerprint of all Rust sources, transitive workspace sibling dependencies,
/// Cargo/Clippy config files, crate generation, and `non_python_environment_hash`.
#[derive(Default, Debug)]
pub(super) struct ClippyTargetCache {
    entries: HashMap<(String, String), ClippyTargetCacheEntry>,
    tick: u64,
}

impl ClippyTargetCache {
    pub(super) fn lookup_file(
        &mut self,
        crate_dir: &str,
        target_key: &str,
        fingerprint: &str,
        rel_file: &str,
    ) -> Option<Vec<RuffDiagnostic>> {
        let key = (crate_dir.to_string(), target_key.to_string());
        let entry = self.entries.get_mut(&key)?;
        if entry.fingerprint != fingerprint {
            return None;
        }
        self.tick = self.tick.saturating_add(1);
        entry.access_tick = self.tick;
        Some(
            entry
                .diagnostics_by_file
                .get(rel_file)
                .cloned()
                .unwrap_or_default(),
        )
    }

    pub(super) fn insert(
        &mut self,
        crate_dir: String,
        target_key: String,
        fingerprint: String,
        diagnostics_by_file: BTreeMap<String, Vec<RuffDiagnostic>>,
    ) {
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        self.entries.insert(
            (crate_dir, target_key),
            ClippyTargetCacheEntry {
                fingerprint,
                diagnostics_by_file,
                access_tick: tick,
            },
        );
        if self.entries.len() > MAX_CLIPPY_TARGET_CACHE_ENTRIES
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.access_tick)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Computes the deterministic Cargo clippy target key (e.g. `"--lib"`, `"--bin\0foo"`,
/// `"--test\0bar"`) for a single `.rs` file within `crate_dir`.
pub(super) fn target_key_for_file(root: &Path, crate_dir: &str, rel_file: &str) -> Option<String> {
    let workdir = if crate_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(crate_dir)
    };
    if !workdir.join("Cargo.toml").is_file() {
        return None;
    }
    let args = super::linters::resolve_clippy_target_args_for_files(
        &workdir,
        crate_dir,
        &[rel_file.to_string()],
    )?;
    if args.is_empty() {
        return None;
    }
    Some(args.join("\0"))
}

/// Computes a strict byte-level fingerprint for all inputs that can affect `cargo clippy`
/// diagnostics inside `crate_dir`:
/// - `non_python_environment_hash` (rustc/cargo/clippy version + env)
/// - `rs_config_gen` and `crate_gen` (`ruff_crate_generations[crate_dir]`)
/// - exact raw `sha256` of workspace root manifests/configs (`Cargo.toml`, `Cargo.lock`,
///   `clippy.toml`, `.clippy.toml`, `rust-toolchain*`, `.cargo/config*`)
/// - exact raw `sha256` of every `.rs`/config file inside `crate_dir` AND every transitive
///   forward dependency reached via `graph.forward_adj` (including sibling path-dependency
///   crates, their `Cargo.toml`s, and compile-time `include_str!`/`include_bytes!` embeds).
pub(super) fn compute_crate_clippy_fingerprint(
    graph: &DependencyGraph,
    crate_dir: &str,
    rs_config_gen: u64,
    crate_gen: u64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tctx-clippy-v2\0env:");
    hasher.update(graph.non_python_environment_hash.as_bytes());
    hasher.update(b"\0rgen:");
    hasher.update(rs_config_gen.to_le_bytes());
    hasher.update(b"\0cgen:");
    hasher.update(crate_gen.to_le_bytes());
    hasher.update(b"\0crate:");
    hasher.update(crate_dir.as_bytes());
    let crate_prefix = if crate_dir.is_empty() {
        String::new()
    } else {
        format!("{crate_dir}/")
    };
    let mut scoped_paths: BTreeSet<String> = BTreeSet::new();
    for root_cfg in [
        "Cargo.toml",
        "Cargo.lock",
        "clippy.toml",
        ".clippy.toml",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config.toml",
        ".cargo/config",
    ] {
        if graph.files.contains_key(root_cfg) {
            scoped_paths.insert(root_cfg.to_string());
        }
    }
    let mut bfs_queue: VecDeque<u32> = VecDeque::new();
    let mut visited_ids: BTreeSet<u32> = BTreeSet::new();
    for path in graph.files.keys() {
        let in_crate = if crate_prefix.is_empty() {
            true
        } else {
            path.starts_with(crate_prefix.as_str())
        };
        if !in_crate {
            continue;
        }
        let relevant = path.ends_with(".rs")
            || path.ends_with("/Cargo.toml")
            || path == "Cargo.toml"
            || path.ends_with("/clippy.toml")
            || path.ends_with("/.clippy.toml")
            || path.ends_with("/.cargo/config.toml")
            || path.ends_with("/.cargo/config")
            || path.ends_with("/Cargo.lock");
        if relevant {
            scoped_paths.insert(path.clone());
            if let Some(&id) = graph.path_to_id.get(path.as_str())
                && visited_ids.insert(id)
            {
                bfs_queue.push_back(id);
            }
        }
    }
    // Walk transitive forward edges so edits in sibling workspace crates (`path = "../core"`),
    // their manifests, or embedded template/data files rotate the fingerprint immediately.
    while let Some(cur) = bfs_queue.pop_front() {
        if let Some(p) = graph.file_index_to_path.get(cur as usize) {
            scoped_paths.insert(p.clone());
            if let Some(dep_crate_dir) = Path::new(p)
                .ancestors()
                .skip(1)
                .map(normalize_rel_str)
                .find(|d| {
                    let m = if d.is_empty() {
                        "Cargo.toml".to_string()
                    } else {
                        format!("{d}/Cargo.toml")
                    };
                    graph.files.contains_key(&m)
                })
            {
                let dep_manifest = if dep_crate_dir.is_empty() {
                    "Cargo.toml".to_string()
                } else {
                    format!("{dep_crate_dir}/Cargo.toml")
                };
                scoped_paths.insert(dep_manifest);
            }
        }
        if let Some(neighbors) = graph.forward_adj.get(cur as usize) {
            for &nxt in neighbors {
                if visited_ids.insert(nxt) {
                    bfs_queue.push_back(nxt);
                }
            }
        }
    }
    for path in scoped_paths {
        if let Some(node) = graph.files.get(&path) {
            hasher.update(b"\0f:");
            hasher.update(path.as_bytes());
            hasher.update(b":");
            hasher.update(node.sha256.as_bytes());
        }
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clippy_cache_hits_same_target_and_misses_on_fingerprint_or_target_change() {
        let mut cache = ClippyTargetCache::default();
        let mut diags = BTreeMap::new();
        diags.insert(
            "crates/a/src/lib.rs".to_string(),
            vec![RuffDiagnostic {
                file: "crates/a/src/lib.rs".to_string(),
                row: 10,
                column: 1,
                code: "clippy::needless_return".to_string(),
                message: "unneeded return".to_string(),
                fixable: true,
                fix_message: None,
            }],
        );
        cache.insert(
            "crates/a".to_string(),
            "--lib".to_string(),
            "fp-1".to_string(),
            diags,
        );

        let hit_clean = cache.lookup_file("crates/a", "--lib", "fp-1", "crates/a/src/util.rs");
        assert_eq!(hit_clean.map(|v| v.len()), Some(0));
        let hit_diag = cache.lookup_file("crates/a", "--lib", "fp-1", "crates/a/src/lib.rs");
        assert_eq!(hit_diag.map(|v| v.len()), Some(1));
        assert!(cache
            .lookup_file("crates/a", "--lib", "fp-2", "crates/a/src/util.rs")
            .is_none());
        assert!(cache
            .lookup_file("crates/a", "--test\0it", "fp-1", "crates/a/tests/it.rs")
            .is_none());
    }

    #[test]
    fn clippy_cache_enforces_bounded_lru_cap() {
        let mut cache = ClippyTargetCache::default();
        for idx in 0..(MAX_CLIPPY_TARGET_CACHE_ENTRIES + 16) {
            cache.insert(
                format!("crates/c{idx}"),
                "--lib".to_string(),
                format!("fp-{idx}"),
                BTreeMap::new(),
            );
        }
        assert_eq!(cache.len(), MAX_CLIPPY_TARGET_CACHE_ENTRIES);
        assert!(cache
            .lookup_file("crates/c0", "--lib", "fp-0", "crates/c0/src/lib.rs")
            .is_none());
        let last = MAX_CLIPPY_TARGET_CACHE_ENTRIES + 15;
        assert!(cache
            .lookup_file(
                &format!("crates/c{last}"),
                "--lib",
                &format!("fp-{last}"),
                &format!("crates/c{last}/src/lib.rs")
            )
            .is_some());
    }

    #[test]
    fn fingerprint_changes_on_raw_rs_config_gen_crate_gen_and_cargo_config() {
        let mut g = DependencyGraph::new();
        g.non_python_environment_hash = "env-1".to_string();
        g.insert_file_bytes_with_stamp("crates/a/src/lib.rs", b"pub fn x() -> u32 { 1 }\n", None);
        let fp1 = compute_crate_clippy_fingerprint(&g, "crates/a", 0, 0);
        assert_ne!(fp1, compute_crate_clippy_fingerprint(&g, "crates/a", 1, 0));
        assert_ne!(fp1, compute_crate_clippy_fingerprint(&g, "crates/a", 0, 1));

        g.insert_file_bytes_with_stamp(".cargo/config.toml", b"[build]\njobs = 4\n", None);
        let fp_cfg = compute_crate_clippy_fingerprint(&g, "crates/a", 0, 0);
        assert_ne!(fp1, fp_cfg);

        g.insert_file_bytes_with_stamp(
            "crates/a/src/lib.rs",
            b"/// doc\npub fn x() -> u32 { 1 }\n",
            None,
        );
        let fp2 = compute_crate_clippy_fingerprint(&g, "crates/a", 0, 0);
        assert_ne!(fp_cfg, fp2);
    }
}
