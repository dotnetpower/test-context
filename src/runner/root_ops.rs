//! State locking, cache synchronization, lease/eviction, shutdown, and queue helpers
//! for `ManagedRoot`.
use std::time::Duration;

use super::*;

impl ManagedRoot {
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
}
