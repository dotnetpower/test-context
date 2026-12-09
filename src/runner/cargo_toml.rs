use super::*;

/// Decodes standard TOML basic-string escape sequences (`\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`,
/// `\uXXXX`, `\UXXXXXXXX`) so escaped target/feature names like `"f\u006f\u006f"` match `"foo"`.
pub(super) fn decode_toml_basic_string(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            match bytes[i + 1] {
                b'"' => {
                    out.push('"');
                    i += 2;
                    continue;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                    continue;
                }
                b'b' => {
                    out.push('\x08');
                    i += 2;
                    continue;
                }
                b'f' => {
                    out.push('\x0c');
                    i += 2;
                    continue;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                    continue;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                b'u' if i + 5 < len
                    && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit) =>
                {
                    if let Some(ch) = u32::from_str_radix(&raw[i + 2..i + 6], 16)
                        .ok()
                        .and_then(char::from_u32)
                    {
                        out.push(ch);
                        i += 6;
                        continue;
                    }
                }
                b'U' if i + 9 < len
                    && bytes[i + 2..i + 10].iter().all(u8::is_ascii_hexdigit) =>
                {
                    if let Some(ch) = u32::from_str_radix(&raw[i + 2..i + 10], 16)
                        .ok()
                        .and_then(char::from_u32)
                    {
                        out.push(ch);
                        i += 10;
                        continue;
                    }
                }
                b' ' | b'\t' | b'\r' | b'\n' => {
                    // TOML 1.0 line-ending backslash inside multiline basic strings: `\` followed
                    // by optional spaces/tabs and a newline trims ALL subsequent whitespace and
                    // newlines up to the next non-whitespace character!
                    let mut j = i + 1;
                    while j < len && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    if j < len && matches!(bytes[j], b'\r' | b'\n') {
                        while j < len && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                            j += 1;
                        }
                        i = j;
                        continue;
                    }
                }
                _ => {}
            }
        }
        let ch = raw[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extracts quoted TOML string elements from `raw_slice` (stripping `#` comments outside quotes and
/// decoding TOML escapes in double-quoted basic strings).
pub(super) fn parse_toml_string_array_items(raw_slice: &str, dest: &mut Vec<String>) {
    let slice = strip_toml_comment_outside_quotes(raw_slice);
    let bytes = slice.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            let start = i + 1;
            i = start;
            while i < len {
                if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    let inner = &slice[start..i];
                    let decoded = if q == b'"' {
                        decode_toml_basic_string(inner)
                    } else {
                        inner.to_string()
                    };
                    let val = decoded.trim();
                    if !val.is_empty() {
                        dest.push(val.to_string());
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
}

pub(super) fn unquote_toml_scalar(raw: &str) -> Option<String> {
    let val = strip_toml_comment_outside_quotes(raw).trim();
    if val.len() >= 6 && val.starts_with("\"\"\"") && val.ends_with("\"\"\"") {
        let mut inner = &val[3..val.len() - 3];
        if let Some(rest) = inner.strip_prefix("\r\n").or_else(|| inner.strip_prefix('\n')) {
            inner = rest;
        }
        Some(decode_toml_basic_string(inner))
    } else if val.len() >= 6 && val.starts_with("'''") && val.ends_with("'''") {
        let mut inner = &val[3..val.len() - 3];
        if let Some(rest) = inner.strip_prefix("\r\n").or_else(|| inner.strip_prefix('\n')) {
            inner = rest;
        }
        Some(inner.to_string())
    } else if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        Some(decode_toml_basic_string(&val[1..val.len() - 1]))
    } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        Some(val[1..val.len() - 1].to_string())
    } else {
        None
    }
}

/// Splits a TOML `key = value` line at the FIRST `=` outside single/double quotes so dotted keys
/// containing quoted `=` (e.g. `target.'cfg(target_os = "linux")'.dependencies.b = { ... }`) are
/// never split inside the quoted segment!
pub(super) fn split_toml_kv_outside_quotes(line: &str) -> Option<(&str, &str)> {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (idx, ch) in line.char_indices() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
            continue;
        }
        if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
            continue;
        }
        match ch {
            '"' => in_dq = true,
            '\'' => in_sq = true,
            '=' => return Some((&line[..idx], &line[idx + 1..])),
            _ => {}
        }
    }
    None
}

