use crate::exclusion_policy::is_excluded_dir_name;
use std::path::Path;

/// Returns `true` when a workspace-relative path looks like a secret, credential,
/// key material, or VCS/build-artifact directory that must never be pinned across
/// workspace exclusion boundaries.
pub(crate) fn is_sensitive_or_secret_rel(rel: &Path) -> bool {
    for comp in rel.components() {
        let Some(name) = comp.as_os_str().to_str() else {
            return true;
        };
        // Allow committed repository documentation/workflow templates under `.github/`
        // (still subject to secret-filename, symlink, gitignore, and size checks below),
        // while keeping VCS internals (`.git`), credentials (`.ssh`/`.aws`/`.env`), and
        // build/cache directories strictly blocked.
        if name != ".github" && is_excluded_dir_name(name) {
            return true;
        }
        let low = name.to_ascii_lowercase();
        if matches!(
            low.as_str(),
            ".env"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".credentials"
                | "credentials"
                | "secrets"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
        ) || low.starts_with(".env.")
            || low.ends_with(".env")
            || low.ends_with(".key")
            || low.ends_with(".pem")
            || low.ends_with(".p12")
            || low.ends_with(".pfx")
            || low.ends_with(".jks")
            || low.ends_with(".kdbx")
            || low.contains("secret")
            || low.contains("credential")
            || low.contains("private_key")
            || low.contains("privkey")
        {
            return true;
        }
    }
    false
}

