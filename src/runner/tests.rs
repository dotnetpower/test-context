use super::*;

fn watcher_fixture(max_watch_dirs: usize) -> (tempfile::TempDir, Arc<ManagedRoot>) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    std::fs::create_dir_all(root.join("pkg/nested")).unwrap();
    std::fs::write(root.join("pkg/nested/module.py"), "VALUE = 1\n").unwrap();
    let managed = ManagedRoot::load(Spec {
        root,
        scopes: Vec::new(),
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: crate::policy::MemoryPolicy {
            background_enabled: false,
            max_watch_dirs,
            ..Default::default()
        },
        allow_worktrees: false,
        managed_parent: None,
    })
    .unwrap();
    (temp, managed)
}

fn wait_for_watcher(managed: &ManagedRoot, predicate: impl Fn(&RootState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut guard = managed.lock_state();
        managed.drain_fs_events_locked(&mut guard);
        if predicate(&guard) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "watch state did not converge: directories={:?}, files={:?}",
            guard.watched_dirs,
            guard.graph.files.keys().collect::<Vec<_>>()
        );
        drop(guard);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn watcher_removes_deleted_and_moved_directory_subtrees() {
    for move_outside in [false, true] {
        let (temp, managed) = watcher_fixture(3);
        let root = temp.path().join("repo");
        if move_outside {
            std::fs::rename(root.join("pkg"), temp.path().join("moved")).unwrap();
        } else {
            std::fs::remove_dir_all(root.join("pkg")).unwrap();
        }
        wait_for_watcher(&managed, |state| {
            state.watched_dirs == BTreeSet::from([root.clone()])
                && !state.graph.files.contains_key("pkg/nested/module.py")
        });
        assert_eq!(
            *managed.watcher_filter_dirs.lock().unwrap(),
            BTreeSet::from([root])
        );
        managed.shutdown();
    }
}

#[test]
fn watcher_releases_capacity_and_rewatches_recreated_directories() {
    let (temp, managed) = watcher_fixture(3);
    let root = temp.path().join("repo");
    for value in [2, 3] {
        std::fs::remove_dir_all(root.join("pkg")).unwrap();
        wait_for_watcher(&managed, |state| state.watched_dirs.len() == 1);
        std::fs::create_dir(root.join("pkg")).unwrap();
        wait_for_watcher(&managed, |state| state.watched_dirs.len() == 2);
        std::fs::create_dir(root.join("pkg/nested")).unwrap();
        wait_for_watcher(&managed, |state| state.watched_dirs.len() == 3);
        let source = format!("VALUE = {value}\n");
        std::fs::write(root.join("pkg/nested/module.py"), &source).unwrap();
        wait_for_watcher(&managed, |state| {
            state
                .graph
                .files
                .get("pkg/nested/module.py")
                .is_some_and(|node| node.sha256 == sha256_hex(source.as_bytes()))
        });
    }
    managed.shutdown();
}

#[test]
fn watcher_overflow_reconciles_missing_directories() {
    let (temp, managed) = watcher_fixture(3);
    std::fs::remove_dir_all(temp.path().join("repo/pkg")).unwrap();
    managed.fs_overflow.store(true, Ordering::Release);
    {
        let mut guard = managed.lock_state();
        managed.drain_fs_events_locked(&mut guard);
        assert_eq!(guard.watched_dirs.len(), 1);
        assert!(!guard.graph.files.contains_key("pkg/nested/module.py"));
    }
    managed.shutdown();
}

#[test]
fn watcher_file_deletion_keeps_parent_watches_for_recreation() {
    let (temp, managed) = watcher_fixture(3);
    let file = temp.path().join("repo/pkg/nested/module.py");
    std::fs::remove_file(&file).unwrap();
    wait_for_watcher(&managed, |state| {
        !state.graph.files.contains_key("pkg/nested/module.py")
    });
    assert_eq!(managed.lock_state().watched_dirs.len(), 3);
    std::fs::write(file, "VALUE = 2\n").unwrap();
    wait_for_watcher(&managed, |state| {
        state
            .graph
            .files
            .get("pkg/nested/module.py")
            .is_some_and(|node| node.sha256 == sha256_hex(b"VALUE = 2\n"))
    });
    managed.shutdown();
}

#[test]
fn watcher_moves_within_workspace_preserve_nested_watches() {
    let (temp, managed) = watcher_fixture(3);
    let root = temp.path().join("repo");
    std::fs::rename(root.join("pkg"), root.join("renamed")).unwrap();
    wait_for_watcher(&managed, |state| {
        state.watched_dirs
            == BTreeSet::from([
                root.clone(),
                root.join("renamed"),
                root.join("renamed/nested"),
            ])
            && state.graph.files.contains_key("renamed/nested/module.py")
            && !state.graph.files.contains_key("pkg/nested/module.py")
    });
    std::fs::write(root.join("renamed/nested/module.py"), "VALUE = 2\n").unwrap();
    wait_for_watcher(&managed, |state| {
        state
            .graph
            .files
            .get("renamed/nested/module.py")
            .is_some_and(|node| node.sha256 == sha256_hex(b"VALUE = 2\n"))
    });
    managed.shutdown();
}

#[test]
fn watcher_root_deletion_removes_all_watches() {
    let (temp, managed) = watcher_fixture(3);
    std::fs::remove_dir_all(temp.path().join("repo")).unwrap();
    wait_for_watcher(&managed, |state| {
        state.watched_dirs.is_empty() && state.graph.files.is_empty()
    });
    assert!(managed.watcher_filter_dirs.lock().unwrap().is_empty());
    managed.shutdown();
}

#[test]
fn watcher_safety_scan_and_sync_prune_missing_directories() {
    for explicit_sync in [false, true] {
        let (temp, managed) = watcher_fixture(3);
        std::fs::remove_dir_all(temp.path().join("repo/pkg")).unwrap();
        if explicit_sync {
            managed.sync(false).unwrap();
        } else {
            let mut guard = managed.lock_state();
            guard.last_safety_scan = Instant::now() - Duration::from_secs(301);
            managed.maybe_safety_reconcile_locked(&mut guard);
        }
        assert_eq!(managed.lock_state().watched_dirs.len(), 1);
        assert_eq!(managed.watcher_filter_dirs.lock().unwrap().len(), 1);
        managed.shutdown();
    }
}

#[test]
fn watcher_failed_registration_is_reported_without_consuming_capacity() {
    let (temp, managed) = watcher_fixture(4);
    let directory = temp.path().join("repo/future");
    {
        let mut guard = managed.lock_state();
        managed.add_watch_dirs_locked(&mut guard, BTreeSet::from([directory.clone()]));
        assert_eq!(guard.watched_dirs.len(), 3);
        assert!(
            guard
                .last_watcher_error
                .as_ref()
                .is_some_and(|error| error.contains("future"))
        );
        assert!(
            !managed
                .watcher_filter_dirs
                .lock()
                .unwrap()
                .contains(&directory)
        );
        std::fs::create_dir(&directory).unwrap();
        managed.add_watch_dirs_locked(&mut guard, BTreeSet::from([directory.clone()]));
        assert!(guard.watched_dirs.contains(&directory));
        assert!(
            managed
                .watcher_filter_dirs
                .lock()
                .unwrap()
                .contains(&directory)
        );
    }
    managed.shutdown();
}

#[test]
fn junit_xml_parser_handles_angle_brackets_inside_quoted_attributes() {
    let mut known = BTreeMap::new();
    known.insert("tests/test_cmp.py".to_string(), "hash1".to_string());
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites>
  <testsuite name="pytest" errors="0" failures="1" skipped="0" tests="2">
    <testcase classname="tests.test_cmp" name="test_gt[a &gt; b -> c > d]" file="tests/test_cmp.py" time="0.012" />
    <testcase classname="tests.test_cmp" name="test_fail[x > y]" file="tests/test_cmp.py" time="0.005">
      <failure message="assert 1 > 2">AssertionError</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
    let parsed = parse_junit_xml_per_file(xml, &known);
    let st = parsed
        .get("tests/test_cmp.py")
        .expect("stats for test_cmp.py");
    assert_eq!(st.passed, 1);
    assert_eq!(st.failed, 1);
    assert_eq!(
        st.failed_nodeids,
        vec!["tests/test_cmp.py::test_fail[x > y]"]
    );
}

#[test]
fn background_policy_requires_module_opt_in_and_denies_live_markers() {
    let root = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(root.path(), Vec::new(), Vec::new()).unwrap();
    let base_spec = Spec {
        root: root.path().to_path_buf(),
        scopes: Vec::new(),
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: Default::default(),
        allow_worktrees: false,
        managed_parent: None,
    };
    let mut graph = DependencyGraph::new();
    graph.insert_file_bytes(
        "test_safe.py",
        b"import pytest\npytestmark = pytest.mark.background_safe\ndef test_ok(): pass\n",
    );
    graph.insert_file_bytes(
        "test_live.py",
        b"import pytest\npytestmark = [pytest.mark.background_safe, pytest.mark.live]\ndef test_live(): pass\n",
    );
    graph.insert_file_bytes("test_plain.py", b"def test_plain(): pass\n");
    graph.recompute_edges();
    let _ = workspace;
    assert!(background_eligible(&base_spec, &graph, "test_safe.py"));
    assert!(!background_eligible(&base_spec, &graph, "test_live.py"));
    assert!(!background_eligible(&base_spec, &graph, "test_plain.py"));
    let mut cache = RootCache::new(root.path().to_path_buf());
    cache.record_invocation(&["test_plain.py".to_string()]);
    assert!(
        !background_eligible_from_parts(&base_spec, &graph, &cache, "test_plain.py"),
        "learned foreground invocations must not bypass background-safe opt-in"
    );
}

#[test]
fn unavailable_python_identity_uses_a_stable_but_uncacheable_partition() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let broken_python = root.path().join("python-broken");
    std::fs::write(&broken_python, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&broken_python, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = Spec {
        root: root.path().to_path_buf(),
        scopes: Vec::new(),
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: vec![broken_python.to_string_lossy().into_owned()],
        policy: Default::default(),
        allow_worktrees: false,
        managed_parent: None,
    };
    let first = environment_fingerprint(&spec);
    let second = environment_fingerprint(&spec);
    assert_eq!(first, second);
    let (identity, plugins) = python_runtime_identity(&spec);
    assert!(identity.contains(PY_ENV_UNCACHEABLE_SENTINEL));
    assert!(plugins
        .iter()
        .any(|plugin| plugin == PLUGIN_DISCOVERY_UNAVAILABLE_SENTINEL));
}

#[test]
fn resource_keys_are_derived_from_module_markers() {
    let mut graph = DependencyGraph::new();
    graph.insert_file_bytes(
        "test_db.py",
        b"import pytest\npytestmark = [pytest.mark.background_safe, pytest.mark.resource_postgres, pytest.mark.serial]\ndef test_db(): pass\n",
    );
    graph.recompute_edges();
    let keys = test_resource_keys(&graph, "test_db.py");
    assert!(keys.contains("postgres"));
    assert!(keys.contains("serial"));
}

#[test]
fn foreground_run_wait_pause_does_not_hold_an_active_slot() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let counter = AtomicUsize::new(0);
    let mut guard = ForegroundRunGuard::enter_for_test(&counter);
    assert_eq!(counter.load(Ordering::Acquire), 1);

    guard.pause();
    guard.pause();
    assert_eq!(counter.load(Ordering::Acquire), 0);

    guard.resume();
    guard.resume();
    assert_eq!(counter.load(Ordering::Acquire), 1);

    drop(guard);
    assert_eq!(counter.load(Ordering::Acquire), 0);
}

