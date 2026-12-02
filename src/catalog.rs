use crate::policy::MemoryPolicy;
use crate::workspace::Workspace;
use crate::{Result, invalid};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const MAX_REGISTERED_ROOTS: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub root: PathBuf,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub globs: Vec<String>,
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default = "default_true")]
    pub default_excludes: bool,
    #[serde(default)]
    pub pytest_cmd: Vec<String>,
    #[serde(default)]
    pub policy: MemoryPolicy,
    #[serde(default)]
    pub allow_worktrees: bool,
    #[serde(default)]
    pub managed_parent: Option<PathBuf>,
}

fn default_true() -> bool {
    true
}

impl Spec {
    pub fn workspace(&self) -> Result<Workspace> {
        Workspace::new_with_excludes(
            &self.root,
            self.scopes.clone(),
            self.globs.clone(),
            self.excludes.clone(),
            self.default_excludes,
        )
    }

    pub fn effective_pytest_cmd(&self) -> Vec<String> {
        if !self.pytest_cmd.is_empty() {
            return self.pytest_cmd.clone();
        }
        detect_pytest_cmd(&self.root, self.managed_parent.as_deref())
    }

    pub fn effective_cargo_cmd(&self) -> Vec<String> {
        detect_cargo_cmd(&self.root)
    }

    pub fn effective_ruff_cmd(&self) -> Option<Vec<String>> {
        detect_ruff_cmd(&self.root, self.managed_parent.as_deref())
    }

    pub fn effective_frontend_test_cmd(&self) -> Vec<String> {
        detect_frontend_test_cmd(&self.root, self.managed_parent.as_deref())
    }
}

/// Verifies `path` is a regular file with executable permission bits set on Unix.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn detect_frontend_test_cmd(root: &Path, managed_parent: Option<&Path>) -> Vec<String> {
    const MAX_CONTAINER_ENTRIES: usize = 256;
    if let Some(env_bin) = std::env::var_os("TCTX_FRONTEND_TEST_BIN") {
        let p = PathBuf::from(env_bin);
        if is_executable_file(&p) {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let bin = p.to_string_lossy().into_owned();
            if name.contains("vitest") {
                return vec![bin, "run".to_string()];
            }
            return vec![bin];
        }
    }
    let mut search_roots = vec![root.to_path_buf()];
    for sub in ["frontend", "web", "client", "app", "ui", "vscode-extension"] {
        let d = root.join(sub);
        if d.is_dir() {
            search_roots.push(d);
        }
    }
    for container in ["packages", "apps", "services"] {
        let dir = root.join(container);
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten().take(MAX_CONTAINER_ENTRIES) {
                let sub = entry.path();
                if sub.is_dir()
                    && (sub.join("package.json").is_file() || sub.join("node_modules").is_dir())
                {
                    search_roots.push(sub);
                }
            }
        }
    }
    if let Some(parent) = managed_parent {
        search_roots.push(parent.to_path_buf());
    }
    for sr in &search_roots {
        let vitest = sr.join("node_modules/.bin/vitest");
        if is_executable_file(&vitest) {
            return vec![vitest.to_string_lossy().into_owned(), "run".to_string()];
        }
        let jest = sr.join("node_modules/.bin/jest");
        if is_executable_file(&jest) {
            return vec![jest.to_string_lossy().into_owned()];
        }
    }
    vec![detect_node_bin(), "--test".to_string()]
}

pub fn detect_node_bin() -> String {
    type NodeCacheKey = (
        Option<std::ffi::OsString>,
        Option<std::ffi::OsString>,
        Option<std::ffi::OsString>,
    );
    type NodeCacheEntry = (NodeCacheKey, std::time::Instant, String);
    static NODE_BIN_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<NodeCacheEntry>>> =
        std::sync::OnceLock::new();
    let cache_key = (
        std::env::var_os("TCTX_NODE_BIN"),
        std::env::var_os("PATH"),
        std::env::var_os("HOME"),
    );
    let cache = NODE_BIN_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Some((ref cached_key, captured, ref cached_val)) =
        *cache.lock().unwrap_or_else(|p| p.into_inner())
        && *cached_key == cache_key
        && captured.elapsed() < std::time::Duration::from_secs(30)
        && (cached_val == "node" || Path::new(cached_val).is_file())
    {
        return cached_val.clone();
    }
    let resolved = detect_node_bin_uncached();
    *cache.lock().unwrap_or_else(|p| p.into_inner()) =
        Some((cache_key, std::time::Instant::now(), resolved.clone()));
    resolved
}

