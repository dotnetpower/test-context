use super::parser_frontend_lex::JsToken;
use std::collections::{BTreeMap, BTreeSet};

/// Tracks statically provable top-level immutable `const` file/base-directory bindings in JS/TS
/// modules (such as `const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url))` and
/// `path.join`/`path.resolve` derivations) so explicit static `fs` reads can be tracked as
/// `fe_raw_url_fs:` dependencies without false-positive `fe_dynamic_import` or root-dir scans.
///
/// Fails closed whenever any binding is block-scoped (`brace_depth > 0`), non-`const`, imported,
/// shadowed by parameters/`catch`/`for`/destructuring, declared multiple times, reassigned,
/// references a non-literal expression, contains `%` escapes, or resolves to an unsafe path.
pub(super) struct FrontendStaticPathIndex {
    const_url_paths: BTreeMap<String, String>,
    skip_pure_dir_anchor_urls: BTreeSet<usize>,
    /// For each fs function name whose EVERY non-string-literal/non-token-resolved call in the
    /// file was a statically resolved interpolated template literal, holds the resolved paths.
    static_template_fs_calls: BTreeMap<String, Vec<String>>,
}

impl FrontendStaticPathIndex {
    pub(super) fn build(
        source: &str,
        tokens: &[JsToken],
        node_fs_fn_aliases: &BTreeSet<String>,
    ) -> Self {
        let disqualified = collect_disqualified_idents(source, tokens);
        let mut const_url_paths: BTreeMap<String, String> = BTreeMap::new();
        let mut skip_pure_dir_anchor_urls: BTreeSet<usize> = BTreeSet::new();

        let n = tokens.len();
        let mut brace_depth = 0usize;
        let mut i = 0usize;
        while i < n {
            match &tokens[i] {
                JsToken::LBrace => {
                    brace_depth = brace_depth.saturating_add(1);
                    i += 1;
                    continue;
                }
                JsToken::RBrace => {
                    brace_depth = brace_depth.saturating_sub(1);
                    i += 1;
                    continue;
                }
                _ => {}
            }
            if let Some((spec, url_idx, _end_idx)) = match_file_url_to_path_new_url(tokens, i)
                && is_pure_dir_anchor(&spec)
            {
                skip_pure_dir_anchor_urls.insert(url_idx);
            }
            if brace_depth == 0
                && matches!(&tokens[i], JsToken::Ident(kw) if kw == "const")
                && let Some(JsToken::Ident(var_name)) = tokens.get(i + 1)
                && !disqualified.contains(var_name)
            {
                let mut rhs_start = i + 2;
                if matches!(tokens.get(rhs_start), Some(JsToken::Colon)) {
                    rhs_start += 1;
                    while rhs_start < n
                        && !matches!(
                            tokens[rhs_start],
                            JsToken::Other | JsToken::Semi | JsToken::LBrace
                        )
                    {
                        rhs_start += 1;
                    }
                }
                if matches!(tokens.get(rhs_start), Some(JsToken::Other)) {
                    let expr_start = rhs_start + 1;
                    if let Some((spec, _url_idx, end_idx)) =
                        match_file_url_to_path_new_url(tokens, expr_start)
                        && is_stmt_terminator(tokens.get(end_idx))
                        && let Some(norm) = normalize_anchor_or_rel_path(&spec)
                    {
                        const_url_paths.insert(var_name.clone(), norm);
                    } else if let Some(end_idx) =
                        match_dirname_file_url_import_meta(tokens, expr_start)
                        && is_stmt_terminator(tokens.get(end_idx))
                    {
                        const_url_paths.insert(var_name.clone(), ".".to_string());
                    }
                }
            }
            i += 1;
        }

        for _ in 0..4 {
            let mut changed = false;
            let mut bd = 0usize;
            let mut k = 0usize;
            while k < n {
                match &tokens[k] {
                    JsToken::LBrace => {
                        bd = bd.saturating_add(1);
                        k += 1;
                        continue;
                    }
                    JsToken::RBrace => {
                        bd = bd.saturating_sub(1);
                        k += 1;
                        continue;
                    }
                    _ => {}
                }
                if bd == 0
                    && matches!(&tokens[k], JsToken::Ident(kw) if kw == "const")
                    && let Some(JsToken::Ident(var_name)) = tokens.get(k + 1)
                    && !disqualified.contains(var_name)
                    && !const_url_paths.contains_key(var_name)
                {
                    let mut rhs_start = k + 2;
                    if matches!(tokens.get(rhs_start), Some(JsToken::Colon)) {
                        rhs_start += 1;
                        while rhs_start < n
                            && !matches!(
                                tokens[rhs_start],
                                JsToken::Other | JsToken::Semi | JsToken::LBrace
                            )
                        {
                            rhs_start += 1;
                        }
                    }
                    if matches!(tokens.get(rhs_start), Some(JsToken::Other))
                        && let Some((joined, end_idx)) =
                            eval_join_or_resolve_expr(tokens, rhs_start + 1, &const_url_paths)
                        && is_stmt_terminator(tokens.get(end_idx))
                    {
                        const_url_paths.insert(var_name.clone(), joined);
                        changed = true;
                    }
                }
                k += 1;
            }
            if !changed {
                break;
            }
        }

        let static_template_fs_calls = if const_url_paths.is_empty() {
            BTreeMap::new()
        } else {
            collect_static_template_fs_calls(source, &const_url_paths, node_fs_fn_aliases)
        };

        Self {
            const_url_paths,
            skip_pure_dir_anchor_urls,
            static_template_fs_calls,
        }
    }