#[test]
fn unavailable_runtime_fingerprints_are_restart_stable() {
    assert_eq!(
        unavailable_python_runtime_identity(),
        unavailable_python_runtime_identity()
    );
    assert_eq!(
        unavailable_rust_toolchain_fingerprint("stable-cache-key"),
        unavailable_rust_toolchain_fingerprint("stable-cache-key")
    );
}

#[test]
fn cargo_target_lane_is_stable_across_workspace_members() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("ws");
    std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/a\"]\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let state = temp.path().join("state");
    assert_eq!(
        cargo_target_lane_for_project(
            &state,
            &crate::runner::cargo_toml::enclosing_cargo_project_root(&root.join("crates/a")),
        ),
        cargo_target_lane_for_project(
            &state,
            &crate::runner::cargo_toml::enclosing_cargo_project_root(&root),
        )
    );

    let external = temp.path().join("external");
    std::fs::create_dir_all(external.join("src")).unwrap();
    std::fs::write(
        external.join("Cargo.toml"),
        "[package]\nname = \"external\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let mut command = Command::new("cargo");
    command.current_dir(&root);
    command.args([
        "test",
        "--manifest-path",
        external.join("Cargo.toml").to_str().unwrap(),
    ]);
    assert_eq!(
        cargo_project_root_for_command(&command),
        Some(external.clone())
    );

    let mut short_manifest_command = Command::new("cargo");
    short_manifest_command.current_dir(&root);
    short_manifest_command.args([
        "test",
        "-m",
        external.join("Cargo.toml").to_str().unwrap(),
    ]);
    assert_eq!(
        cargo_project_root_for_command(&short_manifest_command),
        Some(external.clone())
    );

    let explicit_target = root.join("explicit-target");
    let mut target_command = Command::new("cargo");
    target_command.current_dir(&root);
    target_command.args(["test", "--target-dir", "explicit-target"]);
    assert_eq!(
        cargo_target_dir_arg(&target_command),
        Some(PathBuf::from("explicit-target"))
    );
    assert_eq!(target_command.get_current_dir().unwrap().join("explicit-target"), explicit_target);
}

#[test]
fn resource_waits_always_have_finite_owner_deadlines() {
    let deadline = resource_wait_deadline(60);
    assert!(!resource_wait_expired(&deadline));
}

#[test]
fn rust_singleflight_key_includes_cargo_argument_partition() {
    use crate::runner::orchestrator::request_flight_key;

    let base = "dep-hash";
    let default_key = request_flight_key("src/lib.rs", base, None);
    let all_features =
        request_flight_key("src/lib.rs", base, Some("features=1\nall_features=1\n"));
    let release = request_flight_key("src/lib.rs", base, Some("release=1\n"));

    assert_ne!(default_key, all_features);
    assert_ne!(all_features, release);
    assert_eq!(
        request_flight_key("src/lib.rs", base, Some("")),
        default_key
    );
}

#[test]
fn parses_cargo_test_output_and_compile_errors_with_node_results() {
    let out = r#"
running 3 tests
test math::tests::test_add_unit ... ok
test math::tests::test_sub_unit ... FAILED
test math::tests::test_slow ... ignored, requires cluster

failures:
    math::tests::test_sub_unit

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
"#;
    let stats = parse_cargo_test_output(out, "src/math.rs", 15, false);
    assert_eq!(stats.passed, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.skipped, 1);
    assert_eq!(stats.errors, 0);
    assert_eq!(
        stats.failed_nodeids,
        vec!["src/math.rs::test_sub_unit".to_string()]
    );
    assert_eq!(
        stats.node_results["src/math.rs::test_add_unit"].outcome,
        TestOutcome::Passed
    );
    assert_eq!(
        stats.node_results["src/math.rs::math::tests::test_add_unit"].outcome,
        TestOutcome::Passed
    );

    let compile_err = "error[E0425]: cannot find value `missing` in this scope\nerror: could not compile `sample`";
    let err_stats = parse_cargo_test_output(compile_err, "src/lib.rs", 20, false);
    assert_eq!(err_stats.errors, 1);
    assert_eq!(err_stats.failed_nodeids, vec!["src/lib.rs".to_string()]);
    assert_eq!(
        rust_module_filter_for_file("src/engine/parser.rs"),
        Some("engine::parser::".to_string())
    );
    assert_eq!(rust_module_filter_for_file("src/lib.rs"), None);
}

