//! Scoped static spread analyzer for Vite / Vitest / Jest configuration files.
//!
//! Replaces the coarse whole-file `cleaned_cfg.contains("...")` check so spreads inside
//! non-resolution blocks (e.g. `define`, `build`, `server`) or spreads of same-file static
//! helpers returning only non-resolution keys (plus `envDir: false`) remain soundly cacheable,
//! while external, dynamic, or resolution-affecting spreads (`resolve`, `alias`, `root`, `test`,
//! `ssr`, `worker`, non-`false` `envDir`, `setupFiles`, etc.) always fail closed.

use std::collections::BTreeSet;

/// Config object keys whose nested object/array literals cannot alter module resolution,
/// Vite `root`, `.env` directory discovery, plugins, or Vitest/Jest test setup files.
const SAFE_NON_RESOLUTION_KEYS: &[&str] = &[
    "define",
    "build",
    "server",
    "preview",
    "css",
    "optimizeDeps",
    "esbuild",
    "json",
    "logLevel",
    "clearScreen",
    "envPrefix",
    "base",
];

/// Config object keys that directly control module resolution, root paths, env discovery,
/// plugins, SSR/worker resolution, or test runner setup; spreads inside these scopes must
/// always fail closed.
const UNSAFE_RESOLUTION_OR_SETUP_KEYS: &[&str] = &[
    "resolve",
    "alias",
    "root",
    "envDir",
    "test",
    "plugins",
    "ssr",
    "worker",
    "setupFiles",
    "setupFilesAfterEnv",
    "globalSetup",
    "moduleNameMapper",
    "moduleDirectories",
    "modulePaths",
    "roots",
    "rootDir",
    "projects",
    "workspace",
];

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_quoted(src: &str, mut idx: usize) -> usize {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if idx >= len {
        return len;
    }
    let quote = bytes[idx];
    idx += 1;
    while idx < len {
        if bytes[idx] == b'\\' && idx + 1 < len {
            idx += 2;
            continue;
        }
        if bytes[idx] == quote {
            return idx + 1;
        }
        idx += 1;
    }
    len
}

fn skip_js_regex_literal(src: &str, mut idx: usize) -> usize {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if idx >= len || bytes[idx] != b'/' {
        return idx;
    }
    idx += 1;
    let mut in_class = false;
    while idx < len {
        let b = bytes[idx];
        if b == b'\\' && idx + 1 < len {
            idx += 2;
            continue;
        }
        if b == b'\n' || b == b'\r' {
            return idx;
        }
        if b == b'[' {
            in_class = true;
            idx += 1;
            continue;
        }
        if b == b']' && in_class {
            in_class = false;
            idx += 1;
            continue;
        }
        if b == b'/' && !in_class {
            idx += 1;
            while idx < len && bytes[idx].is_ascii_alphabetic() {
                idx += 1;
            }
            return idx;
        }
        idx += 1;
    }
    len
}

fn keyword_allows_regex(kw: &str) -> bool {
    matches!(
        kw,
        "return" | "case" | "throw" | "typeof" | "void" | "delete" | "in" | "instanceof" | "new" | "else" | "do" | "of" | "yield" | "await"
    )
}

fn char_allows_regex(b: u8) -> bool {
    matches!(
        b,
        b'(' | b'[' | b'{' | b',' | b';' | b':' | b'=' | b'!' | b'&' | b'|' | b'?' | b'+' | b'-' | b'*' | b'%' | b'<' | b'>' | b'^' | b'~'
    )
}

fn skip_template_literal(src: &str, mut idx: usize) -> usize {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if idx >= len || bytes[idx] != b'`' {
        return idx;
    }
    idx += 1;
    let mut expr_depth = 0usize;
    let mut allows_regex = true;
    while idx < len {
        if expr_depth == 0 {
            if bytes[idx] == b'\\' && idx + 1 < len {
                idx += 2;
                continue;
            }
            if bytes[idx] == b'`' {
                return idx + 1;
            }
            if bytes[idx] == b'$' && idx + 1 < len && bytes[idx + 1] == b'{' {
                expr_depth = 1;
                allows_regex = true;
                idx += 2;
                continue;
            }
            idx += 1;
        } else {
            match bytes[idx] {
                b'\'' | b'"' => {
                    idx = skip_quoted(src, idx);
                    allows_regex = false;
                }
                b'`' => {
                    idx = skip_template_literal(src, idx);
                    allows_regex = false;
                }
                b'/' if allows_regex => {
                    idx = skip_js_regex_literal(src, idx);
                    allows_regex = false;
                }
                b'{' => {
                    expr_depth += 1;
                    allows_regex = true;
                    idx += 1;
                }
                b'}' => {
                    expr_depth -= 1;
                    allows_regex = false;
                    idx += 1;
                }
                b if b.is_ascii_whitespace() => idx += 1,
                b if is_ident_start(b) => {
                    if let Some((kw, next)) = read_ident_at(src, idx) {
                        allows_regex = keyword_allows_regex(&kw);
                        idx = next;
                    } else {
                        allows_regex = false;
                        idx += 1;
                    }
                }
                b => {
                    allows_regex = char_allows_regex(b);
                    idx += 1;
                }
            }
        }
    }
    len
}

