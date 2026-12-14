use crate::ast_graph::DependencyGraph;
use std::collections::BTreeSet;

fn normalized_rust_mod_path(tf: &str) -> String {
    let stripped = tf.strip_suffix(".rs").unwrap_or(tf);
    let stripped = stripped.strip_suffix("/mod").unwrap_or(stripped);
    stripped.replace('/', "::")
}

/// Splits a safe Rust `-k` OR-expression (`a|b|c`) into individual libtest filter terms.
/// Conservative: expressions with whitespace, leading `-` flags, or empty segments stay unsplit.
#[must_use]
pub(super) fn split_rust_k_or_terms(k_pat: &str) -> Vec<&str> {
    let trimmed = k_pat.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('-') || trimmed.chars().any(char::is_whitespace) {
        return vec![trimmed];
    }
    if trimmed.contains('|') {
        let parts: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|p| !p.is_empty() && !p.starts_with('-') && !p.chars().any(char::is_whitespace))
        {
            return parts;
        }
    }
    vec![trimmed]
}

/// Evaluates whether a Rust test name matches `-k` (supporting safe `a|b|c` OR-expressions).
#[must_use]
pub(super) fn rust_test_name_matches_k(name: &str, k_pat: &str, exact: bool) -> bool {
    let terms = split_rust_k_or_terms(k_pat);
    if terms.is_empty() {
        return true;
    }
    if exact {
        terms.contains(&name)
    } else {
        terms.iter().any(|term| name.contains(*term))
    }
}

fn is_generic_rust_mod_name(seg: &str) -> bool {
    matches!(
        seg,
        "tests"
            | "test"
            | "mod"
            | "unit"
            | "units"
            | "spec"
            | "specs"
            | "suite"
            | "integration"
            | "helpers"
            | "common"
    )
}

fn is_generic_rust_tail_segment(seg: &str) -> bool {
    seg.len() <= 4 || is_generic_rust_mod_name(seg)
}

struct ParsedRustKTerm<'a> {
    raw: &'a str,
    specific_tail: Option<&'a str>,
    parent_seg: Option<&'a str>,
}

fn parse_rust_k_term(term: &str) -> ParsedRustKTerm<'_> {
    if let Some((prefix, tail)) = term.rsplit_once("::") {
        let parent = prefix
            .rsplit("::")
            .find(|p| !p.is_empty() && !is_generic_rust_mod_name(p));
        let specific_tail = (!tail.is_empty() && !is_generic_rust_tail_segment(tail)).then_some(tail);
        ParsedRustKTerm {
            raw: term,
            specific_tail,
            parent_seg: parent,
        }
    } else {
        ParsedRustKTerm {
            raw: term,
            specific_tail: Some(term),
            parent_seg: None,
        }
    }
}

fn term_matches_symbol(sym: &str, term: &ParsedRustKTerm<'_>) -> bool {
    sym.contains(term.raw)
        || term.specific_tail.is_some_and(|t| sym.contains(t))
        || (term.specific_tail.is_none() && term.parent_seg.is_some_and(|p| sym.contains(p)))
}

fn term_matches_mod_decl(m: &crate::ast_graph::RustModDecl, term: &ParsedRustKTerm<'_>) -> bool {
    m.name.contains(term.raw)
        || term.specific_tail.is_some_and(|t| m.name.contains(t))
        || (term.specific_tail.is_none() && term.parent_seg.is_some_and(|p| m.name.contains(p)))
        || m.custom_path.as_deref().is_some_and(|cp| {
            cp.contains(term.raw)
                || (term.specific_tail.is_none() && term.parent_seg.is_some_and(|p| cp.contains(p)))
        })
}