#[test]
fn fail_first_scheduler_orders_previously_failed_tests_before_passing_and_slow_tests() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = RootCache::new(root.path().to_path_buf());
    let policy = crate::policy::MemoryPolicy::default();
    cache.insert(
        CachedTestRecord {
            test_file: "tests/test_slow_pass.py".to_string(),
            dep_hash: "h1".to_string(),
            outcome: TestOutcome::Passed,
            passed: 1,
            failed: 0,
            skipped: 0,
            errors: 0,
            duration_ms: 800,
            failed_nodeids: Vec::new(),
            output_snippet: String::new(),
            updated_unix_ms: 100,
            source: "on_demand".to_string(),
            environment_hash: String::new(),
            tctx_version: String::new(),
            runner_mode: String::new(),
            started_unix_ms: 0,
            completed_unix_ms: 100,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: true,
            node_results: BTreeMap::new(),
            external_module_stamps: BTreeMap::new(),
            exit_code: None,
        },
        &policy,
    );
    cache.insert(
        CachedTestRecord {
            test_file: "tests/test_prev_failed.rs".to_string(),
            dep_hash: "h2".to_string(),
            outcome: TestOutcome::Failed,
            passed: 0,
            failed: 1,
            skipped: 0,
            errors: 0,
            duration_ms: 500,
            failed_nodeids: vec!["tests/test_prev_failed.rs::test_bug".to_string()],
            output_snippet: "assertion failed".to_string(),
            updated_unix_ms: 200,
            source: "on_demand".to_string(),
            environment_hash: String::new(),
            tctx_version: String::new(),
            runner_mode: String::new(),
            started_unix_ms: 100,
            completed_unix_ms: 200,
            dynamic_dependencies: Vec::new(),
            dynamic_dependencies_complete: true,
            node_results: BTreeMap::new(),
            external_module_stamps: BTreeMap::new(),
            exit_code: None,
        },
        &policy,
    );
    let mut targets = vec![
        "tests/test_slow_pass.py".to_string(),
        "tests/test_unknown.py".to_string(),
        "tests/test_prev_failed.rs".to_string(),
    ];
    sort_targets_fail_first(&mut targets, &cache);
    assert_eq!(
        targets,
        vec![
            "tests/test_prev_failed.rs".to_string(),
            "tests/test_slow_pass.py".to_string(),
            "tests/test_unknown.py".to_string(),
        ]
    );
}

#[test]
fn demux_cargo_lib_output_splits_single_lib_run_across_source_files() {
    let out = r#"
running 4 tests
test calc::tests::test_add ... ok
test calc::sub::tests::test_sub ... ok
test engine::tests::test_run ... FAILED
test tests::test_root_lib ... ok

failures:
    engine::tests::test_run

test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
"#;
    let files = vec![
        "src/lib.rs".to_string(),
        "src/calc.rs".to_string(),
        "src/calc/sub.rs".to_string(),
        "src/engine.rs".to_string(),
    ];
    let demuxed = demux_cargo_lib_output(out, &files, 40, false);
    assert_eq!(demuxed["src/calc.rs"].passed, 1);
    assert_eq!(demuxed["src/calc.rs"].failed, 0);
    assert_eq!(demuxed["src/calc/sub.rs"].passed, 1);
    assert_eq!(demuxed["src/engine.rs"].passed, 0);
    assert_eq!(demuxed["src/engine.rs"].failed, 1);
    assert_eq!(
        demuxed["src/engine.rs"].failed_nodeids,
        vec!["src/engine.rs::test_run".to_string()]
    );
    assert_eq!(demuxed["src/lib.rs"].passed, 1);
}

#[test]
fn parses_ruff_json_diagnostics_and_fixability() {
    let json_bytes = br#"[
  {
"code": "F401",
"filename": "/repo/src/pkg/service.py",
"fix": {
  "applicability": "safe",
  "message": "Remove unused import: `os`"
},
"location": { "row": 3, "column": 8 },
"message": "`os` imported but unused"
  },
  {
"code": "F821",
"filename": "/repo/src/pkg/service.py",
"fix": null,
"location": { "row": 10, "column": 12 },
"message": "Undefined name `missing_symbol`"
  }
]"#;
    let known = vec!["src/pkg/service.py".to_string()];
    let by_file = parse_ruff_json_output(json_bytes, Path::new("/repo"), &known);
    let diags = &by_file["src/pkg/service.py"];
    assert_eq!(diags.len(), 2);
    assert_eq!(diags[0].code, "F401");
    assert_eq!(diags[0].row, 3);
    assert_eq!(diags[0].column, 8);
    assert!(diags[0].fixable);
    assert_eq!(
        diags[0].fix_message.as_deref(),
        Some("Remove unused import: `os`")
    );
    assert_eq!(diags[1].code, "F821");
    assert!(!diags[1].fixable);
}

#[test]
fn parses_vitest_jest_json_and_node_tap_test_outputs() {
    let mut known = BTreeMap::new();
    known.insert(
        "src/__tests__/Button.test.tsx".to_string(),
        "hash_btn".to_string(),
    );
    let vitest_json = br#"{
  "numTotalTests": 3,
  "testResults": [
{
  "name": "/repo/src/__tests__/Button.test.tsx",
  "status": "failed",
  "startTime": 1000,
  "endTime": 1045,
  "assertionResults": [
    {
      "title": "renders primary button",
      "fullName": "Button suite renders primary button",
      "status": "passed",
      "duration": 12.4,
      "failureMessages": []
    },
    {
      "title": "fires onClick handler",
      "fullName": "Button suite fires onClick handler",
      "status": "failed",
      "duration": 8.1,
      "failureMessages": ["AssertionError: expected 0 to be 1"]
    },
    {
      "title": "supports dark theme",
      "fullName": "Button suite supports dark theme",
      "status": "todo",
      "duration": 0.0,
      "failureMessages": []
    }
  ]
}
  ]
}"#;
    let parsed = parse_vitest_jest_json_output(vitest_json, &known);
    let st = &parsed["src/__tests__/Button.test.tsx"];
    assert_eq!(st.passed, 1);
    assert_eq!(st.failed, 1);
    assert_eq!(st.skipped, 1);
    assert_eq!(
        st.failed_nodeids,
        vec!["src/__tests__/Button.test.tsx::fires onClick handler".to_string()]
    );
    assert_eq!(
        st.node_results["src/__tests__/Button.test.tsx::renders primary button"].outcome,
        TestOutcome::Passed
    );
    assert_eq!(
        st.node_results
            ["src/__tests__/Button.test.tsx::Button suite renders primary button"]
            .outcome,
        TestOutcome::Passed
    );

    let tap_out = r#"
TAP version 13
# Subtest: formats instant_cache_hit output
ok 1 - formats instant_cache_hit output
# Subtest: handles missing root
not ok 2 - handles missing root
# Subtest: skipped browser check
ok 3 - skipped browser check # SKIP no display
1..3
"#;
    let tap_stats =
        parse_node_test_output(tap_out, "vscode-extension/test/nativeTools.test.ts", 30, false);
    assert_eq!(tap_stats.passed, 1);
    assert_eq!(tap_stats.failed, 1);
    assert_eq!(tap_stats.skipped, 1);
    assert_eq!(
        tap_stats.failed_nodeids,
        vec!["vscode-extension/test/nativeTools.test.ts::handles missing root".to_string()]
    );
}

#[test]
fn parses_eslint_json_and_node_jsonl_batch_outputs() {
    let eslint_json = br#"[
  {
"filePath": "/repo/vscode-extension/src/resultFormatter.ts",
"messages": [
  {
    "ruleId": "@typescript-eslint/no-unused-vars",
    "severity": 2,
    "message": "'unusedVal' is assigned a value but never used.",
    "line": 14,
    "column": 9,
    "fix": { "range": [100, 115], "text": "" }
  }
]
  }
]"#;
    let known_fe = vec!["vscode-extension/src/resultFormatter.ts".to_string()];
    let eslint_map =
        parse_eslint_json_output(eslint_json, Path::new("/repo"), &known_fe);
    let diags = &eslint_map["vscode-extension/src/resultFormatter.ts"];
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code, "@typescript-eslint/no-unused-vars");
    assert_eq!(diags[0].row, 14);
    assert_eq!(diags[0].column, 9);
    assert!(diags[0].fixable);

    let jsonl = r#"{"t":"test:pass","f":"/repo/vscode-extension/out/test/manifest.test.js","n":"manifest metadata valid","d":4.2}
{"t":"test:fail","f":"/repo/vscode-extension/out/test/nativeTools.test.js","n":"formats status","d":1.8}
{"t":"test:pass","f":"/repo/vscode-extension/out/test/nativeTools.test.js","n":"skipped check","d":0.1,"s":true}
"#;
    let mut runnable_to_src = BTreeMap::new();
    runnable_to_src.insert(
        "vscode-extension/out/test/manifest.test.js".to_string(),
        "vscode-extension/test/manifest.test.ts".to_string(),
    );
    runnable_to_src.insert(
        "vscode-extension/out/test/nativeTools.test.js".to_string(),
        "vscode-extension/test/nativeTools.test.ts".to_string(),
    );
    let mut known = BTreeMap::new();
    known.insert(
        "vscode-extension/test/manifest.test.ts".to_string(),
        "h1".to_string(),
    );
    known.insert(
        "vscode-extension/test/nativeTools.test.ts".to_string(),
        "h2".to_string(),
    );
    let batch_stats = parse_node_jsonl_batch_output(jsonl, &runnable_to_src, &known);
    assert_eq!(
        batch_stats["vscode-extension/test/manifest.test.ts"].passed,
        1
    );
    assert_eq!(
        batch_stats["vscode-extension/test/nativeTools.test.ts"].failed,
        1
    );
    assert_eq!(
        batch_stats["vscode-extension/test/nativeTools.test.ts"].skipped,
        1
    );
    assert_eq!(
        batch_stats["vscode-extension/test/nativeTools.test.ts"].failed_nodeids,
        vec!["vscode-extension/test/nativeTools.test.ts::formats status".to_string()]
    );
}

