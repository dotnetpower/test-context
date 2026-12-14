use super::*;

impl ManagedRoot {
    pub fn workspace_root(&self) -> PathBuf {
        self.lock_state().workspace.root.clone()
    }

    pub fn sync(&self, wait_background: bool) -> Result<serde_json::Value> {
        // Retry if a concurrent request updated/discovered files while we built `new_graph`
        // unlocked, so `sync` never overwrites a newer graph with a stale snapshot.
        for attempt in 0..3 {
            let (workspace, spec, start_gen, env_partition) = {
                let mut guard = self.lock_state();
                self.touch_activity_locked(&mut guard);
                self.drain_fs_events_locked(&mut guard);
                (
                    guard.workspace.clone(),
                    guard.spec.clone(),
                    guard.generation,
                    guard.env_partition.clone(),
                )
            };
            let mut new_graph = DependencyGraph::build(&workspace, &spec.policy)?;
            let part = env_partition.as_deref();
            let environment_hash =
                partition_env_hash(&environment_fingerprint_for_graph(&spec, &new_graph), part);
            let non_py_hash = partition_env_hash(
                &non_python_environment_fingerprint_for_graph(&spec, Some(&new_graph)),
                part,
            );
            let fe_hash = partition_env_hash(
                &frontend_environment_fingerprint_for_graph(&spec, Some(&new_graph)),
                part,
            );
            new_graph.apply_all_environment_hashes(environment_hash, non_py_hash, fe_hash);
            let watch_dirs = workspace
                .watch_directories_for(new_graph.files.keys().map(Path::new), &spec.policy)?;
            let mut sync_watch_set: BTreeSet<PathBuf> = watch_dirs.into_iter().collect();
            for rel_dir in &new_graph.required_watch_dirs {
                if sync_watch_set.len() >= spec.policy.max_watch_dirs {
                    break;
                }
                let full_dir = workspace.root.join(rel_dir);
                if full_dir.is_dir() {
                    sync_watch_set.insert(full_dir);
                }
            }
            for tp_dir in
                collect_testpath_watch_dirs(&workspace.root, &new_graph.testpaths, &spec.policy)
            {
                if sync_watch_set.len() >= spec.policy.max_watch_dirs {
                    break;
                }
                sync_watch_set.insert(tp_dir);
            }
            let (sync_enum_dirs, sync_dirs_truncated) =
                workspace.directories_limited_checked(&spec.policy);
            for dir in sync_enum_dirs {
                if sync_watch_set.len() >= spec.policy.max_watch_dirs {
                    break;
                }
                sync_watch_set.insert(dir);
            }
            let mut guard = self.lock_state();
            self.touch_activity_locked(&mut guard);
            self.drain_fs_events_locked(&mut guard);
            if guard.generation != start_gen {
                if attempt < 2 {
                    continue;
                }
                // Never commit an obsolete matcher/graph built before a concurrent `.gitignore`
                // or filesystem mutation; fail explicitly so the caller retries cleanly.
                return Err(invalid(
                    "Workspace changed concurrently during test_sync; retry test_sync",
                )
                .into());
            }
            // Preserve learned runtime dependencies from both the live graph and cache records
            // across `sync()` so dynamically observed data/fixture edges are never discarded.
            let mut preserved_runtime_deps: BTreeMap<String, BTreeSet<String>> =
                guard.graph.runtime_deps_for_test.clone();
            for rec in guard.cache.latest_by_file.values() {
                if !rec.dynamic_dependencies.is_empty() {
                    preserved_runtime_deps
                        .entry(rec.test_file.clone())
                        .or_default()
                        .extend(rec.dynamic_dependencies.iter().cloned());
                }
            }
            let mut applied_runtime_deps = false;
            for (tf, deps) in preserved_runtime_deps {
                let dep_vec: Vec<String> = deps.into_iter().collect();
                if new_graph.apply_runtime_dependencies(
                    &guard.workspace,
                    &guard.spec.policy,
                    &tf,
                    &dep_vec,
                ) {
                    applied_runtime_deps = true;
                }
            }
            if applied_runtime_deps {
                new_graph.recompute_edges();
            }
            guard.workspace = workspace.clone();
            *self
                .watcher_workspace
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = workspace;
            guard.gitignore_stamp = file_stamp(&guard.spec.root.join(".gitignore"));
            guard.inventory_incomplete =
                sync_dirs_truncated || new_graph.skipped_oversized_inventory;
            guard.unreadable_files = new_graph.unreadable_inventory_files.clone();
            let sync_now = Instant::now();
            let sync_has_py = has_python_test_context(&guard.spec, &new_graph);
            let sync_has_fe = new_graph
                .dep_hash_for_test
                .keys()
                .any(|p| crate::ast_graph::is_frontend_source_path(p))
                || new_graph
                    .files
                    .keys()
                    .any(|p| crate::ast_graph::is_frontend_source_path(p));
            guard.graph = new_graph;
            guard.last_environment_check = sync_now;
            guard.last_rs_env_check = Some(sync_now);
            guard.last_py_env_check = sync_has_py.then_some(sync_now);
            guard.last_fe_env_check = sync_has_fe.then_some(sync_now);
            *self
                .watcher_testpaths
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = guard.graph.testpaths.clone();
            self.sync_watcher_data_directives_locked(&guard);
            self.prune_missing_watch_dirs_locked(&mut guard);
            self.add_watch_dirs_locked(&mut guard, sync_watch_set);
            Self::refresh_required_watches_flag(&mut guard);
            guard.generation = guard.generation.saturating_add(1);
            self.sync_atomic_counters_locked(&guard);
            if guard.spec.policy.background_enabled {
                let mut existing_queued: std::collections::HashSet<String> =
                    guard.pending_queue.iter().cloned().collect();
                let to_enqueue: Vec<String> = guard
                    .graph
                    .dep_hash_for_test
                    .iter()
                    .filter(|(test_file, dep_hash)| {
                        guard.cache.get_matching(test_file, dep_hash).is_none()
                            && background_eligible_with_cache(&guard, test_file)
                            && !existing_queued.contains(test_file.as_str())
                    })
                    .map(|(test_file, _)| test_file.clone())
                    .collect();
                for test_file in to_enqueue {
                    if existing_queued.insert(test_file.clone()) {
                        guard.pending_queue.push_back(test_file);
                    }
                }
                self.condvar.notify_all();
            }
            break;
        }

        if wait_background {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut guard = self.lock_state();
            while (!guard.pending_queue.is_empty()
                || !guard.in_flight.is_empty()
                || !guard.pending_ruff_files.is_empty())
                && Instant::now() < deadline
            {
                guard = self.wait_state_timeout(guard, Duration::from_millis(100));
            }
        }

        Ok(self.status())
    }

