use super::*;

#[derive(Clone, Debug)]
pub(super) struct GitignoreMatcher {
    pub(super) ignore: GlobSet,
    pub(super) ignore_ranks: Vec<usize>,
    pub(super) dir_only_ignore: GlobSet,
    pub(super) dir_only_ignore_ranks: Vec<usize>,
    pub(super) allow: GlobSet,
    pub(super) allow_ranks: Vec<usize>,
    pub(super) allow_ancestors: BTreeSet<PathBuf>,
}


const MAX_GITIGNORE_BYTES: usize = 256 * 1024;
const MAX_GITIGNORE_RULES: usize = 4096;

fn empty_gitignore_matcher_val() -> GitignoreMatcher {
    GitignoreMatcher {
        ignore: GlobSetBuilder::new().build().unwrap_or_default(),
        ignore_ranks: Vec::new(),
        dir_only_ignore: GlobSetBuilder::new().build().unwrap_or_default(),
        dir_only_ignore_ranks: Vec::new(),
        allow: GlobSetBuilder::new().build().unwrap_or_default(),
        allow_ranks: Vec::new(),
        allow_ancestors: BTreeSet::new(),
    }
}

fn empty_gitignore_matcher_arc() -> std::sync::Arc<GitignoreMatcher> {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<GitignoreMatcher>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::new(empty_gitignore_matcher_val())))
}

pub(super) fn compile_root_gitignore(root: &Path, enabled: bool) -> std::sync::Arc<GitignoreMatcher> {
    use std::os::unix::fs::OpenOptionsExt;

    if !enabled {
        return empty_gitignore_matcher_arc();
    }
    type GitignoreCacheKey = (PathBuf, Option<crate::ast_graph::FileStamp>);
    type GitignoreCacheMap =
        std::collections::HashMap<PathBuf, (GitignoreCacheKey, std::sync::Arc<GitignoreMatcher>)>;
    static GITIGNORE_CACHE: std::sync::OnceLock<std::sync::Mutex<GitignoreCacheMap>> =
        std::sync::OnceLock::new();
    let path = root.join(".gitignore");
    let stamp = crate::ast_graph::file_stamp(&path);
    let key = (path.clone(), stamp);
    let cache =
        GITIGNORE_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Some((cached_key, matcher)) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(root)
        && *cached_key == key
    {
        return std::sync::Arc::clone(matcher);
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let m = empty_gitignore_matcher_arc();
            let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
            if guard.len() > 256 {
                guard.clear();
            }
            guard.insert(root.to_path_buf(), (key, std::sync::Arc::clone(&m)));
            return m;
        }
        Err(_) => {
            // Do not cache transient open errors (e.g., EACCES/EMFILE) as an empty matcher
            return empty_gitignore_matcher_arc();
        }
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return empty_gitignore_matcher_arc();
    }
    let mut raw_bytes = Vec::new();
    if file
        .take((MAX_GITIGNORE_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes)
        .is_err()
        || raw_bytes.len() > MAX_GITIGNORE_BYTES
    {
        // Fail closed on read error or oversized `.gitignore` (>256 KiB) instead of compiling truncated rules.
        return empty_gitignore_matcher_arc();
    }
    let compiled =
        std::sync::Arc::new(compile_root_gitignore_from_bytes(&raw_bytes, empty_gitignore_matcher_val));
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if guard.len() > 256 {
        guard.clear();
    }
    guard.insert(root.to_path_buf(), (key, std::sync::Arc::clone(&compiled)));
    compiled
}