#[test]
fn parses_clippy_structured_failures_and_junit_sarif_reports() {
    let clippy_ndjson = br#"{"reason":"compiler-message","message":{"code":{"code":"clippy::needless_return"},"level":"warning","message":"unneeded `return` statement","spans":[{"file_name":"src/lib.rs","is_primary":true,"line_start":12,"column_start":5}],"children":[{"spans":[{"suggested_replacement":"x + 1"}]}]}}
"#;
    let known_rs = vec!["src/lib.rs".to_string()];
    let clippy_map = parse_clippy_json_output(clippy_ndjson, Path::new("/repo"), &known_rs);
    let rs_diags = &clippy_map["src/lib.rs"];
    assert_eq!(rs_diags.len(), 1);
    assert_eq!(rs_diags[0].code, "clippy::needless_return");
    assert_eq!(rs_diags[0].row, 12);
    assert!(rs_diags[0].fixable);

    let raw_tb = "node_modules/vitest/dist/index.js:100:1\nsrc/components/Card.tsx:27:5\nE   AssertionError: expected 41 to equal 42\n";
    let structured = extract_structured_failures(
        "tests/test_card.py",
        &["tests/test_card.py::test_val".to_string()],
        raw_tb,
    );
    assert_eq!(structured.len(), 1);
    assert_eq!(structured[0].file, "src/components/Card.tsx");
    assert_eq!(structured[0].line, 27);
    assert!(structured[0].message.contains("AssertionError"));
    assert_eq!(
        structured[0].user_frames,
        vec!["src/components/Card.tsx:27:5".to_string()]
    );

    let dummy_resp = TestRunResponse {
        root: PathBuf::from("/repo"),
        status: "failed".to_string(),
        mode: "hybrid_delta".to_string(),
        total_test_files: 1,
        cached_files_count: 0,
        joined_background_files_count: 0,
        executed_files_count: 1,
        untrackable_files_count: 0,
        passed: 0,
        failed: 1,
        skipped: 0,
        errors: 0,
        duration_ms: 25,
        saved_ms: 0,
        cached_files: Vec::new(),
        executed_files: vec![FileRunSummary {
            test_file: "tests/test_card.py".to_string(),
            dep_hash: "h1".to_string(),
            outcome: TestOutcome::Failed,
            source: "executed".to_string(),
            passed: 0,
            failed: 1,
            skipped: 0,
            errors: 0,
            duration_ms: 25,
            failed_nodeids: vec!["tests/test_card.py::test_val".to_string()],
        }],
        failed_nodeids: vec!["tests/test_card.py::test_val".to_string()],
        ruff_diagnostics: rs_diags.clone(),
        structured_failures: structured,
        suspected_culprit_files: vec!["src/components/Card.tsx".to_string()],
        untested_modified_files: Vec::new(),
        flaky_tests: Vec::new(),
        missing_prerequisites: Vec::new(),
        warnings_summary: Vec::new(),
        runner_exit_code: Some(1),
        stdout_summary: "=== FAILED ===".to_string(),
    };
    let junit = format_junit_xml_report(&dummy_resp);
    assert!(junit.contains("<testsuites"));
    assert!(junit.contains("tests/test_card.py::test_val"));
    let sarif = format_sarif_report(&dummy_resp);
    assert_eq!(sarif["version"].as_str(), Some("2.1.0"));
    assert_eq!(sarif["runs"][0]["results"].as_array().unwrap().len(), 2);
}

#[test]
fn normalizes_workspace_absolute_targets_and_compacts_passed_boilerplate() {
    let root = Path::new("/home/user/dev/test-context");
    assert_eq!(
        normalize_target_for_root(root, "/home/user/dev/test-context/src/daemon.rs"),
        "src/daemon.rs"
    );
    assert_eq!(
        normalize_target_for_root(
            root,
            "/home/user/dev/test-context/src/daemon.rs::daemon_hub_recovers"
        ),
        "src/daemon.rs::daemon_hub_recovers"
    );
    assert_eq!(
        normalize_target_for_root(root, "./src/ast_graph.rs"),
        "src/ast_graph.rs"
    );
    assert_eq!(
        normalize_target_for_root(
            root,
            "[daemon.rs](/home/user/dev/test-context/src/daemon.rs:42)"
        ),
        "src/daemon.rs"
    );
    assert_eq!(
        normalize_target_for_root(
            root,
            "`file:///home/user/dev/test-context/src/mcp.rs#L10-L25`"
        ),
        "src/mcp.rs"
    );
    assert_eq!(
        normalize_target_for_root(
            root,
            "\\\\wsl.localhost\\Ubuntu\\home\\user\\dev\\test-context\\tests\\integration_test.rs::test_case"
        ),
        "tests/integration_test.rs::test_case"
    );
    assert_eq!(
        normalize_target_for_root(root, "test-context/src/runner.rs:100:5"),
        "src/runner.rs"
    );

    let verbose_pass = concat!(
        "running 3 tests\n",
        "test a::test_one ... ok\n",
        "test a::test_two ... ok\n",
        "warning: DeprecationWarning: legacy call\n",
        "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\n",
        "Compiling sample v0.1.0 (/repo)\n",
        "    Finished `test` profile [unoptimized] target(s) in 0.42s\n",
        "     Running unittests src/lib.rs (target/debug/deps/sample-123)\n",
    );
    let compacted = compact_passed_delta_stdout(verbose_pass);
    assert_eq!(compacted, "warning: DeprecationWarning: legacy call");
}

#[test]
fn rust_unit_tests_are_background_eligible_and_main_bin_is_resolved() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"test-context\"\nversion = \"0.1.3\"\n\n[[bin]]\nname = \"tctx\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let (pkg, main_bin) = parse_cargo_package_and_main_bin(tmp.path());
    assert_eq!(pkg.as_deref(), Some("test-context"));
    assert_eq!(main_bin.as_deref(), Some("tctx"));

    let spec = Spec {
        root: tmp.path().to_path_buf(),
        scopes: Vec::new(),
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: Default::default(),
        allow_worktrees: false,
        managed_parent: None,
    };
    let mut graph = DependencyGraph::new();
    graph.insert_file_bytes(
        "src/calc.rs",
        b"#[cfg(test)]\nmod tests {\n    #[test]\n    fn test_ok() { assert_eq!(1, 1); }\n}\n",
    );
    graph.insert_file_bytes(
        "tests/int_test.rs",
        b"#[test]\nfn test_int() { assert_eq!(1, 1); }\n",
    );
    graph.recompute_edges();
    assert!(background_eligible(&spec, &graph, "src/calc.rs"));
    assert!(!background_eligible(&spec, &graph, "tests/int_test.rs"));
}