fn detect_node_bin_uncached() -> String {
    if let Some(env_bin) = std::env::var_os("TCTX_NODE_BIN") {
        let p = PathBuf::from(env_bin);
        if is_executable_file(&p) {
            return p.to_string_lossy().into_owned();
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("node");
            if is_executable_file(&cand) {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        let nvm_versions = home.join(".nvm/versions/node");
        if let Ok(entries) = std::fs::read_dir(&nvm_versions) {
            let mut candidates: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin/node"))
                .filter(|p| p.is_file())
                .collect();
            candidates.sort();
            if let Some(best) = candidates.pop() {
                return best.to_string_lossy().into_owned();
            }
        }
        for rel in [
            ".volta/bin/node",
            ".fnm/current/bin/node",
            ".asdf/shims/node",
            ".local/share/mise/shims/node",
        ] {
            let cand = home.join(rel);
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    for sys in ["/opt/homebrew/bin/node", "/usr/local/bin/node", "/usr/bin/node"] {
        let cand = Path::new(sys);
        if cand.is_file() {
            return sys.to_string();
        }
    }
    "node".to_string()
}

pub fn augmented_user_path() -> Option<std::ffi::OsString> {
    type PathCacheKey = (
        String,
        Option<std::ffi::OsString>,
        Option<std::ffi::OsString>,
    );
    type PathCacheValue = (PathCacheKey, std::time::Instant, Option<std::ffi::OsString>);
    static AUGMENTED_PATH_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<PathCacheValue>>> =
        std::sync::OnceLock::new();
    let node_bin_str = detect_node_bin();
    let cache_key = (
        node_bin_str.clone(),
        std::env::var_os("PATH"),
        std::env::var_os("HOME"),
    );
    let cache = AUGMENTED_PATH_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Some((ref cached_key, captured, ref cached_val)) =
        *cache.lock().unwrap_or_else(|p| p.into_inner())
        && *cached_key == cache_key
        && captured.elapsed() < std::time::Duration::from_secs(30)
    {
        return cached_val.clone();
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut changed = false;
    let node_bin = PathBuf::from(node_bin_str);
    if node_bin.is_absolute()
        && let Some(parent) = node_bin.parent()
        && !dirs.iter().any(|d| d == parent)
    {
        dirs.insert(0, parent.to_path_buf());
        changed = true;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        for rel in [".cargo/bin", ".local/bin"] {
            let extra = home.join(rel);
            if extra.is_dir() && !dirs.iter().any(|d| d == &extra) {
                dirs.insert(0, extra);
                changed = true;
            }
        }
    }
    let result = if changed {
        std::env::join_paths(dirs).ok()
    } else {
        None
    };
    *cache.lock().unwrap_or_else(|p| p.into_inner()) =
        Some((cache_key, std::time::Instant::now(), result.clone()));
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontendRunnerPreference {
    Vitest,
    Jest,
    NodeTest,
}

fn dir_preferred_frontend_runner(dir: &Path) -> Option<FrontendRunnerPreference> {
    for cfg in [
        "vitest.config.ts",
        "vitest.config.mts",
        "vitest.config.cts",
        "vitest.config.js",
        "vitest.config.mjs",
        "vitest.config.cjs",
    ] {
        if dir.join(cfg).is_file() {
            return Some(FrontendRunnerPreference::Vitest);
        }
    }
    for cfg in [
        "jest.config.ts",
        "jest.config.mts",
        "jest.config.cts",
        "jest.config.js",
        "jest.config.mjs",
        "jest.config.cjs",
        "jest.config.json",
    ] {
        if dir.join(cfg).is_file() {
            return Some(FrontendRunnerPreference::Jest);
        }
    }
    let pkg_json = dir.join("package.json");
    let text = std::fs::read_to_string(&pkg_json).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let has_dep = |name: &str| -> bool {
        [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ]
        .iter()
        .any(|section| {
            val.get(section)
                .and_then(serde_json::Value::as_object)
                .is_some_and(|obj| obj.contains_key(name))
        })
    };
    let test_script = val
        .get("scripts")
        .and_then(|s| s.get("test"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let script_has_vitest = test_script.contains("vitest");
    let script_has_jest = test_script.contains("jest");
    let script_has_node_test = test_script.contains("node ") && test_script.contains("--test");
    if script_has_vitest {
        return Some(FrontendRunnerPreference::Vitest);
    }
    if script_has_jest {
        return Some(FrontendRunnerPreference::Jest);
    }
    if script_has_node_test {
        return Some(FrontendRunnerPreference::NodeTest);
    }
    if has_dep("vitest") {
        return Some(FrontendRunnerPreference::Vitest);
    }
    if has_dep("jest") || val.get("jest").is_some() {
        return Some(FrontendRunnerPreference::Jest);
    }
    None
}

pub fn detect_frontend_runner_for_dir(
    root: &Path,
    pkg_dir: &str,
    managed_parent: Option<&Path>,
) -> (Vec<String>, PathBuf) {
    let workdir = if !pkg_dir.is_empty() && root.join(pkg_dir).is_dir() {
        root.join(pkg_dir)
    } else {
        root.to_path_buf()
    };
    if let Some(env_bin) = std::env::var_os("TCTX_FRONTEND_TEST_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let bin = p.to_string_lossy().into_owned();
            let cmd = if name.contains("vitest") {
                vec![bin, "run".to_string()]
            } else {
                vec![bin]
            };
            return (cmd, workdir);
        }
    }
    let find_specific_in_ancestors =
        |base: &Path, rel_pkg: &str, wanted: Option<FrontendRunnerPreference>| -> Option<Vec<String>> {
            let start = if rel_pkg.is_empty() {
                base.to_path_buf()
            } else {
                base.join(rel_pkg)
            };
            let mut cur: Option<&Path> = Some(start.as_path());
            while let Some(dir) = cur {
                let try_vitest = || -> Option<Vec<String>> {
                    let vitest = dir.join("node_modules/.bin/vitest");
                    vitest
                        .is_file()
                        .then(|| vec![vitest.to_string_lossy().into_owned(), "run".to_string()])
                };
                let try_jest = || -> Option<Vec<String>> {
                    let jest = dir.join("node_modules/.bin/jest");
                    jest.is_file()
                        .then(|| vec![jest.to_string_lossy().into_owned()])
                };
                match wanted {
                    Some(FrontendRunnerPreference::Vitest) => {
                        if let Some(c) = try_vitest() {
                            return Some(c);
                        }
                    }
                    Some(FrontendRunnerPreference::Jest) => {
                        if let Some(c) = try_jest() {
                            return Some(c);
                        }
                    }
                    Some(FrontendRunnerPreference::NodeTest) => return None,
                    None => {
                        if let Some(c) = try_vitest().or_else(try_jest) {
                            return Some(c);
                        }
                    }
                }
                if dir == base {
                    break;
                }
                cur = dir.parent();
            }
            None
        };

    let pkg_pref = dir_preferred_frontend_runner(&workdir);
    if pkg_pref == Some(FrontendRunnerPreference::NodeTest) {
        return (vec![detect_node_bin(), "--test".to_string()], workdir);
    }
    if let Some(wanted) = pkg_pref {
        if let Some(cmd) = find_specific_in_ancestors(root, pkg_dir, Some(wanted)) {
            return (cmd, workdir);
        }
        if let Some(parent) = managed_parent
            && let Some(cmd) = find_specific_in_ancestors(parent, pkg_dir, Some(wanted))
        {
            return (cmd, workdir);
        }
        // The package explicitly declared Vitest or Jest in its config/package.json, but its
        // binary was not installed in node_modules; NEVER silently switch to a different runner
        // (e.g. hoisted sibling Vitest or `node --test`). Return the declared runner command so
        // it either resolves from PATH or fails explicitly as missing.
        return match wanted {
            FrontendRunnerPreference::Vitest => {
                (vec!["vitest".to_string(), "run".to_string()], workdir)
            }
            FrontendRunnerPreference::Jest => (vec!["jest".to_string()], workdir),
            FrontendRunnerPreference::NodeTest => {
                (vec![detect_node_bin(), "--test".to_string()], workdir)
            }
        };
    }
    // Check package-local `node_modules/.bin` before considering any hoisted ancestor runner.
    if !pkg_dir.is_empty() {
        let vitest = workdir.join("node_modules/.bin/vitest");
        if vitest.is_file() {
            return (
                vec![vitest.to_string_lossy().into_owned(), "run".to_string()],
                workdir,
            );
        }
        let jest = workdir.join("node_modules/.bin/jest");
        if jest.is_file() {
            return (vec![jest.to_string_lossy().into_owned()], workdir);
        }
        // In a hoisted monorepo, a subpackage with its own `package.json` that declares neither
        // Vitest nor Jest (e.g. a pure `node --test` package) must NOT silently inherit a sibling
        // package's hoisted `root/node_modules/.bin/vitest` unless the workspace root itself
        // explicitly configures Vitest/Jest at the root level!
        if workdir.join("package.json").is_file() {
            let root_pref = dir_preferred_frontend_runner(root);
            if matches!(
                root_pref,
                Some(FrontendRunnerPreference::Vitest | FrontendRunnerPreference::Jest)
            ) {
                if let Some(cmd) = find_specific_in_ancestors(root, pkg_dir, root_pref) {
                    return (cmd, workdir);
                }
                if let Some(parent) = managed_parent
                    && let Some(cmd) = find_specific_in_ancestors(parent, pkg_dir, root_pref)
                {
                    return (cmd, workdir);
                }
                return match root_pref {
                    Some(FrontendRunnerPreference::Vitest) => {
                        (vec!["vitest".to_string(), "run".to_string()], workdir)
                    }
                    Some(FrontendRunnerPreference::Jest) => (vec!["jest".to_string()], workdir),
                    _ => (vec![detect_node_bin(), "--test".to_string()], workdir),
                };
            }
            return (vec![detect_node_bin(), "--test".to_string()], workdir);
        }
    }
    if let Some(cmd) = find_specific_in_ancestors(root, pkg_dir, None) {
        return (cmd, workdir);
    }
    if let Some(parent) = managed_parent
        && let Some(cmd) = find_specific_in_ancestors(parent, pkg_dir, None)
    {
        return (cmd, workdir);
    }
    (vec![detect_node_bin(), "--test".to_string()], workdir)
}

pub fn detect_eslint_cmd_for_dir(root: &Path, pkg_dir: &str) -> Option<(PathBuf, PathBuf)> {
    if let Some(env_bin) = std::env::var_os("TCTX_ESLINT_BIN") {
        if env_bin == "none" || env_bin == "0" {
            return None;
        }
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            let workdir = if pkg_dir.is_empty() {
                root.to_path_buf()
            } else {
                root.join(pkg_dir)
            };
            return Some((p, workdir));
        }
    }
    if !pkg_dir.is_empty() {
        let sub_root = root.join(pkg_dir);
        let sub_eslint = sub_root.join("node_modules/.bin/eslint");
        if sub_eslint.is_file() {
            return Some((sub_eslint, sub_root));
        }
    }
    let root_eslint = root.join("node_modules/.bin/eslint");
    if root_eslint.is_file() {
        return Some((root_eslint, root.to_path_buf()));
    }
    None
}

pub fn detect_biome_cmd_for_dir(root: &Path, pkg_dir: &str) -> Option<(PathBuf, PathBuf)> {
    if let Some(env_bin) = std::env::var_os("TCTX_BIOME_BIN") {
        if env_bin == "none" || env_bin == "0" {
            return None;
        }
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            let workdir = if pkg_dir.is_empty() {
                root.to_path_buf()
            } else {
                root.join(pkg_dir)
            };
            return Some((p, workdir));
        }
    }
    if !pkg_dir.is_empty() {
        let sub_root = root.join(pkg_dir);
        let sub_biome = sub_root.join("node_modules/.bin/biome");
        if sub_biome.is_file() {
            return Some((sub_biome, sub_root));
        }
    }
    let root_biome = root.join("node_modules/.bin/biome");
    if root_biome.is_file() {
        return Some((root_biome, root.to_path_buf()));
    }
    None
}

pub fn detect_tsc_cmd_for_dir(root: &Path, pkg_dir: &str) -> Option<(PathBuf, PathBuf)> {
    if let Some(env_bin) = std::env::var_os("TCTX_TSC_BIN") {
        if env_bin == "none" || env_bin == "0" {
            return None;
        }
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            let workdir = if pkg_dir.is_empty() {
                root.to_path_buf()
            } else {
                root.join(pkg_dir)
            };
            return Some((p, workdir));
        }
    }
    if !pkg_dir.is_empty() {
        let sub_root = root.join(pkg_dir);
        let sub_tsc = sub_root.join("node_modules/.bin/tsc");
        if sub_tsc.is_file() && sub_root.join("tsconfig.json").is_file() {
            return Some((sub_tsc, sub_root));
        }
    }
    let root_tsc = root.join("node_modules/.bin/tsc");
    if root_tsc.is_file() && root.join("tsconfig.json").is_file() {
        return Some((root_tsc, root.to_path_buf()));
    }
    None
}

pub fn detect_nextest_cmd(root: &Path) -> Option<Vec<String>> {
    if let Some(env_bin) = std::env::var_os("TCTX_NEXTEST_BIN") {
        if env_bin == "none" || env_bin == "0" {
            return None;
        }
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(vec![p.to_string_lossy().into_owned(), "nextest".to_string()]);
        }
    }
    let cargo_bin = detect_cargo_cmd(root)
        .into_iter()
        .next()
        .unwrap_or_else(|| "cargo".to_string());
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join("cargo-nextest").is_file() {
                return Some(vec![cargo_bin, "nextest".to_string()]);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        && PathBuf::from(home).join(".cargo/bin/cargo-nextest").is_file()
    {
        return Some(vec![cargo_bin, "nextest".to_string()]);
    }
    None
}

pub fn detect_cargo_cmd(_root: &Path) -> Vec<String> {
    type CargoCacheKey = (
        Option<std::ffi::OsString>,
        Option<std::ffi::OsString>,
        Option<std::ffi::OsString>,
    );
    type CargoCacheEntry = (CargoCacheKey, std::time::Instant, Vec<String>);
    static CARGO_CMD_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CargoCacheEntry>>> =
        std::sync::OnceLock::new();
    let cache_key = (
        std::env::var_os("TCTX_CARGO_BIN"),
        std::env::var_os("PATH"),
        std::env::var_os("HOME"),
    );
    let cache = CARGO_CMD_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Some((ref cached_key, captured, ref cached_val)) =
        *cache.lock().unwrap_or_else(|p| p.into_inner())
        && *cached_key == cache_key
        && captured.elapsed() < std::time::Duration::from_secs(30)
        && cached_val
            .first()
            .is_some_and(|bin| bin == "cargo" || is_executable_file(Path::new(bin)))
    {
        return cached_val.clone();
    }
    let resolved = detect_cargo_cmd_uncached();
    *cache.lock().unwrap_or_else(|p| p.into_inner()) =
        Some((cache_key, std::time::Instant::now(), resolved.clone()));
    resolved
}

fn detect_cargo_cmd_uncached() -> Vec<String> {
    if let Some(env_bin) = std::env::var_os("TCTX_CARGO_BIN") {
        let p = PathBuf::from(env_bin);
        if is_executable_file(&p) {
            return vec![p.to_string_lossy().into_owned()];
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("cargo");
            if is_executable_file(&cand) {
                return vec![cand.to_string_lossy().into_owned()];
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cand = PathBuf::from(home).join(".cargo/bin/cargo");
        if is_executable_file(&cand) {
            return vec![cand.to_string_lossy().into_owned()];
        }
    }
    vec!["cargo".to_string()]
}

pub fn detect_ruff_cmd(root: &Path, managed_parent: Option<&Path>) -> Option<Vec<String>> {
    const MAX_CONTAINER_ENTRIES: usize = 256;
    if let Some(env_bin) = std::env::var_os("TCTX_RUFF_BIN") {
        if env_bin == "none" || env_bin == "0" {
            return None;
        }
        let p = PathBuf::from(env_bin);
        if is_executable_file(&p) {
            return Some(vec![p.to_string_lossy().into_owned()]);
        }
    }
    let mut candidates = vec![
        root.join(".venv/bin/ruff"),
        root.join("venv/bin/ruff"),
        root.join(".env/bin/ruff"),
    ];
    for container in ["src", "services", "packages", "apps"] {
        let dir = root.join(container);
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten().take(MAX_CONTAINER_ENTRIES) {
                let sub = entry.path();
                if sub.is_dir() {
                    candidates.push(sub.join(".venv/bin/ruff"));
                    candidates.push(sub.join("venv/bin/ruff"));
                }
            }
        }
    }
    if let Some(parent) = managed_parent {
        candidates.push(parent.join(".venv/bin/ruff"));
        candidates.push(parent.join("venv/bin/ruff"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin/ruff"));
    }
    for candidate in candidates {
        if is_executable_file(&candidate) {
            return Some(vec![candidate.to_string_lossy().into_owned()]);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("ruff");
            if is_executable_file(&cand) {
                return Some(vec![cand.to_string_lossy().into_owned()]);
            }
        }
    }
    None
}

pub fn detect_pytest_cmd(root: &Path, managed_parent: Option<&Path>) -> Vec<String> {
    const MAX_CONTAINER_ENTRIES: usize = 256;
    if let Some(env_bin) = std::env::var_os("TCTX_PYTEST_BIN") {
        let p = PathBuf::from(env_bin);
        if is_executable_file(&p) {
            return vec![p.to_string_lossy().into_owned()];
        }
    }
    let mut candidates = vec![
        root.join(".venv/bin/pytest"),
        root.join("venv/bin/pytest"),
        root.join(".env/bin/pytest"),
    ];
    for container in ["src", "services", "packages", "apps"] {
        let dir = root.join(container);
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten().take(MAX_CONTAINER_ENTRIES) {
                let sub = entry.path();
                if sub.is_dir() {
                    candidates.push(sub.join(".venv/bin/pytest"));
                    candidates.push(sub.join("venv/bin/pytest"));
                }
            }
        }
    }
    if let Some(parent) = managed_parent {
        candidates.push(parent.join(".venv/bin/pytest"));
        candidates.push(parent.join("venv/bin/pytest"));
    }
    if let Some(grand) = root.parent().and_then(|p| p.parent()) {
        // Common git worktree sibling layout: <repo>.worktrees/<branch> -> check sibling <repo>/.venv/bin/pytest
        if let Some(dir_name) = root
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            && let Some(base_repo) = dir_name.strip_suffix(".worktrees")
        {
            candidates.push(grand.join(base_repo).join(".venv/bin/pytest"));
        }
    }
    for candidate in candidates {
        if is_executable_file(&candidate) {
            return vec![candidate.to_string_lossy().into_owned()];
        }
    }
    vec![
        "python3".to_string(),
        "-m".to_string(),
        "pytest".to_string(),
    ]
}

pub fn private_dir(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir()
                || metadata.file_type().is_symlink()
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o077 != 0
            {
                return Err(invalid(format!(
                    "directory must be owned, non-symlink and mode 0700: {}",
                    path.display()
                ))
                .into());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub fn state_dir() -> Result<PathBuf> {
    let base = std::env::var_os("TCTX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".local/state/test-context")
        });
    if !base.is_absolute() {
        return Err(invalid("TCTX_HOME/HOME must resolve to an absolute path").into());
    }
    private_dir(&base)?;
    Ok(base)
}

pub fn cache_dir() -> Result<PathBuf> {
    let dir = state_dir()?.join("cache");
    private_dir(&dir)?;
    Ok(dir)
}

pub fn socket_path() -> Result<PathBuf> {
    let path = state_dir()?.join("daemon.sock");
    if path.as_os_str().len() >= 104 {
        return Err(invalid("Unix socket path too long; use a shorter TCTX_HOME").into());
    }
    Ok(path)
}

pub fn load_arc() -> Result<std::sync::Arc<Vec<Spec>>> {
    type RegistryCacheEntry = (
        PathBuf,
        (u64, i64, i64, u64, i64, i64),
        std::sync::Arc<Vec<Spec>>,
    );
    static REGISTRY_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<RegistryCacheEntry>>> =
        std::sync::OnceLock::new();
    let path = state_dir()?.join("workspaces.json");
    let stamp = std::fs::metadata(&path).ok().map(|m| {
        (
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec(),
        )
    });
    let cache_mutex = REGISTRY_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Some(current_stamp) = stamp
        && let Some((cached_path, cached_stamp, cached_specs)) = cache_mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        && cached_path == &path
        && *cached_stamp == current_stamp
    {
        return Ok(std::sync::Arc::clone(cached_specs));
    }
    match std::fs::File::open(&path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 1024 * 1024 {
                return Err(invalid("registry exceeds 1 MiB").into());
            }
            let mut specs: Vec<Spec> = serde_json::from_slice(&bytes)?;
            let default_timeout = MemoryPolicy::default().pytest_timeout_secs;
            for spec in &mut specs {
                if spec.policy.pytest_timeout_secs == 180 {
                    spec.policy.pytest_timeout_secs = default_timeout;
                }
            }
            if specs.len() > MAX_REGISTERED_ROOTS {
                return Err(invalid(format!(
                    "at most {MAX_REGISTERED_ROOTS} roots can be registered"
                ))
                .into());
            }
            let arc = std::sync::Arc::new(specs);
            if let Some(current_stamp) = stamp {
                *cache_mutex
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some((path, current_stamp, std::sync::Arc::clone(&arc)));
            }
            Ok(arc)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(std::sync::Arc::new(Vec::new()))
        }
        Err(error) => Err(error.into()),
    }
}

pub fn load() -> Result<Vec<Spec>> {
    Ok(load_arc()?.as_ref().clone())
}

pub fn mutate<F>(f: F) -> Result<()>
where
    F: FnOnce(&mut Vec<Spec>) -> Result<()>,
{
    let dir = state_dir()?;
    let lock_path = dir.join("registry.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    lock.lock_exclusive()?;
    let mut specs = load()?;
    f(&mut specs)?;
    let bytes = serde_json::to_vec_pretty(&specs)?;
    if bytes.len() > 1024 * 1024 {
        return Err(invalid("registry exceeds 1 MiB").into());
    }
    let tmp_path = dir.join(format!("workspaces.json.tmp.{}", std::process::id()));
    let write_res: Result<()> = (|| {
        let mut tmp = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        tmp.write_all(&bytes)?;
        tmp.sync_all()?;
        std::fs::rename(&tmp_path, dir.join("workspaces.json"))?;
        if let Ok(dir_fd) = std::fs::File::open(&dir) {
            let _ = dir_fd.sync_all();
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn register(spec: Spec) -> Result<Spec> {
    let workspace = spec.workspace()?;
    let normalized = Spec {
        root: workspace.root,
        scopes: workspace.scopes,
        globs: workspace.globs,
        excludes: workspace.excludes,
        default_excludes: workspace.default_excludes,
        pytest_cmd: spec.pytest_cmd,
        policy: spec.policy,
        allow_worktrees: spec.allow_worktrees,
        managed_parent: spec.managed_parent,
    };
    let ret = normalized.clone();
    mutate(|specs| {
        specs.retain(|s| s.root != normalized.root);
        ensure_capacity(specs)?;
        specs.push(normalized);
        specs.sort_by(|a, b| a.root.cmp(&b.root));
        Ok(())
    })?;
    Ok(ret)
}

pub fn is_ephemeral_worktree_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains(".worktrees/")
        || text.contains("/worktrees/")
        || text.contains("\\.worktrees\\")
        || text.contains("\\worktrees\\")
}

pub(crate) fn missing_managed_roots(specs: &[Spec]) -> Result<Vec<PathBuf>> {
    let mut missing = Vec::new();
    for spec in specs
        .iter()
        .filter(|spec| spec.managed_parent.is_some() || is_ephemeral_worktree_path(&spec.root))
    {
        match std::fs::symlink_metadata(&spec.root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(spec.root.clone());
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    Ok(missing)
}

pub(crate) fn ensure_capacity(specs: &mut Vec<Spec>) -> Result<()> {
    if specs.len() < MAX_REGISTERED_ROOTS {
        return Ok(());
    }
    let missing = missing_managed_roots(specs)?;
    specs.retain(|spec| !missing.contains(&spec.root));
    if specs.len() >= MAX_REGISTERED_ROOTS {
        return Err(invalid(format!(
            "{MAX_REGISTERED_ROOTS} registered roots reached; run tctx prune-worktrees"
        ))
        .into());
    }
    Ok(())
}

pub fn unregister(root: &Path) -> Result<()> {
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && root.is_absolute()
                && !root
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir)) =>
        {
            root.to_path_buf()
        }
        Err(error) => return Err(error.into()),
    };
    mutate(|specs| {
        let count = specs.len();
        specs.retain(|s| s.root != root);
        if count == specs.len() {
            return Err(invalid("root is not registered").into());
        }
        Ok(())
    })
}

pub fn resolve_spec_canonical(canonical_path: &Path) -> Result<Spec> {
    let specs = load_arc()?;
    specs
        .iter()
        .filter(|s| canonical_path.starts_with(&s.root))
        .max_by_key(|s| s.root.components().count())
        .cloned()
        .ok_or_else(|| {
            invalid(format!(
                "workspace is not registered with test-context: {} (run `tctx --root {} register`)",
                canonical_path.display(),
                canonical_path.display()
            ))
            .into()
        })
}

pub fn resolve_spec(path: &Path) -> Result<Spec> {
    let path = path.canonicalize()?;
    resolve_spec_canonical(&path)
}