/// Extracts an object-literal property key immediately before `{` or `[` ONLY when the enclosing
/// container is an object literal (`{`) AND the token immediately before the key is `{` or `,`
/// (rejecting ternary colons `cond ? base : { ... }` and `switch` labels `case "build": { ... }`).
fn extract_prev_prop_key(src: &str, open_pos: usize, parent_is_object: bool) -> Option<String> {
    if !parent_is_object {
        return None;
    }
    let bytes = src.as_bytes();
    let mut i = open_pos;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    if i == 0 || bytes[i - 1] != b':' {
        return None;
    }
    i -= 1;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    if i == 0 {
        return None;
    }
    let (key, key_start) = if matches!(bytes[i - 1], b'\'' | b'"') {
        let q = bytes[i - 1];
        let end = i - 1;
        let mut start = end;
        while start > 0 && bytes[start - 1] != q {
            start -= 1;
        }
        if start == 0 || !src.is_char_boundary(start) || !src.is_char_boundary(end) {
            return None;
        }
        (src[start..end].to_string(), start - 1)
    } else {
        let end = i;
        while i > 0 && is_ident_continue(bytes[i - 1]) {
            i -= 1;
        }
        if i >= end || !src.is_char_boundary(i) || !src.is_char_boundary(end) {
            return None;
        }
        (src[i..end].to_string(), i)
    };
    let mut before = key_start;
    while before > 0 && bytes[before - 1].is_ascii_whitespace() {
        before -= 1;
    }
    if before > 0 && matches!(bytes[before - 1], b'{' | b',') {
        Some(key)
    } else {
        None
    }
}

fn read_ident_at(src: &str, mut idx: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    while idx < len && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    if idx >= len || !is_ident_start(bytes[idx]) {
        return None;
    }
    let start = idx;
    idx += 1;
    while idx < len && is_ident_continue(bytes[idx]) {
        idx += 1;
    }
    if src.is_char_boundary(start) && src.is_char_boundary(idx) {
        Some((src[start..idx].to_string(), idx))
    } else {
        None
    }
}

fn find_matching_delim(src: &str, open_pos: usize, open_b: u8, close_b: u8) -> Option<usize> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if open_pos >= len || bytes[open_pos] != open_b {
        return None;
    }
    let mut depth = 0usize;
    let mut allows_regex = true;
    let mut i = open_pos;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(src, i);
                allows_regex = false;
            }
            b'`' => {
                i = skip_template_literal(src, i);
                allows_regex = false;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(src, i);
                allows_regex = false;
            }
            b if b == open_b => {
                depth += 1;
                allows_regex = true;
                i += 1;
            }
            b if b == close_b => {
                depth -= 1;
                allows_regex = false;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            b if b.is_ascii_whitespace() => i += 1,
            b if is_ident_start(b) => {
                if let Some((kw, next)) = read_ident_at(src, i) {
                    allows_regex = keyword_allows_regex(&kw);
                    i = next;
                } else {
                    allows_regex = false;
                    i += 1;
                }
            }
            b => {
                allows_regex = char_allows_regex(b);
                i += 1;
            }
        }
    }
    None
}

fn find_matching_brace(src: &str, open_brace: usize) -> Option<usize> {
    find_matching_delim(src, open_brace, b'{', b'}')
}

fn find_matching_paren(src: &str, open_paren: usize) -> Option<usize> {
    find_matching_delim(src, open_paren, b'(', b')')
}