/// Splits a TOML dotted key (`features . "f\u006f\u006f"`, `dependencies.b.features`) outside quotes
/// into decoded unquoted key segments (decoding `\uXXXX` / `\UXXXXXXXX` TOML escapes in basic strings!).
pub(super) fn split_toml_dotted_key(raw: &str) -> Vec<String> {
    let mut segs: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    let mut cur_was_dq = false;
    for ch in raw.trim().chars() {
        if in_dq {
            if esc {
                cur.push('\\');
                cur.push(ch);
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_sq {
            if ch == '\'' {
                in_sq = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '"' => {
                in_dq = true;
                cur_was_dq = true;
            }
            '\'' => in_sq = true,
            '.' => {
                let decoded = if cur_was_dq {
                    decode_toml_basic_string(&cur)
                } else {
                    cur.trim().to_string()
                };
                if !decoded.is_empty() {
                    segs.push(decoded);
                }
                cur.clear();
                cur_was_dq = false;
            }
            c if c.is_whitespace() => {}
            _ => cur.push(ch),
        }
    }
    let last = if cur_was_dq {
        decode_toml_basic_string(&cur)
    } else {
        cur.trim().to_string()
    };
    if !last.is_empty() {
        segs.push(last);
    }
    segs
}

/// Normalizes a TOML table or array-of-tables header line (already comment-stripped & trimmed)
/// such as `[ features ]`, `[ "features" ]`, `[[ test ]]`, `[ workspace . dependencies ]`, or
/// `[ target . 'cfg(unix)' . dependencies ]` into a canonical bracketed path (`[features]`,
/// `[[test]]`, `[workspace.dependencies]`, `[target.cfg(unix).dependencies]`).
pub(super) fn normalize_toml_table_header(line: &str) -> Option<String> {
    let t = line.trim();
    let (is_array, inner) = if let Some(s) = t.strip_prefix("[[").and_then(|s| s.strip_suffix("]]"))
    {
        (true, s.trim())
    } else {
        let s = t.strip_prefix('[').and_then(|s| s.strip_suffix(']'))?;
        (false, s.trim())
    };
    if inner.is_empty() {
        return None;
    }
    let mut segs: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    let mut cur_was_dq = false;
    for ch in inner.chars() {
        if in_dq {
            if esc {
                cur.push('\\');
                cur.push(ch);
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_sq {
            if ch == '\'' {
                in_sq = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '"' => {
                in_dq = true;
                cur_was_dq = true;
            }
            '\'' => in_sq = true,
            '.' => {
                let s = if cur_was_dq {
                    decode_toml_basic_string(&cur)
                } else {
                    cur.trim().to_string()
                };
                if s.is_empty() {
                    return None;
                }
                segs.push(s);
                cur.clear();
                cur_was_dq = false;
            }
            c if c.is_whitespace() => {}
            _ => cur.push(ch),
        }
    }
    if in_dq || in_sq {
        return None;
    }
    let last = if cur_was_dq {
        decode_toml_basic_string(&cur)
    } else {
        cur.trim().to_string()
    };
    if last.is_empty() {
        return None;
    }
    segs.push(last);
    let joined = segs.join(".");
    if is_array {
        Some(format!("[[{joined}]]"))
    } else {
        Some(format!("[{joined}]"))
    }
}

/// Splits top-level comma-separated items inside a TOML inline `{ ... }` table or `[ ... ]` array,
/// respecting quotes and nested `{}` / `[]`.
pub(super) fn split_toml_top_level_commas(body: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    let mut brack_d = 0usize;
    let mut brace_d = 0usize;
    for (idx, ch) in body.char_indices() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
            continue;
        }
        if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
            continue;
        }
        match ch {
            '"' => in_dq = true,
            '\'' => in_sq = true,
            '[' => brack_d += 1,
            ']' => brack_d = brack_d.saturating_sub(1),
            '{' => brace_d += 1,
            '}' => brace_d = brace_d.saturating_sub(1),
            ',' if brack_d == 0 && brace_d == 0 => {
                items.push(&body[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    items.push(&body[start..]);
    items
}

/// Expands valid TOML root-level dotted keys (`package.name = "demo"`, `lib.path = "custom.rs"`,
/// `features.default = ["x"]`, `dependencies.b = { ... }`, `target.'cfg(...)'.dependencies.b = ...`,
/// `workspace.members = [...]`) AND root/workspace inline tables (`package = { ... }`,
/// `lib = { ... }`, `features = { ... }`, `dependencies = { b = { ... } }`, `workspace = { ... }`,
/// `bin = [{ ... }]`, `test = [{ ... }]`) into canonical `[section]\nkey = value` TOML text so
/// EVERY `Cargo.toml` parser handles all valid TOML syntax uniformly!
pub(super) fn expand_cargo_toml_root_syntaxes(text: &str) -> String {
    pub(super) fn emit_inline_table(section: &str, inline_src: &str, out: &mut Vec<String>) {
        let trimmed = inline_src.trim();
        let body = trimmed
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(trimmed);
        let mut direct_kvs: Vec<(String, String)> = Vec::new();
        let mut sub_tables: Vec<(String, String)> = Vec::new();
        for ent in split_toml_top_level_commas(body) {
            if let Some((ek, ev)) = split_toml_kv_outside_quotes(ent) {
                let kt = ek.trim();
                let vt = ev.trim();
                let ksegs = split_toml_dotted_key(kt);
                if section == "[workspace]"
                    && ksegs.len() == 1
                    && matches!(ksegs[0].as_str(), "dependencies" | "package")
                    && vt.starts_with('{')
                    && vt.ends_with('}')
                {
                    sub_tables.push((format!("[workspace.{}]", ksegs[0]), vt.to_string()));
                } else if section == "[workspace]"
                    && ksegs.len() >= 2
                    && matches!(ksegs[0].as_str(), "dependencies" | "package")
                {
                    sub_tables.push((
                        format!("[workspace.{}]", ksegs[0]),
                        format!("{} = {vt}", ksegs[1..].join(".")),
                    ));
                } else if !kt.is_empty() {
                    direct_kvs.push((kt.to_string(), vt.to_string()));
                }
            }
        }
        out.push(section.to_string());
        for (k, v) in direct_kvs {
            out.push(format!("{k} = {v}"));
        }
        for (sub_sec, payload) in sub_tables {
            if payload.starts_with('{') && payload.ends_with('}') {
                emit_inline_table(&sub_sec, &payload, out);
            } else {
                out.push(sub_sec);
                out.push(payload);
            }
        }
    }

    // First join multi-line `[...]` arrays, `{...}` inline tables, AND decode multi-line
    // `"""..."""` / `'''...'''` strings (preserving TOML 1.0 newlines & line-ending `\` trimming)
    // into canonical single-line `"..."` basic strings so EVERY downstream `.lines()` parser sees
    // exact decoded values and an unmatched `[` in a description NEVER swallows `[lib]`!
    let mut stmts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut brack_d = 0usize;
    let mut brace_d = 0usize;
    let mut in_ml_dq = false;
    let mut in_ml_sq = false;
    let mut ml_buf = String::new();
    let encode_toml_single_basic = |s: &str| -> String {
        serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
    };
    for raw in text.lines() {
        let mut clean_line = String::with_capacity(raw.len());
        let mut in_dq = false;
        let mut in_sq = false;
        let mut esc = false;
        let bytes = raw.as_bytes();
        let mut idx = 0usize;
        if in_ml_dq || in_ml_sq {
            ml_buf.push('\n');
        }
        while idx < bytes.len() {
            if in_ml_dq {
                if esc {
                    let ch = raw[idx..].chars().next().unwrap_or('\0');
                    ml_buf.push(ch);
                    idx += ch.len_utf8();
                    esc = false;
                    continue;
                }
                if bytes[idx] == b'\\' {
                    ml_buf.push('\\');
                    idx += 1;
                    esc = true;
                    continue;
                }
                if raw[idx..].starts_with("\"\"\"") {
                    idx += 3;
                    // Per TOML 1.0, up to 2 extra `"` immediately before closing `"""` are part of content.
                    while idx < bytes.len() && bytes[idx] == b'"' {
                        ml_buf.push('"');
                        idx += 1;
                    }
                    let inner = ml_buf
                        .strip_prefix("\r\n")
                        .or_else(|| ml_buf.strip_prefix('\n'))
                        .unwrap_or(&ml_buf);
                    let decoded = decode_toml_basic_string(inner);
                    clean_line.push_str(&encode_toml_single_basic(&decoded));
                    ml_buf.clear();
                    in_ml_dq = false;
                    continue;
                }
                let ch = raw[idx..].chars().next().unwrap_or('\0');
                ml_buf.push(ch);
                idx += ch.len_utf8();
                continue;
            }
            if in_ml_sq {
                if raw[idx..].starts_with("'''") {
                    idx += 3;
                    while idx < bytes.len() && bytes[idx] == b'\'' {
                        ml_buf.push('\'');
                        idx += 1;
                    }
                    let inner = ml_buf
                        .strip_prefix("\r\n")
                        .or_else(|| ml_buf.strip_prefix('\n'))
                        .unwrap_or(&ml_buf);
                    clean_line.push_str(&encode_toml_single_basic(inner));
                    ml_buf.clear();
                    in_ml_sq = false;
                    continue;
                }
                let ch = raw[idx..].chars().next().unwrap_or('\0');
                ml_buf.push(ch);
                idx += ch.len_utf8();
                continue;
            }
            if in_dq {
                let ch = raw[idx..].chars().next().unwrap_or('\0');
                clean_line.push(ch);
                idx += ch.len_utf8();
                if esc {
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '"' {
                    in_dq = false;
                }
                continue;
            }
            if in_sq {
                let ch = raw[idx..].chars().next().unwrap_or('\0');
                clean_line.push(ch);
                idx += ch.len_utf8();
                if ch == '\'' {
                    in_sq = false;
                }
                continue;
            }
            if bytes[idx] == b'#' {
                break;
            }
            if raw[idx..].starts_with("\"\"\"") {
                idx += 3;
                ml_buf.clear();
                in_ml_dq = true;
                continue;
            }
            if raw[idx..].starts_with("'''") {
                idx += 3;
                ml_buf.clear();
                in_ml_sq = true;
                continue;
            }
            let ch = raw[idx..].chars().next().unwrap_or('\0');
            clean_line.push(ch);
            idx += ch.len_utf8();
            match ch {
                '"' => in_dq = true,
                '\'' => in_sq = true,
                '[' => brack_d += 1,
                ']' => brack_d = brack_d.saturating_sub(1),
                '{' => brace_d += 1,
                '}' => brace_d = brace_d.saturating_sub(1),
                _ => {}
            }
        }
        let code = clean_line.trim();
        if !code.is_empty() {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(code);
        }
        if brack_d == 0 && brace_d == 0 && !in_ml_dq && !in_ml_sq && !cur.is_empty() {
            stmts.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        stmts.push(cur);
    }

    let mut out: Vec<String> = Vec::new();
    let mut cur_sec = String::new();
    for stmt in stmts {
        if let Some(h) = normalize_toml_table_header(&stmt) {
            cur_sec = h.clone();
            out.push(h);
            continue;
        }
        if cur_sec.is_empty()
            && let Some((k, v)) = split_toml_kv_outside_quotes(&stmt)
        {
            let segs = split_toml_dotted_key(k);
            let vt = v.trim();
            if segs.len() == 1 && vt.starts_with('{') && vt.ends_with('}') {
                emit_inline_table(&format!("[{}]", segs[0]), vt, &mut out);
                continue;
            }
            if segs.len() == 1
                && matches!(segs[0].as_str(), "bin" | "test" | "example" | "bench")
                && vt.starts_with('[')
                && vt.ends_with(']')
            {
                let sec = format!("[[{}]]", segs[0]);
                for elem in split_toml_top_level_commas(&vt[1..vt.len() - 1]) {
                    let et = elem.trim();
                    if et.starts_with('{') && et.ends_with('}') {
                        emit_inline_table(&sec, et, &mut out);
                    }
                }
                continue;
            }
            if segs.len() >= 2 {
                if segs[0] == "target"
                    && segs.len() >= 3
                    && matches!(
                        segs[2].as_str(),
                        "dependencies" | "dev-dependencies" | "build-dependencies"
                    )
                {
                    let sec = format!("[target.{}.{}]", segs[1], segs[2]);
                    if segs.len() == 3 && vt.starts_with('{') && vt.ends_with('}') {
                        emit_inline_table(&sec, vt, &mut out);
                    } else if segs.len() >= 4 {
                        out.push(sec);
                        out.push(format!("{} = {vt}", segs[3..].join(".")));
                    }
                    continue;
                }
                if segs[0] == "workspace"
                    && segs.len() >= 2
                    && matches!(segs[1].as_str(), "dependencies" | "package")
                {
                    let sec = format!("[workspace.{}]", segs[1]);
                    if segs.len() == 2 && vt.starts_with('{') && vt.ends_with('}') {
                        emit_inline_table(&sec, vt, &mut out);
                    } else if segs.len() >= 3 {
                        out.push(sec);
                        out.push(format!("{} = {vt}", segs[2..].join(".")));
                    }
                    continue;
                }
                out.push(format!("[{}]", segs[0]));
                out.push(format!("{} = {vt}", segs[1..].join(".")));
                continue;
            }
        } else if cur_sec == "[workspace]"
            && let Some((k, v)) = split_toml_kv_outside_quotes(&stmt)
        {
            let segs = split_toml_dotted_key(k);
            let vt = v.trim();
            if segs.len() == 1
                && matches!(segs[0].as_str(), "dependencies" | "package")
                && vt.starts_with('{')
                && vt.ends_with('}')
            {
                emit_inline_table(&format!("[workspace.{}]", segs[0]), vt, &mut out);
                out.push("[workspace]".to_string());
                continue;
            }
        }
        out.push(stmt);
    }
    out.join("\n")
}

/// Extracts directory paths from a `rustup` `settings.toml` `[overrides]` section (including
/// root-level dotted `overrides."/workspace/b#tools" = "stable"` and inline `overrides = { ... }`)
/// using direct structural TOML key/comment parsing so quoted paths containing `#` or `=` never
/// lose quoting or get truncated!
pub fn parse_rustup_override_dirs(toml_text: &str) -> Vec<String> {
    let mut in_root = true;
    let mut in_overrides = false;
    let mut dirs = Vec::new();
    for raw in toml_text.lines() {
        let line = strip_toml_comment_outside_quotes(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(h) = normalize_toml_table_header(line) {
            in_root = false;
            in_overrides = h == "[overrides]";
            continue;
        }
        if in_overrides && let Some((k, _)) = split_toml_kv_outside_quotes(line) {
            let decoded = unquote_toml_scalar(k.trim()).unwrap_or_else(|| k.trim().to_string());
            if !decoded.is_empty() {
                dirs.push(decoded);
            }
        } else if in_root && let Some((k, v)) = split_toml_kv_outside_quotes(line) {
            let segs = split_toml_dotted_key(k);
            if segs.len() == 2 && segs[0] == "overrides" && !segs[1].is_empty() {
                dirs.push(segs[1].clone());
            } else if segs.len() == 1
                && segs[0] == "overrides"
                && let Some(body) = v.trim().strip_prefix('{').and_then(|s| s.strip_suffix('}'))
            {
                for ent in split_toml_top_level_commas(body) {
                    if let Some((ek, _)) = split_toml_kv_outside_quotes(ent) {
                        let decoded =
                            unquote_toml_scalar(ek.trim()).unwrap_or_else(|| ek.trim().to_string());
                        if !decoded.is_empty() {
                            dirs.push(decoded);
                        }
                    }
                }
            }
        }
    }
    dirs
}

pub(super) fn read_normalized_cargo_toml(crate_root: &Path) -> Option<String> {
    type NormCacheKey = (PathBuf, Option<crate::ast_graph::FileStamp>);
    type NormCacheMap = std::collections::HashMap<PathBuf, (NormCacheKey, String)>;
    static NORM_TOML_CACHE: OnceLock<Mutex<NormCacheMap>> = OnceLock::new();
    let toml_path = crate_root.join("Cargo.toml");
    let stamp = file_stamp(&toml_path);
    let key: NormCacheKey = (toml_path.clone(), stamp);
    let cache = NORM_TOML_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if stamp.is_some()
        && let Some((cached_key, cached_text)) = cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(crate_root)
        && *cached_key == key
    {
        return Some(cached_text.clone());
    }
    let raw = std::fs::read_to_string(&toml_path).ok()?;
    let expanded = expand_cargo_toml_root_syntaxes(&raw);
    if stamp.is_some() {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(crate_root.to_path_buf(), (key, expanded.clone()));
    }
    Some(expanded)
}

pub(super) fn is_cargo_workspace_root(root: &Path) -> bool {
    parse_cargo_workspace_manifest(root).has_workspace
}

#[derive(Debug, Clone, Default)]
pub(super) struct CargoWorkspaceManifest {
    pub(super) has_workspace: bool,
    pub(super) has_package: bool,
    pub(super) members: Vec<String>,
    pub(super) default_members: Vec<String>,
    pub(super) exclude: Vec<String>,
}

/// Parses `[workspace]` (`members`, `default-members`, `exclude`) and `[package]` presence from
/// `root/Cargo.toml` with `FileStamp` caching.
fn prune_manifest_cache_half<V>(map: &mut std::collections::HashMap<PathBuf, V>, cap: usize) {
    if map.len() < cap { return; }
    let mut keys: Vec<PathBuf> = map.keys().cloned().collect();
    keys.sort();
    let drop_n = keys.len() / 2;
    for k in keys.into_iter().take(drop_n) { map.remove(&k); }
}

pub(super) fn toml_contains_unquoted_char(s: &str, needle: u8) -> bool {
    let (bytes, mut in_dq, mut in_sq, mut i) = (s.as_bytes(), false, false, 0usize);
    while i < bytes.len() {
        let b = bytes[i];
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() { i += 2; continue; }
            if b == b'"' { in_dq = false; }
        } else if in_sq {
            if b == b'\'' { in_sq = false; }
        } else if b == b'"' { in_dq = true; } else if b == b'\'' { in_sq = true; } else if b == needle { return true; }
        i += 1;
    }
    false
}

pub(super) fn parse_cargo_workspace_manifest(root: &Path) -> CargoWorkspaceManifest {
    type CachedWsEntry = (Option<crate::ast_graph::FileStamp>, CargoWorkspaceManifest);
    static WS_MANIFEST_CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, CachedWsEntry>>> = OnceLock::new();
    let stamp = file_stamp(&root.join("Cargo.toml"));
    let cache = WS_MANIFEST_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if stamp.is_some()
        && let Some((cs, cv)) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(root)
        && *cs == stamp
    { return cv.clone(); }
    let parsed = parse_cargo_workspace_manifest_uncached(root);
    if stamp.is_some() {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        prune_manifest_cache_half(&mut guard, 512);
        guard.insert(root.to_path_buf(), (stamp, parsed.clone()));
    }
    parsed
}

fn parse_cargo_workspace_manifest_uncached(root: &Path) -> CargoWorkspaceManifest {
    let mut out = CargoWorkspaceManifest::default();
    let Some(text) = read_normalized_cargo_toml(root) else {
        return out;
    };
    let mut in_workspace = false;
    let mut in_root = true;
    let mut collecting: Option<&str> = None;

    for raw in text.lines() {
        let line = strip_toml_comment_outside_quotes(raw).trim();
        if line.is_empty() {
            continue;
        }
        if collecting.is_none()
            && let Some(h) = normalize_toml_table_header(line)
        {
            in_root = false;
            if h == "[workspace]" || h.starts_with("[workspace.") {
                out.has_workspace = true;
            }
            in_workspace = h == "[workspace]";
            if h == "[package]" {
                out.has_package = true;
            }
            continue;
        }
        let target_vec = if let Some(col) = collecting {
            Some((col, line))
        } else if in_workspace && let Some((k, v)) = split_toml_kv_outside_quotes(line) {
            let ws_key = unquote_toml_scalar(k.trim()).unwrap_or_else(|| k.trim().to_string());
            match ws_key.as_str() {
                "members" => Some(("members", v.trim())),
                "default-members" => Some(("default-members", v.trim())),
                "exclude" => Some(("exclude", v.trim())),
                _ => None,
            }
        } else if in_root && let Some((k, v)) = split_toml_kv_outside_quotes(line) {
            let segs = split_toml_dotted_key(k);
            if segs.first().map(String::as_str) == Some("package") {
                out.has_package = true;
                None
            } else if segs.first().map(String::as_str) == Some("workspace") {
                out.has_workspace = true;
                match segs.get(1).map(String::as_str) {
                    Some("members") => Some(("members", v.trim())),
                    Some("default-members") => Some(("default-members", v.trim())),
                    Some("exclude") => Some(("exclude", v.trim())),
                    _ => None,
                }
            } else { None }
        } else { None };
        if let Some((kind, slice)) = target_vec {
            let mut items = Vec::new();
            parse_toml_string_array_items(slice, &mut items);
            let dest = match kind { "members" => &mut out.members, "default-members" => &mut out.default_members, _ => &mut out.exclude };
            for item in items {
                let norm = item.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
                if !norm.is_empty() || item.trim() == "." {
                    dest.push(if norm.is_empty() { ".".to_string() } else { norm });
                }
            }
            if toml_contains_unquoted_char(slice, b']') { collecting = None; } else if toml_contains_unquoted_char(slice, b'[') { collecting = Some(kind); }
        }
    }
    out
}

struct CompiledExcludeMatchers {
    exact_prefixes: Vec<String>,
    globs: Vec<globset::GlobMatcher>,
}

impl CompiledExcludeMatchers {
    fn new(exclude_patterns: &[String]) -> Self {
        let (mut exact_prefixes, mut globs) = (Vec::new(), Vec::new());
        for raw_pat in exclude_patterns {
            let pat = raw_pat.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
            if pat.is_empty() || pat == "." { continue; }
            if pat.contains(['*', '?', '[']) {
                if let Ok(g) = globset::GlobBuilder::new(&pat).literal_separator(true).build() {
                    globs.push(g.compile_matcher());
                }
            } else { exact_prefixes.push(pat); }
        }
        Self { exact_prefixes, globs }
    }

    fn is_excluded(&self, rel: &str) -> bool {
        let norm = rel.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
        if norm.is_empty() || norm == "." { return false; }
        if self.exact_prefixes.iter().any(|p| norm == *p || (norm.starts_with(p.as_str()) && norm.as_bytes().get(p.len()) == Some(&b'/'))) {
            return true;
        }
        if !self.globs.is_empty() {
            if self.globs.iter().any(|m| m.is_match(&norm)) { return true; }
            let mut cur = Path::new(&norm).parent();
            while let Some(anc) = cur {
                let s = anc.to_string_lossy().replace('\\', "/");
                if s.is_empty() { break; }
                if self.globs.iter().any(|m| m.is_match(&s)) { return true; }
                cur = anc.parent();
            }
        }
        false
    }
}

pub(super) fn cargo_workspace_path_is_excluded(rel: &str, exclude_patterns: &[String]) -> bool {
    CompiledExcludeMatchers::new(exclude_patterns).is_excluded(rel)
}

pub(super) fn cargo_workspace_path_matches_patterns(rel: &str, patterns: &[String]) -> bool {
    let norm = rel
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/')
        .replace('\\', "/");
    let norm_cmp = if norm.is_empty() { "." } else { norm.as_str() };
    for raw_pat in patterns {
        let pat = raw_pat
            .trim()
            .trim_start_matches("./")
            .trim_end_matches('/')
            .replace('\\', "/");
        let pat_cmp = if pat.is_empty() { "." } else { pat.as_str() };
        if pat_cmp == norm_cmp {
            return true;
        }
        if pat_cmp.contains(['*', '?', '['])
            && let Ok(glob) = globset::GlobBuilder::new(pat_cmp)
                .literal_separator(true)
                .build()
            && glob.compile_matcher().is_match(norm_cmp)
        {
            return true;
        }
    }
    false
}

/// Expands Cargo `[workspace]` `members` or `default-members` patterns (including globs) relative
/// to `root`, honoring `exclude_patterns` (exact, directory prefix, and glob) and pruning excluded
/// subtrees early during directory traversal.
pub(super) fn expand_cargo_workspace_patterns(
    root: &Path,
    patterns: &[String],
    exclude_patterns: &[String],
    include_root_pkg: bool,
) -> Vec<String> {
    const MAX_WS_GLOB_SCAN_DIRS: usize = 4_096;
    let compiled_excludes = CompiledExcludeMatchers::new(exclude_patterns);
    let mut out: BTreeSet<String> = BTreeSet::new();
    if include_root_pkg && root.join("Cargo.toml").is_file() { out.insert(".".to_string()); }
    for raw_pat in patterns {
        let clean = raw_pat.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
        if clean.is_empty() || clean == "." {
            if include_root_pkg && root.join("Cargo.toml").is_file() { out.insert(".".to_string()); }
            continue;
        }
        if clean.contains(['*', '?', '[']) {
            if let Ok(glob) = globset::GlobBuilder::new(&clean).literal_separator(true).build() {
                let matcher = glob.compile_matcher();
                let (mut stack, mut scanned) = (vec![(root.to_path_buf(), 0usize)], 0usize);
                while let Some((dir, depth)) = stack.pop() {
                    if depth > 6 || scanned >= MAX_WS_GLOB_SCAN_DIRS { continue; }
                    scanned += 1;
                    let Ok(entries) = std::fs::read_dir(&dir) else { continue; };
                    for entry in entries.flatten() {
                        let p = entry.path();
                        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue; };
                        if !meta.file_type().is_symlink() && meta.is_dir() {
                            if let Some(name) = p.file_name().and_then(|n| n.to_str()) && crate::exclusion_policy::is_excluded_dir_name(name) { continue; }
                            if let Ok(rel) = p.strip_prefix(root) {
                                let rel_s = rel.to_string_lossy().replace('\\', "/");
                                if compiled_excludes.is_excluded(&rel_s) { continue; }
                                if matcher.is_match(&rel_s) && p.join("Cargo.toml").is_file() { out.insert(rel_s); continue; }
                                stack.push((p, depth + 1));
                            }
                        }
                    }
                }
            }
        } else if !compiled_excludes.is_excluded(&clean) && root.join(&clean).join("Cargo.toml").is_file() {
            out.insert(clean);
        }
    }
    out.into_iter().collect()
}

fn crate_member_membership_cached(workspace_root: &Path, norm: &str) -> bool {
    type CachedMembers = (Option<crate::ast_graph::FileStamp>, BTreeSet<String>);
    static WS_MEMBERS_SET_CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, CachedMembers>>> = OnceLock::new();
    let canon_root = workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf());
    let stamp = file_stamp(&canon_root.join("Cargo.toml"));
    let cache = WS_MEMBERS_SET_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if stamp.is_some()
        && let Some((cs, members)) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&canon_root)
        && *cs == stamp
    { return members.contains(norm); }
    let members: BTreeSet<String> = discover_cargo_workspace_member_dirs(&canon_root, false).into_iter().collect();
    let found = members.contains(norm);
    if stamp.is_some() {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        prune_manifest_cache_half(&mut guard, 256);
        guard.insert(canon_root, (stamp, members));
    }
    found
}

pub(super) fn crate_is_root_workspace_member(workspace_root: &Path, crate_dir: &str) -> bool {
    let ws = parse_cargo_workspace_manifest(workspace_root);
    if !ws.has_workspace { return false; }
    let norm = crate_dir.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
    if norm.is_empty() || norm == "." { return ws.has_package; }
    if cargo_workspace_path_is_excluded(&norm, &ws.exclude) { return false; }
    let member_dir = workspace_root.join(&norm);
    if !member_dir.join("Cargo.toml").is_file() || parse_cargo_workspace_manifest(&member_dir).has_workspace { return false; }
    if cargo_workspace_path_matches_patterns(&norm, &ws.members) { return true; }
    crate_member_membership_cached(workspace_root, &norm)
}

pub(super) fn has_enclosing_cargo_workspace(crate_root: &Path) -> bool {
    let canon_crate = crate_root.canonicalize().unwrap_or_else(|_| crate_root.to_path_buf());
    if parse_cargo_workspace_manifest(&canon_crate).has_workspace { return true; }
    let mut cur = canon_crate.parent();
    while let Some(anc) = cur {
        if anc.join("Cargo.toml").is_file() {
            let ws = parse_cargo_workspace_manifest(anc);
            if ws.has_workspace {
                let canon_anc = anc.canonicalize().unwrap_or_else(|_| anc.to_path_buf());
                if let Ok(rel) = canon_crate.strip_prefix(&canon_anc) {
                    return !cargo_workspace_path_is_excluded(&rel.to_string_lossy().replace('\\', "/"), &ws.exclude);
                }
                return true;
            }
        }
        cur = anc.parent();
    }
    false
}

pub(super) fn enclosing_cargo_project_root(path: &Path) -> PathBuf {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut current = if canon.is_file() {
        canon.parent().map(Path::to_path_buf).unwrap_or(canon)
    } else {
        canon
    };
    let mut nearest_manifest = None;

    loop {
        let manifest = current.join("Cargo.toml");
        if manifest.is_file() {
            nearest_manifest.get_or_insert_with(|| current.clone());
            let workspace = parse_cargo_workspace_manifest(&current);
            if workspace.has_workspace {
                if let Some(rel) = path.canonicalize().ok().and_then(|p| {
                    p.strip_prefix(&current).ok().map(Path::to_path_buf)
                }) {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    if !cargo_workspace_path_is_excluded(&rel, &workspace.exclude) {
                        return current;
                    }
                } else {
                    return current;
                }
            }
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }

    nearest_manifest.unwrap_or(current)
}

#[derive(Debug, Clone)]
pub(super) struct CargoManifestTargets {
    pub(super) pkg_name: Option<String>,
    pub(super) main_bin: Option<String>,
    pub(super) autobins: bool,
    pub(super) autotests: bool,
    pub(super) autoexamples: bool,
    pub(super) autobenches: bool,
    pub(super) has_workspace: bool,
    pub(super) has_dynamic_lib_crate_type: bool,
    pub(super) build_script: Option<String>,
    pub(super) lib_path: Option<String>,
    pub(super) lib_test_enabled: bool,
    pub(super) test_enabled_examples: Vec<(String, Vec<String>)>,
    /// Explicit `[[bin]]` targets (normalized crate-relative path -> all declared bin names).
    pub(super) custom_bins: BTreeMap<String, Vec<String>>,
    /// `[[bin]]` target names explicitly disabled from default `cargo test` via `test = false`.
    pub(super) bin_test_disabled: BTreeSet<String>,
    /// `required-features` declared on `[[bin]]` targets (bin target name -> required features).
    pub(super) custom_bin_required_features: BTreeMap<String, Vec<String>>,
    /// Explicit `[[test]]` targets (normalized crate-relative path -> all declared test names).
    pub(super) custom_tests: BTreeMap<String, Vec<String>>,
    /// `[[test]]` target names explicitly disabled from default `cargo test` via `test = false`.
    pub(super) test_disabled: BTreeSet<String>,
    /// `required-features` declared on `[[test]]` targets (test target name -> required features).
    pub(super) custom_test_required_features: BTreeMap<String, Vec<String>>,
    /// Explicit `[[example]]` targets (normalized crate-relative path -> all declared example names).
    pub(super) custom_examples: BTreeMap<String, Vec<String>>,
    /// `required-features` declared on `[[example]]` targets (example target name -> required features).
    pub(super) custom_example_required_features: BTreeMap<String, Vec<String>>,
    /// Explicit `[[bench]]` targets (normalized crate-relative path -> all declared bench names).
    pub(super) custom_benches: BTreeMap<String, Vec<String>>,
    /// `required-features` declared on `[[bench]]` targets (bench target name -> required features).
    pub(super) custom_bench_required_features: BTreeMap<String, Vec<String>>,
    /// Targets declared with `harness = false` (`"lib"`, `"bin:<name>"`, `"test:<name>"`) whose
    /// custom harness may not emit libtest `: test` lines under `-- --list`.
    pub(super) harness_false_targets: BTreeSet<String>,
}

impl Default for CargoManifestTargets {
    fn default() -> Self {
        Self {
            pkg_name: None,
            main_bin: None,
            autobins: true,
            autotests: true,
            autoexamples: true,
            autobenches: true,
            has_workspace: false,
            has_dynamic_lib_crate_type: false,
            build_script: None,
            lib_path: None,
            lib_test_enabled: true,
            test_enabled_examples: Vec::new(),
            custom_bins: BTreeMap::new(),
            bin_test_disabled: BTreeSet::new(),
            custom_bin_required_features: BTreeMap::new(),
            custom_tests: BTreeMap::new(),
            test_disabled: BTreeSet::new(),
            custom_test_required_features: BTreeMap::new(),
            custom_examples: BTreeMap::new(),
            custom_example_required_features: BTreeMap::new(),
            custom_benches: BTreeMap::new(),
            custom_bench_required_features: BTreeMap::new(),
            harness_false_targets: BTreeSet::new(),
        }
    }
}

/// Strips a TOML `# ...` comment occurring outside single- or double-quoted strings so quoted
/// words inside comments (e.g. `required-features = ["fast"] # "nightly" optional`) are never
/// parsed as TOML array elements.
pub(super) fn strip_toml_comment_outside_quotes(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'#' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

pub(super) fn rel_path_in_crate<'a>(crate_dir: &str, test_file: &'a str) -> &'a str {
    if crate_dir.is_empty() {
        test_file
    } else {
        test_file
            .strip_prefix(&format!("{crate_dir}/"))
            .unwrap_or(test_file)
    }
}

pub(super) fn parse_cargo_manifest_targets(workdir: &Path) -> CargoManifestTargets {
    type CachedTargetsEntry = (
        Option<crate::ast_graph::FileStamp>,
        Vec<(PathBuf, bool)>,
        CargoManifestTargets,
    );
    static MANIFEST_TARGETS_CACHE: OnceLock<
        Mutex<std::collections::HashMap<PathBuf, CachedTargetsEntry>>,
    > = OnceLock::new();
    let toml_path = workdir.join("Cargo.toml");
    let stamp = file_stamp(&toml_path);
    let cache = MANIFEST_TARGETS_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Some((cached_stamp, probed, cached_val)) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(workdir)
        && *cached_stamp == stamp
        && probed.iter().all(|(p, expected)| p.is_file() == *expected)
    {
        return cached_val.clone();
    }
    let mut probed: Vec<(PathBuf, bool)> = Vec::new();
    let parsed = parse_cargo_manifest_targets_uncached(workdir, &mut probed);
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    prune_manifest_cache_half(&mut guard, 512);
    guard.insert(workdir.to_path_buf(), (stamp, probed, parsed.clone()));
    parsed
}

fn probe_manifest_file(workdir: &Path, rel: &str, probed: &mut Vec<(PathBuf, bool)>) -> bool {
    let path = workdir.join(rel);
    let exists = path.is_file();
    probed.push((path, exists));
    exists
}

fn parse_cargo_manifest_targets_uncached(
    workdir: &Path,
    probed: &mut Vec<(PathBuf, bool)>,
) -> CargoManifestTargets {
    let mut out = CargoManifestTargets::default();
    let Some(text) = read_normalized_cargo_toml(workdir) else {
        if probe_manifest_file(workdir, "src/lib.rs", probed) {
            out.lib_path = Some("src/lib.rs".to_string());
        }
        return out;
    };
    let mut section = "";
    let mut pkg_name: Option<String> = None;
    let mut autobins = true;
    let mut autotests = true;
    let mut autoexamples = true;
    let mut autobenches = true;
    let mut has_workspace = false;
    let mut build_explicit: Option<Option<String>> = None;
    let mut lib_explicit_path: Option<String> = None;
    let (mut lib_test_enabled, mut lib_harness_false, mut lib_has_dynamic_crate_type, mut collecting_lib_crate_types) = (true, false, false, false);
    type ParsedTargetEntry = (Option<String>, Option<String>, Vec<String>, bool, bool);
    let (mut bins, mut cur_bin, mut collecting_bin_req_feats): (Vec<ParsedTargetEntry>, ParsedTargetEntry, bool) = (Vec::new(), (None, None, Vec::new(), true, false), false);
    let (mut tests, mut cur_test, mut collecting_test_req_feats): (Vec<ParsedTargetEntry>, ParsedTargetEntry, bool) = (Vec::new(), (None, None, Vec::new(), true, false), false);
    let (mut examples, mut cur_example, mut collecting_example_req_feats): (Vec<ParsedTargetEntry>, ParsedTargetEntry, bool) = (Vec::new(), (None, None, Vec::new(), false, false), false);
    let (mut benches, mut cur_bench, mut collecting_bench_req_feats): (Vec<ParsedTargetEntry>, ParsedTargetEntry, bool) = (Vec::new(), (None, None, Vec::new(), true, false), false);
    let parse_toml_str_array = parse_toml_string_array_items;

    let norm_manifest_path = |raw: String| -> String {
        raw.trim()
            .trim_start_matches("./")
            .replace('\\', "/")
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if section == "[lib]" && collecting_lib_crate_types {
            let code = strip_toml_comment_outside_quotes(line).trim();
            let mut items = Vec::new();
            parse_toml_str_array(code, &mut items);
            if items.iter().any(|ct| ct == "cdylib" || ct == "dylib") { lib_has_dynamic_crate_type = true; }
            if toml_contains_unquoted_char(code, b']') { collecting_lib_crate_types = false; }
            continue;
        }
        if section == "[[bin]]" && collecting_bin_req_feats {
            let code = strip_toml_comment_outside_quotes(line).trim();
            parse_toml_str_array(code, &mut cur_bin.2);
            if toml_contains_unquoted_char(code, b']') { collecting_bin_req_feats = false; }
            continue;
        }
        if section == "[[test]]" && collecting_test_req_feats {
            let code = strip_toml_comment_outside_quotes(line).trim();
            parse_toml_str_array(code, &mut cur_test.2);
            if toml_contains_unquoted_char(code, b']') { collecting_test_req_feats = false; }
            continue;
        }
        if section == "[[example]]" && collecting_example_req_feats {
            let code = strip_toml_comment_outside_quotes(line).trim();
            parse_toml_str_array(code, &mut cur_example.2);
            if toml_contains_unquoted_char(code, b']') { collecting_example_req_feats = false; }
            continue;
        }
        if section == "[[bench]]" && collecting_bench_req_feats {
            let code = strip_toml_comment_outside_quotes(line).trim();
            parse_toml_str_array(code, &mut cur_bench.2);
            if toml_contains_unquoted_char(code, b']') { collecting_bench_req_feats = false; }
            continue;
        }
        if line.starts_with('[') {
            collecting_lib_crate_types = false;
            if section == "[[bin]]" && (cur_bin.0.is_some() || cur_bin.1.is_some()) {
                bins.push(std::mem::replace(&mut cur_bin, (None, None, Vec::new(), true, false)));
            } else if section == "[[bin]]" { cur_bin = (None, None, Vec::new(), true, false); }
            if section == "[[test]]" && (cur_test.0.is_some() || cur_test.1.is_some()) {
                tests.push(std::mem::replace(&mut cur_test, (None, None, Vec::new(), true, false)));
            } else if section == "[[test]]" { cur_test = (None, None, Vec::new(), true, false); }
            if section == "[[example]]" && (cur_example.0.is_some() || cur_example.1.is_some()) {
                examples.push(std::mem::take(&mut cur_example));
            } else if section == "[[example]]" { cur_example = (None, None, Vec::new(), false, false); }
            if section == "[[bench]]" && (cur_bench.0.is_some() || cur_bench.1.is_some()) {
                benches.push(std::mem::replace(
                    &mut cur_bench,
                    (None, None, Vec::new(), true, false),
                ));
            } else if section == "[[bench]]" {
                cur_bench = (None, None, Vec::new(), true, false);
            }
            let header_raw = strip_toml_comment_outside_quotes(line).trim();
            let header_norm = normalize_toml_table_header(header_raw);
            if header_norm
                .as_deref()
                .is_some_and(|h| h == "[workspace]" || h.starts_with("[workspace."))
            {
                has_workspace = true;
            }
            section = match header_norm.as_deref() {
                Some("[package]") => "package",
                Some("[lib]") => "[lib]",
                Some("[[bin]]") => "[[bin]]",
                Some("[[test]]") => "[[test]]",
                Some("[[example]]") => "[[example]]",
                Some("[[bench]]") => "[[bench]]",
                _ => "other",
            };
            continue;
        }
        let Some((k, v)) = split_toml_kv_outside_quotes(line) else {
            continue;
        };
        let key_owned = unquote_toml_scalar(k.trim()).unwrap_or_else(|| k.trim().to_string());
        let key = key_owned.as_str();
        match section {
            "package" => {
                let v_trim = strip_toml_comment_outside_quotes(v).trim();
                match key {
                    "name" => pkg_name = unquote_toml_scalar(v),
                    "autobins" if v_trim == "false" => autobins = false,
                    "autotests" if v_trim == "false" => autotests = false,
                    "autoexamples" if v_trim == "false" => autoexamples = false,
                    "autobenches" if v_trim == "false" => autobenches = false,
                    "build" if v_trim == "false" => build_explicit = Some(None),
                    "build" => {
                        if let Some(p) = unquote_toml_scalar(v_trim) {
                            let clean = norm_manifest_path(p);
                            if !clean.is_empty() { build_explicit = Some(Some(clean)); }
                        }
                    }
                    _ => {}
                }
            }
            "[lib]" => {
                let v_clean = strip_toml_comment_outside_quotes(v);
                if key == "path" && let Some(p) = unquote_toml_scalar(v) {
                    let clean = norm_manifest_path(p);
                    if !clean.is_empty() { lib_explicit_path = Some(clean); }
                } else if key == "test" && v_clean.trim() == "false" {
                    lib_test_enabled = false;
                } else if key == "harness" && v_clean.trim() == "false" {
                    lib_harness_false = true;
                } else if key == "crate-type" || key == "crate_type" {
                    let mut items = Vec::new();
                    parse_toml_str_array(v_clean, &mut items);
                    if items.iter().any(|ct| ct == "cdylib" || ct == "dylib") { lib_has_dynamic_crate_type = true; }
                    if toml_contains_unquoted_char(v_clean, b'[') && !toml_contains_unquoted_char(v_clean, b']') {
                        collecting_lib_crate_types = true;
                    }
                }
            }
            "[[bin]]" => {
                let v_clean = strip_toml_comment_outside_quotes(v);
                match key {
                    "name" => cur_bin.0 = unquote_toml_scalar(v),
                    "path" => cur_bin.1 = unquote_toml_scalar(v),
                    "test" if v_clean.trim() == "false" => cur_bin.3 = false,
                    "harness" if v_clean.trim() == "false" => cur_bin.4 = true,
                    "required-features" => {
                        parse_toml_str_array(v_clean, &mut cur_bin.2);
                        if toml_contains_unquoted_char(v_clean, b'[') && !toml_contains_unquoted_char(v_clean, b']') { collecting_bin_req_feats = true; }
                    }
                    _ => {}
                }
            }
            "[[test]]" => {
                let v_clean = strip_toml_comment_outside_quotes(v);
                match key {
                    "name" => cur_test.0 = unquote_toml_scalar(v),
                    "path" => cur_test.1 = unquote_toml_scalar(v),
                    "test" if v_clean.trim() == "false" => cur_test.3 = false,
                    "harness" if v_clean.trim() == "false" => cur_test.4 = true,
                    "required-features" => {
                        parse_toml_str_array(v_clean, &mut cur_test.2);
                        if toml_contains_unquoted_char(v_clean, b'[') && !toml_contains_unquoted_char(v_clean, b']') { collecting_test_req_feats = true; }
                    }
                    _ => {}
                }
            }
            "[[example]]" => {
                let v_clean = strip_toml_comment_outside_quotes(v);
                match key {
                    "name" => cur_example.0 = unquote_toml_scalar(v),
                    "path" => cur_example.1 = unquote_toml_scalar(v),
                    "test" => cur_example.3 = v_clean.trim() == "true",
                    "required-features" => {
                        parse_toml_str_array(v_clean, &mut cur_example.2);
                        if toml_contains_unquoted_char(v_clean, b'[') && !toml_contains_unquoted_char(v_clean, b']') { collecting_example_req_feats = true; }
                    }
                    _ => {}
                }
            }
            "[[bench]]" => {
                let v_clean = strip_toml_comment_outside_quotes(v);
                match key {
                    "name" => cur_bench.0 = unquote_toml_scalar(v),
                    "path" => cur_bench.1 = unquote_toml_scalar(v),
                    "required-features" => {
                        parse_toml_str_array(v_clean, &mut cur_bench.2);
                        if toml_contains_unquoted_char(v_clean, b'[') && !toml_contains_unquoted_char(v_clean, b']') { collecting_bench_req_feats = true; }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if section == "[[bin]]" && (cur_bin.0.is_some() || cur_bin.1.is_some()) {
        bins.push(cur_bin);
    }
    if section == "[[test]]" && (cur_test.0.is_some() || cur_test.1.is_some()) {
        tests.push(cur_test);
    }
    if section == "[[example]]" && (cur_example.0.is_some() || cur_example.1.is_some()) {
        examples.push(cur_example);
    }
    if section == "[[bench]]" && (cur_bench.0.is_some() || cur_bench.1.is_some()) {
        benches.push(cur_bench);
    }

    out.lib_test_enabled = lib_test_enabled;
    if lib_harness_false {
        out.harness_false_targets.insert("lib".to_string());
    }
    for (name_opt, path_opt, req_feats, test_enabled, harness_false) in &bins {
        if let Some(raw_p) = path_opt {
            let clean_p = norm_manifest_path(raw_p.clone());
            if !clean_p.is_empty() {
                let bin_name = name_opt.clone().or_else(|| {
                    Path::new(&clean_p)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(ToOwned::to_owned)
                });
                if let Some(bn) = bin_name {
                    if !*test_enabled {
                        out.bin_test_disabled.insert(bn.clone());
                    }
                    if *harness_false {
                        out.harness_false_targets.insert(format!("bin:{bn}"));
                    }
                    if !req_feats.is_empty() {
                        out.custom_bin_required_features
                            .insert(bn.clone(), req_feats.clone());
                    }
                    let entry = out.custom_bins.entry(clean_p).or_default();
                    if !entry.contains(&bn) {
                        entry.push(bn);
                    }
                }
            }
        } else if let Some(bn) = name_opt {
            if !*test_enabled {
                out.bin_test_disabled.insert(bn.clone());
            }
            if *harness_false {
                out.harness_false_targets.insert(format!("bin:{bn}"));
            }
            if !req_feats.is_empty() {
                out.custom_bin_required_features
                    .insert(bn.clone(), req_feats.clone());
            }
            // Explicit `[[bin]] name = "cli"` without `path = "..."` validly infers
            // `src/bin/cli.rs`, `src/bin/cli/main.rs`, or `src/main.rs` (if `name == pkg_name`)
            // even when `autobins = false`.
            let cand_rs = format!("src/bin/{bn}.rs");
            let cand_dir = format!("src/bin/{bn}/main.rs");
            let inferred = if probe_manifest_file(workdir, &cand_rs, probed) {
                Some(cand_rs)
            } else if probe_manifest_file(workdir, &cand_dir, probed) {
                Some(cand_dir)
            } else if pkg_name.as_deref() == Some(bn.as_str())
                && probe_manifest_file(workdir, "src/main.rs", probed)
            {
                Some("src/main.rs".to_string())
            } else {
                None
            };
            if let Some(p) = inferred {
                let entry = out.custom_bins.entry(p).or_default();
                if !entry.contains(bn) {
                    entry.push(bn.clone());
                }
            }
        }
    }

    for (name_opt, path_opt, req_feats, test_enabled, harness_false) in &tests {
        if let Some(raw_p) = path_opt {
            let clean_p = norm_manifest_path(raw_p.clone());
            if !clean_p.is_empty() {
                let test_name = name_opt.clone().or_else(|| {
                    Path::new(&clean_p)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(ToOwned::to_owned)
                });
                if let Some(tn) = test_name {
                    if !*test_enabled {
                        out.test_disabled.insert(tn.clone());
                    }
                    if *harness_false {
                        out.harness_false_targets.insert(format!("test:{tn}"));
                    }
                    if !req_feats.is_empty() {
                        out.custom_test_required_features
                            .insert(tn.clone(), req_feats.clone());
                    }
                    let entry = out.custom_tests.entry(clean_p).or_default();
                    if !entry.contains(&tn) {
                        entry.push(tn);
                    }
                }
            }
        } else if let Some(tn) = name_opt {
            if !*test_enabled {
                out.test_disabled.insert(tn.clone());
            }
            if *harness_false {
                out.harness_false_targets.insert(format!("test:{tn}"));
            }
            if !req_feats.is_empty() {
                out.custom_test_required_features
                    .insert(tn.clone(), req_feats.clone());
            }
            // Explicit `[[test]] name = "smoke"` without `path = "..."` validly infers
            // `tests/smoke.rs` or `tests/smoke/main.rs` even when `autotests = false`.
            let flat = format!("tests/{tn}.rs");
            let nested = format!("tests/{tn}/main.rs");
            let inferred = if probe_manifest_file(workdir, &flat, probed) {
                Some(flat)
            } else if probe_manifest_file(workdir, &nested, probed) {
                Some(nested)
            } else {
                None
            };
            if let Some(p) = inferred {
                let entry = out.custom_tests.entry(p).or_default();
                if !entry.contains(tn) {
                    entry.push(tn.clone());
                }
            }
        }
    }

    out.has_dynamic_lib_crate_type = lib_has_dynamic_crate_type;
    for (name_opt, path_opt, req_feats, test_enabled, _) in &examples {
        if let Some(raw_p) = path_opt {
            let clean_p = norm_manifest_path(raw_p.clone());
            if !clean_p.is_empty()
                && let Some(en) = name_opt.clone().or_else(|| Path::new(&clean_p).file_stem().and_then(|s| s.to_str()).map(ToOwned::to_owned))
            {
                if *test_enabled { out.test_enabled_examples.push((en.clone(), req_feats.clone())); }
                if !req_feats.is_empty() { out.custom_example_required_features.insert(en.clone(), req_feats.clone()); }
                let entry = out.custom_examples.entry(clean_p).or_default();
                if !entry.contains(&en) { entry.push(en); }
            }
        } else if let Some(en) = name_opt {
            if *test_enabled { out.test_enabled_examples.push((en.clone(), req_feats.clone())); }
            if !req_feats.is_empty() { out.custom_example_required_features.insert(en.clone(), req_feats.clone()); }
            let (flat, nested) = (format!("examples/{en}.rs"), format!("examples/{en}/main.rs"));
            let inferred = if probe_manifest_file(workdir, &flat, probed) { Some(flat) } else if probe_manifest_file(workdir, &nested, probed) { Some(nested) } else { None };
            if let Some(p) = inferred {
                let entry = out.custom_examples.entry(p).or_default();
                if !entry.contains(en) { entry.push(en.clone()); }
            }
        }
    }
    out.test_enabled_examples.sort();
    out.test_enabled_examples.dedup();

    for (name_opt, path_opt, req_feats, _, _) in &benches {
        if let Some(raw_p) = path_opt {
            let clean_p = norm_manifest_path(raw_p.clone());
            if !clean_p.is_empty() {
                let bench_name = name_opt.clone().or_else(|| {
                    Path::new(&clean_p)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(ToOwned::to_owned)
                });
                if let Some(bn) = bench_name {
                    if !req_feats.is_empty() {
                        out.custom_bench_required_features
                            .insert(bn.clone(), req_feats.clone());
                    }
                    let entry = out.custom_benches.entry(clean_p).or_default();
                    if !entry.contains(&bn) {
                        entry.push(bn);
                    }
                }
            }
        } else if let Some(bn) = name_opt {
            if !req_feats.is_empty() {
                out.custom_bench_required_features
                    .insert(bn.clone(), req_feats.clone());
            }
            let flat = format!("benches/{bn}.rs");
            let nested = format!("benches/{bn}/main.rs");
            let inferred = if probe_manifest_file(workdir, &flat, probed) {
                Some(flat)
            } else if probe_manifest_file(workdir, &nested, probed) {
                Some(nested)
            } else {
                None
            };
            if let Some(p) = inferred {
                let entry = out.custom_benches.entry(p).or_default();
                if !entry.contains(bn) {
                    entry.push(bn.clone());
                }
            }
        }
    }

    out.build_script = match build_explicit {
        Some(Some(bp)) => probe_manifest_file(workdir, &bp, probed).then_some(bp),
        Some(None) => None,
        None => probe_manifest_file(workdir, "build.rs", probed).then(|| "build.rs".to_string()),
    };

    out.lib_path = if let Some(lp) = lib_explicit_path {
        probe_manifest_file(workdir, &lp, probed).then_some(lp)
    } else if probe_manifest_file(workdir, "src/lib.rs", probed) {
        Some("src/lib.rs".to_string())
    } else {
        None
    };

    out.main_bin = if probe_manifest_file(workdir, "src/main.rs", probed) {
        if let Some((Some(name), _, _, _, _)) = bins.iter().find(|(_, p, _, _, _)| {
            p.as_deref()
                .is_some_and(|path| path.trim_start_matches("./") == "src/main.rs")
        }) {
            Some(name.clone())
        } else if let Some(ref p) = pkg_name
            && let Some((Some(name), None, _, _, _)) = bins
                .iter()
                .find(|(n, path, _, _, _)| n.as_deref() == Some(p.as_str()) && path.is_none())
        {
            Some(name.clone())
        } else if autobins
            && let Some(ref p) = pkg_name
            && !bins.iter().any(|(n, path, _, _, _)| {
                n.as_deref() == Some(p.as_str())
                    && path
                        .as_deref()
                        .is_some_and(|bp| bp.trim_start_matches("./") != "src/main.rs")
            })
        {
            Some(p.clone())
        } else {
            None
        }
    } else {
        None
    };
    out.pkg_name = pkg_name;
    out.autobins = autobins;
    out.autotests = autotests;
    out.autoexamples = autoexamples;
    out.autobenches = autobenches;
    out.has_workspace = has_workspace;
    out
}