    pub(super) fn should_skip_pure_dir_anchor_url(&self, url_token_idx: usize) -> bool {
        self.skip_pure_dir_anchor_urls.contains(&url_token_idx)
    }

    pub(super) fn resolve_fs_arg_tokens(
        &self,
        tokens: &[JsToken],
        arg_start: usize,
    ) -> Option<String> {
        if let Some(JsToken::Ident(id)) = tokens.get(arg_start)
            && matches!(
                tokens.get(arg_start + 1),
                Some(JsToken::RParen | JsToken::Comma)
            )
            && let Some(bound) = self.const_url_paths.get(id)
        {
            return validate_resolved_file_rel(bound);
        }
        if let Some((spec, _url_idx, end_idx)) = match_file_url_to_path_new_url(tokens, arg_start)
            && matches!(tokens.get(end_idx), Some(JsToken::RParen | JsToken::Comma))
        {
            return validate_resolved_file_rel(&spec);
        }
        if let Some((joined, end_idx)) =
            eval_join_or_resolve_expr(tokens, arg_start, &self.const_url_paths)
            && matches!(tokens.get(end_idx), Some(JsToken::RParen | JsToken::Comma))
        {
            return validate_resolved_file_rel(&joined);
        }
        None
    }

    pub(super) fn static_template_paths_for(&self, fn_name: &str) -> Option<&[String]> {
        self.static_template_fs_calls
            .get(fn_name)
            .map(Vec::as_slice)
    }
}

fn is_stmt_terminator(tok: Option<&JsToken>) -> bool {
    matches!(
        tok,
        None | Some(
            JsToken::Semi
                | JsToken::Ident(_)
                | JsToken::RBrace
                | JsToken::Comma
                | JsToken::RParen
        )
    )
}

fn is_pure_dir_anchor(spec: &str) -> bool {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return false;
    }
    let clean = trimmed.replace('\\', "/");
    let parts: Vec<&str> = clean.split('/').filter(|p| !p.is_empty()).collect();
    !parts.is_empty() && parts.iter().all(|p| *p == "." || *p == "..")
}

fn normalize_anchor_or_rel_path(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw != raw.trim()
        || raw.starts_with('/')
        || raw.contains(['\n', '\r', '\0', '*', '?', '#', '\\', '%'])
    {
        return None;
    }
    if let Some(colon) = raw.find(':') {
        let pfx = &raw[..colon];
        if !pfx.is_empty()
            && pfx
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
        {
            return None;
        }
    }
    let no_query = raw.split('?').next().unwrap_or(raw);
    if no_query.is_empty() {
        return None;
    }
    Some(no_query.to_string())
}

fn combine_rel_segments(base: &str, suffix: &str) -> Option<String> {
    if suffix.is_empty() {
        return normalize_anchor_or_rel_path(base);
    }
    if suffix.starts_with('/') {
        return None;
    }
    let mut joined = String::with_capacity(base.len() + suffix.len() + 1);
    let b = base.trim_end_matches('/');
    let s = suffix.trim_start_matches('/');
    if b.is_empty() || b == "." {
        joined.push_str(s);
    } else if s.is_empty() {
        joined.push_str(b);
    } else {
        joined.push_str(b);
        joined.push('/');
        joined.push_str(s);
    }
    normalize_anchor_or_rel_path(&joined)
}

fn validate_resolved_file_rel(raw: &str) -> Option<String> {
    let norm = normalize_anchor_or_rel_path(raw)?;
    let clean = norm
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string();
    if clean.is_empty() || is_pure_dir_anchor(&clean) || clean.starts_with('/') {
        return None;
    }
    Some(clean)
}

fn match_file_url_to_path_new_url(tokens: &[JsToken], start: usize) -> Option<(String, usize, usize)> {
    let mut idx = start;
    if matches!(tokens.get(idx), Some(JsToken::Ident(_)))
        && matches!(tokens.get(idx + 1), Some(JsToken::Dot))
        && matches!(tokens.get(idx + 2), Some(JsToken::Ident(fn_name)) if fn_name == "fileURLToPath")
    {
        idx += 2;
    } else if !matches!(tokens.get(idx), Some(JsToken::Ident(fn_name)) if fn_name == "fileURLToPath") {
        return None;
    }
    if !matches!(tokens.get(idx + 1), Some(JsToken::LParen))
        || !matches!(tokens.get(idx + 2), Some(JsToken::Ident(nw)) if nw == "new")
        || !matches!(tokens.get(idx + 3), Some(JsToken::Ident(u)) if u == "URL")
        || !matches!(tokens.get(idx + 4), Some(JsToken::LParen))
    {
        return None;
    }
    let url_idx = idx + 3;
    let Some(JsToken::StringLit(spec)) = tokens.get(idx + 5) else {
        return None;
    };
    if !matches!(tokens.get(idx + 6), Some(JsToken::Comma))
        || !matches!(tokens.get(idx + 7), Some(JsToken::Ident(im)) if im == "import")
        || !matches!(tokens.get(idx + 8), Some(JsToken::Dot))
        || !matches!(tokens.get(idx + 9), Some(JsToken::Ident(m)) if m == "meta")
        || !matches!(tokens.get(idx + 10), Some(JsToken::Dot))
        || !matches!(tokens.get(idx + 11), Some(JsToken::Ident(u)) if u == "url")
    {
        return None;
    }
    let mut after_url = idx + 12;
    if matches!(tokens.get(after_url), Some(JsToken::Comma)) {
        after_url += 1;
    }
    if !matches!(tokens.get(after_url), Some(JsToken::RParen)) {
        return None;
    }
    let mut after_f2p = after_url + 1;
    if matches!(tokens.get(after_f2p), Some(JsToken::Comma)) {
        after_f2p += 1;
    }
    if !matches!(tokens.get(after_f2p), Some(JsToken::RParen)) {
        return None;
    }
    Some((spec.clone(), url_idx, after_f2p + 1))
}