/// Validates whether an explicit compile-time Rust embed target (`include_str!` /
/// `include_bytes!`) residing inside a workspace `excludes` glob (and NOT `.gitignore`)
/// may be safely pinned as a single regular tracked file for Merkle hashing and watching.
///
/// Fails closed on:
/// - sensitive/secret/credential paths or default excluded build/VCS dirs,
/// - any symlink along ancestor components OR at the leaf path,
/// - directories or special non-regular files,
/// - files exceeding `max_file_bytes`.
pub(crate) fn can_pin_excluded_compile_embed(
    workspace_root: &Path,
    rel: &Path,
    full: &Path,
    max_file_bytes: usize,
) -> bool {
    if rel.as_os_str().is_empty() || rel.is_absolute() || is_sensitive_or_secret_rel(rel) {
        return false;
    }
    let mut cur = workspace_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(c) => {
                cur.push(c);
                let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                    return false;
                };
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    let Ok(meta) = std::fs::symlink_metadata(full) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    usize::try_from(meta.len()).is_ok_and(|sz| sz <= max_file_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_regular_template_file_under_excluded_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let rel = Path::new("data/templates/extracted/sample.tpl");
        let full = dir.path().join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, "hello template").unwrap();
        assert!(can_pin_excluded_compile_embed(
            dir.path(),
            rel,
            &full,
            1024 * 1024
        ));

        // Committed static docs under `.github/` may be pinned, while `.github/` secrets and `.git/` remain blocked
        let gh_rel = Path::new(".github/skills/guide/references/playbook.md");
        let gh_full = dir.path().join(gh_rel);
        std::fs::create_dir_all(gh_full.parent().unwrap()).unwrap();
        std::fs::write(&gh_full, "# playbook\n").unwrap();
        assert!(can_pin_excluded_compile_embed(
            dir.path(),
            gh_rel,
            &gh_full,
            1024 * 1024
        ));

        let gh_secret_rel = Path::new(".github/secrets/signing.pem");
        let gh_secret_full = dir.path().join(gh_secret_rel);
        std::fs::create_dir_all(gh_secret_full.parent().unwrap()).unwrap();
        std::fs::write(&gh_secret_full, "key").unwrap();
        assert!(!can_pin_excluded_compile_embed(
            dir.path(),
            gh_secret_rel,
            &gh_secret_full,
            1024 * 1024
        ));

        let git_rel = Path::new(".git/HEAD");
        let git_full = dir.path().join(git_rel);
        std::fs::create_dir_all(git_full.parent().unwrap()).unwrap();
        std::fs::write(&git_full, "ref: refs/heads/main\n").unwrap();
        assert!(!can_pin_excluded_compile_embed(
            dir.path(),
            git_rel,
            &git_full,
            1024 * 1024
        ));
    }

    #[test]
    fn excluded_absent_data_ref_does_not_watch_excluded_runtime_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("data/storage")).unwrap();
        std::fs::create_dir_all(dir.path().join("data/templates")).unwrap();
        std::fs::write(dir.path().join("data/templates/card.tpl"), "hello").unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            concat!(
                "pub const TPL: &str = include_str!(\"../data/templates/card.tpl\");\n",
                "pub fn db_path() -> &'static str { \"data/storage/missing.sqlite3\" }\n",
                "#[cfg(test)]\nmod tests { #[test] fn ok() { assert!(!super::TPL.is_empty()); } }\n",
            ),
        )
        .unwrap();
        let ws = crate::workspace::Workspace::new_with_excludes(
            dir.path(),
            vec![".".to_string()],
            vec!["*.rs".to_string(), "Cargo.toml".to_string()],
            vec!["data/**".to_string()],
            true,
        )
        .unwrap();
        let graph = crate::ast_graph::DependencyGraph::build(
            &ws,
            &crate::policy::MemoryPolicy::default(),
        )
        .unwrap();
        assert!(
            !graph.required_watch_dirs.contains("data/storage"),
            "excluded absent runtime ref must not install inotify watch on data/storage: {:?}",
            graph.required_watch_dirs
        );
        assert!(
            !graph.missing_data_ref_candidates.contains("data/storage/missing.sqlite3"),
            "excluded absent runtime ref must not enter missing_data_ref_candidates: {:?}",
            graph.missing_data_ref_candidates
        );
        assert!(
            graph.pinned_embed_files.contains("data/templates/card.tpl"),
            "explicit include_str! template inside excludes must remain pinned: {:?}",
            graph.pinned_embed_files
        );
    }

    #[test]
    fn rejects_secret_env_key_and_build_artifact_paths() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "data/.env",
            "data/.env.production",
            "data/tls/server.key",
            "data/tls/cert.pem",
            "data/.credentials/api.json",
            "data/app_secret.json",
            "target/debug/out.txt",
            "node_modules/pkg/a.txt",
        ] {
            let rel = Path::new(bad);
            let full = dir.path().join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, "x").unwrap();
            assert!(
                !can_pin_excluded_compile_embed(dir.path(), rel, &full, 1024 * 1024),
                "expected fail-closed for {bad}"
            );
        }
    }

    #[test]
    fn rejects_symlink_ancestor_directory_and_oversized_embed() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("data/sub");
        std::fs::create_dir_all(&target_dir).unwrap();
        assert!(!can_pin_excluded_compile_embed(
            dir.path(),
            Path::new("data/sub"),
            &target_dir,
            1024
        ));

        let big = dir.path().join("data/big.tpl");
        std::fs::write(&big, vec![b'a'; 2048]).unwrap();
        assert!(!can_pin_excluded_compile_embed(
            dir.path(),
            Path::new("data/big.tpl"),
            &big,
            1024
        ));

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("escaped.tpl"), "secret").unwrap();
            let linked_dir = dir.path().join("data/linked");
            std::os::unix::fs::symlink(outside.path(), &linked_dir).unwrap();
            let rel = Path::new("data/linked/escaped.tpl");
            let full = dir.path().join(rel);
            assert!(!can_pin_excluded_compile_embed(
                dir.path(),
                rel,
                &full,
                1024
            ));

            let real = dir.path().join("data/real.tpl");
            let link = dir.path().join("data/link.tpl");
            std::fs::write(&real, "ok").unwrap();
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(!can_pin_excluded_compile_embed(
                dir.path(),
                Path::new("data/link.tpl"),
                &link,
                1024
            ));
        }
    }
}