/// Validates that an object literal `{ ... }` only defines strictly safe non-resolution keys
/// (or explicit `envDir: false`) with zero spreads and zero computed keys.
fn is_object_literal_strictly_safe_config_fragment(obj_src: &str) -> bool {
    let trimmed = obj_src.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return false;
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return true;
    }
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Any spread or computed property key inside the helper's returned object fails closed.
        if bytes[i] == b'.' || bytes[i] == b'[' {
            return false;
        }
        let key = if matches!(bytes[i], b'\'' | b'"') {
            let end_q = skip_quoted(inner, i);
            if end_q <= i + 1 || !inner.is_char_boundary(i + 1) || !inner.is_char_boundary(end_q - 1)
            {
                return false;
            }
            let k = inner[i + 1..end_q - 1].to_string();
            i = end_q;
            k
        } else if is_ident_start(bytes[i]) {
            let Some((k, next)) = read_ident_at(inner, i) else {
                return false;
            };
            i = next;
            k
        } else {
            return false;
        };
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] == b',' {
            if !SAFE_NON_RESOLUTION_KEYS.contains(&key.as_str()) {
                return false;
            }
            continue;
        }
        if bytes[i] != b':' {
            return false;
        }
        i += 1;
        let val_start = i;
        let mut depth = 0usize;
        let mut allows_regex = true;
        while i < len {
            match bytes[i] {
                b'\'' | b'"' => {
                    i = skip_quoted(inner, i);
                    allows_regex = false;
                }
                b'`' => {
                    i = skip_template_literal(inner, i);
                    allows_regex = false;
                }
                b'/' if allows_regex => {
                    i = skip_js_regex_literal(inner, i);
                    allows_regex = false;
                }
                b'{' | b'[' | b'(' => {
                    depth += 1;
                    allows_regex = true;
                    i += 1;
                }
                b'}' | b']' | b')' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    allows_regex = false;
                    i += 1;
                }
                b',' if depth == 0 => break,
                b if b.is_ascii_whitespace() => i += 1,
                b if is_ident_start(b) => {
                    if let Some((kw, next)) = read_ident_at(inner, i) {
                        allows_regex = keyword_allows_regex(&kw);
                        i = next;
                    } else {
                        allows_regex = false;
                        i += 1;
                    }
                }
                b => {
                    allows_regex = char_allows_regex(b);
                    i += 1;
                }
            }
        }
        let val = inner[val_start..i].trim();
        if key == "envDir" {
            if val != "false" {
                return false;
            }
        } else if !SAFE_NON_RESOLUTION_KEYS.contains(&key.as_str()) {
            return false;
        }
    }
    true
}

/// Validates a return expression (object literal, parenthesized literal, or ternary of literals).
fn is_return_expr_strictly_safe_config_fragment(expr: &str) -> bool {
    let mut s = expr.trim().trim_end_matches(';').trim();
    while s.starts_with('(') && s.ends_with(')') {
        s = s[1..s.len() - 1].trim();
    }
    if s.starts_with('{') && s.ends_with('}') {
        return is_object_literal_strictly_safe_config_fragment(s);
    }
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut depth = 0usize;
    let mut allows_regex = true;
    let mut q_pos: Option<usize> = None;
    let mut colon_pos: Option<usize> = None;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(s, i);
                allows_regex = false;
            }
            b'`' => {
                i = skip_template_literal(s, i);
                allows_regex = false;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(s, i);
                allows_regex = false;
            }
            b'{' | b'[' | b'(' => {
                depth += 1;
                allows_regex = true;
                i += 1;
            }
            b'}' | b']' | b')' => {
                depth = depth.saturating_sub(1);
                allows_regex = false;
                i += 1;
            }
            b'?' if depth == 0 && q_pos.is_none() => {
                let next = bytes.get(i + 1).copied();
                if matches!(next, Some(b'.' | b'?')) {
                    allows_regex = next == Some(b'?');
                    i += 2;
                    continue;
                }
                q_pos = Some(i);
                allows_regex = true;
                i += 1;
            }
            b':' if depth == 0 && q_pos.is_some() => {
                colon_pos = Some(i);
                break;
            }
            b if b.is_ascii_whitespace() => i += 1,
            b if is_ident_start(b) => {
                if let Some((kw, next)) = read_ident_at(s, i) {
                    allows_regex = keyword_allows_regex(&kw);
                    i = next;
                } else {
                    allows_regex = false;
                    i += 1;
                }
            }
            b => {
                allows_regex = char_allows_regex(b);
                i += 1;
            }
        }
    }
    if let (Some(qp), Some(cp)) = (q_pos, colon_pos) {
        let then_branch = &s[qp + 1..cp];
        let else_branch = &s[cp + 1..];
        return is_return_expr_strictly_safe_config_fragment(then_branch)
            && is_return_expr_strictly_safe_config_fragment(else_branch);
    }
    false
}