fn match_dirname_file_url_import_meta(tokens: &[JsToken], start: usize) -> Option<usize> {
    let mut idx = start;
    if matches!(tokens.get(idx), Some(JsToken::Ident(_)))
        && matches!(tokens.get(idx + 1), Some(JsToken::Dot))
        && matches!(tokens.get(idx + 2), Some(JsToken::Ident(fn_name)) if fn_name == "dirname")
    {
        idx += 2;
    } else if !matches!(tokens.get(idx), Some(JsToken::Ident(fn_name)) if fn_name == "dirname") {
        return None;
    }
    if !matches!(tokens.get(idx + 1), Some(JsToken::LParen)) {
        return None;
    }
    let mut inner = idx + 2;
    if matches!(tokens.get(inner), Some(JsToken::Ident(_)))
        && matches!(tokens.get(inner + 1), Some(JsToken::Dot))
        && matches!(tokens.get(inner + 2), Some(JsToken::Ident(f)) if f == "fileURLToPath")
    {
        inner += 2;
    } else if !matches!(tokens.get(inner), Some(JsToken::Ident(f)) if f == "fileURLToPath") {
        return None;
    }
    if matches!(tokens.get(inner + 1), Some(JsToken::LParen))
        && matches!(tokens.get(inner + 2), Some(JsToken::Ident(im)) if im == "import")
        && matches!(tokens.get(inner + 3), Some(JsToken::Dot))
        && matches!(tokens.get(inner + 4), Some(JsToken::Ident(m)) if m == "meta")
        && matches!(tokens.get(inner + 5), Some(JsToken::Dot))
        && matches!(tokens.get(inner + 6), Some(JsToken::Ident(u)) if u == "url")
        && matches!(tokens.get(inner + 7), Some(JsToken::RParen))
        && matches!(tokens.get(inner + 8), Some(JsToken::RParen))
    {
        Some(inner + 9)
    } else {
        None
    }
}

fn eval_join_or_resolve_expr(
    tokens: &[JsToken],
    start: usize,
    const_url_paths: &BTreeMap<String, String>,
) -> Option<(String, usize)> {
    let mut idx = start;
    if matches!(tokens.get(idx), Some(JsToken::Ident(_)))
        && matches!(tokens.get(idx + 1), Some(JsToken::Dot))
        && matches!(tokens.get(idx + 2), Some(JsToken::Ident(f)) if matches!(f.as_str(), "join" | "resolve"))
    {
        idx += 2;
    } else if !matches!(tokens.get(idx), Some(JsToken::Ident(f)) if matches!(f.as_str(), "join" | "resolve")) {
        return None;
    }
    if !matches!(tokens.get(idx + 1), Some(JsToken::LParen)) {
        return None;
    }
    let mut cursor = idx + 2;
    let first_base = if let Some(after_dirname) = match_dirname_file_url_import_meta(tokens, cursor) {
        cursor = after_dirname;
        ".".to_string()
    } else {
        match tokens.get(cursor) {
            Some(JsToken::Ident(id)) => {
                if id == "__dirname" {
                    cursor += 1;
                    ".".to_string()
                } else {
                    let bound = const_url_paths.get(id)?.clone();
                    cursor += 1;
                    bound
                }
            }
            _ => return None,
        }
    };
    let mut acc = first_base;
    let mut arg_count = 1usize;
    while cursor < tokens.len() {
        match tokens.get(cursor) {
            Some(JsToken::RParen) => {
                return Some((acc, cursor + 1));
            }
            Some(JsToken::Comma) => {
                cursor += 1;
                if matches!(tokens.get(cursor), Some(JsToken::RParen)) {
                    return Some((acc, cursor + 1));
                }
                if arg_count >= 16 {
                    return None;
                }
                let Some(JsToken::StringLit(seg)) = tokens.get(cursor) else {
                    return None;
                };
                if seg.starts_with('/') || seg.contains(['\\', '\0', '\r', '\n', '*', '?', '%']) {
                    return None;
                }
                acc = combine_rel_segments(&acc, seg)?;
                cursor += 1;
                arg_count += 1;
            }
            _ => return None,
        }
    }
    None
}

