use super::*;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

impl ThreadManager {
    /// Removes the thread from the manager's internal map, though the thread is stored
    /// as `Arc<CodexThread>`, it is possible that other references to it exist elsewhere.
    /// Returns the thread if the thread was found and removed.
    pub async fn remove_thread(&self, thread_id: &ThreadId) -> Option<Arc<CodexThread>> {
        self.state.remove_thread(thread_id).await
    }

    /// Remove a thread only when the currently loaded instance is the expected one.
    #[doc(hidden)]
    pub async fn remove_thread_if_same(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        self.state
            .remove_thread_if_same(thread_id, expected_thread)
            .await
    }

    /// Observe positive shutdown proof, then retire this exact generation and
    /// ID-keyed consumers under the replacement publication lease (not the map
    /// lock). A replacement is not cleaned up and its creation is reannounced.
    /// An unconfirmed exact generation returns an error without running cleanup.
    #[doc(hidden)]
    pub async fn retire_thread_with_cleanup<F, Fut>(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        shutdown_timeout: Duration,
        allow_confirmed_loop_failure: bool,
        cleanup: F,
    ) -> CodexResult<bool>
    where
        F: FnOnce(bool, bool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.state
            .retire_thread_with_cleanup(
                thread_id,
                expected_thread,
                shutdown_timeout,
                allow_confirmed_loop_failure,
                cleanup,
            )
            .await
    }

    /// Clean ID-keyed consumers only while replacement publication is fenced
    /// and the ID is still absent. No global registry lock spans the callback.
    pub async fn cleanup_absent_thread_with<F, Fut>(&self, thread_id: ThreadId, cleanup: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _lease = self.state.acquire_thread_registry_lease(thread_id).await;
        if self.state.threads.read().await.contains_key(&thread_id) {
            return false;
        }
        cleanup().await;
        true
    }

    /// Roll back a newly spawned thread that failed before its creator could
    /// publish a successful response.
    /// Returns true only after shutdown and persistence cleanup both succeed.
    #[doc(hidden)]
    pub async fn rollback_thread_spawn(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        let state = Arc::clone(&self.state);
        let expected_thread = Arc::clone(expected_thread);
        // A caller that disconnects cannot cancel exact-generation retirement
        // or permit a replacement to publish before persistence cleanup.
        tokio::spawn(async move {
            let lease = state.acquire_thread_registry_lease(thread_id).await;
            if !state.threads.read().await.get(&thread_id)
                .is_some_and(|thread| Arc::ptr_eq(thread, &expected_thread))
            {
                return false;
            }
            let retirement = async {
                expected_thread.request_shutdown().await?;
                expected_thread.confirm_orderly_retirement().await
            }.await;
            if let Err(err) = &retirement {
                warn!(target: "codex_core::thread_manager", "failed to shut down rolled-back thread {thread_id}: {err}");
                return false;
            }
            if !rollback_created_thread_persistence(&state.thread_store, thread_id).await {
                return false;
            }
            state.write_thread_map().await.remove(&thread_id);
            state.forget_thread_created_instance_if_same(&thread_id, &expected_thread);
            if AgentControl::is_v2_resident_thread(&expected_thread) {
                lease.retire_v2_residency(&expected_thread);
            }
            true
        })
        .await
        .unwrap_or(false)
    }

    /// Roll back a resumed thread that failed before its creator could publish
    /// a successful response, preserving the pre-existing persisted thread.
    /// Returns true only after removing the exact runtime and confirming shutdown.
    /// A resident V2 generation must confirm retirement before it can be removed.
    #[doc(hidden)]
    pub async fn rollback_resumed_thread_spawn(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        match self
            .state
            .rollback_resumed_runtime(thread_id, expected_thread, /*shutdown_if_detached*/ false)
            .await
        {
            Ok(removed_expected) => removed_expected,
            Err(err) => {
                warn!(target: "codex_core::thread_manager", "failed to shut down rolled-back resumed thread {thread_id}: {err}");
                false
            }
        }
    }