#[test]
fn non_python_workspace_with_helper_py_skips_eager_ruff_and_python_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let state_home = tmp.path().join("state");
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod tests { #[test] fn ok() { assert_eq!(super::add(1, 2), 3); } }\n",
    )
    .unwrap();
    // Helper script (not a test, no pytest.ini / conftest.py)
    std::fs::write(
        tmp.path().join("scripts/helper.py"),
        "import os\nprint('helper')\n",
    )
    .unwrap();

    let spec = Spec {
        root: tmp.path().to_path_buf(),
        scopes: vec![".".to_string()],
        globs: Vec::new(),
        excludes: vec!["state".to_string()],
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: crate::policy::MemoryPolicy {
            background_enabled: false,
            ..Default::default()
        },
        allow_worktrees: false,
        managed_parent: None,
    };
    let managed = ManagedRoot::load(spec).unwrap();
    let guard = managed.lock_state();
    assert!(
        !has_python_test_context(&guard.spec, &guard.graph),
        "standalone helper .py script without pytest tests/config should not trigger Python test context"
    );
    assert!(
        guard.last_py_env_check.is_none(),
        "Python runtime probe should be skipped on load when there is no Python test context"
    );
    assert!(
        guard.pending_ruff_files.is_empty(),
        "clean helper .py files should not be eagerly queued for ruff on load"
    );
    assert!(is_explicitly_non_python_target(
        &guard.spec.root,
        &guard.graph,
        "src/lib.rs"
    ));
    assert!(is_explicitly_non_python_target(
        &guard.spec.root,
        &guard.graph,
        "Cargo.toml"
    ));
    assert!(!is_explicitly_non_python_target(
        &guard.spec.root,
        &guard.graph,
        "scripts/helper.py"
    ));
    assert!(is_non_python_only_directory(
        &guard.spec.root,
        &guard.graph,
        "src"
    ));
    assert!(!is_non_python_only_directory(
        &guard.spec.root,
        &guard.graph,
        "scripts"
    ));
    drop(guard);
    let _ = state_home;
}

#[test]
fn probe_scope_and_lint_cache_invalidation_are_ecosystem_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::create_dir_all(tmp.path().join("web")).unwrap();
    std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"poly\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("src/lib.rs"),
        "pub fn v() -> i32 { 1 }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::v(), 1); } }\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("package.json"), "{\"name\":\"web\"}\n").unwrap();
    std::fs::write(tmp.path().join("web/app.ts"), "export const x = 1;\n").unwrap();
    std::fs::write(
        tmp.path().join("tests/test_py.py"),
        "def test_ok():\n    assert True\n",
    )
    .unwrap();

    let spec = Spec {
        root: tmp.path().to_path_buf(),
        scopes: vec![".".to_string()],
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: crate::policy::MemoryPolicy {
            background_enabled: false,
            ..Default::default()
        },
        allow_worktrees: false,
        managed_parent: None,
    };
    let managed = ManagedRoot::load(spec).unwrap();
    let mut guard = managed.lock_state();
    assert!(has_python_test_context(&guard.spec, &guard.graph));

    // Request-scoped probing only probes the targeted ecosystem.
    let rs_scope = ProbeScope::for_request(
        &guard.spec.root,
        &guard.graph,
        &["src/lib.rs".to_string()],
        None,
        None,
    );
    assert_eq!(
        rs_scope,
        ProbeScope {
            python: false,
            rust: true,
            frontend: false,
        }
    );
    let fe_scope = ProbeScope::for_request(
        &guard.spec.root,
        &guard.graph,
        &["web/app.ts".to_string()],
        None,
        None,
    );
    assert_eq!(
        fe_scope,
        ProbeScope {
            python: false,
            rust: false,
            frontend: true,
        }
    );
    let lang_scope = ProbeScope::for_request(
        &guard.spec.root,
        &guard.graph,
        &[],
        Some("rust"),
        None,
    );
    assert_eq!(lang_scope, ProbeScope::rust_only());

    // Seed lint cache entries for all three ecosystems and verify config invalidation is isolated.
    for path in ["src/lib.rs", "web/app.ts", "tests/test_py.py"] {
        guard.ruff_cache.insert(
            path.to_string(),
            RuffCacheEntry {
                sha256: "sha".to_string(),
                diagnostics: Vec::new(),
                access_tick: 1,
            },
        );
    }
    ManagedRoot::invalidate_ruff_for_changed_locked(&mut guard, &["Cargo.toml".to_string()]);
    assert!(!guard.ruff_cache.contains_key("src/lib.rs"));
    assert!(guard.ruff_cache.contains_key("web/app.ts"));
    assert!(guard.ruff_cache.contains_key("tests/test_py.py"));
    assert_eq!(guard.ruff_rs_config_gen, 1);
    assert_eq!(guard.ruff_py_config_gen, 0);
    assert_eq!(guard.ruff_fe_config_gen, 0);

    ManagedRoot::invalidate_ruff_for_changed_locked(&mut guard, &["tsconfig.json".to_string()]);
    assert!(!guard.ruff_cache.contains_key("web/app.ts"));
    assert!(guard.ruff_cache.contains_key("tests/test_py.py"));
    assert_eq!(guard.ruff_fe_config_gen, 1);
    assert_eq!(guard.ruff_py_config_gen, 0);

    ManagedRoot::invalidate_ruff_for_changed_locked(&mut guard, &["pyproject.toml".to_string()]);
    assert!(!guard.ruff_cache.contains_key("tests/test_py.py"));
    assert_eq!(guard.ruff_py_config_gen, 1);
}

#[test]
fn lint_and_runner_labels_match_active_ecosystem() {
    let mk = |file: &str, code: &str| RuffDiagnostic {
        file: file.to_string(),
        row: 1,
        column: 1,
        code: code.to_string(),
        message: "msg".to_string(),
        fixable: false,
        fix_message: None,
    };
    assert_eq!(
        orchestrator::lint_label_for_diagnostics(&[mk("src/lib.rs", "clippy::needless_return")]),
        "clippy"
    );
    assert_eq!(
        orchestrator::lint_label_for_diagnostics(&[mk("web/app.ts", "no-unused-vars")]),
        "eslint"
    );
    assert_eq!(
        orchestrator::lint_label_for_diagnostics(&[mk("web/app.ts", "lint/style/useConst")]),
        "biome"
    );
    assert_eq!(
        orchestrator::lint_label_for_diagnostics(&[mk("tests/test_a.py", "F401")]),
        "ruff"
    );
    assert_eq!(
        orchestrator::lint_label_for_diagnostics(&[
            mk("src/lib.rs", "clippy::needless_return"),
            mk("tests/test_a.py", "F401"),
        ]),
        "lint"
    );
    assert_eq!(
        orchestrator::runner_label_for_targets(&["src/lib.rs".to_string()]),
        "cargo test"
    );
    assert_eq!(
        orchestrator::runner_label_for_targets(&["web/app.test.ts".to_string()]),
        "frontend tests"
    );
    assert_eq!(
        orchestrator::runner_label_for_targets(&["tests/test_a.py".to_string()]),
        "pytest"
    );
    assert_eq!(
        orchestrator::runner_label_for_targets(&[
            "src/lib.rs".to_string(),
            "tests/test_a.py".to_string()
        ]),
        "tests"
    );
    assert!(orchestrator::same_lint_ecosystem("src/lib.rs", "src/helper.rs"));
    assert!(!orchestrator::same_lint_ecosystem(
        "src/lib.rs",
        "src/zygote/zygote_worker.py"
    ));
    assert!(!orchestrator::same_lint_ecosystem("web/app.test.ts", "api/views.py"));
    assert!(orchestrator::same_lint_ecosystem("tests/test_a.py", "src/a.py"));
}

#[test]
fn status_and_activity_metadata_remain_non_blocking_when_state_is_held() {
    let (_tmp, root) = watcher_fixture(64);
    let initial = root.status();
    assert_eq!(initial["state_busy"], serde_json::json!(false));
    assert!(initial["adaptive"]["pressure_level"].is_string());
    assert!(initial["adaptive"]["fg_cargo_jobs"].as_u64().unwrap_or(0) >= 1);

    let _held = root.lock_state();
    // All daemon/maintenance metadata probes AND status snapshot fallback must return immediately
    // without deadlocking even while the state mutex is held by a heavy operation.
    let _idle = root.last_activity_elapsed();
    let _files = root.indexed_file_count();
    let _evictable = root.is_evictable();
    let busy_status = root.status();
    assert_eq!(busy_status["state_busy"], serde_json::json!(true));
    assert!(busy_status["adaptive"]["pressure_level"].is_string());
    drop(_held);
    root.shutdown();
}