fn collect_disqualified_idents(source: &str, tokens: &[JsToken]) -> BTreeSet<String> {
    let mut bad = BTreeSet::new();
    let mut seen_const_decls = BTreeSet::new();
    let n = tokens.len();

    let collect_idents_in_delimited = |start: usize, open: &JsToken, close: &JsToken, out: &mut BTreeSet<String>| {
        let mut depth = 0usize;
        let mut idx = start;
        while idx < n {
            if &tokens[idx] == open {
                depth += 1;
            } else if &tokens[idx] == close {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            } else if let JsToken::Ident(id) = &tokens[idx] {
                out.insert(id.clone());
            }
            idx += 1;
        }
    };

    for i in 0..n {
        match &tokens[i] {
            JsToken::Ident(kw) if matches!(kw.as_str(), "let" | "var") => {
                match tokens.get(i + 1) {
                    Some(JsToken::Ident(name)) => {
                        bad.insert(name.clone());
                    }
                    Some(JsToken::LBrace) => {
                        collect_idents_in_delimited(i + 1, &JsToken::LBrace, &JsToken::RBrace, &mut bad);
                    }
                    Some(JsToken::LBracket) => {
                        collect_idents_in_delimited(i + 1, &JsToken::LBracket, &JsToken::RBracket, &mut bad);
                    }
                    _ => {}
                }
            }
            JsToken::Ident(kw) if kw == "const" => match tokens.get(i + 1) {
                Some(JsToken::Ident(name)) => {
                    if !seen_const_decls.insert(name.clone()) {
                        bad.insert(name.clone());
                    }
                }
                Some(JsToken::LBrace) => {
                    collect_idents_in_delimited(i + 1, &JsToken::LBrace, &JsToken::RBrace, &mut bad);
                }
                Some(JsToken::LBracket) => {
                    collect_idents_in_delimited(i + 1, &JsToken::LBracket, &JsToken::RBracket, &mut bad);
                }
                _ => {}
            },
            JsToken::Ident(kw) if kw == "import" => {
                let mut k = i + 1;
                while k < n {
                    if matches!(&tokens[k], JsToken::Semi | JsToken::StringLit(_)) {
                        break;
                    }
                    if let JsToken::Ident(id) = &tokens[k]
                        && !matches!(id.as_str(), "type" | "from" | "as" | "assert" | "with")
                    {
                        bad.insert(id.clone());
                    }
                    k += 1;
                }
            }
            JsToken::Ident(kw) if matches!(kw.as_str(), "function" | "catch" | "for") => {
                let mut k = i + 1;
                if kw == "function" && matches!(tokens.get(k), Some(JsToken::Star)) {
                    k += 1;
                }
                if kw == "function" && matches!(tokens.get(k), Some(JsToken::Ident(_))) {
                    if let Some(JsToken::Ident(fn_name)) = tokens.get(k) {
                        bad.insert(fn_name.clone());
                    }
                    k += 1;
                }
                if matches!(tokens.get(k), Some(JsToken::LParen)) {
                    collect_idents_in_delimited(k, &JsToken::LParen, &JsToken::RParen, &mut bad);
                }
            }
            JsToken::Arrow if i > 0 => match &tokens[i - 1] {
                JsToken::Ident(p) => {
                    bad.insert(p.clone());
                }
                JsToken::RParen => {
                    let mut depth = 0usize;
                    let mut k = i - 1;
                    loop {
                        match &tokens[k] {
                            JsToken::RParen => depth += 1,
                            JsToken::LParen => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    break;
                                }
                            }
                            JsToken::Ident(id) => {
                                bad.insert(id.clone());
                            }
                            _ => {}
                        }
                        if k == 0 {
                            break;
                        }
                        k -= 1;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;
    let mut prev_word = String::new();
    let mut last_allows_regex = true;
    while p < len {
        match bytes[p] {
            b'/' if p + 1 < len && bytes[p + 1] == b'/' => {
                p = skip_line_comment(bytes, p);
            }
            b'/' if p + 1 < len && bytes[p + 1] == b'*' => {
                p = skip_block_comment(bytes, p);
            }
            b'/' if last_allows_regex => {
                p = skip_js_regex_literal(bytes, p);
                last_allows_regex = false;
                prev_word.clear();
            }
            b'\'' | b'"' | b'`' => {
                p = skip_js_string_or_template(bytes, p);
                last_allows_regex = false;
                prev_word.clear();
            }
            b'{' | b'[' => {
                let close = if bytes[p] == b'{' { b'}' } else { b']' };
                if let Some(end_delim) = find_matching_delim_in_source(bytes, p, bytes[p], close) {
                    let mut after = end_delim + 1;
                    while after < len && (bytes[after].is_ascii_whitespace() || bytes[after] == b')') {
                        after += 1;
                    }
                    if after < len
                        && bytes[after] == b'='
                        && bytes.get(after + 1).copied() != Some(b'=')
                        && bytes.get(after + 1).copied() != Some(b'>')
                    {
                        collect_words_in_slice(&source[p + 1..end_delim], &mut bad);
                    }
                }
                last_allows_regex = true;
                prev_word.clear();
                p += 1;
            }
            b if is_js_ident_start(b) => {
                let start = p;
                p += 1;
                while p < len && is_js_ident_continue(bytes[p]) {
                    p += 1;
                }
                let word = &source[start..p];
                let mut q = p;
                while q < len && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                let is_assign = (q < len
                    && bytes[q] == b'='
                    && bytes.get(q + 1).copied() != Some(b'=')
                    && bytes.get(q + 1).copied() != Some(b'>'))
                    || (q + 1 < len
                        && matches!(bytes[q], b'+' | b'-' | b'*' | b'/' | b'|' | b'&' | b'?')
                        && bytes[q + 1] == b'=');
                if is_assign && prev_word != "const" {
                    bad.insert(word.to_string());
                }
                last_allows_regex = matches!(
                    word,
                    "return" | "throw" | "case" | "in" | "of" | "typeof" | "void" | "delete" | "new" | "await" | "yield"
                );
                prev_word.clear();
                prev_word.push_str(word);
            }
            b if b.is_ascii_whitespace() => {
                p += 1;
            }
            b => {
                last_allows_regex = !matches!(b, b')' | b']' | b'}' | b'0'..=b'9');
                prev_word.clear();
                p += 1;
            }
        }
    }
    bad
}

fn collect_words_in_slice(slice: &str, out: &mut BTreeSet<String>) {
    let bytes = slice.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_js_ident_start(bytes[i]) {
            let s = i;
            i += 1;
            while i < bytes.len() && is_js_ident_continue(bytes[i]) {
                i += 1;
            }
            out.insert(slice[s..i].to_string());
        } else {
            i += 1;
        }
    }
}

fn find_matching_delim_in_source(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    let len = bytes.len();
    let mut depth = 0usize;
    let mut p = start;
    let mut steps = 0usize;
    while p < len && steps < 256 {
        steps += 1;
        match bytes[p] {
            b'/' if p + 1 < len && bytes[p + 1] == b'/' => p = skip_line_comment(bytes, p),
            b'/' if p + 1 < len && bytes[p + 1] == b'*' => p = skip_block_comment(bytes, p),
            b'\'' | b'"' | b'`' => p = skip_js_string_or_template(bytes, p),
            b if b == open => {
                depth += 1;
                p += 1;
            }
            b if b == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(p);
                }
                p += 1;
            }
            _ => p += 1,
        }
    }
    None
}