    /// Tries to shut down all tracked threads concurrently within the provided timeout.
    /// Threads that complete shutdown are removed from the manager; incomplete shutdowns
    /// remain tracked so callers can retry or inspect them later.
    pub async fn shutdown_all_threads_bounded(&self, timeout: Duration) -> ThreadShutdownReport {
        let threads = {
            let threads = self.state.threads.read().await;
            threads
                .iter()
                .map(|(thread_id, thread)| (*thread_id, Arc::clone(thread)))
                .collect::<Vec<_>>()
        };

        let observation = codex_protocol::timing::observations::enabled().then(|| {
            codex_protocol::timing::observations::Span::start(
                "shutdown_inventory",
                "",
                "",
                "tracked_threads",
                serde_json::json!({
                    "scope":"tracked_core_threads_not_all_process_resources",
                    "actual_count":threads.len(), "retention_complete":threads.len() <= 8192,
                    "thread_ids":threads.iter().take(8192).map(|(id, _)| id.to_string()).collect::<Vec<_>>(),
                    "budget_ns":u64::try_from(timeout.as_nanos()).ok(),
                    "policy":"observe_concurrent_shutdown_and_drain; timeout_does_not_abort_owner"
                }),
            )
        });
        let mut shutdowns = threads
            .into_iter()
            .map(|(thread_id, thread)| {
                let state = Arc::clone(&self.state);
                // One retained owner spans shutdown, accepted work, and exact-
                // instance registry retirement. The same budget observes all of it.
                let owner = tokio::spawn(async move {
                    let observation = codex_protocol::timing::observations::Span::start_queued(
                        "shutdown_thread", &thread_id.to_string(), "", "drain_and_retire",
                        serde_json::json!({"scope":"exact_tracked_thread_instance"}));
                    let retirement = thread.confirm_orderly_retirement().await?;
                    state
                        .remove_stopped_thread_if_same(thread_id, &thread, &retirement, || {})
                        .await?;
                    observation.finish("drained_and_retired", serde_json::Value::Null);
                    CodexResult::Ok(())
                });
                async move {
                    let outcome = match tokio::time::timeout(timeout, owner).await {
                        Ok(Ok(Ok(()))) => ShutdownOutcome::Complete,
                        Ok(Ok(Err(error))) => ShutdownOutcome::SubmitFailed(error.to_string()),
                        Ok(Err(error)) => ShutdownOutcome::SubmitFailed(error.to_string()),
                        Err(_) => ShutdownOutcome::TimedOut,
                    };
                    (thread_id, outcome)
                }
            })
            .collect::<FuturesUnordered<_>>();
        let mut report = ThreadShutdownReport::default();
        while let Some((thread_id, outcome)) = shutdowns.next().await {
            match outcome {
                ShutdownOutcome::Complete => {
                    report.completed.push(thread_id);
                }
                ShutdownOutcome::SubmitFailed(error) => {
                    report.submit_failed.push(thread_id);
                    report.failures.push((thread_id, error));
                }
                ShutdownOutcome::TimedOut => report.timed_out.push(thread_id),
            }
        }

        report
            .completed
            .sort_by_key(std::string::ToString::to_string);
        report
            .submit_failed
            .sort_by_key(std::string::ToString::to_string);
        report
            .timed_out
            .sort_by_key(std::string::ToString::to_string);
        if let Some(observation) = observation {
            observation.finish(
                "observation_complete",
                serde_json::json!({
                    "completed":report.completed.iter().take(8192).map(ToString::to_string).collect::<Vec<_>>(),
                    "submit_failed":report.submit_failed.iter().take(8192).map(ToString::to_string).collect::<Vec<_>>(),
                    "timed_out_owners_still_retained":report.timed_out.iter().take(8192).map(ToString::to_string).collect::<Vec<_>>(),
                    "actual_completed":report.completed.len(), "actual_submit_failed":report.submit_failed.len(),
                    "actual_timed_out":report.timed_out.len()
                }),
            );
        }
        report
    }
}