/// Returns `true` if `ident` appears in an `import ...` statement in `src`.
fn ident_is_imported(src: &str, ident: &str) -> bool {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut allows_regex = true;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(src, i);
                allows_regex = false;
                continue;
            }
            b'`' => {
                i = skip_template_literal(src, i);
                allows_regex = false;
                continue;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(src, i);
                allows_regex = false;
                continue;
            }
            _ => {}
        }
        if is_ident_start(bytes[i]) {
            let Some((kw, next)) = read_ident_at(src, i) else {
                i += 1;
                continue;
            };
            if kw == "import" {
                let mut p = next;
                while p < len {
                    match bytes[p] {
                        b'\'' | b'"' => p = skip_quoted(src, p),
                        b'`' => p = skip_template_literal(src, p),
                        b';' | b'\n' => break,
                        b if is_ident_start(b) => {
                            if let Some((tok, nt)) = read_ident_at(src, p) {
                                if tok == ident {
                                    return true;
                                }
                                p = nt;
                            } else {
                                p += 1;
                            }
                        }
                        _ => p += 1,
                    }
                }
                i = p.saturating_add(1);
                allows_regex = true;
                continue;
            }
            allows_regex = keyword_allows_regex(&kw);
            i = next;
        } else {
            if !bytes[i].is_ascii_whitespace() {
                allows_regex = char_allows_regex(bytes[i]);
            }
            i += 1;
        }
    }
    false
}

/// Checks if a top-level (`brace_depth == 0`) same-file `function <fn_name>(...) { ... }`
/// returns ONLY safe config fragments and is never shadowed by an import or inner definition.
fn is_same_file_helper_fn_safe(src: &str, fn_name: &str) -> bool {
    if ident_is_imported(src, fn_name) {
        return false;
    }
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut found = 0usize;
    let mut all_safe = true;
    let mut brace_depth = 0usize;
    let mut allows_regex = true;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(src, i);
                allows_regex = false;
                continue;
            }
            b'`' => {
                i = skip_template_literal(src, i);
                allows_regex = false;
                continue;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(src, i);
                allows_regex = false;
                continue;
            }
            b'{' => {
                brace_depth += 1;
                allows_regex = true;
                i += 1;
                continue;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                allows_regex = false;
                i += 1;
                continue;
            }
            _ => {}
        }
        if is_ident_start(bytes[i]) {
            let Some((kw, next)) = read_ident_at(src, i) else {
                i += 1;
                continue;
            };
            if kw == "function"
                && let Some((name, after_name)) = read_ident_at(src, next)
                && name == fn_name
            {
                // Reject nested/inner function definitions that could shadow or spoof an import.
                if brace_depth != 0 {
                    return false;
                }
                found += 1;
                let mut p = after_name;
                while p < len && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p >= len || bytes[p] != b'(' {
                    return false;
                }
                let Some(close_p) = find_matching_paren(src, p) else {
                    return false;
                };
                p = close_p + 1;
                // Skip optional TypeScript return type annotation up to opening `{`.
                let mut angle_depth = 0usize;
                let mut brace_start = None;
                while p < len {
                    match bytes[p] {
                        b'\'' | b'"' => p = skip_quoted(src, p),
                        b'`' => p = skip_template_literal(src, p),
                        b'<' => {
                            angle_depth += 1;
                            p += 1;
                        }
                        b'>' => {
                            angle_depth = angle_depth.saturating_sub(1);
                            p += 1;
                        }
                        b'{' if angle_depth == 0 => {
                            brace_start = Some(p);
                            break;
                        }
                        b';' if angle_depth == 0 => break,
                        _ => p += 1,
                    }
                }
                let Some(bs) = brace_start else {
                    return false;
                };
                let Some(be) = find_matching_brace(src, bs) else {
                    return false;
                };
                let body = &src[bs + 1..be];
                if !helper_body_returns_only_safe_fragments(body) {
                    all_safe = false;
                }
                i = be + 1;
                allows_regex = false;
                continue;
            }
            allows_regex = keyword_allows_regex(&kw);
            i = next;
        } else {
            if !bytes[i].is_ascii_whitespace() {
                allows_regex = char_allows_regex(bytes[i]);
            }
            i += 1;
        }
    }
    found == 1 && all_safe
}