fn skip_line_comment(bytes: &[u8], start: usize) -> usize {
    let mut p = start + 2;
    while p < bytes.len() && bytes[p] != b'\n' {
        p += 1;
    }
    p
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut p = start + 2;
    while p + 1 < bytes.len() && !(bytes[p] == b'*' && bytes[p + 1] == b'/') {
        p += 1;
    }
    (p + 2).min(bytes.len())
}

fn skip_js_regex_literal(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut r = start + 1;
    let mut in_class = false;
    while r < len && bytes[r] != b'\n' && bytes[r] != b'\r' {
        if bytes[r] == b'\\' && r + 1 < len {
            r += 2;
            continue;
        }
        if bytes[r] == b'[' {
            in_class = true;
        } else if bytes[r] == b']' {
            in_class = false;
        } else if bytes[r] == b'/' && !in_class {
            r += 1;
            while r < len && bytes[r].is_ascii_alphabetic() {
                r += 1;
            }
            return r;
        }
        r += 1;
    }
    start + 1
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_js_string_or_template(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let len = bytes.len();
    let mut p = start + 1;
    while p < len {
        if bytes[p] == b'\\' {
            p = (p + 2).min(len);
            continue;
        }
        if quote == b'`' && bytes[p] == b'$' && bytes.get(p + 1) == Some(&b'{') {
            p += 2;
            let mut depth = 1usize;
            while p < len && depth > 0 {
                match bytes[p] {
                    b'/' if p + 1 < len && bytes[p + 1] == b'/' => p = skip_line_comment(bytes, p),
                    b'/' if p + 1 < len && bytes[p + 1] == b'*' => p = skip_block_comment(bytes, p),
                    b'\'' | b'"' | b'`' => p = skip_js_string_or_template(bytes, p),
                    b'{' => {
                        depth += 1;
                        p += 1;
                    }
                    b'}' => {
                        depth -= 1;
                        p += 1;
                    }
                    _ => p += 1,
                }
            }
            continue;
        }
        if bytes[p] == quote {
            return p + 1;
        }
        p += 1;
    }
    len
}

fn is_fs_read_target_name(name: &str, aliases: &BTreeSet<String>) -> bool {
    matches!(
        name,
        "readFileSync" | "readFile" | "existsSync" | "exists" | "open" | "openSync"
    ) || aliases.contains(name)
}

fn collect_static_template_fs_calls(
    source: &str,
    const_url_paths: &BTreeMap<String, String>,
    node_fs_fn_aliases: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    let mut resolved: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut poisoned: BTreeSet<String> = BTreeSet::new();
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;
    let mut last_allows_regex = true;
    while p < len {
        match bytes[p] {
            b'/' if p + 1 < len && bytes[p + 1] == b'/' => p = skip_line_comment(bytes, p),
            b'/' if p + 1 < len && bytes[p + 1] == b'*' => p = skip_block_comment(bytes, p),
            b'/' if last_allows_regex => {
                p = skip_js_regex_literal(bytes, p);
                last_allows_regex = false;
            }
            b'\'' | b'"' | b'`' => {
                p = skip_js_string_or_template(bytes, p);
                last_allows_regex = false;
            }
            b if is_js_ident_start(b) => {
                let start = p;
                p += 1;
                while p < len && is_js_ident_continue(bytes[p]) {
                    p += 1;
                }
                let word = &source[start..p];
                last_allows_regex = matches!(
                    word,
                    "return" | "throw" | "case" | "in" | "of" | "typeof" | "void" | "delete" | "new" | "await" | "yield"
                );
                if !is_fs_read_target_name(word, node_fs_fn_aliases) {
                    continue;
                }
                let mut q = p;
                while q < len && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                if q >= len || bytes[q] != b'(' {
                    continue;
                }
                q += 1;
                while q < len && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                if q >= len {
                    continue;
                }
                match bytes[q] {
                    b')' | b'\'' | b'"' => continue,
                    b if is_js_ident_start(b) => continue,
                    b'`' => {
                        let tpl_end = skip_js_string_or_template(bytes, q);
                        let tpl_body = &source[q + 1..tpl_end.saturating_sub(1)];
                        if tpl_body.is_empty() {
                            poisoned.insert(word.to_string());
                            continue;
                        }
                        if !tpl_body.contains("${") {
                            continue;
                        }
                        let mut after = tpl_end;
                        while after < len && bytes[after].is_ascii_whitespace() {
                            after += 1;
                        }
                        if after >= len || !matches!(bytes[after], b',' | b')') {
                            poisoned.insert(word.to_string());
                            continue;
                        }
                        match eval_static_template_body(tpl_body, const_url_paths) {
                            Some(path) => {
                                resolved.entry(word.to_string()).or_default().push(path);
                            }
                            None => {
                                poisoned.insert(word.to_string());
                            }
                        }
                        p = tpl_end;
                    }
                    _ => {
                        poisoned.insert(word.to_string());
                    }
                }
            }
            b if b.is_ascii_whitespace() => p += 1,
            b => {
                last_allows_regex = !matches!(b, b')' | b']' | b'}' | b'0'..=b'9');
                p += 1;
            }
        }
    }
    for bad_fn in poisoned {
        resolved.remove(&bad_fn);
    }
    resolved
}

fn eval_static_template_body(
    body: &str,
    const_url_paths: &BTreeMap<String, String>,
) -> Option<String> {
    if body.contains(['\\', '\0', '\r', '\n', '*', '?', '%']) {
        return None;
    }
    let mut out = String::with_capacity(body.len() + 16);
    let mut rest = body;
    let mut interpolations = 0usize;
    while let Some(pos) = rest.find("${") {
        let prefix = &rest[..pos];
        if interpolations == 0 && !prefix.is_empty() {
            return None;
        }
        out.push_str(prefix);
        let after_open = &rest[pos + 2..];
        let close = after_open.find('}')?;
        let expr = after_open[..close].trim();
        if expr.is_empty()
            || !expr.bytes().enumerate().all(|(idx, b)| {
                if idx == 0 {
                    is_js_ident_start(b)
                } else {
                    is_js_ident_continue(b)
                }
            })
        {
            return None;
        }
        let val = const_url_paths.get(expr)?;
        let next_rest = &after_open[close + 1..];
        out.push_str(val);
        if is_pure_dir_anchor(val)
            && !next_rest.is_empty()
            && !val.ends_with('/')
            && !next_rest.starts_with('/')
        {
            out.push('/');
        }
        rest = next_rest;
        interpolations += 1;
        if interpolations > 4 {
            return None;
        }
    }
    out.push_str(rest);
    if interpolations == 0 {
        return None;
    }
    validate_resolved_file_rel(&out)
}

#[cfg(test)]
mod tests {
    use super::super::parse_frontend_source;

    fn has(list: &[String], needle: &str) -> bool {
        list.iter().any(|s| s == needle)
    }

    #[test]
    fn folds_repo_root_template_literal_read_file_sync_soundly() {
        let src = r#"
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const css = readFileSync(`${REPO_ROOT}console/src/components/roster.css`, "utf8");
"#;
        let parsed = parse_frontend_source(src);
        assert!(
            !has(&parsed.defined_symbols, "fe_dynamic_import"),
            "static REPO_ROOT template readFileSync should not fail closed: {:?}",
            parsed.defined_symbols
        );
        assert!(
            has(
                &parsed.defined_symbols,
                "fe_raw_url_fs:../../../console/src/components/roster.css"
            ),
            "expected fe_raw_url_fs tracking, got {:?}",
            parsed.defined_symbols
        );
        assert!(
            !has(&parsed.data_refs, "../../.."),
            "pure dir anchor URL must not emit root dir data_ref: {:?}",
            parsed.data_refs
        );
    }

    #[test]
    fn folds_const_file_url_to_path_and_join_reads() {
        let src = r#"
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
const vocabPath = fileURLToPath(new URL("./vocab.json", import.meta.url));
const baseDir = fileURLToPath(new URL("../..", import.meta.url));
const a = readFileSync(vocabPath, "utf8");
const b = readFileSync(join(baseDir, "fixtures", "schema.json"), "utf8");
"#;
        let parsed = parse_frontend_source(src);
        assert!(!has(&parsed.defined_symbols, "fe_dynamic_import"));
        assert!(has(&parsed.defined_symbols, "fe_raw_url_fs:vocab.json"));
        assert!(has(
            &parsed.defined_symbols,
            "fe_raw_url_fs:../../fixtures/schema.json"
        ));
    }

    #[test]
    fn pure_dir_anchor_in_vite_config_does_not_emit_root_escape_ref() {
        let src = r#"
import { fileURLToPath } from "node:url";
export const CONSOLE_VITE_FS_ALLOW = [fileURLToPath(new URL("..", import.meta.url))];
"#;
        let parsed = parse_frontend_source(src);
        assert!(!has(&parsed.defined_symbols, "fe_dynamic_import"));
        assert!(
            !has(&parsed.data_refs, ".."),
            "fileURLToPath(new URL(\"..\", import.meta.url)) must not emit '..' data_ref: {:?}",
            parsed.data_refs
        );
    }

    #[test]
    fn does_not_fabricate_slash_for_non_dir_prefix_and_rejects_percent_encoded_url() {
        let prefix_src = r#"
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
const PREFIX = fileURLToPath(new URL("./fixture", import.meta.url));
const data = readFileSync(`${PREFIX}.json`, "utf8");
"#;
        let parsed = parse_frontend_source(prefix_src);
        assert!(
            has(&parsed.defined_symbols, "fe_raw_url_fs:fixture.json"),
            "must concatenate literally without fabricating slash: {:?}",
            parsed.defined_symbols
        );
        assert!(!has(&parsed.defined_symbols, "fe_raw_url_fs:fixture/.json"));

        let pct_src = r#"
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
const P = fileURLToPath(new URL("./my%20file.json", import.meta.url));
const d = readFileSync(P, "utf8");
"#;
        assert!(has(
            &parse_frontend_source(pct_src).defined_symbols,
            "fe_dynamic_io"
        ));
    }

    #[test]
    fn fails_closed_on_shadowing_block_scope_and_mixed_non_template_other_calls() {
        let mixed_other = r#"
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const a = readFileSync(`${REPO_ROOT}a.css`, "utf8");
const b = readFileSync(!flag ? dynA : dynB, "utf8");
"#;
        assert!(has(
            &parse_frontend_source(mixed_other).defined_symbols,
            "fe_dynamic_io"
        ));

        let param_shadow = r#"
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
const ROOT = fileURLToPath(new URL("../", import.meta.url));
function load(ROOT: string) {
  return readFileSync(join(ROOT, "a.json"), "utf8");
}
"#;
        assert!(has(
            &parse_frontend_source(param_shadow).defined_symbols,
            "fe_dynamic_io"
        ));

        let block_leak = r#"
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { ROOT } from "./dynamic";
function helper() {
  const ROOT = fileURLToPath(new URL("../", import.meta.url));
  return ROOT;
}
readFileSync(join(ROOT, "a.json"), "utf8");
"#;
        assert!(has(
            &parse_frontend_source(block_leak).defined_symbols,
            "fe_dynamic_io"
        ));

        let let_binding = r#"
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
let REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
REPO_ROOT = "/tmp/";
const css = readFileSync(`${REPO_ROOT}a.css`, "utf8");
"#;
        assert!(has(
            &parse_frontend_source(let_binding).defined_symbols,
            "fe_dynamic_io"
        ));
    }

    #[test]
    fn dynamic_playwright_config_scopes_untrackability_to_e2e_specs_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("console/src")).unwrap();
        std::fs::create_dir_all(dir.path().join("console/tests/e2e")).unwrap();
        std::fs::write(
            dir.path().join("console/playwright.config.ts"),
            "import { spawnSync } from 'node:child_process';\nexport default { workers: spawnSync('true').status };\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("console/src/math.test.ts"),
            "import { describe, expect, it } from 'vitest';\ndescribe('m', () => { it('ok', () => expect(1).toBe(1)); });\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("console/tests/e2e/app.spec.ts"),
            "import { test, expect } from '@playwright/test';\ntest('ok', async () => { expect(1).toBe(1); });\n",
        )
        .unwrap();
        let ws = crate::workspace::Workspace::new(
            dir.path(),
            vec![".".to_string()],
            vec!["*.ts".to_string()],
        )
        .unwrap();
        let graph = super::super::DependencyGraph::build(&ws, &crate::policy::MemoryPolicy::default()).unwrap();
        assert!(
            !graph.untrackable_tests.contains("console/src/math.test.ts"),
            "Vitest unit test must NOT be poisoned by dynamic playwright.config.ts: {:?}",
            graph.untrackable_tests
        );
        assert!(
            graph.untrackable_tests.contains("console/tests/e2e/app.spec.ts"),
            "Playwright E2E spec MUST still fail closed on dynamic playwright.config.ts: {:?}",
            graph.untrackable_tests
        );
    }

    #[test]
    fn trailing_comma_new_url_and_excluded_static_json_import_are_soundly_cacheable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("console/src/routes")).unwrap();
        std::fs::create_dir_all(dir.path().join("tools/assets")).unwrap();
        std::fs::create_dir_all(dir.path().join("catalog/collected")).unwrap();
        std::fs::write(dir.path().join("tools/assets/icon.svg"), "<svg/>").unwrap();
        std::fs::write(
            dir.path().join("catalog/collected/shard.json"),
            r#"{"v": 1}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("console/src/routes/icons.ts"),
            concat!(
                "export const ICON_URL = new URL(\n",
                "  \"../../../tools/assets/icon.svg\",\n",
                "  import.meta.url,\n",
                ").href;\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("console/src/routes/model.ts"),
            concat!(
                "import shard from \"../../../catalog/collected/shard.json\";\n",
                "import { ICON_URL } from \"./icons\";\n",
                "export const DATA = { shard, ICON_URL };\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("console/src/routes/model.test.ts"),
            concat!(
                "import { describe, expect, it } from 'vitest';\n",
                "import { DATA } from './model';\n",
                "describe('m', () => { it('ok', () => expect(DATA).toBeTruthy()); });\n",
            ),
        )
        .unwrap();
        let ws = crate::workspace::Workspace::new_with_excludes(
            dir.path(),
            vec![".".to_string()],
            vec!["*.ts".to_string()],
            vec!["catalog/collected/**".to_string()],
            true,
        )
        .unwrap();
        let graph = super::super::DependencyGraph::build(
            &ws,
            &crate::policy::MemoryPolicy::default(),
        )
        .unwrap();
        assert!(
            !graph
                .untrackable_tests
                .contains("console/src/routes/model.test.ts"),
            "trailing-comma new URL and non-gitignored excluded static JSON import must be cacheable: {:?}",
            graph.untrackable_reasons_for("console/src/routes/model.test.ts")
        );
        assert!(
            graph
                .pinned_embed_files
                .contains("catalog/collected/shard.json"),
            "static JSON import inside excludes must be pinned: {:?}",
            graph.pinned_embed_files
        );
        let h1 = graph
            .dep_hash_for_test
            .get("console/src/routes/model.test.ts")
            .cloned()
            .unwrap();
        std::fs::write(
            dir.path().join("catalog/collected/shard.json"),
            r#"{"v": 2}"#,
        )
        .unwrap();
        let graph2 = super::super::DependencyGraph::build(
            &ws,
            &crate::policy::MemoryPolicy::default(),
        )
        .unwrap();
        let h2 = graph2
            .dep_hash_for_test
            .get("console/src/routes/model.test.ts")
            .cloned()
            .unwrap();
        assert_ne!(
            h1, h2,
            "editing pinned excluded JSON shard must invalidate dep_hash"
        );
    }

    #[test]
    fn self_url_dynamic_asset_url_and_vite_configure_server_io_are_classified_precisely() {
        // 1-arg `new URL(import.meta.url)` is a static self-path idiom: neither dynamic import nor dynamic io
        let self_url_src = r#"
import path from "node:path";
const scriptDir = path.dirname(new URL(import.meta.url).pathname);
export const rootDir = path.resolve(scriptDir, "..");
"#;
        let parsed_self = super::super::parse_frontend_source(self_url_src);
        assert!(
            !parsed_self
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import" || s == "fe_dynamic_io"),
            "1-arg new URL(import.meta.url) must stay clean: {:?}",
            parsed_self.defined_symbols
        );

        // Dynamic asset `new URL(\`../../assets/\${name}/\`, import.meta.url)` outside Worker/import -> `fe_dynamic_io` only
        let asset_url_src = r#"
import { fileURLToPath } from "node:url";
export function iconDir(name: string) {
  return fileURLToPath(new URL(`../../assets/${name}/`, import.meta.url));
}
"#;
        let parsed_asset = super::super::parse_frontend_source(asset_url_src);
        assert!(
            !parsed_asset
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import"),
            "asset-path dynamic new URL must not emit fe_dynamic_import: {:?}",
            parsed_asset.defined_symbols
        );
        assert!(
            parsed_asset
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_io"),
            "asset-path dynamic new URL must still emit fe_dynamic_io: {:?}",
            parsed_asset.defined_symbols
        );

        // Dynamic `new Worker(new URL(...))` MUST still fail closed with `fe_dynamic_import`
        let worker_url_src = r#"
export function spawn(name: string) {
  return new Worker(new URL(`./workers/${name}.js`, import.meta.url));
}
"#;
        let parsed_worker = super::super::parse_frontend_source(worker_url_src);
        assert!(
            parsed_worker
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import"),
            "dynamic Worker(new URL(...)) must fail closed with fe_dynamic_import: {:?}",
            parsed_worker.defined_symbols
        );

        // Vite dev-server `configureServer` fs middleware does not taint config with `fe_dynamic_io`,
        // while top-level config fs calls still fail closed.
        let vite_dev_hook_src = r#"
import fs from "node:fs";
import path from "node:path";
function serveWasm() {
  return {
    name: "serve-wasm",
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const p = path.resolve(server.config.root, "node_modules/pkg/a.wasm");
        if (fs.existsSync(p)) {
          fs.createReadStream(p).pipe(res);
          return;
        }
        next();
      });
    },
  };
}
export default { plugins: [serveWasm()] };
"#;
        let parsed_vite_hook = super::super::parse_frontend_source(vite_dev_hook_src);
        assert!(
            !parsed_vite_hook
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_import" || s == "fe_dynamic_io"),
            "dev-only configureServer fs middleware must not emit fe_dynamic_io: {:?}",
            parsed_vite_hook.defined_symbols
        );

        let vite_top_level_fs = r#"