#[test]
fn junit_xml_unescapes_numeric_entities_and_clamps_non_finite_durations() {
    assert_eq!(
        unescape_xml_entities("a &lt; b &amp; &#65; &#x42; &quot;ok&quot;"),
        "a < b & A B \"ok\""
    );
    let mut known = BTreeMap::new();
    known.insert("tests/test_sample.py".to_string(), "h".to_string());
    let xml = r#"<testsuite><testcase file="tests/test_sample.py" classname="tests.test_sample" name="test_inf" time="NaN" /><testcase file="tests/test_sample.py" classname="tests.test_sample" name="test_big" time="999999999" /></testsuite>"#;
    let parsed = parse_junit_xml_per_file(xml, &known);
    let stats = parsed.get("tests/test_sample.py").expect("parsed file stats");
    assert_eq!(stats.passed, 2);
    assert!(stats.duration_ms <= 86_400_000);

    // Round 4: linter boundary-safe suffix resolution rejects partial-segment & ambiguous matches.
    let ws = tempfile::tempdir().unwrap();
    let known_files = vec![
        "pkg/foo_bar.py".to_string(),
        "a/mod.py".to_string(),
        "packages/longer_dir/mod.py".to_string(),
    ];
    let ruff_json = br#"[
        {"filename": "bar.py", "code": "F401", "message": "unused", "location": {"row": 1, "column": 1}},
        {"filename": "mod.py", "code": "F401", "message": "ambiguous", "location": {"row": 2, "column": 1}}
    ]"#;
    let parsed_ruff = parse_ruff_json_output(ruff_json, ws.path(), &known_files);
    assert!(
        !parsed_ruff.contains_key("pkg/foo_bar.py"),
        "partial basename suffix must never collide with foo_bar.py"
    );
    assert!(
        !parsed_ruff.contains_key("a/mod.py") && !parsed_ruff.contains_key("packages/longer_dir/mod.py"),
        "ambiguous multi-root suffix of unequal full path lengths must not silently bind to the longer path"
    );

    // Round 5: demux_cargo_lib_output indexed attribution + reporting bounds + Vitest/Jest huge message cap.
    let lib_files = vec![
        "src/lib.rs".to_string(),
        "src/engine/mod.rs".to_string(),
        "src/engine/parser.rs".to_string(),
    ];
    let cargo_out = "test engine::parser::tests::t1 ... ok\ntest engine::tests::t2 ... ok\ntest root_t3 ... FAILED\n";
    let demuxed = demux_cargo_lib_output(cargo_out, &lib_files, 30, false);
    assert_eq!(demuxed["src/engine/parser.rs"].passed, 1);
    assert_eq!(demuxed["src/engine/mod.rs"].passed, 1);
    assert_eq!(demuxed["src/lib.rs"].failed, 1);

    let many_ids: Vec<String> = (0..120).map(|i| format!("tests/t.py::test_{i}")).collect();
    let structured = extract_structured_failures("tests/t.py", &many_ids, &format!("src/app.py:10: {}\n", "x".repeat(600)));
    assert_eq!(structured.len(), 64);
    assert!(structured[0].user_frames[0].len() <= 260);

    let mut fe_known = BTreeMap::new();
    fe_known.insert("src/a.test.ts".to_string(), "h".to_string());
    let huge_msg = "M".repeat(5000);
    let fe_json = serde_json::json!({
        "testResults": [{
            "name": "src/a.test.ts",
            "status": "failed",
            "assertionResults": [{
                "title": "boom",
                "fullName": "suite boom",
                "status": "failed",
                "duration": 1e30,
                "failureMessages": [huge_msg, huge_msg]
            }]
        }]
    });
    let fe_stats = parse_vitest_jest_json_output(fe_json.to_string().as_bytes(), &fe_known);
    let a_stats = &fe_stats["src/a.test.ts"];
    assert_eq!(a_stats.failed, 1);
    assert!(a_stats.duration_ms <= 86_400_000);
    assert!(a_stats.node_results["src/a.test.ts::boom"].output_snippet.len() <= 2048);

    // Round 6: skip_rust_raw_string 255-hash limit, split_pytest_shlex token cap + fail-closed flag,
    // and clean_path_or_target NUL/embedded-newline rejection while trimming trailing newline.
    let too_many_hashes = format!("r{}\"x\"{}", "#".repeat(300), "#".repeat(300));
    assert!(cargo_mods::skip_rust_raw_string(too_many_hashes.as_bytes(), 0).is_none());
    let huge_addopts = "a ".repeat(6000);
    let (toks, truncated) = exec_pytest_probe::split_pytest_shlex_checked(&huge_addopts);
    assert_eq!(toks.len(), 4096);
    assert!(truncated);
    assert_eq!(clean_path_or_target("tests/a.py\0evil"), "");
    assert_eq!(clean_path_or_target("tests/a.py\nevil"), "");
    assert_eq!(clean_path_or_target("tests/a.py\n"), "tests/a.py");
}