pub(super) fn compile_root_gitignore_from_bytes(
    raw_bytes: &[u8],
    empty: fn() -> GitignoreMatcher,
) -> GitignoreMatcher {
    let text = String::from_utf8_lossy(raw_bytes);
    let est_rules = (raw_bytes.len() / 24).min(1024);
    let mut ignore_builder = GlobSetBuilder::new();
    let mut ignore_ranks = Vec::with_capacity(est_rules);
    let mut dir_only_builder = GlobSetBuilder::new();
    let mut dir_only_ranks = Vec::with_capacity(est_rules / 2);
    let mut allow_builder = GlobSetBuilder::new();
    let mut allow_ranks = Vec::with_capacity(est_rules / 4);
    let mut allow_ancestors = BTreeSet::new();

    let mut active_rules = 0usize;
    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed_start = line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        active_rules += 1;
        if active_rules > MAX_GITIGNORE_RULES {
            // Fail closed on pathological `.gitignore` files with >4096 active rules to avoid
            // excessive GlobSet DFA compilation cost and truncation mismatches.
            return empty();
        }
        let (negated, rest) = if let Some(after_bang) = line.strip_prefix('!') {
            (true, after_bang)
        } else if let Some(escaped) = line.strip_prefix("\\!") {
            (false, escaped)
        } else if let Some(escaped_hash) = line.strip_prefix("\\#") {
            (false, escaped_hash)
        } else {
            (false, line)
        };
        let raw_trimmed = rest.trim();
        let dir_only = raw_trimmed.ends_with('/');
        let cleaned = raw_trimmed.trim_end_matches('/');
        if cleaned.is_empty() || cleaned == "." || cleaned == "**" {
            continue;
        }
        let anchored = cleaned.starts_with('/') || cleaned.contains('/');
        let base = cleaned.trim_start_matches('/');
        if base.is_empty() {
            continue;
        }
        let build_git_glob = |pat: &str| {
            globset::GlobBuilder::new(pat)
                .literal_separator(true)
                .build()
                .ok()
        };
        if negated {
            let mut cur = Path::new(base).parent();
            while let Some(anc) = cur {
                if anc.as_os_str().is_empty() {
                    break;
                }
                let clean_anc: PathBuf = anc
                    .components()
                    .take_while(|c| {
                        let s = c.as_os_str().to_string_lossy();
                        !s.contains(['*', '?', '['])
                    })
                    .collect();
                if !clean_anc.as_os_str().is_empty() {
                    allow_ancestors.insert(clean_anc);
                }
                cur = anc.parent();
            }
            let candidates = if anchored {
                vec![base.to_string(), format!("{base}/**")]
            } else {
                vec![
                    base.to_string(),
                    format!("**/{base}"),
                    format!("{base}/**"),
                    format!("**/{base}/**"),
                ]
            };
            for cand in candidates {
                if let Some(glob) = build_git_glob(&cand) {
                    allow_builder.add(glob);
                    allow_ranks.push(line_idx + 1);
                }
            }
        } else if dir_only {
            let self_dir_cands = if anchored {
                vec![base.to_string()]
            } else {
                vec![base.to_string(), format!("**/{base}")]
            };
            for cand in self_dir_cands {
                if let Some(glob) = build_git_glob(&cand) {
                    dir_only_builder.add(glob);
                    dir_only_ranks.push(line_idx + 1);
                }
            }
            let desc_cands = if anchored {
                vec![format!("{base}/*"), format!("{base}/**/*")]
            } else {
                vec![
                    format!("{base}/*"),
                    format!("{base}/**/*"),
                    format!("**/{base}/*"),
                    format!("**/{base}/**/*"),
                ]
            };
            for cand in desc_cands {
                if let Some(glob) = build_git_glob(&cand) {
                    ignore_builder.add(glob);
                    ignore_ranks.push(line_idx + 1);
                }
            }
        } else {
            let candidates = if anchored {
                vec![base.to_string(), format!("{base}/**")]
            } else {
                vec![
                    base.to_string(),
                    format!("**/{base}"),
                    format!("{base}/**"),
                    format!("**/{base}/**"),
                ]
            };
            for cand in candidates {
                if let Some(glob) = build_git_glob(&cand) {
                    ignore_builder.add(glob);
                    ignore_ranks.push(line_idx + 1);
                }
            }
        }
    }

    let Ok(ignore) = ignore_builder.build() else {
        return empty();
    };
    let Ok(dir_only_ignore) = dir_only_builder.build() else {
        return empty();
    };
    let Ok(allow) = allow_builder.build() else {
        return empty();
    };
    GitignoreMatcher {
        ignore,
        ignore_ranks,
        dir_only_ignore,
        dir_only_ignore_ranks: dir_only_ranks,
        allow,
        allow_ranks,
        allow_ancestors,
    }
}


