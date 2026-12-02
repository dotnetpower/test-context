use crate::Result;
use crate::catalog;
use crate::daemon::{self, Request};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

fn cached_bin_available(bin: &str) -> bool {
    if bin.trim().is_empty() {
        return false;
    }
    let bin_path = Path::new(bin);
    if bin_path.is_absolute() && !catalog::is_executable_file(bin_path) {
        return false;
    }
    type ProbeKey = (String, Option<std::ffi::OsString>);
    type ProbeMap = HashMap<ProbeKey, (Instant, bool)>;
    static BIN_PROBE_CACHE: OnceLock<Mutex<ProbeMap>> = OnceLock::new();
    let key = (bin.to_string(), std::env::var_os("PATH"));
    let cache = BIN_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((ts, ok)) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        let ttl = if *ok {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(5)
        };
        if ts.elapsed() < ttl {
            return *ok;
        }
    }
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--version");
    let ok = crate::workspace::run_command_with_timeout(&mut cmd, Duration::from_secs(5), 16 * 1024)
        .is_ok_and(|out| !out.timed_out && out.status.success());
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(key, (Instant::now(), ok));
    ok
}

pub fn doctor(root: &Path) -> Result<Value> {
    let state_dir = catalog::state_dir()?;
    let sock_path = catalog::socket_path()?;
    let specs = catalog::load_arc()?;
    let cargo_bin = catalog::detect_cargo_cmd(root)
        .into_iter()
        .next()
        .unwrap_or_else(|| "cargo".to_string());
    let (ping, cargo_available, node_available) = std::thread::scope(|scope| {
        let ping_h = scope.spawn(|| {
            daemon::Client::connect_with_timeout(Duration::from_secs(3))
                .and_then(|mut client| {
                    client.call(&Request {
                        root: None,
                        name: "ping".to_string(),
                        arguments: json!({}),
                        compact: false,
                    })
                })
                .ok()
        });
        let cargo_h = scope.spawn(move || cached_bin_available(&cargo_bin));
        let node_bin = catalog::detect_node_bin();
        let node_h = scope.spawn(move || cached_bin_available(&node_bin));
        (
            ping_h.join().ok().flatten(),
            cargo_h.join().unwrap_or(false),
            node_h.join().unwrap_or(false),
        )
    });

    let (resolved, root_error) = match root.canonicalize() {
        Ok(canon) => (catalog::resolve_spec_canonical(&canon).ok(), None),
        Err(err) => (None, Some(err.to_string())),
    };
    let ruff_available = catalog::detect_ruff_cmd(root, None).is_some();
    let frontend_test_cmd = catalog::detect_frontend_test_cmd(root, None);

    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "state_dir": state_dir,
        "socket_path": sock_path,
        "socket_exists": sock_path.exists(),
        "daemon_reachable": ping.is_some(),
        "daemon_ping": ping,
        "cargo_available": cargo_available,
        "node_available": node_available,
        "ruff_available": ruff_available,
        "frontend_test_cmd": frontend_test_cmd,
        "registered_workspaces": specs.len(),
        "current_root_registered": resolved.is_some(),
        "current_root_spec": resolved,
        "current_root_error": root_error,
    }))
}
