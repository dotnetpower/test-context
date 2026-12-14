use super::*;

impl ManagedRoot {
    pub fn load(spec: Spec) -> Result<Arc<Self>> {
        // Capture `.gitignore` stamp BEFORE constructing `Workspace` so any edit between
        // matcher construction and watcher startup is detected and reconciled post-watch.
        let initial_gitignore_stamp = file_stamp(&spec.root.join(".gitignore"));
        let workspace = spec.workspace()?;
        let bg_enabled = spec.policy.background_enabled;
        let (graph_res, cache, dirty) = std::thread::scope(|scope| {
            let ws_ref = &workspace;
            let pol_ref = &spec.policy;
            let spec_ref = &spec;
            let graph_handle = scope.spawn(move || DependencyGraph::build_unindexed(ws_ref, pol_ref));
            let cache_handle = scope.spawn(move || {
                RootCache::load_or_new_with_limits(
                    &ws_ref.root,
                    pol_ref.max_cached_results,
                    pol_ref.max_cache_bytes,
                )
            });
            let dirty_handle = scope.spawn(move || {
                if bg_enabled {
                    git_dirty_files(&ws_ref.root).unwrap_or_default()
                } else {
                    Vec::new()
                }
            });
            let py_handle = scope.spawn(move || {
                // Only speculatively pre-warm Python runtime identity before graph discovery when
                // explicit pytest configuration is present; avoids spawning `python3` in non-Python
                // repos that merely have a `pyproject.toml` or helper `.py` scripts.
                let maybe_has_py = !spec_ref.pytest_cmd.is_empty()
                    || ws_ref.root.join("pytest.ini").is_file()
                    || ws_ref.root.join("conftest.py").is_file();
                if maybe_has_py {
                    let _ = python_runtime_identity(spec_ref);
                }
            });
            let _ = py_handle.join();
            (
                graph_handle
                    .join()
                    .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
                        invalid("parallel AST build panicked").into()
                    })
                    .and_then(|res| res),
                cache_handle
                    .join()
                    .unwrap_or_else(|_| RootCache::new(workspace.root.clone())),
                dirty_handle.join().unwrap_or_default(),
            )
        });
        let mut graph = graph_res?;
        for record in cache.latest_by_file.values() {
            let _ = graph.apply_runtime_dependencies(
                &workspace,
                &spec.policy,
                &record.test_file,
                &record.dynamic_dependencies,
            );
        }
        let next_environment_hash = environment_fingerprint_for_graph(&spec, &graph);
        let next_non_python_environment_hash =
            non_python_environment_fingerprint_for_graph(&spec, Some(&graph));
        let next_frontend_environment_hash =
            frontend_environment_fingerprint_for_graph(&spec, Some(&graph));
        let environment_changed = graph.environment_hash != next_environment_hash
            || graph.non_python_environment_hash != next_non_python_environment_hash
            || graph.frontend_environment_hash != next_frontend_environment_hash;
        graph.apply_all_environment_hashes(
            next_environment_hash,
            next_non_python_environment_hash,
            next_frontend_environment_hash,
        );
        let save_snapshot = environment_changed || !graph.has_persisted_edges();
        graph.recompute_edges_or_reuse_persisted();
        let ast_save_handle = if save_snapshot {
            let root_for_snap = workspace.root.clone();
            let graph_for_snap = graph.clone();
            std::thread::Builder::new()
                .name("tctx-ast-save".to_string())
                .spawn(move || {
                    crate::ast_graph::save_persisted_ast_snapshot(&root_for_snap, &graph_for_snap);
                })
                .ok()
        } else {
            None
        };

        // Queue background execution and pre-flight lint ONLY for dirty git files so loading a
        // workspace never runs `ruff` or tests on untouched Python files during non-Python work.
        let mut pending_queue = VecDeque::new();
        let mut pending_ruff_files = BTreeSet::new();
        if spec.policy.background_enabled {
            let pause_rust_bg = rust_background_paused();
            let dirty = expand_dirty_paths_for_graph(&graph, &dirty);
            for f in &dirty {
                let norm = f.trim().trim_start_matches("./").replace('\\', "/");
                if (norm.ends_with(".py")
                    || (!pause_rust_bg && norm.ends_with(".rs"))
                    || crate::ast_graph::is_frontend_source_path(&norm))
                    && graph.files.contains_key(&norm)
                {
                    pending_ruff_files.insert(norm);
                }
            }
            if !dirty.is_empty() {
                let mut queued_set: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for item in graph.affected_tests(&dirty) {
                    if cache
                        .get_matching(&item.test_file, &item.dep_hash)
                        .is_none()
                        && background_eligible_from_parts(&spec, &graph, &cache, &item.test_file)
                        && queued_set.insert(item.test_file.clone())
                    {
                        pending_queue.push_back(item.test_file);
                    }
                }
            }
        }

        let mut watch_dirs =
            workspace.watch_directories_for(graph.files.keys().map(Path::new), &spec.policy)?;
        // Prioritize dependency-critical Go embed/cgo directories BEFORE filling remaining
        // `max_watch_dirs` capacity with empty ordinary directories; fail closed via
        // `required_watches_incomplete` if any required embed/cgo directory cannot be watched.
        let mut watch_set: BTreeSet<PathBuf> = watch_dirs.iter().cloned().collect();
        let mut unwatched_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for rel_dir in &graph.required_watch_dirs {
            let full_dir = workspace.root.join(rel_dir);
            if full_dir.is_dir() && !watch_set.contains(&full_dir) {
                if watch_set.len() >= spec.policy.max_watch_dirs {
                    unwatched_dirs.insert(full_dir);
                } else if watch_set.insert(full_dir.clone()) {
                    watch_dirs.push(full_dir);
                }
            }
        }
        // Also watch configured pytest `testpaths` directories (including empty hidden testpaths
        // like `.hidden/tests` and their existing ancestors).
        for tp_dir in collect_testpath_watch_dirs(&workspace.root, &graph.testpaths, &spec.policy) {
            if !watch_set.contains(&tp_dir) {
                if watch_set.len() >= spec.policy.max_watch_dirs {
                    unwatched_dirs.insert(tp_dir);
                } else if watch_set.insert(tp_dir.clone()) {
                    watch_dirs.push(tp_dir);
                }
            }
        }
        let (enum_dirs, dirs_truncated) = workspace.directories_limited_checked(&spec.policy);
        for dir in enum_dirs {
            if watch_set.contains(&dir) {
                continue;
            }
            if watch_set.len() >= spec.policy.max_watch_dirs {
                unwatched_dirs.insert(dir);
            } else if watch_set.insert(dir.clone()) {
                watch_dirs.push(dir);
            }
        }
        let required_watches_incomplete = !unwatched_dirs.is_empty() || dirs_truncated;
        let watched_dirs_set: BTreeSet<PathBuf> = watch_set;
        let watcher_filter_dirs = Arc::new(Mutex::new(watched_dirs_set.clone()));
        let watcher_filter_for_callback = Arc::clone(&watcher_filter_dirs);
        let has_raw_or_data_watches =
            Arc::new(AtomicBool::new(graph.has_raw_or_data_watch_directives()));
        let has_raw_or_data_watches_for_cb = Arc::clone(&has_raw_or_data_watches);
        let watcher_workspace = Arc::new(Mutex::new(workspace.clone()));
        let watcher_workspace_for_cb = Arc::clone(&watcher_workspace);
        let watcher_testpaths = Arc::new(Mutex::new(graph.testpaths.clone()));
        let watcher_testpaths_for_cb = Arc::clone(&watcher_testpaths);
        let watcher_required_dirs = Arc::new(Mutex::new(graph.required_watch_dirs.clone()));
        let watcher_required_dirs_for_cb = Arc::clone(&watcher_required_dirs);
        let watcher_pinned_files = Arc::new(Mutex::new(graph.pinned_embed_files.clone()));
        let watcher_pinned_files_for_cb = Arc::clone(&watcher_pinned_files);
        let watcher_referenced_dirs = Arc::new(Mutex::new(graph.referenced_data_dirs.clone()));
        let watcher_referenced_dirs_for_cb = Arc::clone(&watcher_referenced_dirs);
        let initial_indexed_files = graph.files.len();
        let initial_pending_len = pending_queue.len();
        let policy_max_load_ratio_percent = spec.policy.background_max_load_ratio_percent;
        let policy_bg_enabled = spec.policy.background_enabled;
        let policy_timeout_secs = spec.policy.pytest_timeout_secs;
        let initial_inventory_incomplete = graph.skipped_oversized_inventory;
        let initial_unreadable_files = graph.unreadable_inventory_files.clone();

        let has_rs_initial = graph.files.keys().any(|p| {
            p.ends_with(".rs") || p == "Cargo.toml" || p.ends_with("/Cargo.toml")
        });
        let has_fe_initial = graph
            .files
            .keys()
            .any(|p| crate::ast_graph::is_frontend_source_path(p));
        let has_py_initial = has_python_test_context(&spec, &graph);
        let had_external_cargo_cfg = has_rs_initial
            && (has_symlinked_cargo_config(&spec, Some(&graph))
                || !effective_external_cargo_configs(&spec).is_empty());
        let initial_fe_uncacheable =
            frontend_env_is_uncacheable(&spec, Some(&graph), Some(&workspace));
        let initial_py_uncacheable = python_env_is_uncacheable(&spec, &graph);
        let initial_rs_uncacheable = rust_env_is_uncacheable(&spec, Some(&graph));
        let init_now = Instant::now();
        let state = RootState {
            spec: spec.clone(),
            workspace,
            graph,
            cache,
            pending_queue,
            in_flight: BTreeSet::new(),
            watched_dirs: watched_dirs_set,
            background_running: false,
            last_background_error: None,
            last_watcher_error: None,
            background_resources: BTreeSet::new(),
            foreground_resources: BTreeMap::new(),
            background_runs_deferred_load: 0,
            last_safety_scan: init_now,
            generation: 1,
            watch_events_drained: 0,
            watcher_overflows_total: 0,
            background_batches: 0,
            last_environment_check: init_now,
            last_py_env_check: has_py_initial.then_some(init_now),
            last_rs_env_check: Some(init_now),
            last_fe_env_check: has_fe_initial.then_some(init_now),
            env_partition: None,
            had_external_cargo_cfg,
            prediction_enqueues: 0,
            ruff_cache: std::collections::HashMap::new(),
            ruff_cache_tick: 0,
            ruff_py_config_gen: 0,
            ruff_rs_config_gen: 0,
            ruff_fe_config_gen: 0,
            ruff_crate_generations: std::collections::HashMap::new(),
            clippy_target_cache: super::clippy_cache::ClippyTargetCache::default(),
            pending_ruff_files,
            required_watches_incomplete,
            unwatched_dirs,
            inventory_incomplete: initial_inventory_incomplete,
            unreadable_files: initial_unreadable_files,
            next_invalidation_seq: 0,
            invalidation_generation: 0,
            file_invalidation_generations: BTreeMap::new(),
            gitignore_stamp: initial_gitignore_stamp,
            fe_env_uncacheable: initial_fe_uncacheable,
            py_env_uncacheable: initial_py_uncacheable,
            rs_env_uncacheable: initial_rs_uncacheable,
            prewarm_attempted: BTreeMap::new(),
        };

        let (fs_tx, fs_rx) = sync_channel(4096);
        let fs_overflow = Arc::new(AtomicBool::new(false));
        let overflow_for_cb = Arc::clone(&fs_overflow);
        let fs_wake_pending = Arc::new(AtomicBool::new(false));
        let wake_for_cb = Arc::clone(&fs_wake_pending);
        let fs_last_event_unix_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let last_event_for_cb = Arc::clone(&fs_last_event_unix_ms);
        let init_now_ms = now_unix_ms();
        let window_start_for_cb = Arc::new(std::sync::atomic::AtomicU64::new(init_now_ms));
        let window_count_for_cb = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let fs_recent_events_per_sec = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let recent_eps_for_cb = Arc::clone(&fs_recent_events_per_sec);

        let arc = Arc::new({
            let zygote_manager = ZygoteManager::default();
            let bg_zygote_manager = ZygoteManager::default();
            let active_pgid = zygote_manager.active_handle();
            let bg_active_pgid = bg_zygote_manager.active_handle();
            Self {
                state: Mutex::new(state),
                cache_io_lock: Mutex::new(()),
                env_probe_lock: Mutex::new(()),
                condvar: Condvar::new(),
                stopped: AtomicBool::new(false),
                active_requests: std::sync::atomic::AtomicUsize::new(0),
                last_activity_unix_ms: std::sync::atomic::AtomicU64::new(init_now_ms),
                indexed_file_count_atomic: std::sync::atomic::AtomicUsize::new(initial_indexed_files),
                bg_running_atomic: AtomicBool::new(false),
                bg_pending_atomic: std::sync::atomic::AtomicUsize::new(initial_pending_len),
                bg_in_flight_atomic: std::sync::atomic::AtomicUsize::new(0),
                policy_max_load_ratio_percent,
                policy_bg_enabled,
                policy_timeout_secs,
                fs_events_rx: Mutex::new(fs_rx),
                fs_overflow,
                fs_wake_pending,
                fs_last_event_unix_ms,
                fs_recent_events_per_sec,
                has_raw_or_data_watches,
                watcher: Mutex::new(None),
                watcher_filter_dirs,
                watcher_workspace,
                watcher_testpaths,
                watcher_required_dirs,
                watcher_pinned_files,
                watcher_referenced_dirs,
                cached_status_snapshot: Mutex::new(None),
                background_worker: Mutex::new(None),
                ast_save_worker: Mutex::new(ast_save_handle),
                zygote: Mutex::new(zygote_manager),
                bg_zygote: Mutex::new(bg_zygote_manager),
                active_pgid,
                bg_active_pgid,
                active_pgids: Mutex::new(BTreeSet::new()),
                scoped_cancels: Mutex::new(ScopedCancelState::default()),
                cancel_requested: AtomicBool::new(false),
            }
        });
        let weak_for_watcher = Arc::downgrade(&arc);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let event = match res {
                Ok(event) => event,
                Err(_) => {
                    overflow_for_cb.store(true, Ordering::Release);
                    if !wake_for_cb.swap(true, Ordering::AcqRel)
                        && let Some(strong) = weak_for_watcher.upgrade()
                    {
                        strong.condvar.notify_all();
                    }
                    return;
                }
            };
            // Never let our own file reads or access-time updates trigger an inotify feedback storm
            if matches!(
                event.kind,
                notify::EventKind::Access(_)
                    | notify::EventKind::Modify(notify::event::ModifyKind::Metadata(
                        notify::event::MetadataKind::AccessTime
                    ))
            ) {
                return;
            }
            if !event.need_rescan()
                && !event.paths.is_empty()
                && event.paths.iter().all(|path| {
                    if watcher_filter_for_callback
                        .lock()
                        .map(|directories| directories.contains(path))
                        .unwrap_or(false)
                    {
                        return path.is_dir()
                            && !matches!(
                                event.kind,
                                notify::EventKind::Remove(_)
                                    | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                            );
                    }
                    if path.is_dir() {
                        return false;
                    }
                    enum PreCheck {
                        Ignore,
                        Admit,
                        CheckTestpaths(PathBuf),
                        CheckRequiredDirs {
                            rel_norm: String,
                            is_root_unexcluded: bool,
                            is_excluded: bool,
                        },
                    }
                    let pre_check = {
                        let ws_guard = watcher_workspace_for_cb
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        match path.strip_prefix(&ws_guard.root) {
                            Err(_) => PreCheck::Ignore,
                            Ok(relative) => {
                                if relative == Path::new(".gitignore") {
                                    PreCheck::Admit
                                } else if relative.components().any(|c| {
                                    matches!(
                                        c.as_os_str().to_str(),
                                        Some(".git" | ".hg" | ".svn")
                                    )
                                }) {
                                    PreCheck::Ignore
                                } else if ws_guard.is_permitted_rel(relative)
                                    || ws_guard.is_permitted_data_rel(relative)
                                {
                                    PreCheck::Admit
                                } else if relative.extension().and_then(|e| e.to_str()) == Some("py")
                                {
                                    PreCheck::CheckTestpaths(relative.to_path_buf())
                                } else if has_raw_or_data_watches_for_cb.load(Ordering::Acquire) {
                                    let rel_norm = normalize_rel_str(relative);
                                    let is_excluded = ws_guard.is_excluded_or_ignored_rel(relative);
                                    let is_root_unexcluded = relative
                                        .parent()
                                        .is_none_or(|p| p.as_os_str().is_empty())
                                        && !is_excluded;
                                    PreCheck::CheckRequiredDirs {
                                        rel_norm,
                                        is_root_unexcluded,
                                        is_excluded,
                                    }
                                } else {
                                    PreCheck::Ignore
                                }
                            }
                        }
                    };
                    match pre_check {
                        PreCheck::Admit => false,
                        PreCheck::Ignore => true,
                        PreCheck::CheckTestpaths(rel_buf) => {
                            let matched_tp = watcher_testpaths_for_cb.lock().ok().is_some_and(|tps| {
                                !tps.is_empty()
                                    && crate::ast_graph::path_matches_testpaths(
                                        &rel_buf.to_string_lossy().replace('\\', "/"),
                                        &tps,
                                    )
                            });
                            if matched_tp {
                                false
                            } else if has_raw_or_data_watches_for_cb.load(Ordering::Acquire) {
                                let rel_norm = normalize_rel_str(&rel_buf);
                                let in_required_dir = watcher_required_dirs_for_cb
                                    .lock()
                                    .ok()
                                    .is_some_and(|dirs| {
                                        dirs.iter().any(|d| {
                                            !d.is_empty()
                                                && (rel_norm == *d
                                                    || rel_norm.starts_with(&format!("{d}/")))
                                        })
                                    });
                                !in_required_dir
                            } else {
                                true
                            }
                        }
                        PreCheck::CheckRequiredDirs {
                            rel_norm,
                            is_root_unexcluded,
                            is_excluded,
                        } => {
                            if is_root_unexcluded {
                                return false;
                            }
                            if is_excluded {
                                let is_pinned = watcher_pinned_files_for_cb
                                    .lock()
                                    .ok()
                                    .is_some_and(|pins| pins.contains(&rel_norm));
                                if is_pinned {
                                    return false;
                                }
                                let in_ref_dir = watcher_referenced_dirs_for_cb
                                    .lock()
                                    .ok()
                                    .is_some_and(|dirs| {
                                        dirs.iter().any(|d| {
                                            !d.is_empty()
                                                && (rel_norm == *d
                                                    || (rel_norm.starts_with(d.as_str())
                                                        && rel_norm.as_bytes().get(d.len())
                                                            == Some(&b'/')))
                                        })
                                    });
                                return !in_ref_dir;
                            }
                            let in_required_dir = watcher_required_dirs_for_cb
                                .lock()
                                .ok()
                                .is_some_and(|dirs| {
                                    dirs.iter().any(|d| {
                                        if d == "." {
                                            !rel_norm.contains('/')
                                        } else {
                                            !d.is_empty()
                                                && (rel_norm == *d
                                                    || (rel_norm.starts_with(d.as_str())
                                                        && rel_norm.as_bytes().get(d.len())
                                                            == Some(&b'/')))
                                        }
                                    })
                                });
                            !in_required_dir
                        }
                    }
                })
            {
                return;
            }
            let now_ms = now_unix_ms();
            last_event_for_cb.store(now_ms, Ordering::Release);
            let win_start = window_start_for_cb.load(Ordering::Acquire);
            let win_elapsed = now_ms.saturating_sub(win_start);
            if win_elapsed >= 1_000 {
                let prev_cnt = window_count_for_cb.swap(1, Ordering::AcqRel);
                // After an idle gap (>= 2s), reset recent_eps to 1 so an old burst never inflates a single edit.
                let next_eps = if win_elapsed >= 2_000 { 1 } else { prev_cnt };
                recent_eps_for_cb.store(next_eps, Ordering::Release);
                window_start_for_cb.store(now_ms, Ordering::Release);
            } else {
                let cur_cnt = window_count_for_cb.fetch_add(1, Ordering::AcqRel) + 1;
                if cur_cnt > recent_eps_for_cb.load(Ordering::Acquire) {
                    recent_eps_for_cb.store(cur_cnt, Ordering::Release);
                }
            }
            if event.need_rescan() {
                overflow_for_cb.store(true, Ordering::Release);
            }
            if let Err(err) = fs_tx.try_send(event)
                && matches!(err, TrySendError::Full(_))
            {
                overflow_for_cb.store(true, Ordering::Release);
            }
            if !wake_for_cb.swap(true, Ordering::AcqRel)
                && let Some(strong) = weak_for_watcher.upgrade()
            {
                strong.condvar.notify_all();
            }
        })?;
        for dir in &watch_dirs {
            watcher.watch(dir, RecursiveMode::NonRecursive)?;
        }
        *arc.watcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(watcher);

        // Close the startup race window between `DependencyGraph::build` and `watcher.watch`:
        // reload `.gitignore` & prune newly ignored files if it changed during load, watch any
        // newly created directories, discover embeds/cgo headers, and reconcile edits/deletions.
        {
            let mut guard = arc.lock_state();
            if file_stamp(&guard.workspace.root.join(".gitignore")) != initial_gitignore_stamp {
                arc.reload_gitignore_and_prune_locked(&mut guard);
            }
            arc.run_overflow_reconcile_locked(&mut guard);
            arc.sync_watcher_data_directives_locked(&guard);
            arc.sync_atomic_counters_locked(&guard);
        }
        // Seed the cached status snapshot immediately so the very first concurrent `test_status`
        // call can return non-blocking even if an immediate heavy test run holds `state`.
        let _ = arc.status();

        if spec.policy.background_enabled {
            Self::spawn_background_worker(&arc)?;
        }

        Ok(arc)
    }

    pub(super) fn lock_state(&self) -> std::sync::MutexGuard<'_, RootState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn wait_state_timeout<'a>(
        &'a self,
        guard: std::sync::MutexGuard<'a, RootState>,
        dur: Duration,
    ) -> std::sync::MutexGuard<'a, RootState> {
        match self.condvar.wait_timeout(guard, dur) {
            Ok((next_guard, _)) => next_guard,
            Err(poisoned) => poisoned.into_inner().0,
        }
    }

    pub(super) fn touch_activity_locked(&self, _guard: &mut RootState) {
        self.last_activity_unix_ms
            .store(now_unix_ms(), Ordering::Release);
    }

    pub(super) fn sync_atomic_counters_locked(&self, guard: &RootState) {
        self.indexed_file_count_atomic
            .store(guard.graph.files.len(), Ordering::Release);
        self.bg_running_atomic
            .store(guard.background_running, Ordering::Release);
        self.bg_pending_atomic
            .store(guard.pending_queue.len(), Ordering::Release);
        self.bg_in_flight_atomic
            .store(guard.in_flight.len(), Ordering::Release);
    }

    pub(super) fn sync_watcher_data_directives_locked(&self, guard: &RootState) {
        self.has_raw_or_data_watches
            .store(guard.graph.has_raw_or_data_watch_directives(), Ordering::Release);
        let mut required_dirs = guard.graph.required_watch_dirs.clone();
        // Include parent directories of tracked raw/runtime data files so subdirectory edits
        // to non-permitted data assets (e.g. `assets/logo.png`, `fixtures/model.bin`) are never
        // dropped by the watcher callback's `CheckRequiredDirs` pre-filter.
        let mut insert_parent_dir = |rel_str: &str| {
            if let Some(parent) = Path::new(rel_str).parent() {
                let p = normalize_rel_str(parent);
                if p.is_empty() {
                    required_dirs.insert(".".to_string());
                } else {
                    required_dirs.insert(p);
                }
            }
        };
        for p in &guard.graph.raw_embedded_files {
            insert_parent_dir(p);
        }
        for deps in guard.graph.runtime_deps_for_test.values() {
            for p in deps {
                insert_parent_dir(p);
            }
        }
        *self
            .watcher_required_dirs
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = required_dirs;
        *self
            .watcher_pinned_files
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = guard.graph.pinned_embed_files.clone();
        *self
            .watcher_referenced_dirs
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = guard.graph.referenced_data_dirs.clone();
    }

    pub(super) fn recent_fs_events_per_sec(&self) -> u64 {
        let now_ms = now_unix_ms();
        let last_ms = self.fs_last_event_unix_ms.load(Ordering::Acquire);
        if last_ms == 0 || now_ms.saturating_sub(last_ms) > 2_000 {
            0
        } else {
            self.fs_recent_events_per_sec.load(Ordering::Acquire)
        }
    }

    pub fn last_activity_elapsed(&self) -> Duration {
        let last_ms = self.last_activity_unix_ms.load(Ordering::Acquire);
        let now_ms = now_unix_ms();
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    pub fn indexed_file_count(&self) -> usize {
        self.indexed_file_count_atomic.load(Ordering::Acquire)
    }

    pub fn acquire_lease(self: &Arc<Self>) -> RootLease {
        self.active_requests.fetch_add(1, Ordering::AcqRel);
        self.last_activity_unix_ms
            .store(now_unix_ms(), Ordering::Release);
        RootLease {
            root: Arc::clone(self),
        }
    }

    pub fn is_evictable(&self) -> bool {
        if self.active_requests.load(Ordering::Acquire) != 0
            || self.active_pgid.load(Ordering::Acquire) > 0
            || self.bg_active_pgid.load(Ordering::Acquire) > 0
            || self.bg_running_atomic.load(Ordering::Acquire)
            || self.bg_in_flight_atomic.load(Ordering::Acquire) != 0
            || self.bg_pending_atomic.load(Ordering::Acquire) != 0
        {
            return false;
        }
        if !self.active_pgids.try_lock().is_ok_and(|g| g.is_empty()) {
            return false;
        }
        // Confirm exact queue/in_flight emptiness via non-blocking `try_lock()`: if `state` is
        // actively held by another operation, the root is not evictable right now anyway.
        self.state.try_lock().is_ok_and(|guard| {
            !guard.background_running
                && guard.in_flight.is_empty()
                && guard.pending_queue.is_empty()
        })
    }

    pub fn reclaim_idle_zygote(&self) -> bool {
        let configured_secs = std::env::var("TCTX_ZYGOTE_IDLE_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| (1..=3_600).contains(value))
            .unwrap_or(60);
        let timeout_secs = crate::pressure::effective_zygote_idle_secs(configured_secs);
        let dur = Duration::from_secs(timeout_secs);
        // Use try_lock so daemon maintenance never blocks while a test is actively using a zygote.
        let fg = self
            .zygote
            .try_lock()
            .is_ok_and(|mut z| z.shutdown_if_idle(dur));
        let bg = self
            .bg_zygote
            .try_lock()
            .is_ok_and(|mut z| z.shutdown_if_idle(dur));
        fg || bg
    }

    /// Reconciles cross-process on-disk WAL/snapshot updates (such as `tctx invalidate` from
    /// another CLI process) before serving cache hits, preserving `cache_io_lock -> state` lock
    /// ordering. Steady-state cost is two `stat` calls when unchanged.
    pub(super) fn refresh_cache_from_disk_if_changed(&self) {
        let needs_refresh = {
            let guard = self.lock_state();
            guard.cache.disk_changed_since_sync()
        };
        if !needs_refresh {
            return;
        }
        let _io_guard = self
            .cache_io_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut guard = self.lock_state();
        let policy = guard.spec.policy.clone();
        guard.cache.refresh_from_disk_if_changed(&policy);
    }

    pub(super) fn flush_cache_detached_checked(&self) -> Result<()> {
        let _io_guard = self
            .cache_io_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = {
            let mut guard = self.lock_state();
            let policy = guard.spec.policy.clone();
            guard.cache.take_pending_events_for_flush(&policy)
        };
        let Some(pending) = pending else {
            return Ok(());
        };
        match pending.flush() {
            Ok(outcome) => {
                let mut guard = self.lock_state();
                guard.cache.apply_flush_outcome(outcome);
                Ok(())
            }
            Err(error) => {
                let msg = error.to_string();
                let mut guard = self.lock_state();
                guard.cache.restore_failed_flush(pending, msg.clone());
                Err(invalid(format!("CACHE_PERSISTENCE_FAILED: {msg}")).into())
            }
        }
    }

    pub(super) fn flush_cache_detached(&self) {
        let _ = self.flush_cache_detached_checked();
    }

    pub fn flush_pending_cache(&self) {
        self.flush_cache_detached();
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancel_active();
        self.condvar.notify_all();
        *self
            .watcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if let Some(handle) = self
            .background_worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        // Join any initial async AST snapshot writer before writing the final shutdown snapshot
        // so both cannot race on rename ordering.
        if let Some(handle) = self
            .ast_save_worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        {
            let guard = self.lock_state();
            if guard.generation > 1 {
                crate::ast_graph::save_persisted_ast_snapshot(&guard.workspace.root, &guard.graph);
            }
        }
        self.flush_cache_detached();
        *self
            .zygote
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ZygoteManager::default();
        *self
            .bg_zygote
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ZygoteManager::default();
    }

    pub(super) fn enqueue_affected_locked(guard: &mut RootState, affected: Vec<AffectedTest>) {
        let affected_files: Vec<String> =
            affected.iter().map(|item| item.test_file.clone()).collect();
        let predicted = guard.cache.predicted_affected_tests(&affected_files);
        guard.prediction_enqueues = guard
            .prediction_enqueues
            .saturating_add(u64::try_from(predicted.len()).unwrap_or(u64::MAX));
        let mut to_front: Vec<String> = Vec::with_capacity(predicted.len() + affected_files.len());
        let mut to_front_set: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(predicted.len() + affected_files.len());
        for test_file in predicted.into_iter().chain(affected_files) {
            if to_front_set.contains(&test_file) {
                continue;
            }
            let Some(dep_hash) = guard.graph.dep_hash_for_test.get(&test_file) else {
                continue;
            };
            if guard.cache.get_matching(&test_file, dep_hash).is_none()
                && background_eligible_with_cache(guard, &test_file)
                && to_front_set.insert(test_file.clone())
            {
                to_front.push(test_file);
            }
        }
        if !to_front.is_empty() {
            guard
                .pending_queue
                .retain(|queued| !to_front_set.contains(queued));
            for test_file in to_front.into_iter().rev() {
                guard.pending_queue.push_front(test_file);
            }
        }
    }

    pub fn cancel_active(&self) -> bool {
        self.cancel_active_scoped(None)
    }

    pub fn cancel_active_scoped(&self, cancel_id: Option<&str>) -> bool {
        if let Some(id) = cancel_id {
            let mut cancelled = false;
            let handle_opt = {
                let mut sc = self
                    .scoped_cancels
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(h) = sc.active.get(id) {
                    Some(h.clone())
                } else {
                    // Atomically record pre-cancellation under the same lock as registration so
                    // an arriving `run_tests_once` cannot race between pre-cancel check and insert.
                    if sc.pre_cancelled.len() >= 128 {
                        sc.pre_cancelled.clear();
                    }
                    sc.pre_cancelled.insert(id.to_string());
                    None
                }
            };
            if let Some(handle) = handle_opt {
                handle.cancelled.store(true, Ordering::SeqCst);
                let pgids_snapshot: Vec<i32> = {
                    let mut pgids = handle
                        .pgids
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    // Sentinel `i32::MIN` tells any concurrently spawning child under the same
                    // `pgids` lock that this run is already cancelled so it kills itself immediately.
                    pgids.insert(i32::MIN);
                    pgids.iter().copied().filter(|&p| p > 0).collect()
                };
                for pgid in pgids_snapshot {
                    let killed = unsafe {
                        libc::kill(-pgid, libc::SIGKILL) == 0
                            || libc::kill(pgid, libc::SIGKILL) == 0
                    };
                    cancelled |= killed;
                }
                self.condvar.notify_all();
                return cancelled || handle.cancelled.load(Ordering::Acquire);
            }
            return false;
        }
        let mut unscoped_cancelled = cancel_process_group(&self.active_pgid);
        let bg_cancelled = cancel_process_group(&self.bg_active_pgid);
        unscoped_cancelled |= bg_cancelled;
        let pgids_snapshot: Vec<i32> = {
            let pgids = self
                .active_pgids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pgids.iter().copied().filter(|&p| p > 0).collect()
        };
        for pgid in pgids_snapshot {
            unscoped_cancelled |= unsafe { libc::kill(-pgid, libc::SIGKILL) == 0 };
        }
        let (scoped_handles, unscoped_handles): (Vec<ScopedRunHandle>, Vec<ScopedRunHandle>) = {
            let sc = self
                .scoped_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                sc.active.values().cloned().collect(),
                sc.unscoped_active.values().cloned().collect(),
            )
        };
        for handle in unscoped_handles {
            handle.cancelled.store(true, Ordering::SeqCst);
            unscoped_cancelled = true;
            let pgids: Vec<i32> = {
                let mut guard = handle
                    .pgids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.insert(i32::MIN);
                guard.iter().copied().filter(|&p| p > 0).collect()
            };
            for pgid in pgids {
                let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) == 0 };
            }
        }
        let mut scoped_cancelled_any = false;
        for handle in scoped_handles {
            handle.cancelled.store(true, Ordering::SeqCst);
            scoped_cancelled_any = true;
            let pgids: Vec<i32> = {
                let mut guard = handle
                    .pgids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.insert(i32::MIN);
                guard.iter().copied().filter(|&p| p > 0).collect()
            };
            for pgid in pgids {
                let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) == 0 };
            }
        }
        // Only set `cancel_requested` for an interrupted background worker (foreground runs — both
        // scoped and unscoped — use their own per-request `ScopedRunHandle.cancelled` flag so a
        // cancelled run NEVER leaks a stale flag into a subsequent unrelated run!).
        if bg_cancelled {
            self.cancel_requested.store(true, Ordering::Release);
        }
        if unscoped_cancelled || scoped_cancelled_any {
            self.condvar.notify_all();
        }
        unscoped_cancelled || scoped_cancelled_any
    }

    pub(super) fn spawn_background_worker(this: &Arc<Self>) -> Result<()> {
        let worker_root = Arc::clone(this);
        let handle = std::thread::Builder::new()
            .name("tctx-bg-runner".to_string())
            .spawn(move || {
                worker_root.background_loop();
            })?;
        let mut slot = this
            .background_worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(handle);
        Ok(())
    }

    pub(super) fn background_loop(&self) {
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.background_step();
            }));
            if step.is_err() {
                let mut guard = self.lock_state();
                guard.in_flight.clear();
                guard.background_running = false;
                guard.background_resources.clear();
                guard.last_background_error =
                    Some("background worker recovered from an internal panic".to_string());
                self.condvar.notify_all();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    pub(super) fn background_step(&self) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let env_paused =
            std::env::var_os("TCTX_PAUSE_BACKGROUND").is_some_and(|value| value == "1");
        if env_paused {
            // When speculative background execution is paused, coalesce inotify bursts with an
            // adaptive cooldown BEFORE locking state so `tctx-bg-runner` never hot-spins or
            // starves foreground `test_status` / `test_run` calls.
            let eps = self.recent_fs_events_per_sec();
            let cooldown_ms = crate::pressure::effective_watcher_debounce_ms(eps, true);
            if self.fs_wake_pending.load(Ordering::Acquire)
                || self.fs_overflow.load(Ordering::Acquire)
            {
                let mut guard = self.lock_state();
                guard.background_running = false;
                self.drain_fs_events_locked(&mut guard);
                self.maybe_safety_reconcile_locked(&mut guard);
                self.sync_atomic_counters_locked(&guard);
            } else if let Ok(mut guard) = self.state.try_lock() {
                guard.background_running = false;
                self.maybe_safety_reconcile_locked(&mut guard);
                self.sync_atomic_counters_locked(&guard);
            }
            let deadline = Instant::now() + Duration::from_millis(cooldown_ms);
            while !self.stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(50)));
            }
            return;
        }

        // Always keep safety & environment reconciliation running on schedule even when
        // background test execution is deferred due to adaptive pressure.
        let (max_load_ratio, has_queued_work) = {
            let mut guard = self.lock_state();
            self.drain_fs_events_locked(&mut guard);
            self.maybe_safety_reconcile_locked(&mut guard);
            self.sync_atomic_counters_locked(&guard);
            (
                guard.spec.policy.background_max_load_ratio_percent,
                !guard.pending_queue.is_empty() || !guard.pending_ruff_files.is_empty(),
            )
        };
        if has_queued_work && !background_capacity_available(max_load_ratio) {
            let backoff_ms =
                crate::pressure::background_defer_backoff_ms(crate::pressure::current_pressure_level());
            {
                let mut guard = self.lock_state();
                guard.background_runs_deferred_load =
                    guard.background_runs_deferred_load.saturating_add(1);
                guard.background_running = false;
                self.sync_atomic_counters_locked(&guard);
            }
            // Sleep unlocked in short slices so incoming inotify condvar notifies do not spin
            // `background_step` while system pressure or foreground runs defer background work.
            let deadline = Instant::now() + Duration::from_millis(backoff_ms);
            while !self.stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(50)));
            }
            return;
        }
        let mut batch: Vec<(String, String)>;
        let spec: Spec;
        let preload_modules: Vec<String>;
        let environment_hash: String;
        let capture_dynamic_dependencies: bool;
        let _bg_permit: GlobalBackgroundPermit;
        {
            let mut guard = self.lock_state();
            self.drain_fs_events_locked(&mut guard);
            // Perform periodic safety reconcile here on the background worker instead of blocking foreground queries
            self.maybe_safety_reconcile_locked(&mut guard);
            self.sync_atomic_counters_locked(&guard);
            while guard.pending_queue.is_empty()
                && guard.pending_ruff_files.is_empty()
                && !self.stopped.load(Ordering::SeqCst)
            {
                guard.background_running = false;
                self.sync_atomic_counters_locked(&guard);
                let prev_drained = guard.watch_events_drained;
                guard = self.wait_state_timeout(guard, Duration::from_secs(2));
                if !self.stopped.load(Ordering::SeqCst) {
                    self.drain_fs_events_locked(&mut guard);
                    if guard.watch_events_drained > prev_drained {
                        // Adaptive coalescing debounce when a real burst of FS events arrived
                        let eps = self.recent_fs_events_per_sec();
                        let debounce_ms =
                            crate::pressure::effective_watcher_debounce_ms(eps, false);
                        drop(guard);
                        std::thread::sleep(Duration::from_millis(debounce_ms));
                        guard = self.lock_state();
                        self.drain_fs_events_locked(&mut guard);
                    }
                    // Recheck adaptive periodic safety & environment scan even while idle
                    self.maybe_safety_reconcile_locked(&mut guard);
                    // Selectively pre-warm up to 4 hot uncached tests from historical invocation
                    // patterns when predictive background execution is enabled and host is idle.
                    if guard.pending_queue.is_empty()
                        && guard.spec.policy.predictive_background_enabled
                        && background_capacity_available(
                            guard.spec.policy.background_max_load_ratio_percent,
                        )
                    {
                        let pause_rs = rust_background_paused() || rust_background_idle_deferred();
                        let hot = guard
                            .cache
                            .hot_uncached_candidates(&guard.graph.dep_hash_for_test, 4);
                        for tf in hot {
                            if pause_rs && tf.ends_with(".rs") {
                                continue;
                            }
                            let Some(dh) = guard.graph.dep_hash_for_test.get(&tf).cloned() else {
                                continue;
                            };
                            if guard.prewarm_attempted.get(&tf).map(String::as_str)
                                == Some(dh.as_str())
                            {
                                continue;
                            }
                            if Self::is_test_cacheable_in_graph(&guard, &tf)
                                && background_eligible_with_cache(&guard, &tf)
                                && !Self::test_touches_unreadable_file(&guard, &tf)
                                && !guard.pending_queue.contains(&tf)
                            {
                                if guard.prewarm_attempted.len() >= 512 {
                                    guard.prewarm_attempted.clear();
                                }
                                guard.prewarm_attempted.insert(tf.clone(), dh);
                                guard.pending_queue.push_back(tf);
                                guard.prediction_enqueues =
                                    guard.prediction_enqueues.saturating_add(1);
                            }
                        }
                    }
                    self.sync_atomic_counters_locked(&guard);
                }
            }
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            let policy_max_load = guard.spec.policy.background_max_load_ratio_percent;
            if !background_capacity_available(policy_max_load) {
                let backoff_ms = crate::pressure::background_defer_backoff_ms(
                    crate::pressure::current_pressure_level(),
                );
                if !std::env::var_os("TCTX_PAUSE_BACKGROUND").is_some_and(|v| v == "1") {
                    guard.background_runs_deferred_load =
                        guard.background_runs_deferred_load.saturating_add(1);
                }
                guard.background_running = false;
                self.sync_atomic_counters_locked(&guard);
                drop(guard);
                let deadline = Instant::now() + Duration::from_millis(backoff_ms);
                while !self.stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(rem.min(Duration::from_millis(50)));
                }
                return;
            }
            let Some(permit) = GlobalBackgroundPermit::try_acquire(policy_max_load) else {
                let backoff_ms = crate::pressure::background_defer_backoff_ms(
                    crate::pressure::current_pressure_level(),
                );
                guard.background_runs_deferred_load =
                    guard.background_runs_deferred_load.saturating_add(1);
                self.sync_atomic_counters_locked(&guard);
                drop(guard);
                let deadline = Instant::now() + Duration::from_millis(backoff_ms);
                while !self.stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(rem.min(Duration::from_millis(50)));
                }
                return;
            };
            _bg_permit = permit;
            if !guard.pending_ruff_files.is_empty() && background_capacity_available(policy_max_load) {
                let pause_rust_bg = rust_background_paused();
                let defer_rust_bg = rust_background_idle_deferred();
                let skip_heavy_bg_clippy = crate::pressure::adaptive_enabled()
                    && crate::pressure::current_pressure_level()
                        >= crate::pressure::PressureLevel::Elevated;
                const MAX_BG_CLIPPY_CRATES_PER_STEP: usize = 1;
                let mut ruff_files: Vec<String> = Vec::new();
                let mut deferred_rs: BTreeSet<String> = BTreeSet::new();
                let mut selected_rs_crate: BTreeSet<String> = BTreeSet::new();
                for f in std::mem::take(&mut guard.pending_ruff_files) {
                    if f.ends_with(".rs") {
                        if pause_rust_bg {
                            continue;
                        }
                        if defer_rust_bg || skip_heavy_bg_clippy {
                            deferred_rs.insert(f);
                            continue;
                        }
                        let cd = rust_crate_dir_on_disk(&guard.workspace.root, &f);
                        if !selected_rs_crate.contains(&cd)
                            && selected_rs_crate.len() >= MAX_BG_CLIPPY_CRATES_PER_STEP
                        {
                            deferred_rs.insert(f);
                            continue;
                        }
                        selected_rs_crate.insert(cd);
                    }
                    ruff_files.push(f);
                }
                guard.pending_ruff_files = deferred_rs;
                if !ruff_files.is_empty() {
                    drop(guard);
                    self.ensure_ruff_cached_unlocked(&ruff_files);
                    self.condvar.notify_all();
                    guard = self.lock_state();
                }
                if guard.pending_queue.is_empty() {
                    guard.background_running = false;
                    self.sync_atomic_counters_locked(&guard);
                    return;
                }
            }
            let policy_batch = guard.spec.policy.background_batch_size.max(1);
            let max_batch = if crate::pressure::adaptive_enabled()
                && crate::pressure::current_pressure_level() >= crate::pressure::PressureLevel::Elevated
            {
                (policy_batch / 2).max(1)
            } else {
                policy_batch
            };
            // Partial selection when queue is large to avoid sorting thousands of entries
            let mut sorted: Vec<String> = guard.pending_queue.drain(..).collect();
            let prediction_rank: std::collections::HashMap<String, usize> = guard
                .cache
                .predicted_affected_tests(&sorted)
                .into_iter()
                .enumerate()
                .map(|(rank, test_file)| (test_file, rank))
                .collect();
            let reverse_dur = guard.background_batches % 4 == 3;
            let key_fn = |test_file: &String| -> (usize, u64) {
                let rank = prediction_rank
                    .get(test_file)
                    .copied()
                    .unwrap_or(usize::MAX);
                let dur = guard
                    .cache
                    .latest_by_file
                    .get(test_file)
                    .map(|record| record.duration_ms)
                    .unwrap_or(0);
                if reverse_dur {
                    (rank, u64::MAX - dur)
                } else {
                    (rank, dur)
                }
            };
            let window = (max_batch * 4).min(sorted.len());
            if sorted.len() > window && window > 0 {
                sorted.select_nth_unstable_by_key(window, key_fn);
                sorted[..window].sort_unstable_by_key(key_fn);
            } else {
                sorted.sort_unstable_by_key(key_fn);
            }
            guard.pending_queue.extend(sorted);
            let mut selected = Vec::new();
            let mut deferred_busy = Vec::new();
            let pause_rust_bg = rust_background_paused();
            let defer_rust_bg = rust_background_idle_deferred();
            const SLOW_TEST_THRESHOLD_MS: u64 = 5_000;
            while selected.len() < max_batch {
                let Some(test_file) = guard.pending_queue.pop_front() else {
                    break;
                };
                if test_file.ends_with(".rs") {
                    if pause_rust_bg {
                        continue;
                    }
                    if defer_rust_bg {
                        deferred_busy.push(test_file);
                        continue;
                    }
                }
                let Some(dep_hash) = guard.graph.dep_hash_for_test.get(&test_file).cloned()
                else {
                    continue;
                };
                if Self::test_touches_unreadable_file(&guard, &test_file) {
                    // Defer tests blocked by persistently unreadable/oversized dependencies
                    // until those files recover or are deleted (avoiding unbounded background loops).
                    continue;
                }
                if guard.cache.get_matching(&test_file, &dep_hash).is_some() {
                    continue;
                }
                let is_slow = guard
                    .cache
                    .latest_by_file
                    .get(&test_file)
                    .is_some_and(|r| r.duration_ms >= SLOW_TEST_THRESHOLD_MS);
                if is_slow && !selected.is_empty() {
                    // Isolate slow test into its own batch so fast tests commit to cache immediately
                    guard.pending_queue.push_front(test_file);
                    break;
                }
                let test_res_keys = test_resource_keys(&guard.graph, &test_file);
                if test_res_keys
                    .iter()
                    .any(|rk| guard.foreground_resources.contains_key(rk))
                {
                    // Bidirectional resource exclusion: do not start a background test whose
                    // resource key is currently held by an active foreground test run.
                    deferred_busy.push(test_file);
                    continue;
                }
                let flight_key = flight_key(&test_file, &dep_hash);
                if guard.in_flight.insert(flight_key) {
                    selected.push((test_file, dep_hash));
                    if is_slow {
                        break;
                    }
                } else {
                    // Retain files currently in flight (e.g. from a foreground run that was just
                    // invalidated) so they are re-executed once the active run finishes.
                    deferred_busy.push(test_file);
                }
            }
            let had_deferred_busy = !deferred_busy.is_empty();
            for busy_tf in deferred_busy {
                if !guard.pending_queue.contains(&busy_tf) {
                    guard.pending_queue.push_back(busy_tf);
                }
            }
            if selected.is_empty() {
                guard.background_running = false;
                self.sync_atomic_counters_locked(&guard);
                if had_deferred_busy {
                    // Wait briefly on condvar while active foreground/background runs finish
                    // instead of spinning in a hot loop contending on the global permit.
                    drop(self.wait_state_timeout(guard, Duration::from_millis(50)));
                }
                return;
            }
            guard.background_running = true;
            guard.background_batches = guard.background_batches.saturating_add(1);
            self.sync_atomic_counters_locked(&guard);
            guard.background_resources = selected
                .iter()
                .flat_map(|(test_file, _)| {
                    test_resource_keys(&guard.graph, test_file).into_iter()
                })
                .collect();
            spec = guard.spec.clone();
            let has_py = selected.iter().any(|(tf, _)| tf.ends_with(".py"));
            preload_modules = if has_py {
                guard.graph.external_preload_modules_for_tests(
                    &selected
                        .iter()
                        .map(|(test_file, _)| test_file.clone())
                        .collect::<Vec<_>>(),
                )
            } else {
                Vec::new()
            };
            batch = selected;
            environment_hash = guard.graph.environment_hash.clone();
            capture_dynamic_dependencies = batch.iter().any(|(test_file, dep_hash)| {
                guard
                    .cache
                    .get_matching(test_file, dep_hash)
                    .is_none_or(|record| !record.dynamic_dependencies_complete)
            });
        }

        let files_only: Vec<String> = batch.iter().map(|(f, _)| f.clone()).collect();
        let batch_map: BTreeMap<String, String> = batch.iter().cloned().collect();
        let (had_cargo_lock_before_exec, before_non_lock_fp, start_inv_watermarks) = {
            let guard = self.lock_state();
            (
                Self::snapshot_cargo_lock_existence(&guard, &files_only),
                Self::snapshot_non_lock_dep_fingerprints(&guard, &files_only),
                Self::snapshot_invalidation_watermarks(&guard, &files_only),
            )
        };
        let plugins = pytest_plugin_manifest_for_targets(&spec, &files_only);
        let exec_res = execute_pytest_batch(
            &spec,
            &files_only,
            &batch_map,
            None,
            None,
            &[],
            "background",
            Some(&self.bg_zygote),
            None,
            Some(&self.active_pgids),
            &preload_modules,
            &environment_hash,
            &plugins,
            capture_dynamic_dependencies,
        );
        if self.cancel_requested.swap(false, Ordering::AcqRel) {
            let mut guard = self.lock_state();
            for (test_file, dep_hash) in &batch {
                guard.in_flight.remove(&flight_key(test_file, dep_hash));
            }
            guard.last_background_error =
                Some("TEST_CANCELLED: background pytest was terminated".to_string());
            guard.background_running = !guard.pending_queue.is_empty();
            guard.background_resources.clear();
            self.sync_atomic_counters_locked(&guard);
            self.condvar.notify_all();
            return;
        }
        let exec_res = exec_res.map(|(mut records, raw)| {
            records.shrink_to_fit();
            (records, raw)
        });
        self.warm_environment_probes_scoped_unlocked(ProbeScope::for_concrete_files(&files_only));

        {
            let mut guard = self.lock_state();
            for (test_file, dep_hash) in &batch {
                guard.in_flight.remove(&flight_key(test_file, dep_hash));
            }
            if guard.cache.disk_changed_since_sync() {
                drop(guard);
                self.refresh_cache_from_disk_if_changed();
                guard = self.lock_state();
            }
            self.drain_fs_events_locked(&mut guard);
            self.maybe_foreground_safety_reconcile_locked(&mut guard);
            let has_rs_batch = files_only.iter().any(|f| f.ends_with(".rs"));
            Self::reconcile_live_files_inner_locked(&mut guard, Some(&files_only), has_rs_batch);
            // Compute non-lock instability BEFORE syncing newly created `Cargo.lock` by comparing
            // per-test non-lock dependency fingerprints (unaffected by brand-new `Cargo.lock`
            // creation, but catching every source, config, env, or graph edge edit).
            let after_non_lock_fp =
                Self::snapshot_non_lock_dep_fingerprints(&guard, &files_only);
            let mut unstable: BTreeSet<String> = batch
                .iter()
                .filter(|(test_file, expected_hash)| {
                    if test_file.ends_with(".rs") {
                        before_non_lock_fp.get(test_file) != after_non_lock_fp.get(test_file)
                            || Self::test_touches_unreadable_file(&guard, test_file)
                    } else {
                        guard.graph.dep_hash_for_test.get(test_file) != Some(expected_hash)
                            || Self::test_touches_unreadable_file(&guard, test_file)
                    }
                })
                .map(|(test_file, _)| test_file.clone())
                .collect();
            let mut records_opt = exec_res;
            let existing_lock_modified = if let Ok((ref mut recs, _)) = records_opt {
                let (mod_existing, created_new_lock) = Self::sync_cargo_locks_after_exec_locked(
                    &mut guard,
                    &files_only,
                    &had_cargo_lock_before_exec,
                    &unstable,
                    recs,
                );
                if created_new_lock && !mod_existing && has_rs_batch {
                    for rec in recs.iter() {
                        if rec.test_file.ends_with(".rs") && !unstable.contains(&rec.test_file) {
                            for (tf, dh) in &mut batch {
                                if tf == &rec.test_file {
                                    dh.clone_from(&rec.dep_hash);
                                }
                            }
                        }
                    }
                }
                mod_existing
            } else {
                false
            };
            for (test_file, expected_hash) in &batch {
                if guard.graph.dep_hash_for_test.get(test_file) != Some(expected_hash)
                    || Self::test_touches_unreadable_file(&guard, test_file)
                    || (existing_lock_modified && test_file.ends_with(".rs"))
                {
                    unstable.insert(test_file.clone());
                }
            }
            if !unstable.is_empty() {
                let mut requeue_list: Vec<String> = Vec::with_capacity(unstable.len());
                let mut requeue_set: std::collections::HashSet<String> =
                    std::collections::HashSet::with_capacity(unstable.len());
                for test_file in unstable.iter().rev() {
                    if background_eligible_with_cache(&guard, test_file)
                        && !Self::test_touches_unreadable_file(&guard, test_file)
                        && requeue_set.insert(test_file.clone())
                    {
                        requeue_list.push(test_file.clone());
                    }
                }
                if !requeue_list.is_empty() {
                    guard
                        .pending_queue
                        .retain(|queued| !requeue_set.contains(queued));
                    for test_file in requeue_list {
                        guard.pending_queue.push_front(test_file);
                    }
                }
            }
            match records_opt {
                Ok((mut records, _raw_out)) => {
                    let workspace = guard.workspace.clone();
                    let policy_snapshot = guard.spec.policy.clone();
                    let mut runtime_changed = false;
                    let mut runtime_dep_modified = BTreeSet::new();
                    let mut runtime_dep_untrackable = BTreeSet::new();
                    for record in &mut records {
                        resolve_module_attributed_dynamic_deps(&guard.graph, record);
                        let prev_known: BTreeSet<String> = guard
                            .graph
                            .runtime_deps_for_test
                            .get(&record.test_file)
                            .cloned()
                            .unwrap_or_default();
                        let changed_this = guard.graph.apply_runtime_dependencies(
                            &workspace,
                            &policy_snapshot,
                            &record.test_file,
                            &record.dynamic_dependencies,
                        );
                        if changed_this {
                            runtime_changed = true;
                        }
                        let (modified_during_run, has_untrackable) =
                            classify_runtime_deps_stability(&guard, record, &prev_known);
                        if modified_during_run {
                            runtime_dep_modified.insert(record.test_file.clone());
                        } else if has_untrackable {
                            runtime_dep_untrackable.insert(record.test_file.clone());
                        }
                    }
                    if runtime_changed {
                        guard.graph.recompute_edges();
                        let environment_hash = guard.graph.environment_hash.clone();
                        guard.graph.apply_environment_hash(environment_hash);
                        self.sync_watcher_data_directives_locked(&guard);
                        for record in &mut records {
                            if let Some(dep_hash) =
                                guard.graph.dep_hash_for_test.get(&record.test_file)
                            {
                                record.dep_hash.clone_from(dep_hash);
                            }
                        }
                    }
                    let policy = guard.spec.policy.clone();
                    for rec in records {
                        if runtime_dep_modified.contains(&rec.test_file) {
                            if background_eligible_with_cache(&guard, &rec.test_file) {
                                guard.pending_queue.retain(|queued| queued != &rec.test_file);
                                guard.pending_queue.push_front(rec.test_file.clone());
                            }
                            continue;
                        }
                        // Leave untrackable-dep tests (e.g. probing a permanently missing file)
                        // uncached WITHOUT requeuing so background does not spin indefinitely.
                        if !unstable.contains(&rec.test_file)
                            && Self::is_test_cacheable_in_graph(&guard, &rec.test_file)
                            && !runtime_dep_untrackable.contains(&rec.test_file)
                            && rec.dynamic_dependencies_complete
                            && !Self::was_invalidated_since(
                                &guard,
                                &rec.test_file,
                                &start_inv_watermarks,
                            )
                        {
                            guard.cache.insert(rec, &policy);
                        }
                    }
                    guard.cache.total_background_runs =
                        guard.cache.total_background_runs.saturating_add(1);
                    guard.last_background_error = None;
                }
                Err(err) => {
                    guard.last_background_error = Some(err.to_string());
                }
            }
            guard.background_running = !guard.pending_queue.is_empty();
            guard.background_resources.clear();
            self.sync_atomic_counters_locked(&guard);
            self.condvar.notify_all();
        }
        self.flush_cache_detached();
    }

}