fn helper_body_returns_only_safe_fragments(body: &str) -> bool {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut return_count = 0usize;
    let mut allows_regex = true;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(body, i);
                allows_regex = false;
                continue;
            }
            b'`' => {
                i = skip_template_literal(body, i);
                allows_regex = false;
                continue;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(body, i);
                allows_regex = false;
                continue;
            }
            _ => {}
        }
        if is_ident_start(bytes[i]) {
            let Some((kw, next)) = read_ident_at(body, i) else {
                i += 1;
                continue;
            };
            if kw == "return" {
                return_count += 1;
                let expr_start = next;
                let mut p = next;
                let mut depth = 0usize;
                let mut r_allows_regex = true;
                while p < len {
                    match bytes[p] {
                        b'\'' | b'"' => {
                            p = skip_quoted(body, p);
                            r_allows_regex = false;
                        }
                        b'`' => {
                            p = skip_template_literal(body, p);
                            r_allows_regex = false;
                        }
                        b'/' if r_allows_regex => {
                            p = skip_js_regex_literal(body, p);
                            r_allows_regex = false;
                        }
                        b'{' | b'[' | b'(' => {
                            depth += 1;
                            r_allows_regex = true;
                            p += 1;
                        }
                        b'}' | b']' | b')' => {
                            if depth == 0 {
                                break;
                            }
                            depth -= 1;
                            r_allows_regex = false;
                            p += 1;
                        }
                        b';' if depth == 0 => break,
                        b if b.is_ascii_whitespace() => p += 1,
                        b if is_ident_start(b) => {
                            if let Some((ik, nt)) = read_ident_at(body, p) {
                                r_allows_regex = keyword_allows_regex(&ik);
                                p = nt;
                            } else {
                                r_allows_regex = false;
                                p += 1;
                            }
                        }
                        b => {
                            r_allows_regex = char_allows_regex(b);
                            p += 1;
                        }
                    }
                }
                let expr = &body[expr_start..p];
                if !is_return_expr_strictly_safe_config_fragment(expr) {
                    return false;
                }
                i = p.saturating_add(1);
                allows_regex = true;
                continue;
            }
            allows_regex = keyword_allows_regex(&kw);
            i = next;
        } else {
            if !bytes[i].is_ascii_whitespace() {
                allows_regex = char_allows_regex(bytes[i]);
            }
            i += 1;
        }
    }
    return_count >= 1
}

/// Verifies that after a `const` initializer value (`{ ... }` or `helper(...)`), the declarator
/// terminates cleanly at `;` or `\n` (rejecting trailing `|| externalConfig`, `?? fallback`, etc.).
fn initializer_terminates_cleanly(src: &str, mut pos: usize) -> bool {
    let bytes = src.as_bytes();
    let len = bytes.len();
    while pos < len && matches!(bytes[pos], b' ' | b'\t' | b'\r') {
        pos += 1;
    }
    pos >= len || matches!(bytes[pos], b';' | b'\n')
}

/// Ensures `ident` is NEVER mutated (`opts.resolve = ...`, `Object.assign(opts, ...)`) or passed
/// to any unknown function — allowing ONLY its single `const` declaration, `...ident` spreads,
/// and read-only `<ident>.<safe_key>` property reads (never followed by `=`).
fn all_ident_usages_are_read_only(src: &str, ident: &str, decl_pos: usize) -> bool {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut allows_regex = true;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(src, i);
                allows_regex = false;
                continue;
            }
            b'`' => {
                i = skip_template_literal(src, i);
                allows_regex = false;
                continue;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(src, i);
                allows_regex = false;
                continue;
            }
            _ => {}
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            let Some((tok, next)) = read_ident_at(src, i) else {
                i += 1;
                continue;
            };
            if tok == ident {
                // Skip the single `const <ident>` declaration site itself.
                if start == decl_pos {
                    allows_regex = false;
                    i = next;
                    continue;
                }
                // Check preceding non-whitespace character.
                let mut prev = start;
                while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
                    prev -= 1;
                }
                // Allow property access on ANOTHER object (`other.ident`).
                if prev > 0 && bytes[prev - 1] == b'.' && !(prev >= 3 && &bytes[prev - 3..prev] == b"...") {
                    allows_regex = false;
                    i = next;
                    continue;
                }
                // Allow object spread `...<ident>`.
                if prev >= 3 && &bytes[prev - 3..prev] == b"..." {
                    allows_regex = false;
                    i = next;
                    continue;
                }
                // Allow strictly read-only `<ident>.<safe_key>` (e.g. `baseOptions.define ?? {}`),
                // rejecting `<ident>.<prop> = ...` or `<ident>[...]`.
                let mut after = next;
                while after < len && bytes[after].is_ascii_whitespace() {
                    after += 1;
                }
                if after < len
                    && bytes[after] == b'.'
                    && let Some((prop, after_prop)) = read_ident_at(src, after + 1)
                    && SAFE_NON_RESOLUTION_KEYS.contains(&prop.as_str())
                {
                    let mut p = after_prop;
                    while p < len && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    // Reject assignment (`baseOptions.define = ...`).
                    let is_assign = p < len
                        && bytes[p] == b'='
                        && bytes.get(p + 1) != Some(&b'=');
                    if !is_assign {
                        allows_regex = false;
                        i = after_prop;
                        continue;
                    }
                }
                // Any other reference (e.g. `Object.assign(opts, ...)`, `opts.resolve = ...`,
                // function parameter shadowing, mutation helper call) fails closed!
                return false;
            }
            allows_regex = keyword_allows_regex(&tok);
            i = next;
        } else {
            if !bytes[i].is_ascii_whitespace() {
                allows_regex = char_allows_regex(bytes[i]);
            }
            i += 1;
        }
    }
    true
}

