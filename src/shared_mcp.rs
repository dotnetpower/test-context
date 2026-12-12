//! Layer: L6 | Domain: auto_healed
use crate::daemon::{self, Request};
use crate::mcp::MAX_MESSAGE;
use crate::runner::{
    clean_path_or_target, normalize_target_for_root, rebase_target_from_subdir,
    rebase_targets_from_subdir, strip_line_or_fragment_suffix,
};
use crate::{Result, invalid};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};

const INSTRUCTIONS: &str = "Use test_run before shell pytest/cargo/vitest/jest/node --test in registered workspaces (cached passes return in <5ms; only uncached deltas run). Use test_affected to inspect affected tests, cache state, and cached lint issues. Pass explicit absolute `root` when known.";
const MCP_WORKERS: usize = 4;
const MCP_MAX_TEXT_BYTES: usize = 12 * 1024;
const MCP_TRIM_THRESHOLD_BYTES: usize = 256 * 1024;

fn json_rpc_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

#[derive(Default)]
struct ActiveMcpCancelTracker {
    active: Mutex<std::collections::HashMap<String, (PathBuf, String)>>,
    early_cancelled: Mutex<HashSet<String>>,
    seq: std::sync::atomic::AtomicU64,
}

impl ActiveMcpCancelTracker {
    fn next_cancel_id(&self) -> String {
        let n = self
            .seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        format!("mcp-{}-{n}", std::process::id())
    }

    /// Registers an active `test_run` request. Returns `true` if the client already sent
    /// `notifications/cancelled` for this request id before execution began.
    fn register(&self, id_key: &str, root: &Path, cancel_id: &str) -> bool {
        let mut early = self
            .early_cancelled
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if early.remove(id_key) {
            return true;
        }
        drop(early);
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        active.insert(
            id_key.to_string(),
            (root.to_path_buf(), cancel_id.to_string()),
        );
        false
    }

    fn unregister(&self, id_key: &str) {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        active.remove(id_key);
    }

    /// Looks up `(root, cancel_id)` for an in-flight request id; if not yet registered, records it
    /// in `early_cancelled` so it cancels immediately upon registration.
    fn mark_cancelled(&self, id_key: &str) -> Option<(PathBuf, String)> {
        let active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pair) = active.get(id_key).cloned() {
            return Some(pair);
        }
        drop(active);
        let mut early = self
            .early_cancelled
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if early.len() >= 256 {
            early.clear();
        }
        early.insert(id_key.to_string());
        None
    }

    fn cancel_all_in_flight(&self) {
        let pairs: Vec<(PathBuf, String)> = {
            let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
            active.drain().map(|(_, v)| v).collect()
        };
        for (root, cancel_id) in pairs {
            send_daemon_cancel(root, cancel_id);
        }
    }
}

fn send_daemon_cancel(root: PathBuf, cancel_id: String) {
    let req = Request {
        root: Some(root),
        name: "test_cancel".to_string(),
        arguments: json!({ "cancel_id": cancel_id }),
        compact: true,
    };
    let _ = daemon::request_pooled_or_local(&req);
}