import fs from "node:fs";
const entries = fs.readdirSync("./plugins");
export default { define: { __PLUGINS__: JSON.stringify(entries) } };
"#;
        let parsed_vite_top = super::super::parse_frontend_source(vite_top_level_fs);
        assert!(
            parsed_vite_top
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_io"),
            "top-level config fs.readdirSync must still emit fe_dynamic_io: {:?}",
            parsed_vite_top.defined_symbols
        );

        // Adversarial: `if (configureServer(cfg)) { fs.readdirSync(...); }` and ASI call before
        // `export default defineConfig(...)` must NOT suppress top-level config `fe_dynamic_io`!
        let if_call_bypass = r#"
import fs from "node:fs";
if (configureServer(cfg)) {
  const entries = fs.readdirSync("./plugins");
}
"#;
        assert!(
            super::super::parse_frontend_source(if_call_bypass)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_io"),
            "if (configureServer(cfg)) must NOT suppress fe_dynamic_io"
        );
        let asi_call_bypass = r#"
import fs from "node:fs";
configureServer(helper)
export default defineConfig(() => {
  const entries = fs.readdirSync("./plugins");
  return { define: { __E__: JSON.stringify(entries) } };
});
"#;
        assert!(
            super::super::parse_frontend_source(asi_call_bypass)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_io"),
            "ASI configureServer(helper) before defineConfig must NOT suppress fe_dynamic_io"
        );

        // TS inline object return type on `configureServer` must still recognize the hook body
        let ts_ret_hook = r#"