/// Checks whether `...<ident>` at `spread_pos` (with enclosing brace depth `spread_brace_depth`)
/// refers to a unique, un-imported, un-mutated same-file `const <ident> = ...` binding declared
/// in an enclosing lexical scope and statically proven to contain only safe non-resolution keys.
fn is_same_file_const_spread_safe(
    src: &str,
    ident: &str,
    spread_pos: usize,
    spread_brace_depth: usize,
) -> bool {
    if ident_is_imported(src, ident) {
        return false;
    }
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut binding_count = 0usize;
    let mut binding_safe = false;
    let mut decl_ident_pos: Option<usize> = None;
    let mut brace_depth = 0usize;
    let mut allows_regex = true;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(src, i);
                allows_regex = false;
                continue;
            }
            b'`' => {
                i = skip_template_literal(src, i);
                allows_regex = false;
                continue;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(src, i);
                allows_regex = false;
                continue;
            }
            b'{' => {
                brace_depth += 1;
                allows_regex = true;
                i += 1;
                continue;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                allows_regex = false;
                i += 1;
                continue;
            }
            _ => {}
        }
        if is_ident_start(bytes[i]) {
            let Some((kw, next)) = read_ident_at(src, i) else {
                i += 1;
                continue;
            };
            if matches!(kw.as_str(), "const" | "let" | "var")
                && let Some((name, after_name)) = read_ident_at(src, next)
                && name == ident
            {
                let mut name_start = next;
                while name_start < len && bytes[name_start].is_ascii_whitespace() {
                    name_start += 1;
                }
                binding_count += 1;
                if kw != "const" {
                    return false;
                }
                // Declaration MUST precede the spread and be at an enclosing (or top-level) brace depth.
                if name_start >= spread_pos || brace_depth > spread_brace_depth {
                    return false;
                }
                // Also verify no closing `}` between `name_start` and `spread_pos` drops below `brace_depth`
                // (which would mean `const` lived inside a sibling closed block like `function unused() { ... }`).
                {
                    let mut d = brace_depth;
                    let mut k = after_name;
                    let mut k_re = false;
                    while k < spread_pos {
                        match bytes[k] {
                            b'\'' | b'"' => {
                                k = skip_quoted(src, k);
                                k_re = false;
                            }
                            b'`' => {
                                k = skip_template_literal(src, k);
                                k_re = false;
                            }
                            b'/' if k_re => {
                                k = skip_js_regex_literal(src, k);
                                k_re = false;
                            }
                            b'{' => {
                                d += 1;
                                k_re = true;
                                k += 1;
                            }
                            b'}' => {
                                if d <= brace_depth {
                                    return false;
                                }
                                d -= 1;
                                k_re = false;
                                k += 1;
                            }
                            b if b.is_ascii_whitespace() => k += 1,
                            b if is_ident_start(b) => {
                                if let Some((tk, nt)) = read_ident_at(src, k) {
                                    k_re = keyword_allows_regex(&tk);
                                    k = nt;
                                } else {
                                    k_re = false;
                                    k += 1;
                                }
                            }
                            b => {
                                k_re = char_allows_regex(b);
                                k += 1;
                            }
                        }
                    }
                }
                decl_ident_pos = Some(name_start);
                let mut p = after_name;
                let mut depth = 0usize;
                while p < len {
                    match bytes[p] {
                        b'\'' | b'"' => p = skip_quoted(src, p),
                        b'`' => p = skip_template_literal(src, p),
                        b'(' | b'[' | b'{' | b'<' => {
                            depth += 1;
                            p += 1;
                        }
                        b')' | b']' | b'}' | b'>' => {
                            depth = depth.saturating_sub(1);
                            p += 1;
                        }
                        b'=' if depth == 0 && bytes.get(p + 1) != Some(&b'=') => {
                            p += 1;
                            break;
                        }
                        b';' if depth == 0 => return false,
                        _ => p += 1,
                    }
                }
                while p < len && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p >= len {
                    return false;
                }
                if bytes[p] == b'{' {
                    let Some(end_b) = find_matching_brace(src, p) else {
                        return false;
                    };
                    if !initializer_terminates_cleanly(src, end_b + 1) {
                        return false;
                    }
                    binding_safe = is_object_literal_strictly_safe_config_fragment(&src[p..=end_b]);
                    i = end_b + 1;
                    allows_regex = false;
                    continue;
                } else if let Some((callee, after_callee)) = read_ident_at(src, p) {
                    let mut cp = after_callee;
                    while cp < len && bytes[cp].is_ascii_whitespace() {
                        cp += 1;
                    }
                    if cp < len && bytes[cp] == b'(' {
                        let Some(close_p) = find_matching_paren(src, cp) else {
                            return false;
                        };
                        if !initializer_terminates_cleanly(src, close_p + 1) {
                            return false;
                        }
                        binding_safe = is_same_file_helper_fn_safe(src, &callee);
                        i = close_p + 1;
                        allows_regex = false;
                        continue;
                    } else {
                        return false;
                    }
                } else {
                    return false;
                }
            }
            allows_regex = keyword_allows_regex(&kw);
            i = next;
        } else {
            if !bytes[i].is_ascii_whitespace() {
                allows_regex = char_allows_regex(bytes[i]);
            }
            i += 1;
        }
    }
    binding_count == 1
        && binding_safe
        && decl_ident_pos.is_some_and(|dp| all_ident_usages_are_read_only(src, ident, dp))
}

