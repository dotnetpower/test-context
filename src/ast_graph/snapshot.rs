//! Layer: L6 | Domain: auto_healed
use super::*;

pub(crate) const AST_SNAPSHOT_SCHEMA: u32 = 179;
pub(super) const MAX_AST_SNAPSHOT_BYTES: usize = 48 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedEdgeGraph {
    pub(super) file_count: usize,
    pub(super) forward_adj: Vec<Vec<u32>>,
    pub(super) reverse_adj: Vec<Vec<u32>>,
    pub(super) conftest_for_test: BTreeMap<String, Vec<String>>,
    pub(super) transitive_dep_ids_for_test: BTreeMap<String, Vec<u32>>,
    pub(super) local_python_roots: BTreeSet<String>,
    pub(super) runtime_deps_for_test: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedAstSnapshot {
    pub(super) schema: u32,
    pub(super) root: String,
    pub(super) pythonpath_env_bytes: Option<Vec<u8>>,
    pub(super) test_file_patterns: Vec<String>,
    pub(super) test_function_patterns: Vec<String>,
    pub(super) testpaths: Vec<String>,
    pub(super) testpaths_fallback_active: bool,
    pub(super) nodes: Vec<FileNode>,
    pub(super) edges: Option<PersistedEdgeGraph>,
}

pub(super) type LoadedAstSnapshot = (BTreeMap<String, FileNode>, Option<PersistedEdgeGraph>);

#[derive(Serialize)]
struct PersistedEdgeGraphRef<'a> {
    file_count: usize,
    forward_adj: &'a [Vec<u32>],
    reverse_adj: &'a [Vec<u32>],
    conftest_for_test: &'a BTreeMap<String, Vec<String>>,
    transitive_dep_ids_for_test: &'a BTreeMap<String, Vec<u32>>,
    local_python_roots: &'a BTreeSet<String>,
    runtime_deps_for_test: &'a BTreeMap<String, BTreeSet<String>>,
}

#[derive(Serialize)]
struct PersistedAstSnapshotRef<'a> {
    schema: u32,
    root: std::borrow::Cow<'a, str>,
    pythonpath_env_bytes: Option<Vec<u8>>,
    test_file_patterns: &'a [String],
    test_function_patterns: &'a [String],
    testpaths: &'a [String],
    testpaths_fallback_active: bool,
    nodes: Vec<&'a FileNode>,
    edges: Option<PersistedEdgeGraphRef<'a>>,
}

pub(super) fn ast_snapshot_path(root: &Path) -> Result<std::path::PathBuf> {
    let root_hash = sha256_hex(root.as_os_str().as_encoded_bytes());
    Ok(crate::catalog::cache_dir()?.join(format!("{root_hash}.v{AST_SNAPSHOT_SCHEMA}.ast.bin")))
}