    pub fn invalidate(&self, files: &[String]) -> Result<serde_json::Value> {
        let mut guard = self.lock_state();
        self.touch_activity_locked(&mut guard);
        let norm_files = normalize_targets_for_root(&guard.workspace.root, files);
        let removed = if norm_files.is_empty() {
            guard.next_invalidation_seq = guard.next_invalidation_seq.saturating_add(1);
            guard.invalidation_generation = guard.next_invalidation_seq;
            let count = guard.cache.invalidate_all();
            if guard.spec.policy.background_enabled {
                let all_tests: Vec<String> =
                    guard.graph.dep_hash_for_test.keys().cloned().collect();
                let mut queued_set: std::collections::HashSet<String> =
                    guard.pending_queue.iter().cloned().collect();
                for test_file in all_tests {
                    if !background_eligible_with_cache(&guard, &test_file) {
                        continue;
                    }
                    if queued_set.insert(test_file.clone()) {
                        guard.pending_queue.push_back(test_file);
                    }
                }
                self.condvar.notify_all();
            }
            count
        } else {
            let resolved = guard.graph.resolve_target_test_files(&norm_files);
            let mut count = 0usize;
            let mut queued_set: std::collections::HashSet<String> =
                guard.pending_queue.iter().cloned().collect();
            for test_file in resolved {
                guard.next_invalidation_seq = guard.next_invalidation_seq.saturating_add(1);
                let seq = guard.next_invalidation_seq;
                guard
                    .file_invalidation_generations
                    .insert(test_file.clone(), seq);
                count += guard.cache.invalidate_file(&test_file);
                if guard.spec.policy.background_enabled
                    && background_eligible_with_cache(&guard, &test_file)
                    && queued_set.insert(test_file.clone())
                {
                    guard.pending_queue.push_back(test_file);
                }
            }
            self.condvar.notify_all();
            count
        };
        let root_path = guard.workspace.root.clone();
        let pending_bg_len = guard.pending_queue.len();
        let existing_persist_err = guard.cache.persistence_error.clone();
        drop(guard);
        if let Some(err_msg) = existing_persist_err {
            return Err(invalid(format!("CACHE_PERSISTENCE_FAILED: {err_msg}")).into());
        }
        self.flush_cache_detached_checked()?;
        Ok(serde_json::json!({
            "root": root_path,
            "invalidated_entries": removed,
            "pending_background_queue": pending_bg_len,
        }))
    }