#[test]
fn cargo_error_excerpt_custom_path_demux_and_large_mod_tree_index() {
    // 1. Error excerpt skips leading Compiling/warning noise and preserves real error[E...] lines.
    let noisy = format!(
        "{}\nwarning: profiles for the non root package will be ignored\nerror[E0308]: mismatched types\n  --> src/lib.rs:42:5\n   |\n42 |     \"bad\"\n   |     ^^^^^ expected `i32`, found `&str`\nerror: could not compile `demo` (lib test)\n",
        "   Compiling dep_crate v0.1.0\n".repeat(40)
    );
    let excerpt = cargo_output::extract_cargo_error_excerpt(&noisy, 512);
    assert!(
        excerpt.contains("error[E0308]: mismatched types"),
        "expected compiler error to be preserved: {excerpt}"
    );
    assert!(
        !excerpt.starts_with("   Compiling dep_crate"),
        "leading Compiling lines should be skipped: {excerpt}"
    );

    // 2. Custom `#[path]` prefix-aware demuxing attributes renamed module tests accurately.
    let custom_pairs = vec![
        ("src/real_impl.rs".to_string(), "aliased::".to_string()),
        ("src/other.rs".to_string(), "other::".to_string()),
    ];
    let custom_out = "test aliased::tests::works ... ok\ntest other::tests::also_ok ... ok\n";
    let custom_demux =
        cargo_output::demux_cargo_lib_output_with_prefixes(custom_out, &custom_pairs, 20, true);
    assert_eq!(custom_demux["src/real_impl.rs"].passed, 1);
    assert_eq!(custom_demux["src/other.rs"].passed, 1);
    assert!(
        custom_demux["src/real_impl.rs"]
            .node_results
            .contains_key("src/real_impl.rs::aliased::tests::works")
    );

    // 3. Large crate (>256 modules) + `#[path]` resolves cleanly in both CrateModTreeCache and
    //    resolve_rust_file_mod_prefixes without hitting the old 256-module ceiling.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"big_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let mut lib_rs = String::new();
    for i in 0..300 {
        lib_rs.push_str(&format!("pub mod m_{i};\n"));
        std::fs::write(
            tmp.path().join(format!("src/m_{i}.rs")),
            format!("#[test]\nfn t_{i}() {{ assert_eq!({i}, {i}); }}\n"),
        )
        .unwrap();
    }
    lib_rs.push_str("#[path = \"custom_target.rs\"]\npub mod renamed_mod;\n");
    std::fs::write(
        tmp.path().join("src/custom_target.rs"),
        "#[test]\nfn t_custom() { assert!(true); }\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("src/lib.rs"), &lib_rs).unwrap();

    let (pfxs, dyn_flag) =
        cargo_selectors::resolve_rust_file_mod_prefixes(tmp.path(), "src/lib.rs", "src/m_299.rs");
    assert!(!dyn_flag, "300-module crate must not trip traversal cap");
    assert_eq!(pfxs, vec![vec!["m_299".to_string()]]);

    let manifest = cargo_toml::parse_cargo_manifest_targets(tmp.path());
    let mut cache = cargo_mods::CrateModTreeCache::default();
    assert_eq!(
        cache.resolve_child_target_ownership(tmp.path(), &manifest, "src/m_299.rs", None),
        cargo_mods::RustTargetChildOwnership::UniqueLib("m_299::".to_string())
    );
    assert_eq!(
        cache.resolve_child_target_ownership(tmp.path(), &manifest, "src/custom_target.rs", None),
        cargo_mods::RustTargetChildOwnership::UniqueLib("renamed_mod::".to_string())
    );
    assert_eq!(
        cache.resolve_child_target_ownership(tmp.path(), &manifest, "src/unmounted.rs", None),
        cargo_mods::RustTargetChildOwnership::None
    );

    // 4. Canonical Rust build/feature arg cache key normalizes feature order and rejects harness flags.
    let key1 = orchestrator::canonical_cacheable_rust_args_key(&[
        "--features".to_string(),
        "b,a".to_string(),
        "--locked".to_string(),
    ]);
    let key2 = orchestrator::canonical_cacheable_rust_args_key(&[
        "-F".to_string(),
        "a".to_string(),
        "--features=b".to_string(),
    ]);
    assert_eq!(key1, key2);
    assert!(key1.as_deref().is_some_and(|k| k.contains("features=a,b")));
    assert_eq!(
        orchestrator::canonical_cacheable_rust_args_key(&[
            "--".to_string(),
            "--nocapture".to_string()
        ]),
        None
    );

    // 5. Directories carrying `CACHEDIR.TAG` (e.g. custom CARGO_TARGET_DIR pools) are auto-excluded.
    let ws_tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws_tmp.path().join("src")).unwrap();
    std::fs::write(ws_tmp.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    std::fs::create_dir_all(ws_tmp.path().join("pools/p0/debug/build/out")).unwrap();
    std::fs::write(
        ws_tmp.path().join("pools/p0/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(
        ws_tmp.path().join("pools/p0/debug/build/out/gen.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/x.rs\"));\n",
    )
    .unwrap();
    let ws = crate::workspace::Workspace::new(ws_tmp.path(), vec![], vec![]).unwrap();
    let inv = ws.files_limited(&crate::policy::MemoryPolicy::default()).unwrap();
    assert!(inv.files.iter().any(|p| p.ends_with("src/lib.rs")));
    assert!(
        !inv.files.iter().any(|p| p.to_string_lossy().contains("pools/p0")),
        "CACHEDIR.TAG build pool must be excluded from workspace inventory: {:?}",
        inv.files
    );
}

#[test]
fn clippy_target_scoping_selects_only_modified_cargo_targets() {
    let temp = tempfile::tempdir().unwrap();
    let crate_root = temp.path().join("pkg");
    std::fs::create_dir_all(crate_root.join("src/bin")).unwrap();
    std::fs::create_dir_all(crate_root.join("tests")).unwrap();
    std::fs::create_dir_all(crate_root.join("examples")).unwrap();
    std::fs::create_dir_all(crate_root.join("benches")).unwrap();
    std::fs::write(
        crate_root.join("Cargo.toml"),
        r#"[package]
name = "sample_pkg"
version = "0.1.0"
edition = "2021"

[features]
gpu = []

[[bin]]
name = "gpu_worker"
path = "src/bin/gpu_worker.rs"
required-features = ["gpu"]
"#,
    )
    .unwrap();
    std::fs::write(crate_root.join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::write(crate_root.join("src/lib.rs"), "pub mod helper;\n").unwrap();
    std::fs::write(crate_root.join("src/helper.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    std::fs::write(crate_root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(crate_root.join("src/bin/tool_a.rs"), "fn main() {}\n").unwrap();
    std::fs::write(crate_root.join("src/bin/tool_b.rs"), "fn main() {}\n").unwrap();
    std::fs::write(crate_root.join("src/bin/gpu_worker.rs"), "fn main() {}\n").unwrap();
    std::fs::write(crate_root.join("tests/integ_a.rs"), "#[test] fn a() {}\n").unwrap();
    std::fs::write(crate_root.join("tests/integ_b.rs"), "#[test] fn b() {}\n").unwrap();
    std::fs::write(crate_root.join("examples/demo.rs"), "fn main() {}\n").unwrap();
    std::fs::write(crate_root.join("benches/perf.rs"), "fn main() {}\n").unwrap();

    // Library submodule -> `--lib` ONLY (never `--all-targets` or sibling bins/tests).
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/src/helper.rs".to_string()],
        ),
        Some(vec!["--lib".to_string()])
    );
    // Single binary -> `--bin tool_a` ONLY.
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/src/bin/tool_a.rs".to_string()],
        ),
        Some(vec!["--bin".to_string(), "tool_a".to_string()])
    );
    // Single integration test -> `--test integ_a` ONLY.
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/tests/integ_a.rs".to_string()],
        ),
        Some(vec!["--test".to_string(), "integ_a".to_string()])
    );
    // Single example -> `--example demo` ONLY.
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/examples/demo.rs".to_string()],
        ),
        Some(vec!["--example".to_string(), "demo".to_string()])
    );
    // Single bench -> `--bench perf` ONLY.
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/benches/perf.rs".to_string()],
        ),
        Some(vec!["--bench".to_string(), "perf".to_string()])
    );
    // `build.rs` -> minimal single target (`--lib`), never `--all-targets`.
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/build.rs".to_string()],
        ),
        Some(vec!["--lib".to_string()])
    );
    // Feature-gated binary whose required-features are not in defaults -> safely skipped (`None`).
    assert_eq!(
        linters::resolve_clippy_target_args_for_files(
            &crate_root,
            "pkg",
            &["pkg/src/bin/gpu_worker.rs".to_string()],
        ),
        None
    );
}

#[test]
fn workspace_exclude_prefix_glob_and_default_members_resolution() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
resolver = "2"
members = ["crates/*", "services/api"]
default-members = ["crates/core"]
exclude = ["workspaces", "tools/*"]
"#,
    )
    .unwrap();
    for (rel, extra_toml) in [
        ("crates/core", ""),
        ("crates/extra", ""),
        ("crates/sub_ws", "\n[workspace]\n"),
        ("services/api", ""),
        ("workspaces/nested_crate", ""),
        ("tools/standalone", ""),
    ] {
        let dir = root.join(rel);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let pkg_name = rel.replace('/', "_");
        std::fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra_toml}"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    }

    assert!(cargo_toml::crate_is_root_workspace_member(root, "crates/core"));
    assert!(cargo_toml::crate_is_root_workspace_member(root, "services/api"));
    // Directory-prefix exclude (`"workspaces"` excludes `"workspaces/nested_crate"`).
    assert!(!cargo_toml::crate_is_root_workspace_member(
        root,
        "workspaces/nested_crate"
    ));
    // Glob exclude (`"tools/*"` excludes `"tools/standalone"`).
    assert!(!cargo_toml::crate_is_root_workspace_member(
        root,
        "tools/standalone"
    ));
    // Nested independent `[workspace]` is not a member of the root workspace.
    assert!(!cargo_toml::crate_is_root_workspace_member(
        root,
        "crates/sub_ws"
    ));

    assert!(cargo_toml::has_enclosing_cargo_workspace(&root.join("crates/core")));
    assert!(!cargo_toml::has_enclosing_cargo_workspace(
        &root.join("workspaces/nested_crate")
    ));
    assert!(!cargo_toml::has_enclosing_cargo_workspace(
        &root.join("tools/standalone")
    ));

    // Empty invocation targets honor `default-members` instead of widening to all workspace crates,
    // and never include excluded crates in root workspace unified selection.
    let default_selected = cargo_features::requested_workspace_crate_dirs(root, &[], &[]);
    assert_eq!(default_selected, vec!["crates/core".to_string()]);
    let with_excluded_file = cargo_features::requested_workspace_crate_dirs(
        root,
        &[],
        &["workspaces/nested_crate/src/lib.rs".to_string()],
    );
    assert_eq!(with_excluded_file, vec!["crates/core".to_string()]);
}

#[test]
fn workspace_unified_features_avoids_false_positives_on_uniform_workspace_deps() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
resolver = "2"
members = ["crates/core", "crates/app"]

