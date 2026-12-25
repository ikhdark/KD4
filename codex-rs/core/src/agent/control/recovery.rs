use super::*;

/// The parent that both the recorded id and the session source name.
fn agreed_parent(recorded: Option<ThreadId>, source: &SessionSource) -> Option<ThreadId> {
    recorded.filter(|parent| source.parent_thread_id() == Some(*parent))
}

impl AgentControl {
    /// Rebuild the open graph's identities without opening any descendant runtime.
    pub(crate) async fn restore_cold_descendants(
        &self,
        root_thread_id: ThreadId,
    ) -> CodexResult<()> {
        self.restore_cold_descendants_inner(root_thread_id, false, None).await
    }

    pub(super) async fn restore_cold_descendants_inner(
        &self,
        root_thread_id: ThreadId,
        retry_unavailable: bool,
        prefix: Option<&AgentPath>,
    ) -> CodexResult<()> {
        let state = self.upgrade()?;
        let graph = Self::require_agent_graph(&state)?;
        let coordinator = self.task_coordinator();
        let retired = match (coordinator.store(), coordinator.root_session_id()) {
            (Some(store), Some(root)) => store.retired_thread_ids(&root).await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?,
            _ => HashSet::new(),
        };
        // Coverage is needed to prove absence, not to restore known children.
        // Historical gaps must not prevent recovery of an otherwise readable tree.
        // Check without waiting: resume must not stall on a certification that may never return.
        if !retry_unavailable
            && !graph
                .edge_coverage_certified()
                .await
                .map_err(|err| CodexErr::Fatal(err.to_string()))?
        {
            tracing::warn!(target: "codex_core::agent::control",
                %root_thread_id,
                "thread index coverage is incomplete; restoring known descendants only"
            );
        }
        // Listing resumes at the exact unresolved edge, not from the tree root.
        let mut queue = if retry_unavailable {
            let mut targets = self
                .cold_recovery_targets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(&child, (parent, path))| (*parent, path.clone(), Some(child)))
                .collect::<Vec<_>>();
            targets.sort_by_key(|(_, path, child)| (path.as_str().len(), child.map(|id| id.to_string())));
            VecDeque::from(targets)
        } else {
            let root_path = self
                .get_agent_metadata(root_thread_id)
                .and_then(|metadata| metadata.agent_path)
                .unwrap_or_else(AgentPath::root);
            VecDeque::from([(root_thread_id, root_path, None)])
        };
        let mut seen = HashSet::from([root_thread_id]);
        while let Some((parent, parent_path, target)) = queue.pop_front() {
            if retry_unavailable && self.state.agent_id_for_path(&parent_path) != Some(parent) {
                // This target belongs to an older incarnation of the branch.
                if let Some(child) = target {
                    self.resolve_cold_descendant(child);
                }
                continue;
            }
            let children = if let Some(child) = target {
                vec![child]
            } else {
                graph
                    .list_thread_spawn_children(
                        parent,
                        Some(codex_agent_graph_store::ThreadSpawnEdgeStatus::Open),
                    )
                    .await
                    .map_err(|error| CodexErr::Fatal(error.to_string()))?
            };
            for child in children {
                if retired.contains(&child.to_string()) {
                    self.resolve_cold_descendant(child);
                    continue;
                }
                if prefix.is_some_and(|prefix| !self.cold_branch_may_match(child, &parent_path, prefix)) {
                    if target.is_none() {
                        // This newly reachable edge was not visited in the
                        // initial restore. Leave it for a later matching list.
                        self.remember_cold_target(child, parent, &parent_path);
                    }
                    continue;
                }
                if !seen.insert(child) {
                    // A recovered branch may encounter a separately queued retry.
                    if retry_unavailable {
                        continue;
                    }
                    return Err(CodexErr::InvalidRequest(format!(
                        "repeated cold agent edge to {child}"
                    )));
                }
                let registered = self.get_agent_metadata(child);
                if retry_unavailable
                    && let Some(path) = registered.as_ref().and_then(|metadata| metadata.agent_path.clone())
                {
                    if agent_parent(path.as_str()) != Some(parent_path.as_str())
                    {
                        return Err(CodexErr::InvalidRequest(format!(
                            "registered agent `{path}` has inconsistent lineage"
                        )));
                    }
                    // Registered since it was recorded (addressed by id, or a spawn
                    // committed): its identity is resolved, so the record is stale.
                    self.resolve_cold_descendant(child);
                    if target.is_some() && prefix.is_none_or(|prefix| paths_overlap(&path, prefix)) {
                        queue.push_back((child, path, None));
                    }
                    continue;
                }
                // A loaded child not yet registered is an in-flight spawn between
                // publishing its edge and committing its path. That spawn owns the
                // identity; reading its unflushed rollout would misreport it missing.
                // Only a spawn from this tree shares its registry; a child loaded by a
                // direct resume has its own and must still be re-read here. A spawn
                // under such a child is in flight while its own registry has not
                // committed it and still holds the parent's spawn reservation.
                let loaded = state.get_thread(child).await.ok();
                let loaded_unregistered = if registered.is_none() { loaded.as_ref() } else { None };
                if let Some(thread) = loaded_unregistered {
                    let registry = thread.codex.session.services.agent_control.registry();
                    if Arc::ptr_eq(registry, &self.state)
                        || (registry.agent_metadata_for_thread(child).is_none()
                            && registry.has_parent_spawn_reservation(parent))
                    {
                        continue;
                    }
                }
                // A child loaded outside this registry is re-read below; a failure there
                // is its own, so it stays unavailable and its siblings are still repaired.
                let foreign_loaded = loaded_unregistered.is_some();
                // A just-published live child's rollout may not yet be flushed.
                // Its registered runtime is authoritative; do not read it back as cold.
                if let Some(thread) = loaded.as_ref()
                    && let Some(path) = registered.and_then(|metadata| metadata.agent_path)
                {
                    let snapshot = thread.config_snapshot().await;
                    if agreed_parent(snapshot.parent_thread_id, &snapshot.session_source) != Some(parent)
                        || agent_parent(path.as_str()) != Some(parent_path.as_str())
                    {
                        return Err(CodexErr::InvalidRequest(format!(
                            "live agent `{path}` has inconsistent lineage"
                        )));
                    }
                    self.resolve_cold_descendant(child);
                    queue.push_back((child, path, None));
                    continue;
                }
                // Bulk graph observations select candidates only. A close
                // after this exact read invalidates its publication ticket.
                let recovery = match self.state.begin_cold_agent_recovery(parent, child) {
                    Ok(recovery) => recovery,
                    Err(CodexErr::ThreadNotFound(_) | CodexErr::UnsupportedOperation(_)) => {
                        self.defer_cold_descendant(child, parent, &parent_path, false);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if !graph
                    .has_thread_spawn_child(
                        parent,
                        child,
                        codex_agent_graph_store::ThreadSpawnEdgeStatus::Open,
                    )
                    .await
                    .map_err(|error| CodexErr::Fatal(error.to_string()))?
                {
                    self.resolve_cold_descendant(child);
                    continue;
                }
                let stored = match state
                    .read_stored_thread(ReadThreadParams {
                        thread_id: child,
                        include_archived: false,
                        include_history: false,
                    })
                    .await
                {
                    Ok(stored) => stored,
                    Err(CodexErr::ThreadNotFound(_)) => {
                        // Keep the graph edge and obligation; do not resurrect an
                        // archived worker or block healthy sibling restoration.
                        self.defer_cold_descendant(child, parent, &parent_path, false);
                        continue;
                    }
                    Err(error) => {
                        self.keep_foreign_loaded_unavailable(foreign_loaded, child, parent, &parent_path, error)?;
                        continue;
                    }
                };
                if stored.source.get_agent_path().is_none()
                    && stored.source == SessionSource::default()
                    && stored.parent_thread_id.is_none_or(|id| id == parent)
                    && let Some(rollout_path) = stored.rollout_path.as_deref()
                    // A retry finding the row still provisional for a child already
                    // recorded unavailable keeps it so without rescanning its rollout.
                    && (target.is_some()
                        || codex_rollout::has_unavailable_session_meta(rollout_path, child)
                            .await
                            .unwrap_or_else(|error| {
                                // An unreadable provisional rollout proves no identity
                                // either; keep it unavailable rather than abort the tree.
                                tracing::warn!(target: "codex_core::agent::control", %child, %error, "cold agent rollout metadata scan failed");
                                true
                            }))
                {
                    // Preserve the edge and obligation until the actual metadata
                    // returns; never infer an agent identity from a provisional row.
                    self.defer_cold_descendant(child, parent, &parent_path, false);
                    continue;
                }
                let Some(path) = stored.source.get_agent_path() else {
                    self.keep_foreign_loaded_unavailable(
                        foreign_loaded,
                        child,
                        parent,
                        &parent_path,
                        CodexErr::InvalidRequest(format!(
                            "retained agent {child} has no canonical path"
                        )),
                    )?;
                    continue;
                };
                if agreed_parent(stored.parent_thread_id, &stored.source) != Some(parent)
                    || agent_parent(path.as_str()) != Some(parent_path.as_str())
                {
                    self.keep_foreign_loaded_unavailable(
                        foreign_loaded,
                        child,
                        parent,
                        &parent_path,
                        CodexErr::InvalidRequest(format!(
                            "retained agent `{path}` has inconsistent lineage"
                        )),
                    )?;
                    continue;
                }
                if prefix.is_some_and(|prefix| !paths_overlap(&path, prefix)) {
                    self.remember_cold_target(child, parent, &parent_path);
                    continue;
                }
                if let Some(binding) = self.task_coordinator().binding_for_agent_path(&path) {
                    if binding.thread_id.as_deref() != Some(child.to_string().as_str()) {
                        // Refuse this identity without making the parent's history
                        // and unrelated descendants unavailable. Keep the durable
                        // binding/edge intact and expose the unresolved obligation.
                        self.defer_cold_descendant(child, parent, &parent_path, true);
                        tracing::warn!(target: "codex_core::agent::control",
                            %root_thread_id, %child, %path,
                            "retained agent has a conflicting binding; leaving its subtree unavailable"
                        );
                        continue;
                    }
                    if let Err(error) = self.rehydrate_binding_with_stored(binding, Some(stored)).await {
                        if matches!(error, CodexErr::ThreadNotFound(_)) {
                            self.defer_cold_descendant(child, parent, &parent_path, false);
                        } else {
                            self.keep_foreign_loaded_unavailable(
                                foreign_loaded, child, parent, &parent_path, error,
                            )?;
                        }
                        continue;
                    }
                } else if let Err(error) = recovery.restore(AgentMetadata {
                    agent_id: Some(child),
                    agent_path: Some(path.clone()),
                    agent_nickname: stored.agent_nickname,
                    agent_role: stored.agent_role,
                    last_task_message: None,
                }) {
                    if matches!(error, CodexErr::ThreadNotFound(_) | CodexErr::UnsupportedOperation(_)) {
                        self.defer_cold_descendant(child, parent, &parent_path, false);
                    } else {
                        self.keep_foreign_loaded_unavailable(
                            foreign_loaded, child, parent, &parent_path, error,
                        )?;
                    }
                    continue;
                }
                self.resolve_cold_descendant(child);
                queue.push_back((child, path, None));
            }
        }
        Ok(())
    }

    /// A known sibling branch with the requested name rules out unresolved
    /// siblings without reading their metadata. Otherwise the exact path may
    /// only become knowable when the unavailable row returns.
    fn cold_branch_may_match(&self, child: ThreadId, parent: &AgentPath, prefix: &AgentPath) -> bool {
        if agent_matches_prefix(Some(parent), prefix) {
            return true;
        }
        let Some(next) = descendant_suffix(prefix.as_str(), parent.as_str())
            .and_then(|rest| rest.split('/').next())
            .and_then(|name| parent.join(name).ok())
        else {
            return false;
        };
        self.state.agent_id_for_path(&next).is_none_or(|id| id == child)
    }

    fn remember_cold_target(&self, child: ThreadId, parent: ThreadId, parent_path: &AgentPath) {
        self.cold_recovery_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(child, (parent, parent_path.clone()));
    }

    fn defer_cold_descendant(
        &self,
        child: ThreadId,
        parent: ThreadId,
        parent_path: &AgentPath,
        binding_conflict: bool,
    ) {
        let mut targets = self
            .cold_recovery_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        targets.insert(child, (parent, parent_path.clone()));
        if binding_conflict {
            self.task_coordinator().record_descendant_binding_conflict(child);
        } else {
            self.task_coordinator().record_unavailable_descendant(child, true);
        }
    }

    fn resolve_cold_descendant(&self, child: ThreadId) {
        let mut targets = self
            .cold_recovery_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        targets.remove(&child);
        self.task_coordinator().record_unavailable_descendant(child, false);
    }

    /// A retry re-reads a child loaded outside this tree's registry (a direct
    /// resume), which the earlier skip never did. Its own failure keeps it
    /// unavailable instead of ending its siblings' repair; a fatal error, and any
    /// error for a child this traversal always read, still propagates.
    fn keep_foreign_loaded_unavailable(
        &self,
        foreign_loaded: bool,
        child: ThreadId,
        parent: ThreadId,
        parent_path: &AgentPath,
        error: CodexErr,
    ) -> CodexResult<()> {
        if !foreign_loaded || matches!(error, CodexErr::Fatal(_)) {
            return Err(error);
        }
        tracing::warn!(target: "codex_core::agent::control", %child, %error, "directly resumed agent could not be restored; keeping it unavailable");
        self.defer_cold_descendant(child, parent, parent_path, false);
        Ok(())
    }

    pub(crate) async fn rehydrate_bound_agent(&self, thread_id: ThreadId) -> CodexResult<()> {
        if self.state.agent_metadata_for_thread(thread_id).is_some() {
            return Ok(());
        }
        let binding = self
            .task_coordinator()
            .bindings_for_recovery()
            .into_iter()
            .find(|binding| binding.thread_id.as_deref() == Some(thread_id.to_string().as_str()))
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        self.rehydrate_binding(binding).await
    }

    pub(super) async fn rehydrate_binding(
        &self,
        binding: codex_agent_task_store::AgentTaskBinding,
    ) -> CodexResult<()> {
        self.rehydrate_binding_with_stored(binding, None).await
    }

    // Only cold-tree traversal supplies a stored observation: it has already
    // checked this child's direct lineage. Authorization and edge status below
    // remain fresh; a traversal's earlier open-child list is not authority here.
    async fn rehydrate_binding_with_stored(
        &self,
        binding: codex_agent_task_store::AgentTaskBinding,
        validated_stored: Option<codex_thread_store::StoredThread>,
    ) -> CodexResult<()> {
        let thread_id = binding
            .thread_id
            .as_deref()
            .and_then(|id| ThreadId::from_string(id).ok())
            .ok_or_else(|| {
                CodexErr::InvalidRequest(format!(
                    "retained agent `{}` has no valid thread id",
                    binding.agent_path
                ))
            })?;
        if self.state.agent_metadata_for_thread(thread_id).is_some() {
            return Ok(());
        }
        if let Some(stored) = validated_stored.as_ref() {
            let parent = agreed_parent(stored.parent_thread_id, &stored.source)
                .ok_or(CodexErr::ThreadNotFound(thread_id))?;
            if stored.thread_id != thread_id {
                return Err(CodexErr::ThreadNotFound(thread_id));
            }
            self.ensure_agent_in_tree(parent).await?;
        } else {
            self.ensure_agent_in_tree(thread_id).await?;
        }
        let coordinator = self.task_coordinator();
        if coordinator.root_session_id().as_deref() != Some(binding.root_session_id.as_str()) {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let current = coordinator
            .get_agent_task_authorization(binding.assignment_id)
            .await
            .map_err(|error| {
                if matches!(&error, codex_agent_task_store::StoreError::Json(_)
                    | codex_agent_task_store::StoreError::CorruptData(_)
                    | codex_agent_task_store::StoreError::Io(_)
                    | codex_agent_task_store::StoreError::AssignmentNotFound(_)
                    | codex_agent_task_store::StoreError::AttemptNotFound(_))
                {
                    tracing::warn!(target: "codex_core::agent::control", assignment_id = %binding.assignment_id, %error, "retained task identity is unavailable");
                    CodexErr::UnsupportedOperation(format!("assignment {} is unavailable; its obligation remains unresolved", binding.assignment_id))
                } else {
                    CodexErr::Fatal(error.to_string())
                }
            })?;
        if current.current_attempt.attempt_id != binding.attempt_id {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let state = self.upgrade()?;
        let stored = match validated_stored {
            Some(stored) => stored,
            None => state
                .read_stored_thread(codex_thread_store::ReadThreadParams {
                    thread_id,
                    include_archived: false,
                    include_history: false,
                })
                .await?,
        };
        let parent = agreed_parent(stored.parent_thread_id, &stored.source)
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        let path = stored
            .source
            .get_agent_path()
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        if path.as_str() != binding.agent_path {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        // Like cold-tree restore, binding recovery requires a durable open edge.
        let closing_is_absence = |error| match error {
            CodexErr::UnsupportedOperation(_) => CodexErr::ThreadNotFound(thread_id),
            other => other,
        };
        let recovery = self
            .state
            .begin_cold_agent_recovery(parent, thread_id)
            .map_err(closing_is_absence)?;
        let open = Self::require_agent_graph(&state)?
            .has_thread_spawn_child(
                parent,
                thread_id,
                codex_agent_graph_store::ThreadSpawnEdgeStatus::Open,
            )
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        if !open {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        if coordinator
            .binding_for_assignment(binding.assignment_id)
            .as_ref()
            != Some(&binding)
        {
            return Err(CodexErr::InvalidRequest(format!(
                "retained agent `{path}` binding changed during recovery"
            )));
        }
        recovery
            .restore(AgentMetadata {
                agent_id: Some(thread_id),
                agent_path: Some(path),
                agent_nickname: stored.agent_nickname,
                agent_role: stored.agent_role,
                last_task_message: None,
            })
            .map_err(closing_is_absence)?;
        // Its identity, lineage and open edge are proven: any earlier
        // unavailable record for this child no longer holds.
        self.resolve_cold_descendant(thread_id);
        Ok(())
    }
}