impl ThreadManagerState {
    /// Remove a thread from the manager by ID, returning it when present.
    pub(crate) async fn remove_thread(&self, thread_id: &ThreadId) -> Option<Arc<CodexThread>> {
        let _thread_registry_lease = self.acquire_thread_registry_lease(*thread_id).await;
        let removed = self.write_thread_map().await.remove(thread_id);
        if let Some(thread) = removed.as_ref() {
            self.forget_thread_created_instance_if_same(thread_id, thread);
        }
        removed
    }

    /// Remove a thread only when the currently loaded instance is the expected one.
    pub(crate) async fn remove_thread_if_same(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        self.remove_thread_if_same_with_cleanup(thread_id, expected_thread, || {})
            .await
    }

    /// Keep replacement publication fenced until the old instance's dependent state is retired.
    pub(crate) async fn cleanup_thread_if_absent(
        &self,
        thread_id: ThreadId,
        cleanup: impl FnOnce(),
    ) -> bool {
        let _lease = self.acquire_thread_registry_lease(thread_id).await;
        let threads = self.threads.read().await;
        if threads.contains_key(&thread_id) {
            return false;
        }
        cleanup();
        true
    }

    /// Keep replacement publication fenced until the old instance's dependent state is retired.
    pub(crate) async fn remove_thread_if_same_with_cleanup(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
        cleanup: impl FnOnce(),
    ) -> bool {
        let _thread_registry_lease = self.acquire_thread_registry_lease(*thread_id).await;
        let mut threads = self.write_thread_map().await;
        if !threads
            .get(thread_id)
            .is_some_and(|thread| Arc::ptr_eq(thread, expected_thread))
        {
            return false;
        }
        threads.remove(thread_id);
        self.forget_thread_created_instance_if_same(thread_id, expected_thread);
        drop(threads);
        cleanup();
        true
    }

    /// Commit dependent state only while the exact generation is still published.
    pub(crate) async fn with_current_thread_generation<T>(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        commit: impl FnOnce(&ThreadRegistryLease) -> T,
    ) -> Option<T> {
        let lease = self.acquire_thread_registry_lease(thread_id).await;
        let threads = self.threads.read().await;
        threads
            .get(&thread_id)
            .filter(|thread| Arc::ptr_eq(thread, expected_thread))
            .map(|_| commit(&lease))
    }

    async fn rollback_resumed_runtime(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        shutdown_if_detached: bool,
    ) -> CodexResult<bool> {
        if AgentControl::is_v2_resident_thread(expected_thread) {
            // Resuming publishes before setup completes. Other arbiters may
            // already have charged this exact generation. Neither detach nor
            // release those charges until teardown and persistence are proven.
            let retirement = tokio::time::timeout(
                RESUMED_THREAD_ROLLBACK_TIMEOUT,
                expected_thread.retire_stopped_generation(),
            )
            .await
            .map_err(|_| {
                CodexErr::Fatal(format!("resumed thread {thread_id} rollback is still retiring"))
            })??;
            return self
                .remove_stopped_thread_if_same(thread_id, expected_thread, &retirement, || {})
                .await;
        }

        let removed = self.remove_thread_if_same(&thread_id, expected_thread).await;
        if removed || shutdown_if_detached {
            expected_thread.codex.shutdown_and_wait_for_terminals().await?;
        }
        Ok(removed)
    }

    /// Remove a positively retired generation and reconcile its residency
    /// before a replacement can publish for the same ID.
    pub(crate) async fn remove_stopped_thread_if_same(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        retirement: &StoppedThreadRetirement,
        cleanup: impl FnOnce(),
    ) -> CodexResult<bool> {
        let lease = self.acquire_thread_registry_lease(thread_id).await;
        self.detach_stopped_thread_if_same(&lease, expected_thread, retirement, cleanup)
            .await
    }

