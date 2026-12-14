//! Scoped context classifier for frontend string literals (`JsToken::StringLit`).
//!
//! Ensures module-specifier-only guards (`> 4096` byte fail-closed limit and Vite `?raw`/`?url`
//! raw-asset import tags) trigger exclusively on strings in actual import, require, mock, glob,
//! or URL-loader positions, preventing large pure CSS/SVG/HTML template literals from poisoning
//! reverse test cacheability with false-positive `fe_dynamic_import` taints.

use super::parser_frontend_lex::JsToken;

/// Maximum byte length allowed for a module specifier or non-import data-reference candidate.
pub(super) const MAX_FRONTEND_SPECIFIER_BYTES: usize = 4096;

fn is_loader_ident(kw: &str) -> bool {
    matches!(
        kw,
        "import"
            | "require"
            | "mock"
            | "doMock"
            | "importActual"
            | "requireActual"
            | "resolve"
            | "URL"
            | "glob"
            | "globEager"
            | "getBuiltinModule"
    )
}

fn is_glob_ident(kw: &str) -> bool {
    matches!(kw, "glob" | "globEager")
}

/// Checks whether the callee immediately preceding `tokens[lparen_idx]` (`JsToken::LParen`)
/// satisfies `pred`, supporting both direct calls (`glob(...)`) and TypeScript generic calls
/// (`import.meta.glob<Record<string, unknown>>(...)`, `vi.importActual<typeof import('./m')>(...)`).
fn callee_before_lparen_matches<F>(tokens: &[JsToken], lparen_idx: usize, pred: F) -> bool
where
    F: Fn(&str) -> bool,
{
    if lparen_idx == 0 {
        return false;
    }
    match tokens.get(lparen_idx - 1) {
        Some(JsToken::Ident(kw)) => pred(kw.as_str()),
        Some(JsToken::Other) => {
            // `JsToken::Other` covers `<` and `>` (and collapsed operator runs). Scan backwards
            // across balanced nested parens/brackets/braces inside `<...>` to find `<callee><...>(`,
            // bounded to prevent pathological scanning on malformed input.
            let mut scan = lparen_idx - 1;
            let mut paren_depth = 0usize;
            let mut bracket_depth = 0usize;
            let mut brace_depth = 0usize;
            let mut steps = 0usize;
            while scan > 0 && steps < 128 {
                scan -= 1;
                steps += 1;
                match &tokens[scan] {
                    JsToken::RParen => paren_depth += 1,
                    JsToken::LParen => {
                        if paren_depth == 0 {
                            return false;
                        }
                        paren_depth -= 1;
                    }
                    JsToken::RBracket => bracket_depth += 1,
                    JsToken::LBracket => {
                        if bracket_depth == 0 {
                            return false;
                        }
                        bracket_depth -= 1;
                    }
                    JsToken::RBrace => brace_depth += 1,
                    JsToken::LBrace => {
                        if brace_depth == 0 {
                            return false;
                        }
                        brace_depth -= 1;
                    }
                    JsToken::Semi => {
                        if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                            return false;
                        }
                    }
                    JsToken::Other
                        if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 =>
                    {
                        if let Some(JsToken::Ident(kw)) = scan.checked_sub(1).and_then(|p| tokens.get(p))
                            && pred(kw.as_str())
                        {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            false
        }
        _ => false,
    }
}

/// Returns `true` when `tokens[idx]` (`JsToken::StringLit`) sits in a module-specifier,
/// dynamic-loader, mock, `new URL(...)`, or `import.meta.glob(...)` position.
pub(super) fn is_import_specifier_string_token(tokens: &[JsToken], idx: usize) -> bool {
    if idx == 0 {
        return false;
    }
    match tokens.get(idx - 1) {
        Some(JsToken::Ident(kw)) if matches!(kw.as_str(), "from" | "import") => true,
        Some(JsToken::LParen) => callee_before_lparen_matches(tokens, idx - 1, is_loader_ident),
        Some(JsToken::LBracket | JsToken::Comma) => is_inside_glob_array_arg(tokens, idx),
        _ => false,
    }
}

fn is_inside_glob_array_arg(tokens: &[JsToken], idx: usize) -> bool {
    let mut scan = idx;
    while scan > 0 {
        scan -= 1;
        match &tokens[scan] {
            JsToken::StringLit(_) | JsToken::Comma => continue,
            JsToken::LBracket => {
                return scan >= 1
                    && matches!(tokens.get(scan - 1), Some(JsToken::LParen))
                    && callee_before_lparen_matches(tokens, scan - 1, is_glob_ident);
            }
            _ => return false,
        }
    }
    false
}

/// Returns `true` when an ordinary (non-import) string literal could plausibly represent a
/// static workspace data file reference (`normalize_data_ref` candidate). Multi-line template
/// strings (inline CSS/SVG/HTML/SQL) and oversized payloads are excluded.
pub(super) fn is_short_single_line_data_ref_candidate(lit: &str) -> bool {
    !lit.is_empty()
        && lit.len() <= MAX_FRONTEND_SPECIFIER_BYTES
        && !lit.contains(['\n', '\r', '\0'])
}

#[cfg(test)]
mod tests {
    use crate::ast_graph::parse_frontend_source;

    #[test]
    fn large_pure_css_template_literal_does_not_trigger_fe_dynamic_import() {
        let mut src = String::from("export function themeCss(): string {\n  return `\n");
        for i in 0..260 {
            src.push_str(&format!(
                "    svg[data-kind=\"panel-{i}\"] {{ fill: #ffffff; stroke: #20262d; }}\n"
            ));
        }
        src.push_str("  `;\n}\n");
        assert!(src.len() > 8192);

        let parsed = parse_frontend_source(&src);
        assert!(
            !parsed.defined_symbols.iter().any(|s| s == "fe_dynamic_import"),
            "large pure CSS template literal must not trigger fe_dynamic_import: {:?}",
            parsed.defined_symbols
        );
    }

    #[test]
    fn oversized_import_specifier_still_fails_closed() {
        let big = "a".repeat(4100);
        let src = format!("import x from './{big}';\n");
        let parsed = parse_frontend_source(&src);
        assert!(
            parsed.defined_symbols.iter().any(|s| s == "fe_dynamic_import"),
            "oversized module import specifier must fail closed"
        );
    }

    #[test]
    fn raw_query_tag_applies_only_to_import_contexts_not_ordinary_strings() {
        let imp_src = "import css from './styles.css?raw';\n";
        let imp_parsed = parse_frontend_source(imp_src);
        assert!(
            imp_parsed
                .defined_symbols
                .iter()
                .any(|s| s == "fe_raw_import:./styles.css"),
            "static import with ?raw must emit fe_raw_import"
        );

        let glob_src = "const mods = import.meta.glob(['./a.css?raw', './b.css?inline']);\n";
        let glob_parsed = parse_frontend_source(glob_src);
        assert!(
            glob_parsed
                .defined_symbols
                .iter()
                .any(|s| s == "fe_raw_import:./a.css")
                && glob_parsed
                    .defined_symbols
                    .iter()
                    .any(|s| s == "fe_raw_import:./b.css"),
            "glob array entries with ?raw/?inline must emit fe_raw_import: {:?}",
            glob_parsed.defined_symbols
        );

        let plain_src = "export const doc = './styles.css?raw';\nexport const href = 'https://example.com?url=1';\n";
        let plain_parsed = parse_frontend_source(plain_src);
        assert!(
            !plain_parsed
                .defined_symbols
                .iter()
                .any(|s| s.starts_with("fe_raw_import:")),
            "ordinary non-import strings must not emit fe_raw_import: {:?}",
            plain_parsed.defined_symbols
        );
    }

    #[test]
    fn short_single_line_data_ref_still_extracted_outside_imports() {
        let src = "export const FIXTURE = 'fixtures/sample.json';\n";
        let parsed = parse_frontend_source(src);
        assert!(
            parsed.data_refs.iter().any(|r| r == "fixtures/sample.json"),
            "short single-line static data ref must still be tracked: {:?}",
            parsed.data_refs
        );
    }

    #[test]
    fn generic_loader_calls_and_large_glob_arrays_are_classified_as_import_specifiers() {
        let generic_src = "const a = import.meta.glob<string>('./g1.css?raw');\n\
            const b = import.meta.glob<Record<string, () => Promise<string>>>(['./g2.css?inline']);\n\
            const c = await vi.importActual<typeof import('./m')>('./g3.css?raw');\n";
        let parsed = parse_frontend_source(generic_src);
        for expected in [
            "fe_raw_import:./g1.css",
            "fe_raw_import:./g2.css",
            "fe_raw_import:./g3.css",
        ] {
            assert!(
                parsed.defined_symbols.iter().any(|s| s == expected),
                "missing expected generic loader raw import tag {expected}: {:?}",
                parsed.defined_symbols
            );
        }

        let mut entries = Vec::new();
        for i in 0..40 {
            if i == 35 {
                entries.push("'./entry35.css?raw'".to_string());
            } else {
                entries.push(format!("'./entry{i}.ts'"));
            }
        }
        let large_glob = format!("const many = import.meta.glob([{}]);\n", entries.join(", "));
        let large_parsed = parse_frontend_source(&large_glob);
        assert!(
            large_parsed
                .defined_symbols
                .iter()
                .any(|s| s == "fe_raw_import:./entry35.css"),
            "glob array entry #36 must still emit fe_raw_import: {:?}",
            large_parsed.defined_symbols
        );

        let oversized_pkg = "a".repeat(4100);
        let cr_src = format!(
            "import {{ createRequire }} from 'node:module';\nconst req = createRequire(import.meta.url);\nconst x = req('{oversized_pkg}');\n"
        );
        let cr_parsed = parse_frontend_source(&cr_src);
        assert!(
            cr_parsed
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import"),
            "oversized createRequire alias package must fail closed: {:?}",
            cr_parsed.defined_symbols
        );
    }
}