pub(super) fn load_persisted_ast_nodes(
    root: &Path,
    patterns: &[String],
    fn_patterns: &[String],
    testpaths: &[String],
    testpaths_fallback_active: bool,
) -> LoadedAstSnapshot {
    use std::os::unix::fs::OpenOptionsExt;

    let Ok(path) = ast_snapshot_path(root) else {
        return (BTreeMap::new(), None);
    };
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    else {
        return (BTreeMap::new(), None);
    };
    let Ok(meta) = file.metadata() else {
        return (BTreeMap::new(), None);
    };
    if !meta.is_file() || usize::try_from(meta.len()).unwrap_or(usize::MAX) > MAX_AST_SNAPSHOT_BYTES
    {
        return (BTreeMap::new(), None);
    }
    let cap = usize::try_from(meta.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    if std::io::Read::take(file, MAX_AST_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_AST_SNAPSHOT_BYTES
    {
        return (BTreeMap::new(), None);
    }
    use bincode::Options;
    let Ok(snap) = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .allow_trailing_bytes()
        .with_limit(MAX_AST_SNAPSHOT_BYTES as u64)
        .deserialize::<PersistedAstSnapshot>(&bytes)
    else {
        return (BTreeMap::new(), None);
    };
    if snap.schema != AST_SNAPSHOT_SCHEMA
        || snap.root != root.to_string_lossy()
        || snap.test_file_patterns != patterns
        || snap.test_function_patterns != fn_patterns
        || snap.testpaths != testpaths
        || snap.testpaths_fallback_active != testpaths_fallback_active
    {
        return (BTreeMap::new(), None);
    }
    let mut map: BTreeMap<String, FileNode> = BTreeMap::new();
    for node in snap.nodes {
        if node.path.is_empty()
            || node.path.contains('\0')
            || Path::new(&node.path).components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return (BTreeMap::new(), None);
        }
        if map.insert(node.path.clone(), node).is_some() {
            return (BTreeMap::new(), None);
        }
    }
    // If `PYTHONPATH` changed since the snapshot was written, keep parsed file ASTs but discard
    // persisted edges so imports are recomputed cleanly. Always validate all edge IDs are in-bounds.
    let current_pythonpath =
        std::env::var_os("PYTHONPATH").map(|v| v.as_encoded_bytes().to_vec());
    let n_files = map.len();
    let edges_valid = |e: &PersistedEdgeGraph| -> bool {
        let limit = u32::try_from(n_files).unwrap_or(u32::MAX);
        e.file_count == n_files
            && e.forward_adj.len() == n_files
            && e.reverse_adj.len() == n_files
            && e.forward_adj
                .iter()
                .all(|adj| adj.iter().all(|&id| id < limit))
            && e.reverse_adj
                .iter()
                .all(|adj| adj.iter().all(|&id| id < limit))
            && e.transitive_dep_ids_for_test
                .values()
                .all(|ids| ids.iter().all(|&id| id < limit))
    };
    let edges = if snap.pythonpath_env_bytes == current_pythonpath {
        snap.edges.filter(edges_valid)
    } else {
        None
    };
    (map, edges)
}

pub fn save_persisted_ast_snapshot(root: &Path, graph: &DependencyGraph) {
    use std::io::{BufWriter, Write};
    use std::os::unix::fs::OpenOptionsExt;

    struct BoundedWriter<W> {
        inner: W,
        written: usize,
        limit: usize,
    }
    impl<W: Write> Write for BoundedWriter<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let next = self.written.saturating_add(buf.len());
            if next > self.limit {
                return Err(std::io::Error::other("AST snapshot exceeded byte limit"));
            }
            let n = self.inner.write(buf)?;
            self.written = self.written.saturating_add(n);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    let Ok(path) = ast_snapshot_path(root) else {
        return;
    };
    use bincode::Options;
    let edges = if !graph.file_index_to_path.is_empty()
        && graph.file_index_to_path.len() == graph.files.len()
        && graph.forward_adj.len() == graph.files.len()
    {
        Some(PersistedEdgeGraphRef {
            file_count: graph.files.len(),
            forward_adj: &graph.forward_adj,
            reverse_adj: &graph.reverse_adj,
            conftest_for_test: &graph.conftest_for_test,
            transitive_dep_ids_for_test: &graph.transitive_dep_ids_for_test,
            local_python_roots: &graph.local_python_roots,
            runtime_deps_for_test: &graph.runtime_deps_for_test,
        })
    } else {
        None
    };
    let snap = PersistedAstSnapshotRef {
        schema: AST_SNAPSHOT_SCHEMA,
        root: root.to_string_lossy(),
        pythonpath_env_bytes: std::env::var_os("PYTHONPATH")
            .map(|v| v.as_encoded_bytes().to_vec()),
        test_file_patterns: &graph.test_file_patterns,
        test_function_patterns: &graph.test_function_patterns,
        testpaths: &graph.testpaths,
        testpaths_fallback_active: graph.testpaths_fallback_active,
        nodes: graph.files.values().collect(),
        edges,
    };
    static SNAPSHOT_TMP_SEQ: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let seq = SNAPSHOT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("bin.tmp.{}.{seq}", std::process::id()));
    let write_ok = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|file| {
            let mut bounded = BoundedWriter {
                inner: BufWriter::with_capacity(64 * 1024, file),
                written: 0,
                limit: MAX_AST_SNAPSHOT_BYTES,
            };
            bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .allow_trailing_bytes()
                .with_limit(MAX_AST_SNAPSHOT_BYTES as u64)
                .serialize_into(&mut bounded, &snap)
                .map_err(std::io::Error::other)?;
            bounded.flush()?;
            let file = bounded
                .inner
                .into_inner()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            file.sync_data()
        })
        .is_ok();
    if !write_ok || std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if let Some(parent) = path.parent()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
}