fn resolve_custom_mod_path(declaring_file: &str, custom_path: &str) -> Option<String> {
    let parent = std::path::Path::new(declaring_file)
        .parent()
        .unwrap_or_else(|| std::path::Path::new(""));
    let joined = parent.join(custom_path);
    let mut parts: Vec<String> = Vec::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn resolve_crate_include_path(
    graph: &DependencyGraph,
    declaring_file: &str,
    rel_from_crate: &str,
) -> Option<String> {
    let clean_rel = rel_from_crate.trim_start_matches('/');
    if clean_rel.is_empty() {
        return None;
    }
    let mut cur = declaring_file.rsplit_once('/').map_or("", |(d, _)| d);
    loop {
        let candidate_manifest = if cur.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{cur}/Cargo.toml")
        };
        if graph.files.contains_key(&candidate_manifest) {
            return resolve_custom_mod_path(&candidate_manifest, clean_rel);
        }
        if cur.is_empty() {
            break;
        }
        cur = cur.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    None
}

/// Collects transitively included `.rs` files declared via static `include!("...")` or
/// `include!(concat!(env!("CARGO_MANIFEST_DIR"), "/..."))` so `-k` pruning never drops
/// a parent module whose tests live inside an included fragment.
/// Returns `(resolved_included_files, has_unresolved_or_dynamic_include)`.
fn collect_static_rust_includes(graph: &DependencyGraph, root_file: &str) -> (Vec<String>, bool) {
    let mut resolved = Vec::new();
    let mut visited = BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    visited.insert(root_file.to_string());
    queue.push_back(root_file.to_string());
    let mut has_unresolved = false;

    while let Some(cur) = queue.pop_front() {
        let Some(node) = graph.files.get(&cur) else {
            continue;
        };
        for sym in &node.parsed.defined_symbols {
            let target_opt = if let Some(rel) = sym.strip_prefix("rust_static_include:") {
                resolve_custom_mod_path(&cur, rel)
            } else if let Some(rel) = sym.strip_prefix("rust_static_include_crate:") {
                resolve_crate_include_path(graph, &cur, rel)
            } else {
                continue;
            };
            let Some(inc_path) = target_opt else {
                has_unresolved = true;
                continue;
            };
            if !graph.files.contains_key(&inc_path) {
                has_unresolved = true;
                continue;
            }
            if visited.insert(inc_path.clone()) {
                resolved.push(inc_path.clone());
                if resolved.len() >= 64 {
                    has_unresolved = true;
                    return (resolved, has_unresolved);
                }
                queue.push_back(inc_path);
            }
        }
    }
    (resolved, has_unresolved)
}

/// Prunes `.rs` target test files for a simple `-k` substring or `a|b` OR filter using the indexed
/// `symbol_to_test_files` map, inline/custom `rust_mods`, and normalized module/path names.
///
/// Soundness invariants (zero false negatives):
/// - Non-`.rs` targets are never pruned here (preserving pytest/vitest `-k` boolean & case rules).
/// - Patterns containing whitespace or leading flags (`-`) bypass pruning.
/// - Generic trailing module names in scoped patterns (e.g. `foo::tests`) never match unrelated
///   `mod tests` files across a crate; they anchor on the nearest non-generic parent segment (`foo`).
/// - If any term in a `|` OR-expression has no non-generic anchor or matches 0 files statically,
///   the original target list is returned unchanged.
/// - Target files referenced via matching `#[path = "..."] mod ...;` declarations are preserved.
/// - Any `.rs` file whose parsed `test_symbols` is empty (potential macro-generated tests) or
///   that signals compile-time `include!` (`rust_dynamic_include`) is conservatively kept.
pub(super) fn prune_targets_for_k_filter(
    graph: &DependencyGraph,
    targets: Vec<String>,
    k_pat: &str,
) -> Vec<String> {
    let trimmed = k_pat.trim();
    if targets.len() <= 1
        || trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.chars().any(char::is_whitespace)
    {
        return targets;
    }

    let raw_terms = split_rust_k_or_terms(trimmed);
    if raw_terms.is_empty() {
        return targets;
    }
    let parsed_terms: Vec<ParsedRustKTerm<'_>> =
        raw_terms.iter().map(|t| parse_rust_k_term(t)).collect();
    if parsed_terms
        .iter()
        .any(|t| t.specific_tail.is_none() && t.parent_seg.is_none())
    {
        return targets;
    }

    let mut matched_rs_files_per_term: Vec<BTreeSet<&str>> =
        vec![BTreeSet::new(); parsed_terms.len()];
    for (sym, files) in &graph.symbol_to_test_files {
        for (idx, term) in parsed_terms.iter().enumerate() {
            if term_matches_symbol(sym, term) {
                for f in files {
                    if f.ends_with(".rs") {
                        matched_rs_files_per_term[idx].insert(f.as_str());
                    }
                }
            }
        }
    }

    // Collect files referenced by matching `#[path = "..."] mod ...;` declarations across the graph
    // so renamed external module files are never dropped when filtering by module name, and also
    // record every file declared as a standalone `mod` so pure `include!()` fragments can be folded
    // into their kept owner file without dropping dual-role (`mod` + `include!()`) modules.
    let mut custom_path_targets_per_term: Vec<BTreeSet<String>> =
        vec![BTreeSet::new(); parsed_terms.len()];
    let mut standalone_rs_mods: BTreeSet<String> = BTreeSet::new();
    for (decl_path, node) in &graph.files {
        if !decl_path.ends_with(".rs") {
            continue;
        }
        let decl_dir = decl_path.rsplit_once('/').map_or("", |(d, _)| d);
        let decl_stem = decl_path
            .rsplit_once('/')
            .map_or(decl_path.as_str(), |(_, f)| f)
            .strip_suffix(".rs")
            .unwrap_or("");
        let mod_base_dir = if matches!(decl_stem, "lib" | "main" | "mod") {
            decl_dir.to_string()
        } else if decl_dir.is_empty() {
            decl_stem.to_string()
        } else {
            format!("{decl_dir}/{decl_stem}")
        };
        let stem_anchor = if mod_base_dir.is_empty() {
            "mod.rs".to_string()
        } else {
            format!("{mod_base_dir}/mod.rs")
        };
        for m in &node.parsed.rust_mods {
            if let Some(cp) = m.custom_path.as_deref() {
                for resolved_cp in [
                    resolve_custom_mod_path(decl_path, cp),
                    resolve_custom_mod_path(&stem_anchor, cp),
                ]
                .into_iter()
                .flatten()
                {
                    if graph.files.contains_key(&resolved_cp) {
                        standalone_rs_mods.insert(resolved_cp.clone());
                    }
                    for (idx, term) in parsed_terms.iter().enumerate() {
                        if term_matches_mod_decl(m, term) {
                            custom_path_targets_per_term[idx].insert(resolved_cp.clone());
                        }
                    }
                }
            } else if !m.is_inline {
                for base in [decl_dir, mod_base_dir.as_str()] {
                    let c1 = if base.is_empty() {
                        format!("{}.rs", m.name)
                    } else {
                        format!("{base}/{}.rs", m.name)
                    };
                    let c2 = if base.is_empty() {
                        format!("{}/mod.rs", m.name)
                    } else {
                        format!("{base}/{}/mod.rs", m.name)
                    };
                    if graph.files.contains_key(&c1) {
                        standalone_rs_mods.insert(c1);
                    }
                    if graph.files.contains_key(&c2) {
                        standalone_rs_mods.insert(c2);
                    }
                }
            }
        }
    }

    let mut kept = Vec::with_capacity(targets.len());
    let mut matched_per_term = vec![0usize; parsed_terms.len()];
    let mut total_rs = 0usize;
    let mut owner_includes: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();

    for tf in &targets {
        if !tf.ends_with(".rs") {
            kept.push(tf.clone());
            continue;
        }
        total_rs += 1;
        let mod_path = normalized_rust_mod_path(tf);
        let node_opt = graph.files.get(tf);
        let (included_files, has_unresolved_include) = collect_static_rust_includes(graph, tf);
        let mut any_term_matched = false;

        for (idx, term) in parsed_terms.iter().enumerate() {
            let path_or_mod = tf.contains(term.raw)
                || mod_path.contains(term.raw)
                || term.specific_tail.is_some_and(|t| mod_path.contains(t))
                || (term.specific_tail.is_none()
                    && term
                        .parent_seg
                        .is_some_and(|p| tf.contains(p) || mod_path.contains(p)));
            let inline_mod = node_opt.is_some_and(|node| {
                node.parsed
                    .rust_mods
                    .iter()
                    .any(|m| term_matches_mod_decl(m, term))
            }) || included_files.iter().any(|inc| {
                graph.files.get(inc).is_some_and(|inc_node| {
                    inc_node
                        .parsed
                        .rust_mods
                        .iter()
                        .any(|m| term_matches_mod_decl(m, term))
                })
            });
            let custom_path_hit = custom_path_targets_per_term[idx].contains(tf.as_str());
            let direct_sym = matched_rs_files_per_term[idx].contains(tf.as_str())
                || node_opt.is_some_and(|node| {
                    node.parsed
                        .test_symbols
                        .iter()
                        .any(|sym| term_matches_symbol(sym, term))
                })
                || included_files.iter().any(|inc| {
                    matched_rs_files_per_term[idx].contains(inc.as_str())
                        || graph.files.get(inc).is_some_and(|inc_node| {
                            inc_node
                                .parsed
                                .test_symbols
                                .iter()
                                .any(|sym| term_matches_symbol(sym, term))
                        })
                });
            if direct_sym || path_or_mod || inline_mod || custom_path_hit {
                matched_per_term[idx] += 1;
                any_term_matched = true;
            }
        }

        if any_term_matched {
            if !included_files.is_empty() {
                owner_includes.insert(tf.clone(), included_files);
            }
            kept.push(tf.clone());
            continue;
        }
        let included_maybe_macro_or_dynamic = has_unresolved_include
            || included_files.iter().any(|inc| {
                graph.files.get(inc).is_none_or(|inc_node| {
                    inc_node.parsed.test_symbols.is_empty()
                        || inc_node
                            .parsed
                            .defined_symbols
                            .iter()
                            .any(|s| s == "rust_dynamic_include")
                })
            });
        let maybe_macro_or_include = included_maybe_macro_or_dynamic
            || node_opt.is_none_or(|node| {
                node.parsed.test_symbols.is_empty()
                    || node
                        .parsed
                        .defined_symbols
                        .iter()
                        .any(|s| s == "rust_dynamic_include")
            });
        if maybe_macro_or_include {
            if !included_files.is_empty() {
                owner_includes.insert(tf.clone(), included_files);
            }
            kept.push(tf.clone());
        }
    }

    if total_rs == 0 || matched_per_term.contains(&0) {
        return targets;
    }

    // Fold pure static `include!()` fragments into their surviving same-crate owner file so
    // subfile `-k` runs do not invoke Cargo separately on an unaddressable fragment (which always
    // yields 0 matches and prevents instant cache hits). Preserve standalone `mod` files,
    // crate/target roots, cross-crate includes, directly targeted fragments, and at least one
    // surviving file in any cyclic `include!()` graph.
    if kept.len() > 1 && !owner_includes.is_empty() {
        let is_crate_target_root = |p: &str| -> bool {
            let fname = p.rsplit_once('/').map_or(p, |(_, f)| f);
            matches!(fname, "lib.rs" | "main.rs" | "build.rs")
                || p.starts_with("tests/")
                || p.contains("/tests/")
                || p.starts_with("examples/")
                || p.contains("/examples/")
                || p.starts_with("benches/")
                || p.contains("/benches/")
                || p.starts_with("src/bin/")
                || p.contains("/src/bin/")
        };
        let crate_dir_in_graph = |p: &str| -> Option<String> {
            let mut cur = p.rsplit_once('/').map_or("", |(d, _)| d);
            loop {
                let manifest = if cur.is_empty() {
                    "Cargo.toml".to_string()
                } else {
                    format!("{cur}/Cargo.toml")
                };
                if graph.files.contains_key(&manifest) {
                    return Some(cur.to_string());
                }
                if cur.is_empty() {
                    return None;
                }
                cur = cur.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
        };
        let mut folded: BTreeSet<String> = BTreeSet::new();
        for f in &kept {
            if !f.ends_with(".rs") || standalone_rs_mods.contains(f) || is_crate_target_root(f) {
                continue;
            }
            let f_crate = crate_dir_in_graph(f);
            let has_surviving_same_crate_owner = owner_includes.iter().any(|(owner, incs)| {
                owner != f
                    && !folded.contains(owner)
                    && incs.iter().any(|inc| inc == f)
                    && crate_dir_in_graph(owner) == f_crate
            });
            if has_surviving_same_crate_owner {
                folded.insert(f.clone());
            }
        }
        if !folded.is_empty() {
            kept.retain(|f| !folded.contains(f));
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast_graph::{DependencyGraph, FileNode, ParsedPythonFile, RustModDecl};

    fn make_rs_node(path: &str, test_symbols: &[&str], mods: Vec<RustModDecl>) -> FileNode {
        FileNode {
            path: path.to_string(),
            sha256: "raw".to_string(),
            semantic_sha256: "sem".to_string(),
            api_semantic_sha256: "api".to_string(),
            stamp: None,
            is_test: true,
            is_conftest: false,
            is_config: false,
            parsed: ParsedPythonFile {
                test_symbols: test_symbols.iter().map(|s| (*s).to_string()).collect(),
                rust_mods: mods,
                ..ParsedPythonFile::default()
            },
        }
    }

    #[test]
    fn prunes_unrelated_rust_files_while_matching_mod_paths_inline_mods_and_scoped_k() {
        let mut graph = DependencyGraph::new();
        graph.files.insert(
            "crates/a/src/target/mod.rs".to_string(),
            make_rs_node("crates/a/src/target/mod.rs", &["test_special_needle"], Vec::new()),
        );
        graph.files.insert(
            "crates/a/src/inline_holder.rs".to_string(),
            make_rs_node(
                "crates/a/src/inline_holder.rs",
                &["test_alpha"],
                vec![RustModDecl {
                    name: "custom_inline_suite".to_string(),
                    custom_path: None,
                    is_inline: true,
                    is_cfg_test: true,
                }],
            ),
        );
        graph.files.insert(
            "crates/a/src/unrelated.rs".to_string(),
            make_rs_node("crates/a/src/unrelated.rs", &["test_beta"], Vec::new()),
        );
        graph.files.insert(
            "crates/a/src/macro_only.rs".to_string(),
            make_rs_node("crates/a/src/macro_only.rs", &[], Vec::new()),
        );
        graph.symbol_to_test_files.insert(
            "test_special_needle".to_string(),
            vec!["crates/a/src/target/mod.rs".to_string()],
        );

        let targets = vec![
            "crates/a/src/target/mod.rs".to_string(),
            "crates/a/src/inline_holder.rs".to_string(),
            "crates/a/src/unrelated.rs".to_string(),
            "crates/a/src/macro_only.rs".to_string(),
            "tests/test_py.py".to_string(),
        ];

        // Scoped `mod::fn` pattern matches target/mod.rs (stripping `/mod.rs`) and drops unrelated.rs
        let pruned = prune_targets_for_k_filter(&graph, targets.clone(), "target::test_special_needle");
        assert!(pruned.contains(&"crates/a/src/target/mod.rs".to_string()));
        assert!(pruned.contains(&"crates/a/src/macro_only.rs".to_string()));
        assert!(pruned.contains(&"tests/test_py.py".to_string()));
        assert!(!pruned.contains(&"crates/a/src/unrelated.rs".to_string()));

        // Inline `mod` name matches inline_holder.rs
        let inline_pruned = prune_targets_for_k_filter(&graph, targets.clone(), "custom_inline_suite");
        assert!(inline_pruned.contains(&"crates/a/src/inline_holder.rs".to_string()));
        assert!(!inline_pruned.contains(&"crates/a/src/unrelated.rs".to_string()));

        // Zero-match pattern falls back to original targets
        let fallback = prune_targets_for_k_filter(&graph, targets.clone(), "nonexistent_symbol");
        assert_eq!(fallback, targets);
    }

    #[test]
    fn scoped_generic_tests_tail_does_not_match_unrelated_mod_tests_files() {
        let mut graph = DependencyGraph::new();
        let make_inline_tests = || {
            vec![RustModDecl {
                name: "tests".to_string(),
                custom_path: None,
                is_inline: true,
                is_cfg_test: true,
            }]
        };
        graph.files.insert(
            "crates/a/src/route_competition/tests.rs".to_string(),
            make_rs_node("crates/a/src/route_competition/tests.rs", &["test_route"], Vec::new()),
        );
        graph.files.insert(
            "crates/a/src/other_a.rs".to_string(),
            make_rs_node("crates/a/src/other_a.rs", &["test_a"], make_inline_tests()),
        );
        graph.files.insert(
            "crates/a/src/other_b.rs".to_string(),
            make_rs_node("crates/a/src/other_b.rs", &["test_b"], make_inline_tests()),
        );
        let targets = vec![
            "crates/a/src/route_competition/tests.rs".to_string(),
            "crates/a/src/other_a.rs".to_string(),
            "crates/a/src/other_b.rs".to_string(),
        ];

        let pruned = prune_targets_for_k_filter(&graph, targets, "route_competition::tests");
        assert_eq!(pruned, vec!["crates/a/src/route_competition/tests.rs".to_string()]);
    }

    #[test]
    fn splits_and_prunes_pipe_or_rust_k_patterns() {
        assert_eq!(split_rust_k_or_terms("alpha|beta|gamma"), vec!["alpha", "beta", "gamma"]);
        assert_eq!(split_rust_k_or_terms("alpha|-flag"), vec!["alpha|-flag"]);
        assert!(rust_test_name_matches_k("mod_x::beta_case", "alpha|beta", false));
        assert!(!rust_test_name_matches_k("mod_x::delta_case", "alpha|beta", false));

        let mut graph = DependencyGraph::new();
        graph.files.insert(
            "crates/a/src/f1.rs".to_string(),
            make_rs_node("crates/a/src/f1.rs", &["test_alpha_one"], Vec::new()),
        );
        graph.files.insert(
            "crates/a/src/f2.rs".to_string(),
            make_rs_node("crates/a/src/f2.rs", &["test_beta_two"], Vec::new()),
        );
        graph.files.insert(
            "crates/a/src/f3.rs".to_string(),
            make_rs_node("crates/a/src/f3.rs", &["test_gamma_three"], Vec::new()),
        );
        let targets = vec![
            "crates/a/src/f1.rs".to_string(),
            "crates/a/src/f2.rs".to_string(),
            "crates/a/src/f3.rs".to_string(),
        ];
        let pruned = prune_targets_for_k_filter(&graph, targets.clone(), "alpha_one|beta_two");
        assert_eq!(
            pruned,
            vec![
                "crates/a/src/f1.rs".to_string(),
                "crates/a/src/f2.rs".to_string(),
            ]
        );

        // If any term in a `|` expression has 0 static matches, fall back to full targets
        let partial_unmatched =
            prune_targets_for_k_filter(&graph, targets.clone(), "alpha_one|unknown_term");
        assert_eq!(partial_unmatched, targets);
    }

    #[test]
    fn preserves_short_parent_mod_and_custom_path_mod_targets() {
        let mut graph = DependencyGraph::new();
        graph.files.insert(
            "crates/a/src/auth.rs".to_string(),
            make_rs_node(
                "crates/a/src/auth.rs",
                &["ok"],
                vec![RustModDecl {
                    name: "tests".to_string(),
                    custom_path: None,
                    is_inline: true,
                    is_cfg_test: true,
                }],
            ),
        );
        graph.files.insert(
            "crates/a/src/other.rs".to_string(),
            make_rs_node("crates/a/src/other.rs", &["other_ok"], Vec::new()),
        );
        graph.files.insert(
            "crates/a/src/lib.rs".to_string(),
            make_rs_node(
                "crates/a/src/lib.rs",
                &["lib_ok"],
                vec![RustModDecl {
                    name: "billing".to_string(),
                    custom_path: Some("impl_v2.rs".to_string()),
                    is_inline: false,
                    is_cfg_test: false,
                }],
            ),
        );
        graph.files.insert(
            "crates/a/src/impl_v2.rs".to_string(),
            make_rs_node("crates/a/src/impl_v2.rs", &["ok"], Vec::new()),
        );

        let targets = vec![
            "crates/a/src/auth.rs".to_string(),
            "crates/a/src/other.rs".to_string(),
            "crates/a/src/lib.rs".to_string(),
            "crates/a/src/impl_v2.rs".to_string(),
        ];

        // Short 4-char parent segment (`auth::tests`) must keep `auth.rs` and prune `other.rs`
        let auth_pruned = prune_targets_for_k_filter(&graph, targets.clone(), "auth::tests");
        assert!(auth_pruned.contains(&"crates/a/src/auth.rs".to_string()));
        assert!(!auth_pruned.contains(&"crates/a/src/other.rs".to_string()));

        // `#[path = "impl_v2.rs"] mod billing;` must keep `impl_v2.rs` for `billing::tests`
        let billing_pruned = prune_targets_for_k_filter(&graph, targets, "billing::tests");
        assert!(billing_pruned.contains(&"crates/a/src/impl_v2.rs".to_string()));
        assert!(!billing_pruned.contains(&"crates/a/src/other.rs".to_string()));
    }

    #[test]
    fn preserves_parent_rust_test_file_for_static_include_test_symbols() {
        let mut graph = DependencyGraph::new();
        let mut parent = make_rs_node(
            "crates/app/src/billing/tests.rs",
            &["local_billing_smoke"],
            Vec::new(),
        );
        parent
            .parsed
            .defined_symbols
            .push("rust_static_include:billing_tests_tail.rs".to_string());
        graph
            .files
            .insert("crates/app/src/billing/tests.rs".to_string(), parent);
        graph.files.insert(
            "crates/app/src/billing/billing_tests_tail.rs".to_string(),
            make_rs_node(
                "crates/app/src/billing/billing_tests_tail.rs",
                &["billing_end_to_end_parity_gate"],
                Vec::new(),
            ),
        );
        graph.files.insert(
            "crates/app/src/other/tests.rs".to_string(),
            make_rs_node("crates/app/src/other/tests.rs", &["other_test"], Vec::new()),
        );

        let targets = vec![
            "crates/app/src/billing/tests.rs".to_string(),
            "crates/app/src/other/tests.rs".to_string(),
        ];

        // Searching for a test defined inside the statically included tail must keep parent tests.rs
        let kept = prune_targets_for_k_filter(
            &graph,
            targets.clone(),
            "billing_end_to_end_parity_gate",
        );
        assert_eq!(kept, vec!["crates/app/src/billing/tests.rs".to_string()]);

        // Searching for an unrelated test still prunes parent tests.rs when both parent & tail symbols are known
        let unrelated = prune_targets_for_k_filter(&graph, targets.clone(), "other_test");
        assert_eq!(unrelated, vec!["crates/app/src/other/tests.rs".to_string()]);

        // CARGO_MANIFEST_DIR include with the same basename as the declaring file must anchor at Cargo.toml, not self
        graph.files.insert(
            "crates/app/Cargo.toml".to_string(),
            make_rs_node("crates/app/Cargo.toml", &[], Vec::new()),
        );
        let mut crate_parent = make_rs_node("crates/app/src/tests.rs", &["local_unit"], Vec::new());
        crate_parent
            .parsed
            .defined_symbols
            .push("rust_static_include_crate:tests.rs".to_string());
        graph
            .files
            .insert("crates/app/src/tests.rs".to_string(), crate_parent);
        graph.files.insert(
            "crates/app/tests.rs".to_string(),
            make_rs_node("crates/app/tests.rs", &["manifest_root_included_test"], Vec::new()),
        );
        let manifest_kept = prune_targets_for_k_filter(
            &graph,
            vec![
                "crates/app/src/tests.rs".to_string(),
                "crates/app/src/other/tests.rs".to_string(),
            ],
            "manifest_root_included_test",
        );
        assert_eq!(manifest_kept, vec!["crates/app/src/tests.rs".to_string()]);

        // Pure included fragment present alongside its owner in targets must fold into the owner
        // so `-k` runs do not re-execute a 0-match fragment on every cached hit.
        let folded = prune_targets_for_k_filter(
            &graph,
            vec![
                "crates/app/src/billing/tests.rs".to_string(),
                "crates/app/src/billing/billing_tests_tail.rs".to_string(),
                "crates/app/src/other/tests.rs".to_string(),
            ],
            "billing_end_to_end_parity_gate",
        );
        assert_eq!(folded, vec!["crates/app/src/billing/tests.rs".to_string()]);

        // Targeting the fragment alone without its owner must still preserve it
        let direct_fragment = prune_targets_for_k_filter(
            &graph,
            vec!["crates/app/src/billing/billing_tests_tail.rs".to_string()],
            "billing_end_to_end_parity_gate",
        );
        assert_eq!(
            direct_fragment,
            vec!["crates/app/src/billing/billing_tests_tail.rs".to_string()]
        );

        // If the included file is ALSO declared as a standalone `mod`, it must NOT be folded away
        graph
            .files
            .get_mut("crates/app/src/billing/tests.rs")
            .unwrap()
            .parsed
            .rust_mods
            .push(RustModDecl {
                name: "billing_tests_tail".to_string(),
                custom_path: Some("billing_tests_tail.rs".to_string()),
                is_inline: false,
                is_cfg_test: false,
            });
        let dual_role = prune_targets_for_k_filter(
            &graph,
            vec![
                "crates/app/src/billing/tests.rs".to_string(),
                "crates/app/src/billing/billing_tests_tail.rs".to_string(),
            ],
            "billing_end_to_end_parity_gate",
        );
        assert_eq!(dual_role.len(), 2);

        // Cyclic `include!()` between two files must NEVER fold both away to an empty list
        let mut cyc_a = make_rs_node("crates/app/src/cyc_a.rs", &["cyc_test"], Vec::new());
        cyc_a
            .parsed
            .defined_symbols
            .push("rust_static_include:cyc_b.rs".to_string());
        let mut cyc_b = make_rs_node("crates/app/src/cyc_b.rs", &["cyc_test"], Vec::new());
        cyc_b
            .parsed
            .defined_symbols
            .push("rust_static_include:cyc_a.rs".to_string());
        graph
            .files
            .insert("crates/app/src/cyc_a.rs".to_string(), cyc_a);
        graph
            .files
            .insert("crates/app/src/cyc_b.rs".to_string(), cyc_b);
        let cyc_kept = prune_targets_for_k_filter(
            &graph,
            vec![
                "crates/app/src/cyc_a.rs".to_string(),
                "crates/app/src/cyc_b.rs".to_string(),
            ],
            "cyc_test",
        );
        assert!(
            !cyc_kept.is_empty(),
            "cyclic include!() must preserve at least one surviving owner"
        );

        // Cross-crate include must NOT fold away a file belonging to a different crate
        graph.files.insert(
            "crates/other_crate/Cargo.toml".to_string(),
            make_rs_node("crates/other_crate/Cargo.toml", &[], Vec::new()),
        );
        let mut cross_owner =
            make_rs_node("crates/other_crate/src/runner.rs", &["cross_test"], Vec::new());
        cross_owner
            .parsed
            .defined_symbols
            .push("rust_static_include:../../app/src/shared_frag.rs".to_string());
        graph
            .files
            .insert("crates/other_crate/src/runner.rs".to_string(), cross_owner);
        graph.files.insert(
            "crates/app/src/shared_frag.rs".to_string(),
            make_rs_node("crates/app/src/shared_frag.rs", &["cross_test"], Vec::new()),
        );
        let cross_kept = prune_targets_for_k_filter(
            &graph,
            vec![
                "crates/other_crate/src/runner.rs".to_string(),
                "crates/app/src/shared_frag.rs".to_string(),
            ],
            "cross_test",
        );
        assert_eq!(cross_kept.len(), 2);

        // Unresolved static include must fail closed and keep parent tests.rs
        graph
            .files
            .remove("crates/app/src/billing/billing_tests_tail.rs");
        let missing = prune_targets_for_k_filter(&graph, targets, "other_test");
        assert!(missing.contains(&"crates/app/src/billing/tests.rs".to_string()));
    }
}
