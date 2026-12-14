//! Sound static validator for Node.js `createRequire(import.meta.url)` usage.
//!
//! Allows a file importing `createRequire` from `"module"` / `"node:module"` to remain
//! cacheable ONLY when:
//! 1. Every `"module"` / `"node:module"` import in the file is strictly a named ES import of
//!    `createRequire` (no default/namespace imports, no other runtime symbols, no dynamic `require`).
//! 2. Every non-import use of `createRequire` is `const <id> = createRequire(import.meta.url)`.
//! 3. Every non-declaration reference to `<id>` is a direct call `<id>("<bare_third_party_pkg>")`
//!    with a static bare package literal (no relative paths, no Node.js builtins, no value escape,
//!    no member access such as `.resolve`, and no reassignment).

use super::parser_frontend_lex::JsToken;
use std::collections::BTreeSet;

const NODE_BUILTINS: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "sqlite",
    "stream",
    "string_decoder",
    "sys",
    "test",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

fn is_safe_bare_third_party_pkg(raw: &str) -> bool {
    let spec = raw.trim();
    if spec.is_empty()
        || spec.len() > super::frontend_string_context::MAX_FRONTEND_SPECIFIER_BYTES
        || spec != raw
        || spec.chars().any(char::is_whitespace)
        || spec.starts_with('.')
        || spec.starts_with('/')
        || spec.starts_with('#')
        || spec.starts_with('~')
        || spec.starts_with("@/")
        || spec.starts_with("node:")
        || spec.starts_with("file:")
        || spec.starts_with("data:")
        || spec.contains('?')
        || spec.contains('\\')
        || spec
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return false;
    }
    let root_seg = spec.split('/').next().unwrap_or("");
    !NODE_BUILTINS.contains(&root_seg)
}