fn read_next_line_poll_fd(
    fd: std::os::fd::RawFd,
    pending: &mut Vec<u8>,
    draining_oversized: &mut bool,
    line_out: &mut Vec<u8>,
    output_broken: &std::sync::atomic::AtomicBool,
) -> std::io::Result<usize> {
    use std::sync::atomic::Ordering;
    line_out.clear();
    let mut chunk = [0u8; 4096];
    let mut scan_from = 0usize;
    loop {
        if *draining_oversized {
            if let Some(rel_nl) = memchr::memchr(b'\n', pending) {
                pending.drain(..rel_nl + 1);
                *draining_oversized = false;
                scan_from = 0;
            } else {
                pending.clear();
                scan_from = 0;
            }
        }
        if !*draining_oversized {
            let start = scan_from.min(pending.len());
            if let Some(rel_nl) = memchr::memchr(b'\n', &pending[start..]) {
                let nl = start + rel_nl;
                let take = (nl + 1).min(MAX_MESSAGE + 1);
                line_out.extend_from_slice(&pending[..take]);
                pending.drain(..nl + 1);
                return Ok(line_out.len());
            }
            scan_from = pending.len();
            if pending.len() > MAX_MESSAGE {
                // Report oversized line immediately so caller receives -32600 without deadlock;
                // remaining bytes up to the next '\n' are discarded on the next call.
                line_out.extend_from_slice(&pending[..MAX_MESSAGE + 1]);
                pending.clear();
                *draining_oversized = true;
                return Ok(line_out.len());
            }
        }
        if output_broken.load(Ordering::Acquire) {
            return Ok(0);
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if (pfd.revents & libc::POLLNVAL) != 0 {
            return Ok(0);
        }
        let n = unsafe {
            libc::read(
                fd,
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                chunk.len(),
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            if *draining_oversized || pending.is_empty() {
                pending.clear();
                *draining_oversized = false;
                return Ok(0);
            }
            let take = pending.len().min(MAX_MESSAGE + 1);
            line_out.extend_from_slice(&pending[..take]);
            pending.clear();
            return Ok(line_out.len());
        }
        pending.extend_from_slice(&chunk[..n as usize]);
    }
}

fn drain_bufread_until_newline<R: BufRead>(input: &mut R) -> std::io::Result<()> {
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(pos) = memchr::memchr(b'\n', buf) {
            input.consume(pos + 1);
            return Ok(());
        }
        let len = buf.len();
        input.consume(len);
    }
}

pub fn serve_stdio() -> Result<()> {
    let stdout = std::io::stdout();
    serve_inner(std::io::empty(), stdout, Some(libc::STDIN_FILENO))
}

pub fn serve(input: impl BufRead, output: impl Write + Send) -> Result<()> {
    serve_inner(input, output, None)
}

fn serve_inner<R: BufRead>(
    mut input: R,
    output: impl Write + Send,
    poll_stdin_fd: Option<std::os::fd::RawFd>,
) -> Result<()> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    let output = Arc::new(Mutex::new(std::io::BufWriter::with_capacity(
        64 * 1024,
        output,
    )));
    let output_broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let default_root = Arc::new(std::env::current_dir().ok());
    let cancel_tracker = Arc::new(ActiveMcpCancelTracker::default());

    std::thread::scope(|scope| -> Result<()> {
        let (tx, rx) = sync_channel::<Value>(MCP_WORKERS * 4);
        let (ctrl_tx, ctrl_rx) = sync_channel::<Value>(16);
        let (cancel_tx, cancel_rx) = sync_channel::<Value>(32);
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..MCP_WORKERS {
            let rx_w = Arc::clone(&rx);
            let out_w = Arc::clone(&output);
            let broken_w = Arc::clone(&output_broken);
            let root_w = Arc::clone(&default_root);
            let tracker_w = Arc::clone(&cancel_tracker);
            scope.spawn(move || {
                use std::sync::atomic::Ordering;
                loop {
                    if broken_w.load(Ordering::Acquire) {
                        return;
                    }
                    let req = {
                        let guard = rx_w.lock().unwrap_or_else(|p| p.into_inner());
                        guard.recv()
                    };
                    let Ok(parsed) = req else {
                        return;
                    };
                    if broken_w.load(Ordering::Acquire) {
                        return;
                    }
                    if let Some(reply) = dispatch_with_context(
                        parsed,
                        root_w.as_ref().as_ref(),
                        Some(&tracker_w),
                        Some((&out_w, &broken_w)),
                    ) {
                        let serialized = reply.to_string();
                        let large = serialized.len() >= MCP_TRIM_THRESHOLD_BYTES;
                        let write_err = {
                            let mut out = out_w.lock().unwrap_or_else(|p| p.into_inner());
                            writeln!(out, "{serialized}")
                                .and_then(|()| out.flush())
                                .is_err()
                        };
                        if write_err {
                            broken_w.store(true, Ordering::Release);
                            return;
                        }
                        if large {
                            let _ = daemon::trim_allocator();
                        }
                    }
                }
            });
        }
        // Dedicated control worker so `test_cancel` / `test_status` / `test_workspaces`
        // never starve behind long-running `test_run` calls occupying all base workers.
        {
            let out_w = Arc::clone(&output);
            let broken_w = Arc::clone(&output_broken);
            let root_w = Arc::clone(&default_root);
            scope.spawn(move || {
                use std::sync::atomic::Ordering;
                while let Ok(parsed) = ctrl_rx.recv() {
                    if broken_w.load(Ordering::Acquire) {
                        return;
                    }
                    if let Some(reply) = dispatch_with_root(parsed, root_w.as_ref().as_ref()) {
                        let serialized = reply.to_string();
                        let write_err = {
                            let mut out = out_w.lock().unwrap_or_else(|p| p.into_inner());
                            writeln!(out, "{serialized}")
                                .and_then(|()| out.flush())
                                .is_err()
                        };
                        if write_err {
                            broken_w.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
            });
        }
        // Dedicated cancel worker isolated from both `test_run` and `test_status(load=true)`:
        // handles both explicit `test_cancel` tool calls AND MCP `notifications/cancelled`.
        {
            let out_w = Arc::clone(&output);
            let broken_w = Arc::clone(&output_broken);
            let root_w = Arc::clone(&default_root);
            let tracker_w = Arc::clone(&cancel_tracker);
            scope.spawn(move || {
                use std::sync::atomic::Ordering;
                while let Ok(parsed) = cancel_rx.recv() {
                    if broken_w.load(Ordering::Acquire) {
                        return;
                    }
                    if parsed.get("method").and_then(Value::as_str)
                        == Some("notifications/cancelled")
                    {
                        if let Some(req_id) = parsed.get("params").and_then(|p| p.get("requestId"))
                            && let Some(id_key) = json_rpc_id_key(req_id)
                            && let Some((root_str, cid)) = tracker_w.mark_cancelled(&id_key)
                        {
                            send_daemon_cancel(root_str, cid);
                        }
                        continue;
                    }
                    if let Some(reply) = dispatch_with_root(parsed, root_w.as_ref().as_ref()) {
                        let serialized = reply.to_string();
                        let write_err = {
                            let mut out = out_w.lock().unwrap_or_else(|p| p.into_inner());
                            writeln!(out, "{serialized}")
                                .and_then(|()| out.flush())
                                .is_err()
                        };
                        if write_err {
                            broken_w.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
            });
        }
        // Drop parent's handle to `rx` so if all workers exit on broken stdout, `tx.send`
        // fails immediately instead of deadlocking on a full bounded channel.
        drop(rx);

        let mut line = Vec::new();
        let mut fd_pending = Vec::new();
        let mut draining_oversized = false;
        loop {
            if output_broken.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            line.clear();
            if line.capacity() > 64 * 1024 {
                line.shrink_to(16 * 1024);
            }
            let read = if let Some(fd) = poll_stdin_fd {
                read_next_line_poll_fd(
                    fd,
                    &mut fd_pending,
                    &mut draining_oversized,
                    &mut line,
                    &output_broken,
                )?
            } else {
                let n = (&mut input)
                    .take(MAX_MESSAGE as u64 + 1)
                    .read_until(b'\n', &mut line)?;
                if line.len() > MAX_MESSAGE && !line.ends_with(b"\n") {
                    // Drain the remainder of the oversized line so it is never parsed as a second message.
                    let _ = drain_bufread_until_newline(&mut input);
                }
                n
            };
            if read == 0 {
                break;
            }
            if line.len() > MAX_MESSAGE {
                let serialized = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32600, "message": "MCP message exceeds MAX_MESSAGE" }
                })
                .to_string();
                let mut out = output.lock().unwrap_or_else(|p| p.into_inner());
                writeln!(out, "{serialized}")?;
                out.flush()?;
                continue;
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let parsed: Value = match serde_json::from_slice(&line) {
                Ok(v) => v,
                Err(e) => {
                    let serialized = json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": { "code": -32700, "message": format!("parse error: {e}") }
                    })
                    .to_string();
                    let mut out = output.lock().unwrap_or_else(|p| p.into_inner());
                    writeln!(out, "{serialized}")?;
                    out.flush()?;
                    continue;
                }
            };
            let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "notifications/cancelled" {
                let _ = cancel_tx.try_send(parsed);
                continue;
            }
            let is_tool_call = method == "tools/call";
            if is_tool_call {
                let tool_name = parsed
                    .get("params")
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_status_load = tool_name == "test_status"
                    && parsed
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .and_then(|a| a.get("load"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let send_res = if tool_name == "test_cancel" {
                    cancel_tx.try_send(parsed)
                } else if matches!(tool_name, "test_workspaces" | "ping")
                    || (tool_name == "test_status" && !is_status_load)
                {
                    ctrl_tx.try_send(parsed)
                } else {
                    tx.try_send(parsed)
                };
                match send_res {
                    Ok(()) => {}
                    Err(std::sync::mpsc::TrySendError::Full(rejected)) => {
                        if let Some(id) = rejected.get("id").cloned() {
                            let err = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": -32000,
                                    "message": "MCP server overloaded; retry"
                                }
                            });
                            let mut out = output.lock().unwrap_or_else(|p| p.into_inner());
                            writeln!(out, "{err}")?;
                            out.flush()?;
                        }
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                }
            } else if let Some(reply) = dispatch_with_root(parsed, default_root.as_ref().as_ref()) {
                let mut out = output.lock().unwrap_or_else(|p| p.into_inner());
                writeln!(out, "{reply}")?;
                out.flush()?;
            }
        }
        // On EOF / broken pipe (client disconnected or exited), cancel any still-running
        // foreground `test_run` calls initiated by this MCP bridge so no zombie `cargo test`
        // keeps holding `cargo_build` locks or consuming CPU.
        cancel_tracker.cancel_all_in_flight();
        drop(tx);
        drop(ctrl_tx);
        drop(cancel_tx);
        Ok(())
    })
}

fn compact_mcp_payload(name: &str, mut val: Value) -> Value {
    let Some(obj) = val.as_object_mut() else {
        return val;
    };
    match name {
        "test_run" => {
            // Preserve cached_files intact for small runs (<=10); retain non-passing in place on large runs.
            let mut omitted_passing = 0usize;
            if let Some(arr) = obj.get_mut("cached_files").and_then(Value::as_array_mut)
                && arr.len() > 10
            {
                let total_cached = arr.len();
                arr.retain(|item| item.get("outcome").and_then(Value::as_str) != Some("passed"));
                omitted_passing = total_cached.saturating_sub(arr.len());
            }
            if omitted_passing > 0 {
                obj.insert("cached_passing_files_omitted".into(), json!(omitted_passing));
            }
            if let Some(arr) = obj.get_mut("executed_files").and_then(Value::as_array_mut) {
                for item in arr.iter_mut() {
                    if let Some(item_obj) = item.as_object_mut() {
                        item_obj.remove("dep_hash");
                    }
                }
                if arr.len() > 25 {
                    let omitted = arr.len() - 25;
                    arr.truncate(25);
                    obj.insert("executed_files_omitted".into(), json!(omitted));
                }
            }
            if let Some(arr) = obj.get_mut("ruff_diagnostics").and_then(Value::as_array_mut)
                && arr.len() > 20
            {
                let omitted = arr.len() - 20;
                arr.truncate(20);
                obj.insert("ruff_diagnostics_omitted".into(), json!(omitted));
            }
            if let Some(arr) = obj.get_mut("failed_nodeids").and_then(Value::as_array_mut)
                && arr.len() > 40
            {
                let omitted = arr.len() - 40;
                arr.truncate(40);
                obj.insert("failed_nodeids_omitted".into(), json!(omitted));
            }
            if let Some(arr) = obj.get_mut("structured_failures").and_then(Value::as_array_mut)
                && arr.len() > 15
            {
                let omitted = arr.len() - 15;
                arr.truncate(15);
                obj.insert("structured_failures_omitted".into(), json!(omitted));
            }
            if let Some(s) = obj.get("stdout_summary").and_then(Value::as_str)
                && s.len() > 6 * 1024
            {
                let mut end = 6 * 1024;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                let truncated = format!(
                    "{}\n... [truncated {} bytes of stdout_summary]",
                    &s[..end],
                    s.len() - end
                );
                obj.insert("stdout_summary".into(), Value::String(truncated));
            }
        }
        "test_affected" => {
            let mut extra_paths: Vec<Value> = Vec::new();
            const MAX_AFFECTED_EXTRA_PATHS: usize = 200;
            if let Some(arr) = obj.get_mut("affected_tests").and_then(Value::as_array_mut) {
                if arr.len() > 20 {
                    for item in arr.drain(20..) {
                        if extra_paths.len() < MAX_AFFECTED_EXTRA_PATHS
                            && let Some(tf) = item.get("test_file").and_then(Value::as_str)
                        {
                            extra_paths.push(Value::String(tf.to_string()));
                        }
                    }
                }
                for item in arr.iter_mut() {
                    if let Some(item_obj) = item.as_object_mut() {
                        item_obj.remove("dep_hash");
                        let mut syms_omitted = 0usize;
                        if let Some(syms) =
                            item_obj.get_mut("test_symbols").and_then(Value::as_array_mut)
                            && syms.len() > 10
                        {
                            syms_omitted = syms.len() - 10;
                            syms.truncate(10);
                        }
                        if syms_omitted > 0 {
                            item_obj.insert("test_symbols_omitted".into(), json!(syms_omitted));
                        }
                    }
                }
            }
            if !extra_paths.is_empty() {
                obj.insert("additional_affected_test_files".into(), Value::Array(extra_paths));
            }
            if let Some(arr) = obj.get_mut("ruff_diagnostics").and_then(Value::as_array_mut)
                && arr.len() > 20
            {
                let omitted = arr.len() - 20;
                arr.truncate(20);
                obj.insert("ruff_diagnostics_omitted".into(), json!(omitted));
            }
        }
        "test_graph" => {
            for key in [
                "direct_imports",
                "direct_imported_by",
                "transitive_dependencies",
                "affected_tests",
                "test_symbols",
                "fixtures_defined",
                "env_vars_referenced",
            ] {
                if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut)
                    && arr.len() > 30
                {
                    let omitted = arr.len() - 30;
                    arr.truncate(30);
                    obj.insert(format!("{key}_omitted"), json!(omitted));
                }
            }
        }
        _ => {}
    }
    val
}

fn extract_failed_file_identities(val: &Value) -> (Vec<Value>, u64) {
    let mut paths: Vec<Value> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut omitted = 0u64;
    if let Some(obj) = val.as_object() {
        for src_key in ["executed_files", "cached_files"] {
            if let Some(arr) = obj.get(src_key).and_then(Value::as_array) {
                for item in arr {
                    if matches!(
                        item.get("outcome").and_then(Value::as_str),
                        Some("failed" | "error")
                    ) && let Some(tf) = item.get("test_file").and_then(Value::as_str)
                        && seen.insert(tf)
                    {
                        if paths.len() < 15 && tf.len() <= 512 {
                            paths.push(Value::String(tf.to_string()));
                        } else {
                            omitted = omitted.saturating_add(1);
                        }
                    }
                }
            }
        }
    }
    (paths, omitted)
}

fn serialize_mcp_result(name: &str, val: Value) -> String {
    // Preserve full lossless JSON (including dep_hash, test_symbols, test_conventions, cached_files)
    // whenever the compact serialization already fits within the MCP_MAX_TEXT_BYTES budget.
    let raw_text = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
    if raw_text.len() <= MCP_MAX_TEXT_BYTES {
        return raw_text;
    }
    // Capture failed/error file identities BEFORE compact_mcp_payload truncates executed_files
    let (pre_failed_files, pre_failed_files_omitted) = extract_failed_file_identities(&val);
    let mut compacted = compact_mcp_payload(name, val);
    if let Some(obj) = compacted.as_object_mut() {
        obj.insert("truncated".into(), Value::Bool(true));
        if (!pre_failed_files.is_empty() || pre_failed_files_omitted > 0)
            && (obj.contains_key("executed_files_omitted")
                || obj.contains_key("cached_passing_files_omitted")
                || obj.contains_key("cached_files_omitted"))
        {
            if !pre_failed_files.is_empty() {
                obj.insert("failed_files".into(), Value::Array(pre_failed_files.clone()));
            }
            if pre_failed_files_omitted > 0 {
                obj.insert(
                    "failed_files_omitted".into(),
                    json!(pre_failed_files_omitted),
                );
            }
        }
    }
    let text = serde_json::to_string(&compacted).unwrap_or_else(|_| compacted.to_string());
    if text.len() <= MCP_MAX_TEXT_BYTES {
        return text;
    }
    // Handle top-level arrays (e.g., `test_workspaces`) by compacting each entry while ALWAYS
    // preserving complete roots/scopes (usable for follow-up calls), dynamically reserving the
    // exact sentinel size, and strictly enforcing MCP_MAX_TEXT_BYTES.
    if let Value::Array(items) = &compacted {
        let total = items.len();
        let worst_sentinel = json!({
            "_truncated": true,
            "fields_compacted": true,
            "total": total,
            "omitted": total,
            "hint": "Run `tctx workspaces` CLI for full globs/policy details.",
        })
        .to_string();
        let reserve_sentinel = worst_sentinel.len() + 2;
        let mut out = String::with_capacity(MCP_MAX_TEXT_BYTES.min(8192));
        out.push('[');
        let mut kept_count = 0usize;
        let mut fields_compacted = false;
        for item in items {
            let entry = if let Some(obj) = item.as_object() {
                if obj.len() > 3 {
                    fields_compacted = true;
                }
                // Keep complete `root` and `scopes` intact so paths remain usable in subsequent calls
                let root_val = obj.get("root").cloned().unwrap_or(Value::Null);
                let scopes_val = obj.get("scopes").cloned().unwrap_or(Value::Null);
                let globs_count = obj
                    .get("globs")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                json!({
                    "root": root_val,
                    "scopes": scopes_val,
                    "globs_count": globs_count,
                })
            } else {
                item.clone()
            };
            let Ok(entry_json) = serde_json::to_string(&entry) else {
                continue;
            };
            let comma_len = usize::from(kept_count > 0);
            if out.len() + comma_len + entry_json.len() + 1 + reserve_sentinel > MCP_MAX_TEXT_BYTES
            {
                break;
            }
            if kept_count > 0 {
                out.push(',');
            }
            out.push_str(&entry_json);
            kept_count += 1;
        }
        let omitted = total.saturating_sub(kept_count);
        if omitted > 0 || fields_compacted {
            let sentinel = json!({
                "_truncated": true,
                "fields_compacted": fields_compacted,
                "total": total,
                "omitted": omitted,
                "hint": "Run `tctx workspaces` CLI for full globs/policy details.",
            })
            .to_string();
            let comma_len = usize::from(kept_count > 0);
            if out.len() + comma_len + sentinel.len() < MCP_MAX_TEXT_BYTES {
                if kept_count > 0 {
                    out.push(',');
                }
                out.push_str(&sentinel);
            }
        }
        out.push(']');
        if out.len() <= MCP_MAX_TEXT_BYTES {
            return out;
        }
        return json!([{"_truncated": true, "total": total, "omitted": total, "hint": "Run `tctx workspaces` CLI for full list."}]).to_string();
    }
    // Always preserve valid JSON and actionable failure details by shedding bulky fields progressively
    if let Some(obj) = compacted.as_object_mut() {
        obj.insert("truncated".into(), Value::Bool(true));
        obj.remove("test_conventions");
        for (trim_key, omitted_key) in [
            ("executed_files", Some("executed_files_omitted")),
            ("cached_files", Some("cached_files_omitted")),
            ("structured_failures", Some("structured_failures_omitted")),
            ("ruff_diagnostics", Some("ruff_diagnostics_omitted")),
            ("warnings_summary", Some("warnings_summary_omitted")),
            (
                "additional_affected_test_files",
                Some("additional_affected_test_files_omitted"),
            ),
        ] {
            let mut newly_shed = 0usize;
            if let Some(arr) = obj.get_mut(trim_key).and_then(Value::as_array_mut)
                && arr.len() > 5
            {
                newly_shed = arr.len() - 5;
                arr.truncate(5);
            }
            if newly_shed > 0
                && let Some(ok) = omitted_key
            {
                let prev = obj.get(ok).and_then(Value::as_u64).unwrap_or(0);
                obj.insert(ok.to_string(), json!(prev.saturating_add(newly_shed as u64)));
            }
        }
        if !pre_failed_files.is_empty() && !obj.contains_key("failed_files") {
            obj.insert("failed_files".into(), Value::Array(pre_failed_files.clone()));
        }
        if pre_failed_files_omitted > 0 && !obj.contains_key("failed_files_omitted") {
            obj.insert(
                "failed_files_omitted".into(),
                json!(pre_failed_files_omitted),
            );
        }
        if let Some(s) = obj.get("stdout_summary").and_then(Value::as_str)
            && s.len() > 2048
        {
            let mut end = 2048;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            let shorter = format!("{}\n... [truncated]", &s[..end]);
            obj.insert("stdout_summary".into(), Value::String(shorter));
        }
        let retry =
            serde_json::to_string(obj).unwrap_or_else(|_| Value::Object(obj.clone()).to_string());
        if retry.len() <= MCP_MAX_TEXT_BYTES {
            return retry;
        }
        // Final valid-JSON fallback retaining counts PLUS actionable failure IDs, top diagnostics, and short stdout excerpt
        let mut minimal = serde_json::Map::new();
        minimal.insert("truncated".into(), Value::Bool(true));
        for keep in [
            "root",
            "status",
            "mode",
            "total_test_files",
            "cached_files_count",
            "executed_files_count",
            "passed",
            "failed",
            "skipped",
            "errors",
            "duration_ms",
            "saved_ms",
            "total_affected_test_files",
            "ruff_errors_count",
            "path",
            "dep_hash",
        ] {
            if let Some(v) = obj.get(keep) {
                // Never corrupt paths or hashes by slicing with "..."; omit only if absurdly huge
                let keep_val = match v {
                    Value::String(s) if s.len() > 2048 => None,
                    other => Some(other.clone()),
                };
                if let Some(bounded) = keep_val {
                    minimal.insert(keep.to_string(), bounded);
                }
            }
        }
        // Preserve compact failed/error file paths collected before array truncation
        if !pre_failed_files.is_empty() || pre_failed_files_omitted > 0 {
            if !pre_failed_files.is_empty() {
                minimal.insert("failed_files".into(), Value::Array(pre_failed_files));
            }
            if pre_failed_files_omitted > 0 {
                minimal.insert(
                    "failed_files_omitted".into(),
                    json!(pre_failed_files_omitted),
                );
            }
        }
        if let Some(arr) = obj.get("affected_tests").and_then(Value::as_array) {
            let mut compact_affected: Vec<Value> = Vec::new();
            for item in arr.iter().take(15) {
                if let Some(s) = item.as_str() {
                    // `test_graph` emits `affected_tests` as plain string paths
                    if s.len() <= 512 {
                        compact_affected.push(Value::String(s.to_string()));
                    }
                    continue;
                }
                let Some(tf) = item.get("test_file").and_then(Value::as_str) else {
                    continue;
                };
                // Never alter/truncate paths with "..."; omit oversized paths cleanly instead
                if tf.len() > 512 {
                    continue;
                }
                let sym_count = item
                    .get("test_symbols")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len) as u64
                    + item
                        .get("test_symbols_omitted")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                let mut entry = json!({
                    "test_file": tf,
                    "cache_state": item.get("cache_state").and_then(Value::as_str).unwrap_or("unknown"),
                });
                if sym_count > 0
                    && let Some(eobj) = entry.as_object_mut()
                {
                    eobj.insert("test_symbols_omitted".into(), json!(sym_count));
                }
                compact_affected.push(entry);
            }
            let prior_omitted = obj
                .get("affected_tests_omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_known = obj
                .get("total_affected_test_files")
                .and_then(Value::as_u64)
                .unwrap_or((arr.len() as u64).saturating_add(prior_omitted));
            let omitted = total_known.saturating_sub(compact_affected.len() as u64);
            minimal.insert("affected_tests".into(), Value::Array(compact_affected));
            if omitted > 0 {
                minimal.insert("affected_tests_omitted".into(), json!(omitted));
            }
        }
        if let Some(arr) = obj.get("failed_nodeids").and_then(Value::as_array) {
            let kept: Vec<Value> = arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| s.len() <= 512)
                .take(15)
                .map(|s| Value::String(s.to_string()))
                .collect();
            let prev_omitted = obj
                .get("failed_nodeids_omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_omitted =
                prev_omitted.saturating_add(arr.len().saturating_sub(kept.len()) as u64);
            minimal.insert("failed_nodeids".into(), Value::Array(kept));
            if total_omitted > 0 {
                minimal.insert("failed_nodeids_omitted".into(), json!(total_omitted));
            }
        }
        if let Some(arr) = obj.get("ruff_diagnostics").and_then(Value::as_array) {
            let kept: Vec<Value> = arr
                .iter()
                .take(5)
                .map(|d| {
                    json!({
                        "file": d.get("file").and_then(Value::as_str).filter(|s| s.len() <= 512),
                        "row": d.get("row"),
                        "code": d.get("code"),
                        "message": d.get("message").and_then(Value::as_str).map(|s| truncate_utf8_str(s, 200)),
                    })
                })
                .collect();
            let prev_omitted = obj
                .get("ruff_diagnostics_omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_omitted =
                prev_omitted.saturating_add(arr.len().saturating_sub(kept.len()) as u64);
            minimal.insert("ruff_diagnostics".into(), Value::Array(kept));
            if total_omitted > 0 {
                minimal.insert("ruff_diagnostics_omitted".into(), json!(total_omitted));
            }
        }
        if let Some(arr) = obj.get("structured_failures").and_then(Value::as_array) {
            let kept: Vec<Value> = arr
                .iter()
                .take(3)
                .map(|f| {
                    json!({
                        "file": f.get("file").and_then(Value::as_str).filter(|s| s.len() <= 512),
                        "line": f.get("line"),
                        "nodeid": f.get("nodeid").and_then(Value::as_str).filter(|s| s.len() <= 512),
                        "message": f.get("message").and_then(Value::as_str).map(|s| truncate_utf8_str(s, 200)),
                    })
                })
                .collect();
            let prev_omitted = obj
                .get("structured_failures_omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_omitted =
                prev_omitted.saturating_add(arr.len().saturating_sub(kept.len()) as u64);
            minimal.insert("structured_failures".into(), Value::Array(kept));
            if total_omitted > 0 {
                minimal.insert("structured_failures_omitted".into(), json!(total_omitted));
            }
        }
        if let Some(s) = obj.get("stdout_summary").and_then(Value::as_str) {
            minimal.insert("stdout_summary".into(), Value::String(truncate_utf8_str(s, 1536)));
        }
        minimal.insert(
            "hint".into(),
            Value::String(
                "Narrow `targets` or run `tctx` CLI directly for untruncated output.".to_string(),
            ),
        );
        // Enforce strict MCP_MAX_TEXT_BYTES while keeping omission counts accurate when shedding arrays
        for (shed_key, omitted_key) in [
            ("stdout_summary", None),
            ("structured_failures", Some("structured_failures_omitted")),
            ("ruff_diagnostics", Some("ruff_diagnostics_omitted")),
            ("failed_nodeids", Some("failed_nodeids_omitted")),
            ("affected_tests", Some("affected_tests_omitted")),
            ("failed_files", Some("failed_files_omitted")),
            ("hint", None),
            ("root", None),
            ("path", None),
        ] {
            let encoded = serde_json::to_string(&minimal)
                .unwrap_or_else(|_| "{\"truncated\":true}".to_string());
            if encoded.len() <= MCP_MAX_TEXT_BYTES {
                return encoded;
            }
            if let Some(removed) = minimal.remove(shed_key)
                && let Some(ok) = omitted_key
                && let Some(arr) = removed.as_array()
                && !arr.is_empty()
            {
                let prev = minimal.get(ok).and_then(Value::as_u64).unwrap_or(0);
                minimal.insert(ok.to_string(), json!(prev.saturating_add(arr.len() as u64)));
            }
        }
        let final_encoded = serde_json::to_string(&Value::Object(minimal))
            .unwrap_or_else(|_| "{\"truncated\":true}".to_string());
        if final_encoded.len() <= MCP_MAX_TEXT_BYTES {
            return final_encoded;
        }
        return "{\"truncated\":true}".to_string();
    }
    json!({ "truncated": true, "operation": name }).to_string()
}

fn truncate_utf8_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

type ProgressSink<'a, W> = (
    &'a Arc<Mutex<std::io::BufWriter<W>>>,
    &'a Arc<std::sync::atomic::AtomicBool>,
);

pub fn dispatch_with_root(request: Value, default_root: Option<&PathBuf>) -> Option<Value> {
    dispatch_with_context::<std::io::Sink>(request, default_root, None, None)
}

fn dispatch_with_context<W: Write + Send>(
    request: Value,
    default_root: Option<&PathBuf>,
    cancel_tracker: Option<&ActiveMcpCancelTracker>,
    progress_sink: Option<ProgressSink<'_, W>>,
) -> Option<Value> {
    if request["jsonrpc"] == "2.0" && request.get("id").is_some() && request.get("method").and_then(Value::as_str) == Some("tools/call") && request.get("params").and_then(|p| p.get("arguments")).is_some_and(|a| !a.is_object() && !a.is_null()) {
        return Some(json!({ "jsonrpc": "2.0", "id": request.get("id").cloned().unwrap_or(Value::Null), "error": { "code": -32602, "message": "MCP tool arguments must be a JSON object" } }));
    }
    if !request.is_object() || request["jsonrpc"] != "2.0" || !request["method"].is_string() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": { "code": -32600, "message": "invalid JSON-RPC request" }
        }));
    }
    let id = request.get("id")?.clone();
    let method = request["method"].as_str()?;
    let params = &request["params"];

    let result = match method {
        "initialize" => {
            let version = params["protocolVersion"].as_str().unwrap_or("2025-06-18");
            eprintln!(
                "[tctx-mcp] status=initialized version={} protocol={version}",
                env!("CARGO_PKG_VERSION")
            );
            let supported = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
            Ok(json!({
                "protocolVersion": if supported.contains(&version) { version } else { "2025-06-18" },
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "test-context",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(crate::mcp::tools()),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "missing tool name" }
                }));
            };
            if !matches!(
                name,
                "test_run"
                    | "test_affected"
                    | "test_graph"
                    | "test_status"
                    | "test_sync"
                    | "test_invalidate"
                    | "test_workspaces"
                    | "test_cancel"
                    | "test_ruff"
                    | "test_explain"
                    | "test_cache_export"
                    | "test_cache_import"
                    | "test_trace"
            ) {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("unknown MCP tool: {name}") }
                }));
            }
            let mut arguments = params
                .get("arguments")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            normalize_mcp_arguments(name, &mut arguments);
            let root = resolve_tool_root(name, &mut arguments, default_root);
            let progress_token = params
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .filter(|v| v.is_string() || v.is_number())
                .cloned();
            match root {
                Ok(resolved_root) => {
                    let mut registered_id_key: Option<String> = None;
                    let mut cancelled_before_start = false;
                    if name == "test_run"
                        && let Some(tracker) = cancel_tracker
                        && let Some(id_key) = json_rpc_id_key(&id)
                        && let Some(root_str) = resolved_root.as_deref()
                    {
                        let cid = arguments
                            .get("cancel_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| {
                                let auto_cid = tracker.next_cancel_id();
                                if let Some(obj) = arguments.as_object_mut() {
                                    obj.insert("cancel_id".into(), Value::String(auto_cid.clone()));
                                }
                                auto_cid
                            });
                        if tracker.register(&id_key, root_str, &cid) {
                            cancelled_before_start = true;
                        } else {
                            registered_id_key = Some(id_key);
                        }
                    }
                    let req = Request {
                        root: resolved_root,
                        name: name.to_string(),
                        arguments,
                        compact: true,
                    };
                    let daemon_res = if cancelled_before_start {
                        Err(invalid("TEST_CANCELLED: MCP request was cancelled before execution").into())
                    } else if let Some(token) = progress_token
                        && let Some((out_sink, broken_flag)) = progress_sink
                        && matches!(name, "test_run" | "test_sync" | "test_affected" | "test_ruff")
                    {
                        // Emit periodic MCP `notifications/progress` heartbeats during long Rust
                        // compilations so progress-aware clients reset their request timeout.
                        let done_pair = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
                        let done_bg = Arc::clone(&done_pair);
                        let out_bg = Arc::clone(out_sink);
                        let broken_bg = Arc::clone(broken_flag);
                        let tool_label = name.to_string();
                        std::thread::scope(|s| {
                            s.spawn(move || {
                                use std::sync::atomic::Ordering;
                                let started = std::time::Instant::now();
                                let (lock, cvar) = &*done_bg;
                                let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                                while !*guard && !broken_bg.load(Ordering::Acquire) {
                                    let (next_g, _) = cvar
                                        .wait_timeout(guard, std::time::Duration::from_secs(10))
                                        .unwrap_or_else(|p| p.into_inner());
                                    guard = next_g;
                                    if *guard || broken_bg.load(Ordering::Acquire) {
                                        break;
                                    }
                                    let elapsed = started.elapsed().as_secs();
                                    let note = json!({
                                        "jsonrpc": "2.0",
                                        "method": "notifications/progress",
                                        "params": {
                                            "progressToken": token,
                                            "progress": elapsed,
                                            "message": format!("tctx running {tool_label} ({elapsed}s)")
                                        }
                                    })
                                    .to_string();
                                    if let Ok(mut out) = out_bg.lock()
                                        && writeln!(out, "{note}").and_then(|()| out.flush()).is_err()
                                    {
                                        broken_bg.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                            });
                            let res = daemon::request_pooled_or_local(&req);
                            let (lock, cvar) = &*done_pair;
                            *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
                            cvar.notify_all();
                            res
                        })
                    } else {
                        daemon::request_pooled_or_local(&req)
                    };
                    if let (Some(tracker), Some(id_key)) = (cancel_tracker, registered_id_key.as_deref()) {
                        tracker.unregister(id_key);
                    }
                    match daemon_res {
                        Ok(val) => Ok(json!({
                            "content": [{
                                "type": "text",
                                "text": serialize_mcp_result(name, val)
                            }],
                            "isError": false
                        })),
                        Err(err) => {
                            let msg = err.to_string();
                            eprintln!(
                                "[tctx-mcp] op={name} outcome=error err={}",
                                msg.lines().next().unwrap_or(&msg)
                            );
                            Ok(json!({
                                "content": [{
                                    "type": "text",
                                    "text": msg
                                }],
                                "isError": true
                            }))
                        }
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    eprintln!(
                        "[tctx-mcp] op={name} outcome=root_error err={}",
                        msg.lines().next().unwrap_or(&msg)
                    );
                    Ok(json!({
                        "content": [{
                            "type": "text",
                            "text": msg
                        }],
                        "isError": true
                    }))
                }
            }
        }
        _ => Err((-32601, format!("unknown method: {method}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

fn extract_string_list(val: &Value) -> Vec<String> {
    const MAX_EXTRACTED_STRINGS: usize = 4096;
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(MAX_EXTRACTED_STRINGS)
            .map(ToOwned::to_owned)
            .collect(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else if trimmed.contains(',') && !trimmed.starts_with('[') {
                trimmed
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .take(MAX_EXTRACTED_STRINGS)
                    .map(ToOwned::to_owned)
                    .collect()
            } else {
                vec![trimmed.to_owned()]
            }
        }
        _ => Vec::new(),
    }
}

fn take_alias_strings(
    obj: &mut serde_json::Map<String, Value>,
    aliases: &[&str],
) -> Vec<String> {
    const MAX_ALIAS_STRINGS: usize = 2048;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for &alias in aliases {
        if let Some(val) = obj.remove(alias) {
            for item in extract_string_list(&val) {
                if out.len() >= MAX_ALIAS_STRINGS {
                    break;
                }
                if seen.insert(item.clone()) {
                    out.push(item);
                }
            }
        }
    }
    out
}

fn take_first_alias_value(
    obj: &mut serde_json::Map<String, Value>,
    aliases: &[&str],
) -> Option<Value> {
    let mut chosen = None;
    for &alias in aliases {
        if let Some(val) = obj.remove(alias)
            && chosen.is_none()
            && !val.is_null()
        {
            chosen = Some(val);
        }
    }
    chosen
}

pub fn normalize_mcp_arguments(name: &str, arguments: &mut Value) {
    let Some(obj) = arguments.as_object_mut() else {
        return;
    };
    let has_non_empty_root = obj
        .get("root")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_non_empty_root {
        obj.remove("root");
        if let Some(root_alias) = take_first_alias_value(
            obj,
            &[
                "workspace",
                "workspaceRoot",
                "workspace_root",
                "cwd",
                "project",
                "repo",
            ],
        ) {
            obj.insert("root".into(), root_alias);
        }
    } else {
        for alias in [
            "workspace",
            "workspaceRoot",
            "workspace_root",
            "cwd",
            "project",
            "repo",
        ] {
            obj.remove(alias);
        }
    }

    match name {
        "test_run" => {
            let existing = obj
                .get("targets")
                .map(extract_string_list)
                .unwrap_or_default();
            let alias_targets = take_alias_strings(
                obj,
                &[
                    "files",
                    "file",
                    "target",
                    "path",
                    "filePath",
                    "file_path",
                    "filepath",
                    "relative_path",
                    "relativePath",
                    "target_file",
                    "targetFile",
                    "uri",
                ],
            );
            if !existing.is_empty() {
                obj.insert("targets".into(), json!(existing));
            } else if !alias_targets.is_empty() {
                obj.insert("targets".into(), json!(alias_targets));
            }
            let filter_alias = take_first_alias_value(
                obj,
                &["filter", "test_filter", "testFilter", "pattern"],
            );
            if !obj.contains_key("k")
                && let Some(v) = filter_alias
            {
                obj.insert("k".into(), v);
            }
            let mark_alias = take_first_alias_value(obj, &["marker", "markers"]);
            if !obj.contains_key("mark")
                && let Some(v) = mark_alias
            {
                obj.insert("mark".into(), v);
            }
            let fix_alias = take_first_alias_value(obj, &["fix", "lint_fix", "lintFix"]);
            if !obj.contains_key("ruff_fix")
                && let Some(v) = fix_alias
            {
                obj.insert("ruff_fix".into(), v);
            }
            let lang_alias =
                take_first_alias_value(obj, &["language", "lang", "languageFilter", "ecosystem"]);
            if !obj.contains_key("language_filter")
                && let Some(v) = lang_alias
            {
                obj.insert("language_filter".into(), v);
            }
            let args_alias = take_alias_strings(obj, &["args", "extra_args", "extraArgs"]);
            if let Some(existing_args) = obj.get("pytest_args").map(extract_string_list)
                && !existing_args.is_empty()
            {
                obj.insert("pytest_args".into(), json!(existing_args));
            } else if !args_alias.is_empty() {
                obj.insert("pytest_args".into(), json!(args_alias));
            }
        }
        "test_affected" | "test_invalidate" | "test_ruff" => {
            let existing = obj
                .get("files")
                .map(extract_string_list)
                .unwrap_or_default();
            let alias_files = take_alias_strings(
                obj,
                &[
                    "targets",
                    "target",
                    "file",
                    "path",
                    "filePath",
                    "file_path",
                    "filepath",
                    "relative_path",
                    "relativePath",
                    "target_file",
                    "targetFile",
                    "uri",
                ],
            );
            if !existing.is_empty() {
                obj.insert("files".into(), json!(existing));
            } else if !alias_files.is_empty() {
                obj.insert("files".into(), json!(alias_files));
            }
        }
        "test_graph" => {
            let existing = obj
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let alias_files = take_alias_strings(
                obj,
                &[
                    "path",
                    "filePath",
                    "file_path",
                    "filepath",
                    "relative_path",
                    "relativePath",
                    "target",
                    "target_file",
                    "targetFile",
                    "uri",
                    "files",
                    "targets",
                ],
            );
            if existing.is_none()
                && let Some(first) = alias_files.into_iter().next()
            {
                obj.insert("file".into(), Value::String(first));
            }
        }
        _ => {}
    }
}

fn apply_subpath_root_to_arguments(
    name: &str,
    obj: &mut serde_json::Map<String, Value>,
    spec_root: &Path,
    raw_root: &str,
    candidate_path: &Path,
) {
    if candidate_path == spec_root || !candidate_path.starts_with(spec_root) {
        return;
    }
    let cleaned_raw = clean_path_or_target(raw_root);
    let has_subtarget_syntax = cleaned_raw.contains("::")
        || cleaned_raw.contains('#')
        || strip_line_or_fragment_suffix(&cleaned_raw) != cleaned_raw;

    if candidate_path.is_dir() && !has_subtarget_syntax {
        let Ok(sub_rel_path) = candidate_path.strip_prefix(spec_root) else {
            return;
        };
        let sub_rel = sub_rel_path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_matches('/')
            .to_string();
        if sub_rel.is_empty() {
            return;
        }
        match name {
            "test_run" => {
                let existing = obj
                    .get("targets")
                    .map(extract_string_list)
                    .unwrap_or_default();
                if existing.is_empty() {
                    obj.insert("targets".into(), json!([sub_rel]));
                } else {
                    let rebased = rebase_targets_from_subdir(spec_root, candidate_path, &existing);
                    obj.insert("targets".into(), json!(rebased));
                }
            }
            "test_affected" => {
                let existing = obj
                    .get("files")
                    .map(extract_string_list)
                    .unwrap_or_default();
                if !existing.is_empty() {
                    let rebased = rebase_targets_from_subdir(spec_root, candidate_path, &existing);
                    obj.insert("files".into(), json!(rebased));
                }
            }
            "test_invalidate" | "test_ruff" => {
                let existing = obj
                    .get("files")
                    .map(extract_string_list)
                    .unwrap_or_default();
                if existing.is_empty() {
                    obj.insert("files".into(), json!([sub_rel]));
                } else {
                    let rebased = rebase_targets_from_subdir(spec_root, candidate_path, &existing);
                    obj.insert("files".into(), json!(rebased));
                }
            }
            "test_graph" => {
                if let Some(file) = obj
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                {
                    let rebased = rebase_target_from_subdir(spec_root, candidate_path, &file);
                    obj.insert("file".into(), Value::String(rebased));
                }
            }
            _ => {}
        }
        return;
    }

    let is_subfile = candidate_path.is_file() || has_subtarget_syntax || name == "test_graph";
    if !is_subfile {
        return;
    }
    let rel_target = normalize_target_for_root(spec_root, raw_root);
    if rel_target.is_empty() || rel_target == "." || rel_target.starts_with('/') {
        return;
    }
    let file_only = rel_target.split("::").next().unwrap_or(&rel_target);
    match name {
        "test_run" => {
            let empty = obj
                .get("targets")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            if empty {
                obj.insert("targets".into(), json!([rel_target]));
            }
        }
        "test_affected" | "test_invalidate" | "test_ruff" => {
            let empty = obj
                .get("files")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            if empty {
                obj.insert("files".into(), json!([file_only]));
            }
        }
        "test_graph" => {
            let empty = obj
                .get("file")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty());
            if empty {
                obj.insert("file".into(), Value::String(file_only.to_owned()));
            }
        }
        _ => {}
    }
}

fn resolve_tool_root(
    name: &str,
    arguments: &mut Value,
    default_root: Option<&PathBuf>,
) -> Result<Option<PathBuf>> {
    if name == "test_workspaces" || name == "ping" {
        return Ok(None);
    }
    let specs = crate::catalog::load_arc().unwrap_or_else(|_| Arc::new(Vec::new()));
    if let Some(obj) = arguments.as_object_mut()
        && let Some(root_val) = obj.remove("root")
        && let Some(raw_root) = root_val.as_str()
        && !raw_root.trim().is_empty()
    {
        let cleaned = clean_path_or_target(raw_root);
        let base_part = cleaned.split("::").next().unwrap_or(&cleaned).trim();
        let file_part = strip_line_or_fragment_suffix(base_part);
        if !file_part.contains('/') && !file_part.contains('\\') {
            let exact: Vec<_> = specs
                .iter()
                .filter(|s| s.root.file_name().and_then(|n| n.to_str()) == Some(file_part))
                .collect();
            if exact.len() == 1 {
                return Ok(Some(exact[0].root.clone()));
            }
            let lower = file_part.to_ascii_lowercase();
            let ci: Vec<_> = specs
                .iter()
                .filter(|s| {
                    s.root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.to_ascii_lowercase() == lower)
                })
                .collect();
            if ci.len() == 1 {
                return Ok(Some(ci[0].root.clone()));
            }
        }
        let norm_file_part = file_part.replace('\\', "/");
        if !norm_file_part.starts_with('/')
            && let Some((first_seg, rest)) = norm_file_part.split_once('/')
            && !first_seg.is_empty()
            && !rest.split('/').any(|seg| seg == "..")
        {
            let rest_trimmed = rest.trim_matches('/');
            let by_name: Vec<_> = specs
                .iter()
                .filter(|s| s.root.file_name().and_then(|n| n.to_str()) == Some(first_seg))
                .collect();
            if by_name.len() == 1 {
                let candidate = if rest_trimmed.is_empty() {
                    by_name[0].root.clone()
                } else {
                    by_name[0].root.join(rest_trimmed)
                };
                if candidate.exists()
                    && let Ok(resolved_candidate) = candidate.canonicalize()
                    && resolved_candidate.starts_with(&by_name[0].root)
                {
                    let synthetic_raw = if let Some((_, node)) = cleaned.split_once("::") {
                        format!("{}::{node}", resolved_candidate.display())
                    } else {
                        resolved_candidate.display().to_string()
                    };
                    apply_subpath_root_to_arguments(
                        name,
                        obj,
                        &by_name[0].root,
                        &synthetic_raw,
                        &resolved_candidate,
                    );
                    return Ok(Some(by_name[0].root.clone()));
                }
            }
        }
        let raw_path_buf = PathBuf::from(file_part);
        let path_buf = if raw_path_buf.is_relative()
            && let Some(def) = default_root
            && def.join(&raw_path_buf).exists()
        {
            def.join(&raw_path_buf)
        } else {
            raw_path_buf
        };
        let has_parent_dir_traversal = path_buf
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        let resolved_candidate = match path_buf.canonicalize() {
            Ok(c) => c,
            Err(_) if has_parent_dir_traversal => {
                return Err(invalid(format!(
                    "root path does not exist or cannot be resolved safely: {}",
                    path_buf.display()
                ))
                .into());
            }
            Err(_) => path_buf.clone(),
        };
        if let Some(spec) = specs
            .iter()
            .filter(|s| resolved_candidate.starts_with(&s.root))
            .max_by_key(|s| s.root.components().count())
        {
            apply_subpath_root_to_arguments(
                name,
                obj,
                &spec.root,
                raw_root,
                &resolved_candidate,
            );
            return Ok(Some(spec.root.clone()));
        }
        if let Ok(spec) = crate::registration::prepare_or_resolve_spec_canonical(&resolved_candidate)
        {
            apply_subpath_root_to_arguments(
                name,
                obj,
                &spec.root,
                raw_root,
                &resolved_candidate,
            );
            return Ok(Some(spec.root));
        }
        return Ok(Some(resolved_candidate));
    }

    let mut raw_hints: Vec<String> = Vec::new();
    if let Some(obj) = arguments.as_object() {
        if let Some(f) = obj.get("file").and_then(Value::as_str) {
            raw_hints.push(f.to_owned());
        }
        for key in ["targets", "files"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for item in arr.iter().filter_map(Value::as_str) {
                    raw_hints.push(item.to_owned());
                }
            }
        }
    }

    for hint in &raw_hints {
        let cleaned = clean_path_or_target(hint);
        let base_part = cleaned.split("::").next().unwrap_or(&cleaned).trim();
        let file_part = strip_line_or_fragment_suffix(base_part);
        let p = Path::new(file_part);
        if p.is_absolute() {
            let resolved_p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            if let Some(spec) = specs
                .iter()
                .filter(|s| resolved_p.starts_with(&s.root))
                .max_by_key(|s| s.root.components().count())
            {
                return Ok(Some(spec.root.clone()));
            }
            if let Ok(spec) = crate::registration::prepare_or_resolve_spec_canonical(&resolved_p) {
                return Ok(Some(spec.root));
            }
        }
    }

    let canon_default = default_root.and_then(|def| def.canonicalize().ok());
    if let Some(canon) = &canon_default
        && let Ok(spec) = crate::registration::prepare_or_resolve_spec_canonical(canon)
    {
        if canon != &spec.root
            && let Some(obj) = arguments.as_object_mut()
        {
            let raw_default = canon.to_string_lossy().into_owned();
            apply_subpath_root_to_arguments(name, obj, &spec.root, &raw_default, canon);
        }
        return Ok(Some(spec.root));
    }

    if !specs.is_empty() {
        for hint in &raw_hints {
            let cleaned = clean_path_or_target(hint);
            let base_part = cleaned.split("::").next().unwrap_or(&cleaned).trim();
            let file_part = strip_line_or_fragment_suffix(base_part)
                .replace('\\', "/")
                .trim_start_matches("./")
                .trim_end_matches('/')
                .to_string();
            if file_part.is_empty() || file_part.starts_with('/') || file_part.starts_with("..") {
                continue;
            }
            if let Some((first_seg, rest)) = file_part.split_once('/') {
                let by_name: Vec<_> = specs
                    .iter()
                    .filter(|s| s.root.file_name().and_then(|n| n.to_str()) == Some(first_seg))
                    .collect();
                if by_name.len() == 1
                    && (rest.is_empty() || by_name[0].root.join(rest).exists())
                {
                    return Ok(Some(by_name[0].root.clone()));
                }
            }
            let matching: Vec<_> = specs
                .iter()
                .filter(|s| s.root.join(&file_part).exists())
                .collect();
            if matching.len() == 1 {
                return Ok(Some(matching[0].root.clone()));
            }
        }
    }

    if specs.len() == 1 {
        return Ok(Some(specs[0].root.clone()));
    }
    if name == "test_status" {
        return Ok(None);
    }
    if let Some(canon) = canon_default {
        return Ok(Some(canon));
    }
    Err(invalid("workspace root is required when current directory is unavailable").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_subagent_mcp_aliases_and_string_targets() {
        let mut run_args = json!({
            "workspace": "/repo",
            "file": "tests/test_service.py",
            "filter": "test_add",
            "marker": "slow",
            "fix": true,
            "args": "-vv"
        });
        normalize_mcp_arguments("test_run", &mut run_args);
        assert_eq!(run_args["root"], json!("/repo"));
        assert_eq!(run_args["targets"], json!(["tests/test_service.py"]));
        assert_eq!(run_args["k"], json!("test_add"));
        assert_eq!(run_args["mark"], json!("slow"));
        assert_eq!(run_args["ruff_fix"], json!(true));
        assert_eq!(run_args["pytest_args"], json!(["-vv"]));
        assert!(run_args.get("file").is_none());
        assert!(run_args.get("filter").is_none());

        let mut graph_args = json!({
            "filePath": "src/service.py"
        });
        normalize_mcp_arguments("test_graph", &mut graph_args);
        assert_eq!(graph_args["file"], json!("src/service.py"));
        assert!(graph_args.get("filePath").is_none());

        let mut affected_args = json!({
            "targets": "src/a.py, src/b.py"
        });
        normalize_mcp_arguments("test_affected", &mut affected_args);
        assert_eq!(affected_args["files"], json!(["src/a.py", "src/b.py"]));
        assert!(affected_args.get("targets").is_none());

        let mut blank_root_args = json!({
            "root": "   ",
            "workspace": "/repo"
        });
        normalize_mcp_arguments("test_run", &mut blank_root_args);
        assert_eq!(blank_root_args["root"], json!("/repo"));
    }

    #[test]
    fn rebases_relative_targets_when_subdir_root_is_promoted_to_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let crate_dir = ws.join("lib_rs/bori_dev_discuss");
        let sibling_dir = ws.join("lib_rs/bori_cog_kernels");
        std::fs::create_dir_all(crate_dir.join("src")).unwrap();
        std::fs::create_dir_all(sibling_dir.join("src")).unwrap();
        std::fs::write(
            crate_dir.join("src/owner_direct_discussion_answerer.rs"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        std::fs::write(sibling_dir.join("src/lib.rs"), "").unwrap();

        let mut run_args = json!({
            "targets": [
                "src/owner_direct_discussion_answerer.rs",
                "lib_rs/bori_dev_discuss/src/owner_direct_discussion_answerer.rs",
                "../bori_cog_kernels/src/lib.rs",
                "."
            ]
        });
        apply_subpath_root_to_arguments(
            "test_run",
            run_args.as_object_mut().unwrap(),
            &ws,
            &crate_dir.to_string_lossy(),
            &crate_dir,
        );
        assert_eq!(
            run_args["targets"],
            json!([
                "lib_rs/bori_dev_discuss/src/owner_direct_discussion_answerer.rs",
                "lib_rs/bori_dev_discuss/src/owner_direct_discussion_answerer.rs",
                "lib_rs/bori_cog_kernels/src/lib.rs",
                "lib_rs/bori_dev_discuss"
            ])
        );

        let mut empty_run = json!({});
        apply_subpath_root_to_arguments(
            "test_run",
            empty_run.as_object_mut().unwrap(),
            &ws,
            &crate_dir.to_string_lossy(),
            &crate_dir,
        );
        assert_eq!(empty_run["targets"], json!(["lib_rs/bori_dev_discuss"]));

        let mut graph_args = json!({
            "file": "src/owner_direct_discussion_answerer.rs"
        });
        apply_subpath_root_to_arguments(
            "test_graph",
            graph_args.as_object_mut().unwrap(),
            &ws,
            &crate_dir.to_string_lossy(),
            &crate_dir,
        );
        assert_eq!(
            graph_args["file"],
            json!("lib_rs/bori_dev_discuss/src/owner_direct_discussion_answerer.rs")
        );

        let mut affected_empty = json!({"git_diff": true});
        apply_subpath_root_to_arguments(
            "test_affected",
            affected_empty.as_object_mut().unwrap(),
            &ws,
            &crate_dir.to_string_lossy(),
            &crate_dir,
        );
        assert!(affected_empty.get("files").is_none());

        let mut affected_explicit = json!({"files": ["src/owner_direct_discussion_answerer.rs"]});
        apply_subpath_root_to_arguments(
            "test_affected",
            affected_explicit.as_object_mut().unwrap(),
            &ws,
            &crate_dir.to_string_lossy(),
            &crate_dir,
        );
        assert_eq!(
            affected_explicit["files"],
            json!(["lib_rs/bori_dev_discuss/src/owner_direct_discussion_answerer.rs"])
        );
    }

    #[test]
    fn cleans_vscode_remote_and_tilde_paths() {
        assert_eq!(
            clean_path_or_target("vscode-remote://wsl+Ubuntu-22.04/home/user/dev/repo"),
            "/home/user/dev/repo"
        );
        if let Some(home) = std::env::var_os("HOME") {
            let expected = format!("{}/dev/repo", home.to_string_lossy().trim_end_matches('/'));
            assert_eq!(clean_path_or_target("~/dev/repo"), expected);
        }
    }

    #[test]
    fn bufread_oversized_line_drains_remainder_before_next_message() {
        let mut raw = Vec::new();
        raw.extend(std::iter::repeat_n(b'x', MAX_MESSAGE + 1024));
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n");
        let mut out = Vec::new();
        serve(std::io::Cursor::new(raw), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "expected 1 oversize error + 1 ping reply: {lines:?}");
        assert_eq!(lines[0]["error"]["code"], json!(-32600));
        assert_eq!(lines[1]["id"], json!(42));
        assert!(lines[1].get("result").is_some());

        let unknown = dispatch_with_root(
            json!({"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"test_nonexistent","arguments":{}}}),
            None,
        )
        .unwrap();
        assert_eq!(unknown["error"]["code"], json!(-32601));
    }
}

#[cfg(test)]
mod bori_nl_oracle_mod_8934bf8d {
    #[allow(unused_imports)]
    use super::*;

    #[test]
    fn bori_nl_oracle_case_8934bf8d() {
        assert_eq!({ let r = crate::shared_mcp::dispatch_with_root(serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"test_workspaces","arguments":[1,2,3]}}), None).unwrap(); r["error"]["code"].to_string() }, "-32602");
    }
}
