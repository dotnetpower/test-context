use super::sha256_hex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// Computes a comment- and blank-line-insensitive SHA-256 for `Cargo.toml`, preserving `#`
/// inside quoted strings. Falls back to raw SHA-256 if multi-line TOML strings (`"""`/`'''`)
/// are present so embedded `#` lines or whitespace inside multi-line literals remain exact.
#[must_use]
pub(super) fn semantic_cargo_toml_hash(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    if text.contains("\"\"\"") || text.contains("'''") {
        return sha256_hex(raw);
    }
    let mut normalized = String::with_capacity(text.len());
    for line in text.lines() {
        let stripped = strip_toml_line_comment(line).trim();
        if stripped.is_empty() {
            continue;
        }
        normalized.push_str(stripped);
        normalized.push('\n');
    }
    sha256_hex(normalized.as_bytes())
}

fn strip_toml_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Extracts `[package] name = "..."` from a `Cargo.toml` file if present.
#[must_use]
pub(super) fn extract_cargo_package_name(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let mut in_package = false;
    for line in text.lines() {
        let trimmed = strip_toml_line_comment(line).trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = trimmed.strip_prefix("name")
            && let Some(val) = rest.trim_start().strip_prefix('=')
        {
            let v = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
struct LockPackage {
    name: String,
    version: String,
    source: String,
    checksum: String,
    /// Full dependency entry strings (including version/source disambiguators) so switching a
    /// crate from `foo 1.0` to `foo 2.0` when both exist in `Cargo.lock` always changes the hash.
    deps_raw: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct CargoLockIndex {
    by_name: BTreeMap<String, Vec<LockPackage>>,
    header_hash: String,
}

impl CargoLockIndex {
    #[must_use]
    pub(super) fn parse(raw: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(raw);
        let mut by_name: BTreeMap<String, Vec<LockPackage>> = BTreeMap::new();
        let mut header = String::new();
        let mut cur: Option<LockPackage> = None;
        let mut in_deps = false;
        let mut saw_package = false;

        let flush = |by_name: &mut BTreeMap<String, Vec<LockPackage>>, cur: &mut Option<LockPackage>| {
            if let Some(pkg) = cur.take()
                && !pkg.name.is_empty()
            {
                by_name.entry(pkg.name.clone()).or_default().push(pkg);
            }
        };

        for line in text.lines() {
            let trimmed = strip_toml_line_comment(line).trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "[[package]]" {
                saw_package = true;
                in_deps = false;
                flush(&mut by_name, &mut cur);
                cur = Some(LockPackage {
                    name: String::new(),
                    version: String::new(),
                    source: String::new(),
                    checksum: String::new(),
                    deps_raw: Vec::new(),
                });
                continue;
            }
            if trimmed.starts_with('[') {
                in_deps = false;
                flush(&mut by_name, &mut cur);
                header.push_str(trimmed);
                header.push('\n');
                continue;
            }
            if !saw_package {
                header.push_str(trimmed);
                header.push('\n');
                continue;
            }
            let Some(pkg) = cur.as_mut() else {
                header.push_str(trimmed);
                header.push('\n');
                continue;
            };
            if in_deps {
                if trimmed.starts_with(']') {
                    in_deps = false;
                    continue;
                }
                let dep_entry = trimmed
                    .trim_end_matches(',')
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if !dep_entry.is_empty() {
                    pkg.deps_raw.push(dep_entry.to_string());
                }
                if trimmed.ends_with(']') {
                    in_deps = false;
                }
                continue;
            }
            if let Some(val) = trimmed.strip_prefix("name").and_then(|r| r.trim_start().strip_prefix('=')) {
                pkg.name = val.trim().trim_matches('"').to_string();
            } else if let Some(val) = trimmed.strip_prefix("version").and_then(|r| r.trim_start().strip_prefix('=')) {
                pkg.version = val.trim().trim_matches('"').to_string();
            } else if let Some(val) = trimmed.strip_prefix("source").and_then(|r| r.trim_start().strip_prefix('=')) {
                pkg.source = val.trim().trim_matches('"').to_string();
            } else if let Some(val) = trimmed.strip_prefix("checksum").and_then(|r| r.trim_start().strip_prefix('=')) {
                pkg.checksum = val.trim().trim_matches('"').to_string();
            } else if let Some(val) = trimmed.strip_prefix("dependencies").and_then(|r| r.trim_start().strip_prefix('=')) {
                let v = val.trim();
                if v.starts_with('[') && v.ends_with(']') {
                    let inner = &v[1..v.len() - 1];
                    for part in inner.split(',') {
                        let clean = part.trim().trim_matches('"').trim_matches('\'');
                        if !clean.is_empty() {
                            pkg.deps_raw.push(clean.to_string());
                        }
                    }
                } else if v.starts_with('[') {
                    in_deps = true;
                }
            }
        }
        flush(&mut by_name, &mut cur);
        if by_name.is_empty() {
            return None;
        }
        Some(Self {
            by_name,
            header_hash: sha256_hex(header.as_bytes()),
        })
    }

    /// Computes a deterministic hash covering ONLY `root_pkgs` and all their transitive
    /// dependencies (including exact dependency version edges) in `Cargo.lock`. Returns `None`
    /// (caller falls back to full lock hash) if any requested root package is missing.
    #[must_use]
    pub(super) fn scoped_hash(&self, root_pkgs: &BTreeSet<String>) -> Option<String> {
        if root_pkgs.is_empty() {
            return None;
        }
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        for name in root_pkgs {
            if !self.by_name.contains_key(name) {
                return None;
            }
            if visited.insert(name.clone()) {
                queue.push_back(name.clone());
            }
        }
        while let Some(name) = queue.pop_front() {
            if let Some(versions) = self.by_name.get(&name) {
                for pkg in versions {
                    for dep_raw in &pkg.deps_raw {
                        if let Some(dep_name) = dep_raw.split_whitespace().next()
                            && !dep_name.is_empty()
                            && visited.insert(dep_name.to_string())
                        {
                            queue.push_back(dep_name.to_string());
                        }
                    }
                }
            }
        }
        let mut buf = format!("lock-scoped:v2:{}\n", self.header_hash);
        for name in &visited {
            if let Some(versions) = self.by_name.get(name) {
                for pkg in versions {
                    buf.push_str(&pkg.name);
                    buf.push('@');
                    buf.push_str(&pkg.version);
                    buf.push('|');
                    buf.push_str(&pkg.source);
                    buf.push('|');
                    buf.push_str(&pkg.checksum);
                    buf.push('|');
                    for dep_raw in &pkg.deps_raw {
                        buf.push_str(dep_raw);
                        buf.push(',');
                    }
                    buf.push('\n');
                }
            }
        }
        Some(sha256_hex(buf.as_bytes()))
    }
}

/// Cached lookup for parsed `CargoLockIndex` keyed by `(lock_path, expected_sha)`.
/// Verifies `sha256_hex(&bytes) == expected_sha` before caching to eliminate TOCTOU poisoning.
pub(super) fn cached_cargo_lock_index(
    workspace_root: &Path,
    lock_rel: &str,
    expected_sha: &str,
) -> Option<Arc<CargoLockIndex>> {
    type CacheMap = BTreeMap<(String, String), Option<Arc<CargoLockIndex>>>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    let key = (format!("{}:{lock_rel}", workspace_root.display()), expected_sha.to_string());
    {
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(found) = guard.get(&key) {
            return found.clone();
        }
    }
    let bytes = std::fs::read(workspace_root.join(lock_rel)).ok()?;
    if sha256_hex(&bytes) != expected_sha {
        return None;
    }
    let parsed = CargoLockIndex::parse(&bytes).map(Arc::new);
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if guard.len() > 32 {
        guard.clear();
    }
    guard.insert(key, parsed.clone());
    parsed
}

/// Cached lookup for crate `[package] name` keyed by `(toml_rel, expected_sha)`.
/// Verifies `sha256_hex(&bytes) == expected_sha` before caching to eliminate TOCTOU poisoning.
pub(super) fn cached_cargo_pkg_name(
    workspace_root: &Path,
    toml_rel: &str,
    expected_sha: &str,
) -> Option<String> {
    type CacheMap = BTreeMap<(String, String), Option<String>>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    let key = (format!("{}:{toml_rel}", workspace_root.display()), expected_sha.to_string());
    {
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(found) = guard.get(&key) {
            return found.clone();
        }
    }
    let bytes = std::fs::read(workspace_root.join(toml_rel)).ok()?;
    if sha256_hex(&bytes) != expected_sha {
        return None;
    }
    let parsed = extract_cargo_package_name(&bytes);
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if guard.len() > 512 {
        guard.clear();
    }
    guard.insert(key, parsed.clone());
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_cargo_toml_hash_ignores_comments_but_preserves_multiline_strings() {
        let a = b"[package]\nname = \"demo\" # comment 1\n\nversion = \"0.1.0\"\ndesc = \"#not-a-comment\"\n";
        let b = b"# header comment\n[package]\n  name = \"demo\"\nversion = \"0.1.0\" # other\ndesc = \"#not-a-comment\"\n";
        let c = b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndesc = \"#different\"\n";
        assert_eq!(semantic_cargo_toml_hash(a), semantic_cargo_toml_hash(b));
        assert_ne!(semantic_cargo_toml_hash(a), semantic_cargo_toml_hash(c));

        let ml1 = b"[package]\ndescription = \"\"\"\n# line1\n\"\"\"\n";
        let ml2 = b"[package]\ndescription = \"\"\"\n# line2\n\"\"\"\n";
        assert_ne!(semantic_cargo_toml_hash(ml1), semantic_cargo_toml_hash(ml2));
    }

    #[test]
    fn scoped_cargo_lock_hash_isolates_unrelated_crates_and_catches_multiversion_switches() {
        let lock_v1 = br#"
version = 4

[[package]]
name = "crate-a"
version = "0.1.0"
dependencies = [
 "shared-dep 1.0.0",
]

[[package]]
name = "crate-b"
version = "0.1.0"
dependencies = [
 "only-b-dep",
 "shared-dep 2.0.0",
]

[[package]]
name = "shared-dep"
version = "1.0.0"
checksum = "aaa1"

[[package]]
name = "shared-dep"
version = "2.0.0"
checksum = "aaa2"

[[package]]
name = "only-b-dep"
version = "1.0.0"
checksum = "bbb1"
"#;
        let lock_b_changed = br#"
version = 4

[[package]]
name = "crate-a"
version = "0.1.0"
dependencies = [
 "shared-dep 1.0.0",
]

[[package]]
name = "crate-b"
version = "0.1.0"
dependencies = [
 "only-b-dep",
 "shared-dep 2.0.0",
]

[[package]]
name = "shared-dep"
version = "1.0.0"
checksum = "aaa1"

[[package]]
name = "shared-dep"
version = "2.0.0"
checksum = "aaa2"

[[package]]
name = "only-b-dep"
version = "1.0.1"
checksum = "bbb2"
"#;
        let lock_a_switched_ver = br#"
version = 4

[[package]]
name = "crate-a"
version = "0.1.0"
dependencies = [
 "shared-dep 2.0.0",
]

[[package]]
name = "crate-b"
version = "0.1.0"
dependencies = [
 "only-b-dep",
 "shared-dep 2.0.0",
]

[[package]]
name = "shared-dep"
version = "1.0.0"
checksum = "aaa1"

[[package]]
name = "shared-dep"
version = "2.0.0"
checksum = "aaa2"

[[package]]
name = "only-b-dep"
version = "1.0.0"
checksum = "bbb1"
"#;
        let idx1 = CargoLockIndex::parse(lock_v1).unwrap();
        let idx2 = CargoLockIndex::parse(lock_b_changed).unwrap();
        let idx3 = CargoLockIndex::parse(lock_a_switched_ver).unwrap();
        let pkg_a: BTreeSet<String> = ["crate-a".to_string()].into_iter().collect();
        let pkg_b: BTreeSet<String> = ["crate-b".to_string()].into_iter().collect();

        assert_eq!(idx1.scoped_hash(&pkg_a), idx2.scoped_hash(&pkg_a));
        assert_ne!(idx1.scoped_hash(&pkg_b), idx2.scoped_hash(&pkg_b));
        assert_ne!(
            idx1.scoped_hash(&pkg_a),
            idx3.scoped_hash(&pkg_a),
            "switching crate-a from shared-dep 1.0.0 to 2.0.0 must invalidate crate-a"
        );
    }
}