import fs from "node:fs";
export default {
  plugins: [{
    name: "ts-dev",
    configureServer(server): { close(): void } | void {
      if (fs.existsSync(server.config.root)) return;
    },
  }],
};
"#;
        assert!(
            !super::super::parse_frontend_source(ts_ret_hook)
                .defined_symbols
                .iter()
                .any(|s| s == "fe_dynamic_io"),
            "TS inline return type on configureServer must mask hook body fs I/O"
        );

        // Runtime HTTP URL `navigator.serviceWorker.register(scriptUrl)` must NOT falsely taint browser tests
        assert!(
            !super::super::parse_frontend_source(
                "navigator.serviceWorker.register(scriptUrl, { scope });"
            )
            .defined_symbols
            .iter()
            .any(|s| s == "fe_dynamic_import"),
            "runtime HTTP scriptUrl in serviceWorker.register must not emit fe_dynamic_import"
        );

        // Indirect and wrapped dynamic Worker / serviceWorker.register(import.meta) loaders must fail closed
        for bad_worker in [
            "const u = new URL(`./workers/${name}.js`, import.meta.url); new Worker(u);",
            "new Worker(fileURLToPath(new URL(`./workers/${name}.js`, import.meta.url)));",
            "navigator.serviceWorker.register(new URL(`./sw-${env}.js`, import.meta.url));",
        ] {
            let parsed = super::super::parse_frontend_source(bad_worker);
            assert!(
                parsed
                    .defined_symbols
                    .iter()
                    .any(|s| s == "fe_dynamic_import"),
                "indirect/wrapped dynamic worker must emit fe_dynamic_import for `{bad_worker}`: {:?}",
                parsed.defined_symbols
            );
        }
    }
}