    pub(super) async fn detach_stopped_thread_if_same(
        &self,
        lease: &ThreadRegistryLease,
        expected_thread: &Arc<CodexThread>,
        retirement: &StoppedThreadRetirement,
        cleanup: impl FnOnce(),
    ) -> CodexResult<bool> {
        AgentControl::confirm_stopped_v2_residency(expected_thread)?;
        let thread_id = lease.entry.thread_id;
        let mut threads = self.write_thread_map().await;
        let removed = threads
            .get(&thread_id)
            .is_some_and(|current| Arc::ptr_eq(current, expected_thread));
        if removed {
            threads.remove(&thread_id);
            self.forget_thread_created_instance_if_same(&thread_id, expected_thread);
        }
        drop(threads);
        if removed {
            // A successful eviction transfers its own exact charge to a pending
            // slot before retiring any other arbiter's charge for this generation.
            cleanup();
        }
        // A genuine receipt authorizes clearing this generation's charges
        // even if another owner detached it first, never a replacement's.
        lease.retire_v2_residency(expected_thread);
        if removed
            && let StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure) = retirement
        {
            warn!(target: "codex_core::thread_manager", %thread_id, failure = *failure, "retired stopped generation after independent shutdown confirmation");
        }
        Ok(removed)
    }

    async fn retire_thread_with_cleanup<F, Fut>(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        shutdown_timeout: Duration,
        allow_confirmed_loop_failure: bool,
        cleanup: F,
    ) -> CodexResult<bool>
    where
        F: FnOnce(bool, bool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let is_current = self
            .threads
            .read()
            .await
            .get(&thread_id)
            .is_some_and(|current| Arc::ptr_eq(current, expected_thread));
        // Do not fence registry publication while waiting for accepted owners
        // or the writer. The final exact-instance check is under the lease.
        let retirement = if is_current {
            let proof = tokio::time::timeout(shutdown_timeout, async {
                if allow_confirmed_loop_failure {
                    let retirement = expected_thread.retire_stopped_generation().await?;
                    AgentControl::confirm_stopped_v2_residency(expected_thread)?;
                    Ok::<_, CodexErr>(retirement)
                } else {
                    expected_thread.confirm_orderly_retirement().await
                }
            })
            .await
            .map_err(|_| CodexErr::Fatal(format!("thread {thread_id} retirement is still pending")))??;
            Some(proof)
        } else {
            None
        };

        let lease = self.acquire_thread_registry_lease(thread_id).await;
        let (removed_expected, replacement) = {
            let mut threads = self.write_thread_map().await;
            match threads.get(&thread_id) {
                Some(current) if Arc::ptr_eq(current, expected_thread) => {
                    if retirement.is_none() {
                        return Err(CodexErr::Fatal(format!(
                            "thread {thread_id} is current but retirement is unconfirmed"
                        )));
                    }
                    threads.remove(&thread_id);
                    self.forget_thread_created_instance_if_same(&thread_id, expected_thread);
                    (true, None)
                }
                Some(current) => (false, Some(Arc::clone(current))),
                None => (false, None),
            }
        };
        if retirement.is_some() && AgentControl::is_v2_resident_thread(expected_thread) {
            lease.retire_v2_residency(expected_thread);
        }
        if removed_expected
            && let Some(StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure)) = retirement
        {
            warn!(target: "codex_core::thread_manager", %thread_id, failure, "retired stopped generation after independent shutdown confirmation");
        }
        cleanup(removed_expected, replacement.is_some()).await;
        drop(lease);
        if let Some(replacement) = replacement {
            self.notify_thread_created(thread_id, &replacement).await;
            Ok(false)
        } else {
            Ok(true)
        }
    }
}