    pub fn status(&self) -> serde_json::Value {
        let eps = self.recent_fs_events_per_sec();
        let active_fg = ACTIVE_FOREGROUND_RUNS.load(Ordering::Acquire);
        let env_paused =
            std::env::var_os("TCTX_PAUSE_BACKGROUND").is_some_and(|value| value == "1");
        let guard_opt = match self.state.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        let mut guard = match guard_opt {
            Some(g) => g,
            None => {
                // Non-blocking fast path when `state` is held by an active watcher reconcile or
                // test setup: serve the latest cached snapshot with refreshed adaptive pressure
                // telemetry instead of stalling status/UI polling for tens of seconds.
                if let Some((captured, _key, mut snap)) = self
                    .cached_status_snapshot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                {
                    let indexed_approx = self.indexed_file_count();
                    let p_snap = crate::pressure::current_snapshot(
                        active_fg,
                        self.policy_max_load_ratio_percent,
                        indexed_approx,
                        eps,
                        env_paused || !self.policy_bg_enabled,
                        self.policy_timeout_secs,
                    );
                    snap["state_busy"] = serde_json::json!(true);
                    snap["snapshot_age_ms"] = serde_json::json!(
                        u64::try_from(captured.elapsed().as_millis()).unwrap_or(u64::MAX)
                    );
                    snap["background_running"] =
                        serde_json::json!(self.bg_running_atomic.load(Ordering::Acquire));
                    snap["background_pending_queue"] =
                        serde_json::json!(self.bg_pending_atomic.load(Ordering::Acquire));
                    snap["background_in_flight"] =
                        serde_json::json!(self.bg_in_flight_atomic.load(Ordering::Acquire));
                    snap["adaptive"] = serde_json::json!({
                        "adaptive_enabled": p_snap.adaptive_enabled,
                        "pressure_level": p_snap.level.as_str(),
                        "load_1m": p_snap.load_1m,
                        "load_ratio_percent": p_snap.load_ratio_percent,
                        "cpu_psi_avg10": p_snap.cpu_psi_avg10,
                        "io_psi_avg10": p_snap.io_psi_avg10,
                        "mem_available_percent": p_snap.mem_available_percent,
                        "fg_cargo_jobs": p_snap.fg_cargo_jobs,
                        "bg_cargo_jobs": p_snap.bg_cargo_jobs,
                        "parallel_workers": p_snap.parallel_workers,
                        "watcher_debounce_ms": p_snap.watcher_debounce_ms,
                        "events_per_sec": eps,
                        "safety_scan_interval_secs": p_snap.safety_scan_interval_secs,
                        "resource_wait_cargo_secs": p_snap.resource_wait_cargo_secs,
                        "background_allowed": p_snap.background_allowed,
                    });
                    return snap;
                }
                self.lock_state()
            }
        };
        // Only drain synchronously on overflow OR when the background worker cannot drain
        // `fs_wake_pending` promptly (paused, disabled, or busy in a long build).
        if self.fs_overflow.load(Ordering::Acquire)
            || (self.fs_wake_pending.load(Ordering::Acquire)
                && (env_paused
                    || !guard.spec.policy.background_enabled
                    || guard.background_running))
        {
            self.drain_fs_events_locked(&mut guard);
        }
        self.sync_atomic_counters_locked(&guard);
        let status_key = StatusCacheKey {
            generation: guard.generation,
            wal_sequence: guard.cache.wal_sequence,
            cache_latest_len: guard.cache.latest_by_file.len(),
            total_cache_hits: guard.cache.total_cache_hits,
            total_delta_runs: guard.cache.total_delta_runs,
            total_background_runs: guard.cache.total_background_runs,
            ruff_cache_len: guard.ruff_cache.len(),
            bg_running: guard.background_running,
            pending_len: guard.pending_queue.len(),
            in_flight_len: guard.in_flight.len(),
            env_paused,
            watcher_overflow: self.fs_overflow.load(Ordering::Acquire),
        };
        if let Some((captured, cached_key, mut snap)) = self
            .cached_status_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            && cached_key == status_key
            && captured.elapsed() < Duration::from_secs(3)
        {
            let indexed_total_files = guard.graph.files.len();
            let policy_max_load = guard.spec.policy.background_max_load_ratio_percent;
            let policy_timeout_secs = guard.spec.policy.pytest_timeout_secs;
            let bg_disabled = env_paused || !guard.spec.policy.background_enabled;
            let watch_events_drained = guard.watch_events_drained;
            let watcher_overflows_total = guard.watcher_overflows_total;
            drop(guard);
            let p_snap = crate::pressure::current_snapshot(
                active_fg,
                policy_max_load,
                indexed_total_files,
                eps,
                bg_disabled,
                policy_timeout_secs,
            );
            snap["state_busy"] = serde_json::json!(false);
            snap["watch_events_drained"] = serde_json::json!(watch_events_drained);
            snap["watcher_overflows_total"] = serde_json::json!(watcher_overflows_total);
            snap["adaptive"] = serde_json::json!({
                "adaptive_enabled": p_snap.adaptive_enabled,
                "pressure_level": p_snap.level.as_str(),
                "load_1m": p_snap.load_1m,
                "load_ratio_percent": p_snap.load_ratio_percent,
                "cpu_psi_avg10": p_snap.cpu_psi_avg10,
                "io_psi_avg10": p_snap.io_psi_avg10,
                "mem_available_percent": p_snap.mem_available_percent,
                "fg_cargo_jobs": p_snap.fg_cargo_jobs,
                "bg_cargo_jobs": p_snap.bg_cargo_jobs,
                "parallel_workers": p_snap.parallel_workers,
                "watcher_debounce_ms": p_snap.watcher_debounce_ms,
                "events_per_sec": eps,
                "safety_scan_interval_secs": p_snap.safety_scan_interval_secs,
                "resource_wait_cargo_secs": p_snap.resource_wait_cargo_secs,
                "background_allowed": p_snap.background_allowed,
            });
            return snap;
        }
        let total_tests = guard.graph.dep_hash_for_test.len();
        let mut cached_passed = 0usize;
        let mut cached_failed = 0usize;
        let mut uncached = 0usize;
        for (test_file, dep_hash) in &guard.graph.dep_hash_for_test {
            if !Self::is_test_cacheable_in_graph(&guard, test_file) {
                uncached += 1;
                continue;
            }
            match guard.cache.get_matching(test_file, dep_hash) {
                Some(rec) if rec.outcome.is_green() => cached_passed += 1,
                Some(_) => cached_failed += 1,
                None => uncached += 1,
            }
        }
        let root = guard.workspace.root.clone();
        let pytest_cmd = guard.spec.effective_pytest_cmd();
        let cargo_cmd = guard.spec.effective_cargo_cmd();
        let frontend_test_cmd = guard.spec.effective_frontend_test_cmd();
        let indexed_rust_files = guard
            .graph
            .files
            .keys()
            .filter(|k| k.ends_with(".rs"))
            .count();
        let indexed_frontend_files = guard
            .graph
            .files
            .keys()
            .filter(|k| crate::ast_graph::is_frontend_source_path(k))
            .count();
        let total_rust_test_files = guard
            .graph
            .dep_hash_for_test
            .keys()
            .filter(|k| k.ends_with(".rs"))
            .count();
        let total_frontend_test_files = guard
            .graph
            .dep_hash_for_test
            .keys()
            .filter(|k| crate::ast_graph::is_frontend_source_path(k))
            .count();
        let total_python_test_files = guard
            .graph
            .dep_hash_for_test
            .keys()
            .filter(|k| k.ends_with(".py"))
            .count();
        let background_safe_only = guard.spec.policy.background_safe_only;
        let bg_env_paused =
            std::env::var_os("TCTX_PAUSE_BACKGROUND").is_some_and(|value| value == "1");
        let background_paused = bg_env_paused || !guard.spec.policy.background_enabled;
        let background_pause_reason: Option<&str> = if bg_env_paused {
            Some("TCTX_PAUSE_BACKGROUND")
        } else if !guard.spec.policy.background_enabled {
            Some("policy_disabled")
        } else {
            None
        };
        let graph_incomplete = Self::is_graph_incomplete(&guard);
        let discovery_budget_exceeded = guard.graph.discovery_budget_exceeded;
        let py_env_uncacheable = guard.py_env_uncacheable;
        let rs_env_uncacheable = guard.rs_env_uncacheable;
        let fe_env_uncacheable = guard.fe_env_uncacheable;
        let required_watches_incomplete = guard.required_watches_incomplete;
        let inventory_incomplete = guard.inventory_incomplete;
        let unreadable_files_count = guard.unreadable_files.len();
        let untrackable_test_files = guard.graph.untrackable_tests.len();
        let top_untrackable_reasons: Vec<serde_json::Value> = guard
            .graph
            .top_untrackable_taint_sources(5)
            .into_iter()
            .map(|(reason, count)| serde_json::json!({ "reason": reason, "count": count }))
            .collect();
        let cacheable_test_files = guard
            .graph
            .dep_hash_for_test
            .keys()
            .filter(|tf| Self::is_test_cacheable_in_graph(&guard, tf))
            .count();
        let background_deferred = guard.background_runs_deferred_load;
        let generation = guard.generation;
        let environment_fingerprint = guard.graph.environment_hash.clone();
        let non_python_environment_fingerprint =
            guard.graph.non_python_environment_hash.clone();
        let frontend_environment_fingerprint =
            guard.graph.frontend_environment_hash.clone();
        let watch_events_drained = guard.watch_events_drained;
        let watcher_overflows_total = guard.watcher_overflows_total;
        let background_batches = guard.background_batches;
        let prediction_enqueues = guard.prediction_enqueues;
        let environment_check_age_ms =
            u64::try_from(guard.last_environment_check.elapsed().as_millis()).unwrap_or(u64::MAX);
        let safety_scan_age_ms =
            u64::try_from(guard.last_safety_scan.elapsed().as_millis()).unwrap_or(u64::MAX);
        let watched_directories = guard.watched_dirs.len();
        let watcher_overflow = self.fs_overflow.load(Ordering::Acquire);
        let cache_storage = guard.cache.storage_metrics();
        let indexed_python_files = guard
            .graph
            .files
            .keys()
            .filter(|k| k.ends_with(".py"))
            .count();
        let indexed_total_files = guard.graph.files.len();
        let ruff_cached_files = guard.ruff_cache.len();
        let ruff_diagnostics_count: usize = guard
            .graph
            .files
            .iter()
            .filter(|(p, _)| {
                p.ends_with(".py")
                    || p.ends_with(".rs")
                    || crate::ast_graph::is_frontend_source_path(p)
            })
            .filter_map(|(p, n)| {
                guard
                    .ruff_cache
                    .get(p.as_str())
                    .filter(|e| e.sha256 == n.sha256)
            })
            .map(|e| e.diagnostics.len())
            .sum();
        let policy_max_load = guard.spec.policy.background_max_load_ratio_percent;
        let policy_timeout_secs = guard.spec.policy.pytest_timeout_secs;
        let pressure_snap = crate::pressure::current_snapshot(
            active_fg,
            policy_max_load,
            indexed_total_files,
            eps,
            env_paused || !guard.spec.policy.background_enabled,
            policy_timeout_secs,
        );
        let adaptive_json = serde_json::json!({
            "adaptive_enabled": pressure_snap.adaptive_enabled,
            "pressure_level": pressure_snap.level.as_str(),
            "load_1m": pressure_snap.load_1m,
            "load_ratio_percent": pressure_snap.load_ratio_percent,
            "cpu_psi_avg10": pressure_snap.cpu_psi_avg10,
            "io_psi_avg10": pressure_snap.io_psi_avg10,
            "mem_available_percent": pressure_snap.mem_available_percent,
            "fg_cargo_jobs": pressure_snap.fg_cargo_jobs,
            "bg_cargo_jobs": pressure_snap.bg_cargo_jobs,
            "parallel_workers": pressure_snap.parallel_workers,
            "watcher_debounce_ms": pressure_snap.watcher_debounce_ms,
            "events_per_sec": eps,
            "safety_scan_interval_secs": pressure_snap.safety_scan_interval_secs,
            "resource_wait_cargo_secs": pressure_snap.resource_wait_cargo_secs,
            "background_allowed": pressure_snap.background_allowed,
        });
        let payload = serde_json::json!({
            "root": root,
            "pytest_cmd": pytest_cmd,
            "cargo_cmd": cargo_cmd,
            "frontend_test_cmd": frontend_test_cmd,
            "indexed_total_files": indexed_total_files,
            "indexed_python_files": indexed_python_files,
            "indexed_rust_files": indexed_rust_files,
            "indexed_frontend_files": indexed_frontend_files,
            "total_test_files": total_tests,
            "total_python_test_files": total_python_test_files,
            "total_rust_test_files": total_rust_test_files,
            "total_frontend_test_files": total_frontend_test_files,
            "cached_passed_files": cached_passed,
            "cached_failed_files": cached_failed,
            "uncached_or_stale_files": uncached,
            "ruff_cached_files": ruff_cached_files,
            "ruff_diagnostics_count": ruff_diagnostics_count,
            "background_pending_queue": guard.pending_queue.len(),
            "background_in_flight": guard.in_flight.len(),
            "background_running": guard.background_running,
            "last_background_error": guard.last_background_error,
            "last_watcher_error": guard.last_watcher_error,
            "total_saved_ms": guard.cache.total_saved_ms,
            "total_cache_hits": guard.cache.total_cache_hits,
            "total_delta_runs": guard.cache.total_delta_runs,
            "total_background_runs": guard.cache.total_background_runs,
            "background_safe_only": background_safe_only,
            "background_runs_deferred_load": background_deferred,
            "watcher_overflow_pending": watcher_overflow,
            "generation": generation,
            "watch_events_drained": watch_events_drained,
            "watcher_overflows_total": watcher_overflows_total,
            "background_batches": background_batches,
            "prediction_enqueues": prediction_enqueues,
            "environment_check_age_ms": environment_check_age_ms,
            "safety_scan_age_ms": safety_scan_age_ms,
            "watched_directories": watched_directories,
            "cache_quarantined_keys": guard.cache.quarantined_keys.len(),
            "cache_persistence_error": guard.cache.persistence_error,
            "cache_storage": cache_storage,
        });
        drop(guard);
        let zygote = match self.zygote.try_lock() {
            Ok(z) => z.status(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().status(),
            Err(std::sync::TryLockError::WouldBlock) => serde_json::json!({
                "running": true,
                "busy": true,
            }),
        };
        let mut payload = payload;
        payload["environment_fingerprint"] = serde_json::json!(environment_fingerprint);
        payload["non_python_environment_fingerprint"] =
            serde_json::json!(non_python_environment_fingerprint);
        payload["frontend_environment_fingerprint"] =
            serde_json::json!(frontend_environment_fingerprint);
        payload["zygote"] = zygote;
        payload["background_paused"] = serde_json::json!(background_paused);
        payload["background_pause_reason"] = serde_json::json!(background_pause_reason);
        payload["cacheable_test_files"] = serde_json::json!(cacheable_test_files);
        payload["untrackable_test_files"] = serde_json::json!(untrackable_test_files);
        payload["top_untrackable_reasons"] = serde_json::json!(top_untrackable_reasons);
        payload["graph_incomplete"] = serde_json::json!(graph_incomplete);
        payload["discovery_budget_exceeded"] = serde_json::json!(discovery_budget_exceeded);
        payload["py_env_uncacheable"] = serde_json::json!(py_env_uncacheable);
        payload["rs_env_uncacheable"] = serde_json::json!(rs_env_uncacheable);
        payload["fe_env_uncacheable"] = serde_json::json!(fe_env_uncacheable);
        payload["required_watches_incomplete"] = serde_json::json!(required_watches_incomplete);
        payload["inventory_incomplete"] = serde_json::json!(inventory_incomplete);
        payload["unreadable_files_count"] = serde_json::json!(unreadable_files_count);
        payload["state_busy"] = serde_json::json!(false);
        payload["adaptive"] = adaptive_json;
        *self
            .cached_status_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), status_key, payload.clone()));
        payload
    }

    pub fn graph_info(&self, file: &str) -> Result<FileGraphInfo> {
        let mut guard = self.lock_state();
        self.touch_activity_locked(&mut guard);
        self.drain_fs_events_locked(&mut guard);
        let norm_file = normalize_target_for_root(&guard.workspace.root, file);
        self.ingest_explicit_paths_locked(&mut guard, std::slice::from_ref(&norm_file));
        self.maybe_safety_reconcile_locked(&mut guard);
        guard.graph.file_graph_info(&norm_file).ok_or_else(|| {
            let suggestions = guard
                .graph
                .suggest_closest_targets(std::slice::from_ref(&norm_file));
            let hint = if suggestions.is_empty() {
                String::new()
            } else {
                format!("; did_you_mean=[{}]", suggestions.join(", "))
            };
            invalid(format!(
                "file is not indexed in the TCTX polyglot AST graph: {norm_file}{hint}"
            ))
            .into()
        })
    }

    pub fn affected(&self, files: &[String], use_git_diff: bool) -> Result<serde_json::Value> {
        self.refresh_cache_from_disk_if_changed();
        let workspace_root = {
            let mut guard = self.lock_state();
            self.touch_activity_locked(&mut guard);
            self.drain_fs_events_locked(&mut guard);
            self.ingest_explicit_paths_locked(&mut guard, files);
            self.maybe_foreground_safety_reconcile_locked(&mut guard);
            guard.workspace.root.clone()
        };

        let changed_files = if !files.is_empty() {
            normalize_targets_for_root(&workspace_root, files)
        } else if use_git_diff {
            let raw_dirty =
                normalize_targets_for_root(&workspace_root, &git_dirty_files(&workspace_root)?);
            let guard = self.lock_state();
            expand_dirty_paths_for_graph(&guard.graph, &raw_dirty)
        } else {
            Vec::new()
        };

        if !changed_files.is_empty() {
            let probe_scope = {
                let guard = self.lock_state();
                ProbeScope::for_request(
                    &guard.spec.root,
                    &guard.graph,
                    &changed_files,
                    None,
                    None,
                )
            };
            self.warm_environment_probes_scoped_if_stale(probe_scope, Duration::from_secs(60));
        }

        let mut fast_lint_changed: Vec<String> = Vec::new();
        let mut rs_lint_changed: Vec<String> = Vec::new();
        let mut all_lint_changed: Vec<String> = Vec::new();
        for f in &changed_files {
            if f.ends_with(".py") || crate::ast_graph::is_frontend_source_path(f) {
                fast_lint_changed.push(f.clone());
                all_lint_changed.push(f.clone());
            } else if f.ends_with(".rs") {
                rs_lint_changed.push(f.clone());
                all_lint_changed.push(f.clone());
            }
        }
        if !fast_lint_changed.is_empty() {
            const MAX_SYNC_AFFECTED_LINT_UNDER_PRESSURE: usize = 8;
            let under_high_pressure = crate::pressure::adaptive_enabled()
                && crate::pressure::current_pressure_level() >= crate::pressure::PressureLevel::High;
            if under_high_pressure && fast_lint_changed.len() > MAX_SYNC_AFFECTED_LINT_UNDER_PRESSURE
            {
                let (sync_slice, deferred_slice) =
                    fast_lint_changed.split_at(MAX_SYNC_AFFECTED_LINT_UNDER_PRESSURE);
                let sync_vec = sync_slice.to_vec();
                {
                    let mut guard = self.lock_state();
                    if guard.spec.policy.background_enabled {
                        for f in deferred_slice {
                            guard.pending_ruff_files.insert(f.clone());
                        }
                        self.condvar.notify_all();
                    }
                }
                self.ensure_ruff_cached_unlocked(&sync_vec);
            } else {
                self.ensure_ruff_cached_unlocked(&fast_lint_changed);
            }
        }
        let mut rust_lint_status: Option<&'static str> = None;
        if !rs_lint_changed.is_empty() {
            // Avoid blocking read-only test_affected on heavy `cargo clippy --all-targets`;
            // enqueue uncached Rust files for background clippy when background execution is enabled.
            let mut guard = self.lock_state();
            let bg_enabled = guard.spec.policy.background_enabled && !rust_background_paused();
            let mut uncached_rs = false;
            for f in &rs_lint_changed {
                if let Some(node) = guard.graph.files.get(f)
                    && !guard
                        .ruff_cache
                        .get(f.as_str())
                        .is_some_and(|e| e.sha256 == node.sha256)
                {
                    uncached_rs = true;
                    if bg_enabled {
                        guard.pending_ruff_files.insert(f.clone());
                    }
                }
            }
            if uncached_rs {
                if bg_enabled {
                    rust_lint_status = Some("queued_in_background");
                    self.condvar.notify_all();
                } else {
                    rust_lint_status = Some("unavailable_background_disabled");
                }
            }
        }
        let mut guard = self.lock_state();
        let ruff_diagnostics = Self::collect_ruff_diagnostics_locked(&mut guard, &all_lint_changed);

        let mut affected_modules = guard.graph.affected_modules(&changed_files);
        let mut untested_modified_files = guard.graph.untested_modified_files(&changed_files);
        let suggested_tests = guard
            .graph
            .suggest_tests_for_untested(&untested_modified_files);
        let test_conventions = guard.graph.test_conventions_summary();
        let affected_raw: Vec<AffectedTest> = guard.graph.affected_tests(&changed_files);
        let total_affected = affected_raw.len();
        let mut items = Vec::with_capacity(total_affected);
        for a in affected_raw {
            let f_key = flight_key(&a.test_file, &a.dep_hash);
            let (cache_state, last_duration_ms) = if guard.in_flight.contains(&f_key) {
                ("running_in_background".to_string(), None)
            } else if !Self::is_graph_incomplete(&guard)
                && let Some(rec) = guard.cache.get_matching(&a.test_file, &a.dep_hash)
                && rec.dynamic_dependencies_complete
            {
                (
                    format!("cached_{}", rec.outcome.as_str()),
                    Some(rec.duration_ms),
                )
            } else if guard.pending_queue.contains(&a.test_file) {
                ("queued_in_background".to_string(), None)
            } else {
                ("uncached".to_string(), None)
            };
            items.push(AffectedTestStatus {
                test_file: a.test_file,
                dep_hash: a.dep_hash,
                cache_state,
                last_duration_ms,
                test_symbols: a.test_symbols,
                reason_chain: a.reason_chain,
            });
        }
        if items.len() > 30 {
            items.sort_by(|a, b| {
                a.reason_chain
                    .len()
                    .cmp(&b.reason_chain.len())
                    .then_with(|| a.test_file.cmp(&b.test_file))
            });
            items.truncate(30);
        }
        affected_modules.truncate(30);
        untested_modified_files.truncate(30);

        let mut payload = serde_json::json!({
            "root": guard.workspace.root,
            "changed_files": changed_files,
            "affected_modules": affected_modules,
            "total_affected_test_files": total_affected,
            "affected_tests": items,
            "untested_modified_files": untested_modified_files,
            "suggested_tests": suggested_tests,
            "test_conventions": test_conventions,
            "ruff_errors_count": ruff_diagnostics.len(),
            "ruff_diagnostics": ruff_diagnostics,
        });
        if let Some(status) = rust_lint_status
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("rust_lint_status".into(), serde_json::Value::String(status.to_string()));
        }
        Ok(payload)
    }

    pub fn check_ruff(&self, files: &[String], fix: bool) -> Result<serde_json::Value> {
        let (workspace_root, spec_snapshot, target_py_files, authorized_crates, all_rs_files) = {
            let mut guard = self.lock_state();
            self.touch_activity_locked(&mut guard);
            self.drain_fs_events_locked(&mut guard);
            self.ingest_explicit_paths_locked(&mut guard, files);
            self.maybe_safety_reconcile_locked(&mut guard);
            let root_path = guard.workspace.root.clone();
            let norm_files = normalize_targets_for_root(&root_path, files);
            let authorized_crates = if norm_files.is_empty() {
                guard.graph.files.keys().filter(|k| k.ends_with(".rs")).map(|k| rust_crate_dir_on_disk(&root_path, k)).collect::<BTreeSet<String>>()
            } else { authorized_clippy_fix_crates(&root_path, &norm_files, &guard.graph.files) };

            let target_py_files: Vec<String> = if !norm_files.is_empty() {
                let mut set = BTreeSet::new();
                for raw in &norm_files {
                    let raw_trimmed = raw
                        .split("::")
                        .next()
                        .unwrap_or(raw)
                        .trim()
                        .replace('\\', "/");
                    let is_root_equiv = raw_trimmed == "." || raw_trimmed == "./";
                    let norm = raw_trimmed
                        .trim_start_matches("./")
                        .trim_end_matches('/');
                    if norm.ends_with(".py")
                        || norm.ends_with(".rs")
                        || crate::ast_graph::is_frontend_source_path(norm)
                    {
                        set.insert(norm.to_string());
                    } else {
                        let prefix = if is_root_equiv || norm.is_empty() || norm == "." {
                            String::new()
                        } else {
                            format!("{norm}/")
                        };
                        for k in guard.graph.files.keys() {
                            if (k.ends_with(".py")
                                || k.ends_with(".rs")
                                || crate::ast_graph::is_frontend_source_path(k))
                                && (prefix.is_empty() || k.starts_with(&prefix))
                            {
                                set.insert(k.clone());
                            }
                        }
                    }
                }
                set.into_iter().collect()
            } else {
                let raw_dirty = git_dirty_files(&root_path).unwrap_or_default();
                let dirty: Vec<String> = expand_dirty_paths_for_graph(&guard.graph, &raw_dirty)
                    .into_iter()
                    .filter(|f| {
                        (f.ends_with(".py")
                            || f.ends_with(".rs")
                            || crate::ast_graph::is_frontend_source_path(f))
                            && guard.graph.files.contains_key(f)
                    })
                    .collect();
                if !dirty.is_empty() { dirty } else {
                    let default_rs_crates: Option<BTreeSet<String>> = if is_cargo_workspace_root(&root_path)
                        && !parse_cargo_workspace_manifest(&root_path).default_members.is_empty()
                    {
                        let dirs: BTreeSet<String> = discover_cargo_workspace_member_dirs(&root_path, true).into_iter().collect();
                        (!dirs.is_empty()).then_some(dirs)
                    } else { None };
                    guard.graph.files.keys().filter(|k| {
                        if k.ends_with(".rs") {
                            default_rs_crates.as_ref().is_none_or(|d| {
                                let cd = rust_crate_dir_on_disk(&root_path, k);
                                d.contains(if cd.is_empty() { "." } else { cd.as_str() })
                            })
                        } else { k.ends_with(".py") || crate::ast_graph::is_frontend_source_path(k) }
                    }).cloned().collect()
                }
            };
            let all_rs_files: Vec<String> = guard
                .graph
                .files
                .keys()
                .filter(|k| k.ends_with(".rs"))
                .cloned()
                .collect();
            (
                root_path,
                guard.spec.clone(),
                target_py_files,
                authorized_crates,
                all_rs_files,
            )
        };

        if fix && !target_py_files.is_empty() {
            let fix_files: Vec<String> = target_py_files.iter().filter(|f| !f.ends_with(".rs") || authorized_crates.contains(&rust_crate_dir_on_disk(&workspace_root, f))).cloned().collect();
            if !fix_files.is_empty() {
                let touched_crates: BTreeSet<String> = fix_files.iter().filter(|f| f.ends_with(".rs")).map(|f| rust_crate_dir_on_disk(&workspace_root, f)).collect();
                let mut reconcile_targets: BTreeSet<String> = fix_files.iter().cloned().collect();
                if !touched_crates.is_empty() {
                    for rs in &all_rs_files {
                        if touched_crates.contains(&rust_crate_dir_on_disk(&workspace_root, rs)) { reconcile_targets.insert(rs.clone()); }
                    }
                }
                let reconcile_vec: Vec<String> = reconcile_targets.into_iter().collect();
                let _ = execute_ruff_check(&spec_snapshot, &fix_files, true);
                let mut guard = self.lock_state();
                Self::reconcile_live_files_locked(&mut guard, Some(&reconcile_vec));
                for f in &reconcile_vec {
                    guard.ruff_cache.remove(f);
                }
            }
        }
        self.ensure_ruff_cached_unlocked(&target_py_files);
        let mut guard = self.lock_state();
        let diagnostics = Self::collect_ruff_diagnostics_locked(&mut guard, &target_py_files);
        let unchecked_files: Vec<String> = target_py_files
            .iter()
            .filter(|f| {
                // Missing/unindexed explicit targets must be reported as unchecked (status=error),
                // never silently treated as passing lint.
                guard.graph.files.get(f.as_str()).is_none_or(|node| {
                    !guard
                        .ruff_cache
                        .get(f.as_str())
                        .is_some_and(|entry| entry.sha256 == node.sha256)
                })
            })
            .cloned()
            .collect();
        let status = if !unchecked_files.is_empty() {
            "error"
        } else if diagnostics.is_empty() {
            "passed"
        } else {
            "failed"
        };
        let mut payload = serde_json::json!({
            "root": workspace_root,
            "status": status,
            "fixed": fix,
            "checked_files_count": target_py_files.len().saturating_sub(unchecked_files.len()),
            "ruff_errors_count": diagnostics.len(),
            "ruff_diagnostics": diagnostics,
        });
        if !unchecked_files.is_empty()
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("unchecked_files".into(), serde_json::json!(unchecked_files));
        }
        Ok(payload)
    }

    pub fn explain_failures(&self) -> Result<serde_json::Value> {
        let mut guard = self.lock_state();
        self.touch_activity_locked(&mut guard);
        self.drain_fs_events_locked(&mut guard);
        let raw_dirty = git_dirty_files(&guard.workspace.root).unwrap_or_default();
        let dirty = expand_dirty_paths_for_graph(&guard.graph, &raw_dirty);
        let mut failing_files = Vec::new();
        let mut all_failures = Vec::new();
        let mut culprits = BTreeSet::new();
        for (test_file, rec) in &guard.cache.latest_by_file {
            if !rec.outcome.is_green() {
                failing_files.push(test_file.clone());
                all_failures.extend(extract_structured_failures(
                    test_file,
                    &rec.failed_nodeids,
                    &rec.output_snippet,
                ));
                let deps = guard.graph.transitive_deps_for(test_file);
                for d in &dirty {
                    let norm = d.trim().trim_start_matches("./").replace('\\', "/");
                    if deps.contains(&norm) || norm == *test_file {
                        culprits.insert(norm);
                    }
                }
            }
        }
        Ok(serde_json::json!({
            "root": guard.workspace.root,
            "failing_test_files": failing_files,
            "structured_failures": all_failures,
            "suspected_culprit_files": culprits.into_iter().collect::<Vec<_>>(),
            "flaky_tests": guard.cache.flaky_test_files(),
        }))
    }

    pub fn export_cache_bundle(&self) -> Result<serde_json::Value> {
        let guard = self.lock_state();
        Ok(guard.cache.export_bundle())
    }

    pub fn import_cache_bundle(&self, bundle: &serde_json::Value) -> Result<serde_json::Value> {
        let (root_path, imported) = {
            let mut guard = self.lock_state();
            let policy = guard.spec.policy.clone();
            let imported = guard.cache.import_bundle(bundle, &policy);
            (guard.workspace.root.clone(), imported)
        };
        self.flush_cache_detached();
        Ok(serde_json::json!({
            "root": root_path,
            "imported_records": imported,
        }))
    }

    pub(super) fn ensure_ruff_cached_unlocked(&self, py_files: &[String]) {
        self.ensure_ruff_cached_unlocked_tracked(py_files, None);
    }

    pub(super) fn ensure_ruff_cached_unlocked_tracked(
        &self,
        py_files: &[String],
        active_pgids: Option<&Mutex<BTreeSet<i32>>>,
    ) {
        for _attempt in 0..3 {
            let (spec, uncached, expected_shas, start_cfg_gens, start_crate_gens, rs_target_fps) = {
                let mut guard = self.lock_state();
                let mut uncached = Vec::new();
                let mut expected_shas = BTreeMap::new();
                let mut crate_gens: std::collections::HashMap<String, u64> =
                    std::collections::HashMap::new();
                let mut crate_fps: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                let mut rs_target_fps: BTreeMap<(String, String), (String, Vec<String>)> =
                    BTreeMap::new();
                let ws_root = guard.workspace.root.clone();
                let rs_cfg_gen = guard.ruff_rs_config_gen;
                for f in py_files {
                    if !f.ends_with(".py")
                        && !f.ends_with(".rs")
                        && !crate::ast_graph::is_frontend_source_path(f)
                    {
                        continue;
                    }
                    let Some(sha) = guard.graph.files.get(f).map(|n| n.sha256.clone()) else {
                        continue;
                    };
                    if !guard
                        .ruff_cache
                        .get(f.as_str())
                        .is_some_and(|entry| entry.sha256 == sha)
                    {
                        if f.ends_with(".rs") {
                            let crate_dir = rust_crate_dir_on_disk(&ws_root, f);
                            let cur_gen = guard
                                .ruff_crate_generations
                                .get(&crate_dir)
                                .copied()
                                .unwrap_or(0);
                            let fp = crate_fps
                                .entry(crate_dir.clone())
                                .or_insert_with(|| {
                                    super::clippy_cache::compute_crate_clippy_fingerprint(
                                        &guard.graph,
                                        &crate_dir,
                                        rs_cfg_gen,
                                        cur_gen,
                                    )
                                })
                                .clone();
                            if let Some(target_key) =
                                super::clippy_cache::target_key_for_file(&ws_root, &crate_dir, f)
                            {
                                if let Some(mut cached_diags) = guard
                                    .clippy_target_cache
                                    .lookup_file(&crate_dir, &target_key, &fp, f)
                                {
                                    cached_diags.truncate(100);
                                    guard.ruff_cache_tick =
                                        guard.ruff_cache_tick.saturating_add(1);
                                    let tick = guard.ruff_cache_tick;
                                    guard.ruff_cache.insert(
                                        f.clone(),
                                        RuffCacheEntry {
                                            sha256: sha,
                                            diagnostics: cached_diags,
                                            access_tick: tick,
                                        },
                                    );
                                    continue;
                                }
                                rs_target_fps
                                    .entry((crate_dir.clone(), target_key))
                                    .or_insert_with(|| (fp, Vec::new()))
                                    .1
                                    .push(f.clone());
                            }
                            let cur_gen = guard
                                .ruff_crate_generations
                                .get(&crate_dir)
                                .copied()
                                .unwrap_or(0);
                            crate_gens.insert(crate_dir, cur_gen);
                        }
                        uncached.push(f.clone());
                        expected_shas.insert(f.clone(), sha);
                    }
                }
                (
                    guard.spec.clone(),
                    uncached,
                    expected_shas,
                    (
                        guard.ruff_py_config_gen,
                        guard.ruff_rs_config_gen,
                        guard.ruff_fe_config_gen,
                    ),
                    crate_gens,
                    rs_target_fps,
                )
            };
            if uncached.is_empty() {
                return;
            }
            let (by_file, checked_files) =
                execute_ruff_check_tracked(&spec, &uncached, false, active_pgids);
            let mut guard = self.lock_state();
            // Drain watcher events before validating hashes/generations so edits made during
            // the lint subprocess are immediately reflected and retried.
            self.drain_fs_events_locked(&mut guard);
            let has_py = uncached.iter().any(|f| f.ends_with(".py"));
            let has_rs = uncached.iter().any(|f| f.ends_with(".rs"));
            let has_fe = uncached
                .iter()
                .any(|f| crate::ast_graph::is_frontend_source_path(f));
            let cfg_changed = (has_py && guard.ruff_py_config_gen != start_cfg_gens.0)
                || (has_rs && guard.ruff_rs_config_gen != start_cfg_gens.1)
                || (has_fe && guard.ruff_fe_config_gen != start_cfg_gens.2);
            if cfg_changed {
                // Relevant ecosystem lint config changed while subprocess was in flight; retry.
                continue;
            }
            let batch_size = expected_shas.len();
            let protected: std::collections::HashSet<&str> =
                py_files.iter().map(String::as_str).collect();
            let mut any_stale = false;
            for (file, sha) in expected_shas {
                // Never cache files whose linter invocation failed to spawn, timed out, or emitted invalid JSON.
                if !checked_files.contains(&file) {
                    continue;
                }
                // Guard against out-of-order concurrent lint jobs and Rust crate-wide invalidations
                let still_current = guard
                    .graph
                    .files
                    .get(&file)
                    .is_some_and(|node| node.sha256 == sha);
                let crate_still_current = if file.ends_with(".rs") {
                    let crate_dir = rust_crate_dir_on_disk(&guard.workspace.root, &file);
                    let cur_gen = guard.ruff_crate_generations.get(&crate_dir).copied().unwrap_or(0);
                    start_crate_gens.get(&crate_dir).copied().unwrap_or(0) == cur_gen
                } else { true };
                if !still_current || !crate_still_current {
                    any_stale = true;
                    continue;
                }
                let mut diags = by_file.get(&file).cloned().unwrap_or_default();
                diags.truncate(100);
                guard.ruff_cache_tick = guard.ruff_cache_tick.saturating_add(1);
                let tick = guard.ruff_cache_tick;
                guard.ruff_cache.insert(
                    file,
                    RuffCacheEntry {
                        sha256: sha,
                        diagnostics: diags,
                        access_tick: tick,
                    },
                );
            }
            if !any_stale {
                // Only cache per-(crate_dir, target_key) when a crate had strictly ONE target in
                // this clippy invocation so `--lib --profile test` is never conflated with a
                // multi-target batch where `--profile test` was omitted.
                let mut targets_per_crate: BTreeMap<String, usize> = BTreeMap::new();
                for (crate_dir, _) in rs_target_fps.keys() {
                    *targets_per_crate.entry(crate_dir.clone()).or_insert(0) += 1;
                }
                for ((crate_dir, target_key), (fp, target_files)) in rs_target_fps {
                    if targets_per_crate.get(&crate_dir).copied().unwrap_or(0) == 1
                        && !target_files.is_empty()
                        && target_files.iter().all(|f| checked_files.contains(f))
                        && start_crate_gens.get(&crate_dir).copied().unwrap_or(0)
                            == guard
                                .ruff_crate_generations
                                .get(&crate_dir)
                                .copied()
                                .unwrap_or(0)
                    {
                        let crate_prefix = if crate_dir.is_empty() {
                            String::new()
                        } else {
                            format!("{crate_dir}/")
                        };
                        let mut target_diags: BTreeMap<String, Vec<RuffDiagnostic>> =
                            BTreeMap::new();
                        for (df, dlist) in &by_file {
                            if crate_prefix.is_empty() || df.starts_with(crate_prefix.as_str()) {
                                target_diags.insert(df.clone(), dlist.clone());
                            }
                        }
                        guard.clippy_target_cache.insert(
                            crate_dir,
                            target_key,
                            fp,
                            target_diags,
                        );
                    }
                }
            }
            let max_entries = 4096usize.max(batch_size);
            if guard.ruff_cache.len() > max_entries {
                let excess = guard
                    .ruff_cache
                    .len()
                    .saturating_sub(max_entries.saturating_sub(512).max(batch_size));
                let mut entries: Vec<(u64, String)> = guard
                    .ruff_cache
                    .iter()
                    .filter(|(k, _)| !protected.contains(k.as_str()))
                    .map(|(k, v)| (v.access_tick, k.clone()))
                    .collect();
                if excess < entries.len() {
                    entries.select_nth_unstable_by_key(excess, |(tick, _)| *tick);
                    entries.truncate(excess);
                }
                for (_, k) in entries {
                    guard.ruff_cache.remove(&k);
                }
            }
            if !any_stale {
                return;
            }
        }
    }

    pub(super) fn collect_ruff_diagnostics_locked(
        guard: &mut RootState,
        py_files: &[String],
    ) -> Vec<RuffDiagnostic> {
        let mut out = Vec::new();
        for f in py_files {
            if let Some(sha) = guard.graph.files.get(f).map(|n| n.sha256.clone()) {
                guard.ruff_cache_tick = guard.ruff_cache_tick.saturating_add(1);
                let tick = guard.ruff_cache_tick;
                if let Some(entry) = guard.ruff_cache.get_mut(f.as_str())
                    && entry.sha256 == sha
                {
                    entry.access_tick = tick;
                    out.extend(entry.diagnostics.iter().cloned());
                }
            }
        }
        out
    }

}

