use super::*;

#[test]
fn active_connection_guard_releases_exactly_one_slot() {
    let count = Arc::new(AtomicUsize::new(1));
    {
        let _guard = ActiveConnection(Arc::clone(&count));
        assert_eq!(count.load(Ordering::Acquire), 1);
    }
    assert_eq!(count.load(Ordering::Acquire), 0);
}

#[test]
fn shutdown_gate_rejects_queued_requests() {
    let hub = DaemonHub::new();
    hub.begin_shutdown();
    let error = hub
        .execute(Request {
            root: None,
            name: "ping".to_string(),
            arguments: json!({}),
            compact: false,
        })
        .unwrap_err();
    assert_eq!(error, "daemon is shutting down");
}

#[test]
fn allocator_trim_is_safe_without_loaded_roots() {
    let _ = trim_allocator();
}

#[test]
fn daemon_rss_probe_reports_current_process_memory() {
    assert!(daemon_rss_bytes().is_some_and(|rss| rss > 0));
}

#[test]
fn large_roots_use_shorter_idle_retention() {
    assert_eq!(root_idle_timeout(4_999), IDLE_ROOT_TIMEOUT);
    assert_eq!(root_idle_timeout(5_000), LARGE_ROOT_IDLE_TIMEOUT);
}

#[test]
fn connection_workers_are_bounded_for_local_daemon_load() {
    assert_eq!(connection_worker_count(1), 4);
    assert_eq!(connection_worker_count(8), 8);
    assert_eq!(connection_worker_count(64), MAX_CONNECTION_WORKERS);
}

#[test]
fn persistent_connections_expire_after_idle_deadline() {
    let recent = Instant::now();
    assert!(!persistent_connection_expired(recent));
    let stale = Instant::now() - PERSISTENT_CONNECTION_IDLE_TIMEOUT;
    assert!(persistent_connection_expired(stale));
}

#[test]
fn native_bridge_classifies_transport_disconnects() {
    for kind in [
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::UnexpectedEof,
    ] {
        let error = std::io::Error::new(kind, "transport closed");
        assert!(is_transport_disconnect(&error));
    }
    let application_error = ApplicationError("test failed".to_string());
    assert!(!is_transport_disconnect(&application_error));
}

#[test]
fn status_loading_is_explicit() {
    assert!(
        !json!({})
            .get("load")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    assert!(
        json!({"load": true})
            .get("load")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
}

#[test]
fn daemon_hub_recovers_from_poisoned_load_gate_and_roots_mutex() {
    let hub = Arc::new(DaemonHub::new());
    let hub_for_panic = Arc::clone(&hub);
    let _ = std::thread::spawn(move || {
        let _gate = hub_for_panic.load_gate.lock().unwrap();
        let _roots = hub_for_panic.roots.lock().unwrap();
        panic!("simulated panic while holding load_gate and roots");
    })
    .join();

    assert!(hub.load_gate.is_poisoned());
    assert!(hub.roots.is_poisoned());

    let pong = hub
        .execute(Request {
            root: None,
            name: "ping".to_string(),
            arguments: json!({}),
            compact: false,
        })
        .expect("ping succeeds after poison");
    assert_eq!(pong["ok"], json!(true));

    let temp = tempfile::tempdir().unwrap();
    let err = hub
        .get_or_load_root(&temp.path().join("nonexistent-subdir"))
        .err()
        .expect("missing directory returns error, not load gate poisoned");
    assert!(
        !err.to_string().contains("poisoned"),
        "unexpected poisoned error: {err}"
    );
}

#[test]
fn daemon_metrics_hydrates_from_metrics_jsonl_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("metrics.jsonl.1"),
        concat!(
            "{\"op\":\"test_run\",\"status\":\"passed\",\"cached_files\":3,\"executed_files\":1,\"saved_ms\":4200}\n",
            "not-valid-json\n",
        ),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("metrics.jsonl"),
        concat!(
            "{\"op\":\"test_run\",\"status\":\"passed\",\"cached_files\":2,\"executed_files\":4,\"saved_ms\":1800}\n",
            "{\"op\":\"test_affected\",\"ok\":true}\n",
            "{\"op\":\"test_run\",\"ok\":false,\"error\":\"boom\"}\n",
        ),
    )
    .unwrap();

    let metrics = DaemonMetrics::hydrate_from_dir(dir.path());
    assert_eq!(metrics.total_requests, 4);
    assert_eq!(metrics.error_requests, 1);
    assert_eq!(metrics.test_runs, 2);
    assert_eq!(metrics.total_cached_files, 5);
    assert_eq!(metrics.total_executed_files, 5);
    assert_eq!(metrics.total_saved_ms, 6_000);
}

#[test]
fn canonicalize_requested_root_reports_clear_missing_path_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist-root");
    let err = hub::canonicalize_requested_root(&missing)
        .expect_err("missing root should return clear error");
    let msg = err.to_string();
    assert!(
        msg.contains("workspace root does not exist") && msg.contains("does-not-exist-root"),
        "unexpected missing-root error: {msg}"
    );
}

#[test]
fn daemon_rebases_targets_from_subdir_root() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    let sub = ws.join("desktop");
    std::fs::create_dir_all(sub.join("src")).unwrap();
    std::fs::write(sub.join("src/App.session.test.tsx"), "").unwrap();

    let rebased = crate::runner::rebase_targets_from_subdir(
        &ws,
        &sub,
        &[
            "src/App.session.test.tsx".to_string(),
            "desktop/src/App.session.test.tsx".to_string(),
            ".".to_string(),
        ],
    );
    assert_eq!(
        rebased,
        vec![
            "desktop/src/App.session.test.tsx".to_string(),
            "desktop/src/App.session.test.tsx".to_string(),
            "desktop".to_string(),
        ]
    );
}

#[test]
fn memory_policy_rejects_excessive_limits_and_metrics_preserves_valid_prefix() {
    let bad = crate::policy::MemoryPolicy {
        max_files: usize::MAX,
        ..Default::default()
    };
    assert!(bad.validate().is_err());

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("metrics.jsonl"),
        format!(
            "{{\"op\":\"test\\u005frun\",\"ok\":true,\"saved_ms\":42,\"cached_files\":2,\"executed_files\":1}}\n{{\"op\":\"test_run\",\"ok\":true,\"pad\":\"{}\"}}\n{{corrupt_tail",
            "x".repeat(70_000)
        ),
    )
    .unwrap();
    let hydrated = metrics::DaemonMetrics::hydrate_from_dir(dir.path());
    assert_eq!(hydrated.total_requests, 1);
    assert_eq!(hydrated.test_runs, 1);
    assert_eq!(hydrated.total_saved_ms, 42);

    // Round 4: catalog::is_executable_file requires executable permission bits on Unix.
    let non_exec = dir.path().join("fake_cargo");
    std::fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!crate::catalog::is_executable_file(&non_exec));
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(crate::catalog::is_executable_file(&non_exec));
    }

    // Round 5: Bori's secondary MemoryPolicy bounds reject excessive batch & path-byte ceilings.
    let bad_batch = crate::policy::MemoryPolicy {
        background_batch_size: 512,
        ..Default::default()
    };
    assert!(bad_batch.validate().is_err());
    let bad_paths = crate::policy::MemoryPolicy {
        max_total_path_bytes: usize::MAX,
        ..Default::default()
    };
    assert!(bad_paths.validate().is_err());
}