/// Returns `true` if `cleaned_cfg` (comment-stripped Vite/Vitest/Jest config source) contains
/// any spread (`...`) that could dynamically affect module resolution, root, envDir, plugins,
/// SSR/worker resolution, or test setup files.
pub(super) fn has_unsafe_vite_config_spread(cleaned_cfg: &str) -> bool {
    let bytes = cleaned_cfg.as_bytes();
    let len = bytes.len();
    let mut stack: Vec<(u8, Option<String>)> = Vec::new();
    let mut safe_ident_cache: BTreeSet<String> = BTreeSet::new();
    let mut brace_depth = 0usize;
    let mut allows_regex = true;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\'' | b'"' => {
                i = skip_quoted(cleaned_cfg, i);
                allows_regex = false;
                continue;
            }
            b'`' => {
                i = skip_template_literal(cleaned_cfg, i);
                allows_regex = false;
                continue;
            }
            b'/' if allows_regex => {
                i = skip_js_regex_literal(cleaned_cfg, i);
                allows_regex = false;
                continue;
            }
            b'{' | b'[' => {
                let parent_is_obj = stack.last().is_some_and(|(d, _)| *d == b'{');
                let prop = extract_prev_prop_key(cleaned_cfg, i, parent_is_obj);
                if bytes[i] == b'{' {
                    brace_depth += 1;
                }
                stack.push((bytes[i], prop));
                allows_regex = true;
                i += 1;
                continue;
            }
            b'}' | b']' => {
                if bytes[i] == b'}' {
                    brace_depth = brace_depth.saturating_sub(1);
                }
                stack.pop();
                allows_regex = false;
                i += 1;
                continue;
            }
            b'.' if i + 2 < len && bytes[i + 1] == b'.' && bytes[i + 2] == b'.' => {
                let has_unsafe_ancestor = stack.iter().any(|(_, prop)| {
                    prop.as_deref()
                        .is_some_and(|k| UNSAFE_RESOLUTION_OR_SETUP_KEYS.contains(&k))
                });
                let has_safe_ancestor = stack.iter().any(|(_, prop)| {
                    prop.as_deref()
                        .is_some_and(|k| SAFE_NON_RESOLUTION_KEYS.contains(&k))
                });
                if !has_unsafe_ancestor && has_safe_ancestor {
                    i += 3;
                    allows_regex = true;
                    continue;
                }
                if !has_unsafe_ancestor
                    && stack.last().is_some_and(|(delim, _)| *delim == b'{')
                    && let Some((ident, after_ident)) = read_ident_at(cleaned_cfg, i + 3)
                {
                    let mut p = after_ident;
                    while p < len && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    let is_bare_ident = p >= len || matches!(bytes[p], b',' | b'}' | b'\n');
                    if is_bare_ident
                        && (safe_ident_cache.contains(&ident)
                            || is_same_file_const_spread_safe(
                                cleaned_cfg,
                                &ident,
                                i,
                                brace_depth,
                            ))
                    {
                        safe_ident_cache.insert(ident);
                        i = after_ident;
                        allows_regex = false;
                        continue;
                    }
                }
                return true;
            }
            b if b.is_ascii_whitespace() => i += 1,
            b if is_ident_start(b) => {
                if let Some((kw, next)) = read_ident_at(cleaned_cfg, i) {
                    allows_regex = keyword_allows_regex(&kw);
                    i = next;
                } else {
                    allows_regex = false;
                    i += 1;
                }
            }
            b => {
                allows_regex = char_allows_regex(b);
                i += 1;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_define_spread_and_same_file_safe_helper_spread() {
        let cfg = r#"
export function offlineBuildOptions(mode: string): Pick<UserConfig, "envDir" | "envPrefix" | "define"> {
  return mode === "offline"
    ? {
        envDir: false,
        envPrefix: [],
        define: { "import.meta.env.VITE_REQUIRE_RUNTIME_CONFIG": JSON.stringify("1") },
      }
    : {};
}
export default defineConfig(({ mode }) => {
  const baseOptions = offlineBuildOptions(mode);
  return {
    ...baseOptions,
    define: {
      ...(baseOptions.define ?? {}),
      ...(mode === "offline" ? { "import.meta.env.FLAG": "1" } : {}),
    },
    build: {
      ...{ sourcemap: true },
    },
  };
});
"#;
        assert!(!has_unsafe_vite_config_spread(cfg));
    }

    #[test]
    fn fails_closed_on_external_spread_or_resolution_spread_or_non_false_env_dir() {
        let external_spread = r#"
import { sharedConfig } from "./shared";
export default defineConfig({ ...sharedConfig });
"#;
        assert!(has_unsafe_vite_config_spread(external_spread));

        let alias_spread = r#"
export default defineConfig({
  resolve: {
    alias: { ...extraAliases },
  },
});
"#;
        assert!(has_unsafe_vite_config_spread(alias_spread));

        let unsafe_helper_env_dir = r#"
function customOptions() {
  return { envDir: "./custom-env", define: {} };
}
export default defineConfig(() => {
  const opts = customOptions();
  return { ...opts };
});
"#;
        assert!(has_unsafe_vite_config_spread(unsafe_helper_env_dir));

        let unsafe_helper_resolve = r#"
function customOptions() {
  return { resolve: { alias: { "@": "./src" } } };
}
export default defineConfig(() => {
  const opts = customOptions();
  return { ...opts };
});
"#;
        assert!(has_unsafe_vite_config_spread(unsafe_helper_resolve));

        let ellipsis_in_string_only = r#"
export default defineConfig({
  define: { MSG: JSON.stringify("loading...") },
});
"#;
        assert!(!has_unsafe_vite_config_spread(ellipsis_in_string_only));
    }

    #[test]
    fn fails_closed_on_adversarial_ternary_switch_mutation_scope_regex_and_ssr_worker_bypasses() {
        // Ternary colon with safe identifier name `base` must NOT mark else-branch safe.
        assert!(has_unsafe_vite_config_spread(
            r#"
import { base, prodConfig } from "./vite.shared";
export default defineConfig(process.env.CI ? base : { ...prodConfig });
"#
        ));
        // Switch case `"build": { ... }` must NOT mark case block safe.
        assert!(has_unsafe_vite_config_spread(
            r#"
export default defineConfig(({ mode }) => {
  switch (mode) {
    case "build": { return { ...externalConfig }; }
  }
  return {};
});
"#
        ));
        // Trailing RHS expression after `{ ... }` or `helper()` must fail closed.
        assert!(has_unsafe_vite_config_spread(
            r#"
const opts = { define: {} } || externalConfig;
export default defineConfig({ ...opts });
"#
        ));
        assert!(has_unsafe_vite_config_spread(
            r#"
function safeHelper() { return { define: {} }; }
const opts = safeHelper() ?? externalConfig;
export default defineConfig({ ...opts });
"#
        ));
        // Post-declaration object mutation (`Object.assign` / property write) must fail closed.
        assert!(has_unsafe_vite_config_spread(
            r#"
const opts: any = { define: {} };
Object.assign(opts, externalConfig);
export default defineConfig({ ...opts });
"#
        ));
        assert!(has_unsafe_vite_config_spread(
            r#"
const opts: any = { define: {} };
opts.resolve = { alias: dynamicAliases };
export default defineConfig({ ...opts });
"#
        ));
        // Inner-scope shadowing of imported `opts` must fail closed.
        assert!(has_unsafe_vite_config_spread(
            r#"
import { opts } from "./external";
function unused() { const opts = { define: {} }; }
export default defineConfig({ ...opts });
"#
        ));
        // Regex literals with quote or brace must not desynchronize scanner.
        assert!(has_unsafe_vite_config_spread(
            r#"
export default defineConfig({
  define: { X: s.replace(/'/g, "") },
  ...externalConfig,
});
"#
        ));
        assert!(has_unsafe_vite_config_spread(
            r#"
export default defineConfig({
  define: { RE: /\{/ },
  ...externalConfig,
});
"#
        ));
        assert!(has_unsafe_vite_config_spread(
            r#"
const opts = { define: /"/, resolve: { alias: extraAliases }, z: /"/ };
export default defineConfig({ ...opts });
"#
        ));
        // `ssr` and `worker` spreads can alter resolution/plugins -> must fail closed.
        assert!(has_unsafe_vite_config_spread(
            r#"export default defineConfig({ ssr: { ...sharedSsr } });"#
        ));
        assert!(has_unsafe_vite_config_spread(
            r#"export default defineConfig({ worker: { ...sharedWorker } });"#
        ));
    }
}
