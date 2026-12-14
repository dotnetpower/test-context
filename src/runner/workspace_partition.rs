use super::cargo_mods::rust_crate_dir_on_disk;
use std::collections::BTreeMap;
use std::path::Path;

/// Returns true when the caller explicitly selected `.rs` file or `file.rs::node` targets
/// (as opposed to whole packages/directories or a targetless workspace run).
pub(super) fn has_explicit_rs_file_targets(
    orig_targets: &[String],
    has_explicit_rs_node: bool,
) -> bool {
    has_explicit_rs_node
        || orig_targets
            .iter()
            .any(|t| t.split("::").next().unwrap_or(t).ends_with(".rs"))
}

/// Partitions `.rs` test file paths by their owning Cargo crate directory relative to `root`.
#[allow(dead_code)]
pub(super) fn partition_rs_targets_by_crate(
    root: &Path,
    rs_files: &[String],
) -> BTreeMap<String, Vec<String>> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for tf in rs_files {
        if !tf.ends_with(".rs") {
            continue;
        }
        let cd = rust_crate_dir_on_disk(root, tf);
        let key = if cd.is_empty() {
            ".".to_string()
        } else {
            cd
        };
        groups.entry(key).or_default().push(tf.clone());
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_explicit_rs_file_and_node_targets() {
        assert!(!has_explicit_rs_file_targets(&[], false));
        assert!(!has_explicit_rs_file_targets(&["crates/a".to_string()], false));
        assert!(has_explicit_rs_file_targets(
            &["crates/a/src/lib.rs".to_string()],
            false
        ));
        assert!(has_explicit_rs_file_targets(
            &["crates/a/src/lib.rs::tests::smoke".to_string()],
            false
        ));
        assert!(has_explicit_rs_file_targets(&[], true));
    }

    #[test]
    fn partitions_rs_targets_by_owning_crate() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("crates/a/src")).unwrap();
        std::fs::create_dir_all(tmp.path().join("crates/b/src")).unwrap();
        std::fs::write(
            tmp.path().join("crates/a/Cargo.toml"),
            "[package]\nname=\"a\"\nversion=\"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("crates/b/Cargo.toml"),
            "[package]\nname=\"b\"\nversion=\"0.1.0\"\n",
        )
        .unwrap();
        let files = vec![
            "crates/a/src/lib.rs".to_string(),
            "crates/b/src/main.rs".to_string(),
            "crates/a/src/util.rs".to_string(),
            "tests/test_py.py".to_string(),
        ];
        let groups = partition_rs_targets_by_crate(tmp.path(), &files);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups["crates/a"].len(), 2);
        assert_eq!(groups["crates/b"].len(), 1);
    }
}