[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("crates/core/src")).unwrap();
    std::fs::create_dir_all(root.join("crates/app/src")).unwrap();
    std::fs::write(
        root.join("crates/core/Cargo.toml"),
        r#"[package]
name = "core_pkg"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = { workspace = true }
uuid = { version = "1", features = ["v4"] }
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("crates/app/Cargo.toml"),
        r#"[package]
name = "app_pkg"
version = "0.1.0"
edition = "2021"

[dependencies]
core_pkg = { path = "../core" }
serde = { workspace = true }
"#,
    )
    .unwrap();
    let bases = vec!["crates/core".to_string(), "crates/app".to_string()];

    // Uniform `serde.workspace = true` + single-crate `uuid` + plain inter-crate path dep:
    // split `-p` runs produce identical features, so unified workspace rebuild is NOT required.
    assert!(!workspace_needs_unified_cargo_features(root, &bases, &[]));

    // Explicit CLI feature flag still requires unified workspace resolution.
    assert!(workspace_needs_unified_cargo_features(
        root,
        &bases,
        &["--features".to_string(), "extra".to_string()],
    ));

    // Shared dependency with a local feature override in one crate requires unified resolution.
    std::fs::write(
        root.join("crates/app/Cargo.toml"),
        r#"[package]
name = "app_pkg"
version = "0.1.0"
edition = "2021"

[dependencies]
core_pkg = { path = "../core" }
serde = { workspace = true, features = ["rc"] }
"#,
    )
    .unwrap();
    assert!(workspace_needs_unified_cargo_features(root, &bases, &[]));

    // Inter-package dependency enabling a feature on the target workspace crate requires unified resolution.
    std::fs::write(
        root.join("crates/app/Cargo.toml"),
        r#"[package]
name = "app_pkg"
version = "0.1.0"
edition = "2021"

[dependencies]
core_pkg = { path = "../core", features = ["extra"] }
serde = { workspace = true }
"#,
    )
    .unwrap();
    assert!(workspace_needs_unified_cargo_features(root, &bases, &[]));
}

#[test]
fn subcrate_cargo_toml_invalidation_preserves_unrelated_crate_clippy_cache() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("ws");
    std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
    std::fs::create_dir_all(root.join("crates/b/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/a\", \"crates/b\"]\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/a/Cargo.toml"),
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/b/Cargo.toml"),
        "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("crates/a/src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(root.join("crates/b/src/lib.rs"), "pub fn b() {}\n").unwrap();

    let managed = ManagedRoot::load(Spec {
        root: root.clone(),
        scopes: Vec::new(),
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: crate::policy::MemoryPolicy {
            background_enabled: false,
            ..Default::default()
        },
        allow_worktrees: false,
        managed_parent: None,
    })
    .unwrap();

    {
        let mut guard = managed.lock_state();
        guard.ruff_cache.insert(
            "crates/a/src/lib.rs".to_string(),
            RuffCacheEntry {
                sha256: "sha_a".to_string(),
                diagnostics: Vec::new(),
                access_tick: 1,
            },
        );
        guard.ruff_cache.insert(
            "crates/b/src/lib.rs".to_string(),
            RuffCacheEntry {
                sha256: "sha_b".to_string(),
                diagnostics: Vec::new(),
                access_tick: 2,
            },
        );
        ManagedRoot::invalidate_ruff_for_changed_locked(
            &mut guard,
            &["crates/a/Cargo.toml".to_string()],
        );
        assert!(
            !guard.ruff_cache.contains_key("crates/a/src/lib.rs"),
            "subcrate Cargo.toml edit must invalidate that crate's clippy cache"
        );
        assert!(
            guard.ruff_cache.contains_key("crates/b/src/lib.rs"),
            "subcrate Cargo.toml edit must NOT wipe unrelated sibling crate's clippy cache"
        );
        // Root workspace Cargo.toml change still invalidates all Rust clippy caches.
        ManagedRoot::invalidate_ruff_for_changed_locked(&mut guard, &["Cargo.toml".to_string()]);
        assert!(!guard.ruff_cache.contains_key("crates/b/src/lib.rs"));
    }
    managed.shutdown();
}

#[test]
fn crate_fingerprint_and_resource_keys_isolate_unrelated_and_excluded_crates() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("ws");
    std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
    std::fs::create_dir_all(root.join("crates/b/src")).unwrap();
    std::fs::create_dir_all(root.join("tools/ext/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\ndefault-members = [\"crates/a\"]\nexclude = [\"crates/[0-9]*\", \"tools/ext\"]\n",
    )
    .unwrap();
    for (rel, name, body) in [
        ("crates/a", "crate_a", "#[test]\nfn ta() {}\n"),
        ("crates/b", "crate_b", "#[test]\nfn tb() {}\n"),
        ("tools/ext", "ext_tool", "#[test]\nfn te() {}\n"),
    ] {
        std::fs::write(
            root.join(rel).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(root.join(rel).join("src/lib.rs"), body).unwrap();
    }
    let ws = cargo_toml::parse_cargo_workspace_manifest(&root);
    assert!(ws.exclude.iter().any(|e| e == "tools/ext"));
    assert!(!cargo_toml::crate_is_root_workspace_member(&root, "tools/ext"));

    let managed = ManagedRoot::load(Spec {
        root: root.clone(),
        scopes: Vec::new(),
        globs: Vec::new(),
        excludes: Vec::new(),
        default_excludes: true,
        pytest_cmd: Vec::new(),
        policy: crate::policy::MemoryPolicy {
            background_enabled: false,
            ..Default::default()
        },
        allow_worktrees: false,
        managed_parent: None,
    })
    .unwrap();

    {
        let mut guard = managed.lock_state();
        let fp_a_before = ManagedRoot::snapshot_rust_crate_fingerprint(&guard, "crates/a");
        guard
            .graph
            .insert_file_bytes("crates/b/src/lib.rs", b"#[test]\nfn tb() { assert_eq!(1, 1); }\n");
        let fp_a_after = ManagedRoot::snapshot_rust_crate_fingerprint(&guard, "crates/a");
        assert_eq!(fp_a_before, fp_a_after);

        let member_keys = types::test_resource_keys(&guard.graph, "crates/a/src/lib.rs");
        let excluded_keys = types::test_resource_keys(&guard.graph, "tools/ext/src/lib.rs");
        assert!(member_keys.contains("cargo_build"));
        assert!(excluded_keys.contains("cargo_build:tools/ext"));
        assert!(!excluded_keys.contains("cargo_build"));

        guard.rs_env_uncacheable = true;
        assert!(!ManagedRoot::is_test_cacheable_in_graph(
            &guard,
            "crates/a/src/lib.rs"
        ));
        guard.rs_env_uncacheable = false;
    }
    managed.shutdown();
}

#[test]
fn unified_features_parses_inline_tables_and_default_feature_activations() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/my-features\", \"crates/consumer\"]\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("crates/my-features/src")).unwrap();
    std::fs::create_dir_all(root.join("crates/consumer/src")).unwrap();
    std::fs::write(
        root.join("crates/my-features/Cargo.toml"),
        "[package]\nname = \"my-features\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nopt = []\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/consumer/Cargo.toml"),
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmy_features = { package = \"my-features\", path = \"../my-features\" }\n",
    )
    .unwrap();
    let bases = vec!["crates/my-features".to_string(), "crates/consumer".to_string()];
    assert!(!workspace_needs_unified_cargo_features(root, &bases, &[]));

    std::fs::write(
        root.join("crates/consumer/Cargo.toml"),
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\ndefault = [\"my_features/opt\"]\n\n[dependencies]\nmy_features = { package = \"my-features\", path = \"../my-features\" }\n",
    )
    .unwrap();
    assert!(workspace_needs_unified_cargo_features(root, &bases, &[]));
}

#[test]
fn nested_independent_workspace_ignores_outer_cargo_toml_and_lock() {
    let mut graph = crate::ast_graph::DependencyGraph::new();
    graph.insert_file_bytes(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"sub_ws\"]\n",
    );
    graph.insert_file_bytes("Cargo.lock", b"version = 3\n");
    graph.insert_file_bytes(
        "crates/a/Cargo.toml",
        b"[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    graph.insert_file_bytes("crates/a/src/lib.rs", b"#[test]\nfn ta() {}\n");
    graph.insert_file_bytes("sub_ws/Cargo.toml", b"[workspace]\nmembers = [\"pkg\"]\n");
    graph.insert_file_bytes(
        "sub_ws/pkg/Cargo.toml",
        b"[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    graph.insert_file_bytes("sub_ws/pkg/src/lib.rs", b"#[test]\nfn tp() {}\n");
    graph.recompute_edges();

    assert!(graph.is_config_relevant_to_test_ids("Cargo.toml", "crates/a/src/lib.rs", &[]));
    assert!(!graph.is_config_relevant_to_test_ids("Cargo.toml", "sub_ws/pkg/src/lib.rs", &[]));
    assert!(!graph.is_config_relevant_to_test_ids("Cargo.lock", "sub_ws/pkg/src/lib.rs", &[]));
}