/// Returns `Some((bare_package_specs, anchor_data_refs))` when the file uses `createRequire` /
/// `"node:module"` in a provably static, bare-third-party-only form, or `None` when the file
/// does not use `createRequire` safely (meaning the caller must keep fail-closed behavior).
pub(super) fn extract_safe_static_create_require_imports(
    source: &str,
    tokens: &[JsToken],
) -> Option<(Vec<String>, Vec<String>)> {
    let n = tokens.len();
    let has_module_or_cr = tokens.iter().any(|t| {
        matches!(t, JsToken::Ident(id) if id == "createRequire")
            || matches!(t, JsToken::StringLit(s) if matches!(s.trim(), "module" | "node:module" | "createRequire"))
    });
    if !has_module_or_cr {
        return None;
    }

    // Any string literal `"createRequire"` (e.g. dynamic property lookup `mod["createRequire"]`) fails closed.
    if tokens
        .iter()
        .any(|t| matches!(t, JsToken::StringLit(s) if s.trim() == "createRequire"))
    {
        return None;
    }

    let mut cr_aliases: BTreeSet<String> = BTreeSet::new();
    let mut import_ident_indices: BTreeSet<usize> = BTreeSet::new();
    let mut matched_module_import_lit_indices: BTreeSet<usize> = BTreeSet::new();

    // 1. Validate every `import { createRequire [as <alias>] } from "node:module" | "module"`.
    let mut i = 0usize;
    while i < n {
        if matches!(tokens.get(i), Some(JsToken::Ident(kw)) if kw == "import")
            && matches!(tokens.get(i + 1), Some(JsToken::LBrace))
        {
            let mut j = i + 2;
            let mut close_brace = None;
            while j < n {
                if matches!(tokens.get(j), Some(JsToken::RBrace)) {
                    close_brace = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(rb) = close_brace
                && matches!(tokens.get(rb + 1), Some(JsToken::Ident(kw)) if kw == "from")
                && let Some(JsToken::StringLit(mod_spec)) = tokens.get(rb + 2)
                && matches!(mod_spec.trim(), "module" | "node:module")
            {
                let inner = &tokens[i + 2..rb];
                // Accept ONLY `{ createRequire }`, `{ createRequire, }`, or `{ createRequire as <alias> [,] }`.
                let mut trimmed = inner;
                if matches!(trimmed.last(), Some(JsToken::Comma)) {
                    trimmed = &trimmed[..trimmed.len() - 1];
                }
                match trimmed {
                    [JsToken::Ident(name)] if name == "createRequire" => {
                        cr_aliases.insert("createRequire".to_string());
                        import_ident_indices.insert(i + 2);
                        matched_module_import_lit_indices.insert(rb + 2);
                        i = rb + 3;
                        continue;
                    }
                    [
                        JsToken::Ident(name),
                        JsToken::Ident(as_kw),
                        JsToken::Ident(alias),
                    ] if name == "createRequire" && as_kw == "as" => {
                        cr_aliases.insert(alias.clone());
                        import_ident_indices.insert(i + 2);
                        import_ident_indices.insert(i + 4);
                        matched_module_import_lit_indices.insert(rb + 2);
                        i = rb + 3;
                        continue;
                    }
                    _ => return None,
                }
            }
        }
        i += 1;
    }

    if cr_aliases.is_empty() {
        return None;
    }

    // Reject any other import/require of `"module"` or `"node:module"` in the file.
    for (idx, tok) in tokens.iter().enumerate() {
        if let JsToken::StringLit(lit) = tok
            && matches!(lit.trim(), "module" | "node:module")
            && !matched_module_import_lit_indices.contains(&idx)
        {
            let is_import_or_req = (idx > 0
                && matches!(
                    tokens.get(idx - 1),
                    Some(JsToken::Ident(kw)) if kw == "from" || kw == "import"
                ))
                || (idx >= 2
                    && matches!(tokens.get(idx - 1), Some(JsToken::LParen))
                    && matches!(
                        tokens.get(idx - 2),
                        Some(JsToken::Ident(kw))
                            if matches!(
                                kw.as_str(),
                                "import"
                                    | "require"
                                    | "importActual"
                                    | "requireActual"
                                    | "getBuiltinModule"
                            )
                    ));
            if is_import_or_req {
                return None;
            }
        }
    }

    // 2. Validate every non-import occurrence of `createRequire` (or its alias) is
    //    `const <req_ident> = createRequire(import.meta.url)` OR
    //    `const <req_ident> = createRequire(<static_resolved_path>)` (e.g. `join(REPO_ROOT, "packages/web/package.json")`).
    let mut req_idents: BTreeSet<String> = BTreeSet::new();
    let mut decl_ident_indices: BTreeSet<usize> = BTreeSet::new();
    let mut anchor_data_refs: BTreeSet<String> = BTreeSet::new();
    let mut lazy_static_paths: Option<super::frontend_static_paths::FrontendStaticPathIndex> = None;

    for (idx, tok) in tokens.iter().enumerate() {
        let JsToken::Ident(id) = tok else {
            continue;
        };
        if import_ident_indices.contains(&idx) {
            continue;
        }
        // Fail closed if an unaliased `createRequire` identifier appears elsewhere when
        // `createRequire` was imported only under an alias (e.g. `globalThis.createRequire`).
        if id == "createRequire" && !cr_aliases.contains("createRequire") {
            return None;
        }
        if !cr_aliases.contains(id) {
            continue;
        }
        // Must be preceded by `const <req_ident> =` (`Other`).
        if idx < 3 {
            return None;
        }
        let valid_lhs = matches!(tokens.get(idx - 3), Some(JsToken::Ident(kw)) if kw == "const")
            && matches!(tokens.get(idx - 2), Some(JsToken::Ident(_)))
            && matches!(tokens.get(idx - 1), Some(JsToken::Other));
        if !valid_lhs {
            return None;
        }
        let Some(JsToken::Ident(req_ident)) = tokens.get(idx - 2) else {
            return None;
        };
        if !matches!(tokens.get(idx + 1), Some(JsToken::LParen)) {
            return None;
        }
        // Must be followed by `( import . meta . url [,] )` OR a single provably static path
        // expression (e.g. `join(REPO_ROOT, "packages/web/package.json")`), and MUST NOT be immediately
        // invoked or chained (rejecting `createRequire(...)("./local.cjs")` or `.resolve(...)`).
        let close_paren_idx = if matches!(tokens.get(idx + 2), Some(JsToken::Ident(k)) if k == "import")
            && matches!(tokens.get(idx + 3), Some(JsToken::Dot))
            && matches!(tokens.get(idx + 4), Some(JsToken::Ident(k)) if k == "meta")
            && matches!(tokens.get(idx + 5), Some(JsToken::Dot))
            && matches!(tokens.get(idx + 6), Some(JsToken::Ident(k)) if k == "url")
        {
            if matches!(tokens.get(idx + 7), Some(JsToken::RParen)) {
                idx + 7
            } else if matches!(tokens.get(idx + 7), Some(JsToken::Comma))
                && matches!(tokens.get(idx + 8), Some(JsToken::RParen))
            {
                idx + 8
            } else {
                return None;
            }
        } else {
            let sp = lazy_static_paths.get_or_insert_with(|| {
                super::frontend_static_paths::FrontendStaticPathIndex::build(
                    source,
                    tokens,
                    &BTreeSet::new(),
                )
            });
            let resolved_anchor = sp.resolve_fs_arg_tokens(tokens, idx + 2)?;
            // Walk to the matching closing `)` of `createRequire(...)` while ensuring only one arg.
            let mut depth = 1usize;
            let mut scan = idx + 2;
            let mut top_level_comma_seen = false;
            let mut close_idx = None;
            while scan < n {
                match tokens[scan] {
                    JsToken::LParen => depth += 1,
                    JsToken::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            close_idx = Some(scan);
                            break;
                        }
                    }
                    JsToken::Comma if depth == 1 => {
                        if top_level_comma_seen
                            || !matches!(tokens.get(scan + 1), Some(JsToken::RParen))
                        {
                            return None;
                        }
                        top_level_comma_seen = true;
                    }
                    _ => {}
                }
                scan += 1;
            }
            let cidx = close_idx?;
            anchor_data_refs.insert(resolved_anchor);
            cidx
        };
        let after_call_ok = match tokens.get(close_paren_idx + 1) {
            None | Some(JsToken::Semi | JsToken::RBrace) => true,
            Some(JsToken::Ident(next_kw))
                if matches!(
                    next_kw.as_str(),
                    "const"
                        | "let"
                        | "var"
                        | "function"
                        | "export"
                        | "import"
                        | "return"
                        | "if"
                        | "for"
                        | "while"
                        | "class"
                        | "interface"
                        | "type"
                        | "async"
                ) =>
            {
                true
            }
            _ => false,
        };
        if !after_call_ok {
            return None;
        }
        if !req_idents.insert(req_ident.clone()) {
            // Duplicate binding for the same identifier -> fail closed.
            return None;
        }
        decl_ident_indices.insert(idx - 2);
    }

    if req_idents.is_empty() {
        return None;
    }

    // 3. Validate every non-declaration occurrence of every `<req_ident>` is strictly
    //    `<req_ident>("<safe_bare_pkg>")`.
    let mut specs: BTreeSet<String> = BTreeSet::new();
    for (idx, tok) in tokens.iter().enumerate() {
        let JsToken::Ident(id) = tok else {
            continue;
        };
        if !req_idents.contains(id) || decl_ident_indices.contains(&idx) {
            continue;
        }
        // Ignore property accesses (`obj.require`) and object-literal property keys
        // (`{ require: ... }` or `, require: ...`), NEVER ternary `cond ? req : fallback`.
        if idx > 0 && matches!(tokens.get(idx - 1), Some(JsToken::Dot)) {
            continue;
        }
        if matches!(tokens.get(idx + 1), Some(JsToken::Colon))
            && idx > 0
            && matches!(tokens.get(idx - 1), Some(JsToken::LBrace | JsToken::Comma))
        {
            continue;
        }
        // Reject shadowing/rebinding (`let req`, `var req`, `const req`, `function req`).
        if idx > 0
            && matches!(
                tokens.get(idx - 1),
                Some(JsToken::Ident(kw))
                    if matches!(kw.as_str(), "const" | "let" | "var" | "function")
            )
        {
            return None;
        }
        // Require exact call `<req_ident>("<static_bare_pkg>" [,])`.
        if !matches!(tokens.get(idx + 1), Some(JsToken::LParen)) {
            return None;
        }
        let Some(JsToken::StringLit(spec)) = tokens.get(idx + 2) else {
            return None;
        };
        let closed_ok = matches!(tokens.get(idx + 3), Some(JsToken::RParen))
            || (matches!(tokens.get(idx + 3), Some(JsToken::Comma))
                && matches!(tokens.get(idx + 4), Some(JsToken::RParen)));
        if !closed_ok || !is_safe_bare_third_party_pkg(spec) {
            return None;
        }
        specs.insert(spec.clone());
    }

    Some((specs.into_iter().collect(), anchor_data_refs.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::super::parser_frontend::parse_frontend_source;

    #[test]
    fn allows_static_bare_package_create_require_and_records_imports() {
        let src = r#"
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
const AjvConstructor = require("ajv") as typeof import("ajv").default;
const addFormats = require("ajv-formats") as typeof import("ajv-formats").default;
export const ajv = new AjvConstructor({ strict: true });
addFormats(ajv);
"#;
        let parsed = parse_frontend_source(src);
        assert!(
            !parsed.defined_symbols.iter().any(|s| s == "fe_dynamic_import"),
            "static bare-package createRequire must not emit fe_dynamic_import: {:?}",
            parsed.defined_symbols
        );
        assert!(
            !parsed.defined_symbols.iter().any(|s| s == "fe_dynamic_env"),
            "static bare-package createRequire must not emit fe_dynamic_env: {:?}",
            parsed.defined_symbols
        );
        assert!(parsed.imports.iter().any(|i| i.module == "ajv"));
        assert!(parsed.imports.iter().any(|i| i.module == "ajv-formats"));

        let join_anchor_src = r#"
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "../../../..");
export function loadBrowserDriver() {
  const req = createRequire(join(REPO_ROOT, "packages/web/package.json"));
  return req("browser-driver");
}
"#;
        let join_parsed = parse_frontend_source(join_anchor_src);
        assert!(
            !join_parsed
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import"),
            "static join(REPO_ROOT, ...) createRequire must not emit fe_dynamic_import: {:?}",
            join_parsed.defined_symbols
        );
        assert!(join_parsed.imports.iter().any(|i| i.module == "browser-driver"));
        assert!(
            join_parsed
                .data_refs
                .iter()
                .any(|r| r == "../../../../packages/web/package.json"),
            "static createRequire anchor must be hashed in data_refs: {:?}",
            join_parsed.data_refs
        );
    }

    #[test]
    fn fails_closed_on_builtin_relative_dynamic_or_escaped_create_require() {
        let builtin_src = r#"
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
export const h = req("node:os").homedir();
"#;
        assert!(
            parse_frontend_source(builtin_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let relative_src = r#"
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
export const cfg = req("./local.json");
"#;
        assert!(
            parse_frontend_source(relative_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let dynamic_src = r#"
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
export function load(name: string) { return req(name); }
"#;
        assert!(
            parse_frontend_source(dynamic_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let escaped_src = r#"
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
export const leaked = req;
"#;
        assert!(
            parse_frontend_source(escaped_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let immediate_call_src = r#"
import { createRequire } from "node:module";
const _ = createRequire(import.meta.url)("./local-side-effect.cjs");
"#;
        assert!(
            parse_frontend_source(immediate_call_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let ternary_escape_src = r#"
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
const fn = true ? req : (() => {});
export const data = fn("./local-secret.json");
"#;
        assert!(
            parse_frontend_source(ternary_escape_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let traversal_src = r#"
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
export const data = req("ajv/../../src/local.cjs");
"#;
        assert!(
            parse_frontend_source(traversal_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );

        let aliased_plus_global_src = r#"
import { createRequire as cr } from "node:module";
const req = cr(import.meta.url);
export const x = req("ajv");
export const y = globalThis.createRequire(import.meta.url)("./secret.cjs");
"#;
        assert!(
            parse_frontend_source(aliased_plus_global_src)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import")
        );
    }
}
