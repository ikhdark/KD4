//! Owns the capacity a typed spawn holds before its assignment is created.

use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

use crate::agent::registry::AgentMetadata;
use super::cleanup::PendingSpawnCleanupAdmission;
use super::super::*;
use super::super::AgentControl;

/// Logical capacity reserved before a durable typed assignment is prepared.
///
/// Each field is an RAII token backed by bounded in-memory state. No registry,
/// capacity, workspace, or database lock is retained while this value crosses
/// asynchronous worktree or task-store preparation. Dropping an unconsumed value
/// releases every reservation exactly once.
pub(crate) struct PreparedTypedSpawn {
    pub(super) reservation: crate::agent::registry::SpawnReservation,
    pub(super) session_source: SessionSource,
    pub(super) agent_metadata: AgentMetadata,
    pub(super) residency_slot: super::super::residency::V2ResidencySlot,
    pub(super) cleanup_admission: PendingSpawnCleanupAdmission,
}

impl std::fmt::Debug for PreparedTypedSpawn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PreparedTypedSpawn { .. }")
    }
}

/// Revalidated logical capacity consumed immediately before durable assignment creation.
pub(crate) struct ConsumedTypedSpawn(pub(super) PreparedTypedSpawn);

impl PreparedTypedSpawn {
    fn consume(
        self,
        requested_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
    ) -> CodexResult<ConsumedTypedSpawn> {
        if !typed_spawn_sources_match(&self.session_source, requested_source) {
            return Err(CodexErr::InvalidRequest(
                "prepared typed spawn no longer matches the requested source".to_string(),
            ));
        }
        if !matches!(requested_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { parent_thread_id: source_parent, .. })
                if Some(*source_parent) == parent_thread_id)
        {
            return Err(CodexErr::InvalidRequest(
                "prepared typed spawn parent does not match the requested parent".to_string(),
            ));
        }
        Ok(ConsumedTypedSpawn(self))
    }
}

fn typed_spawn_sources_match(prepared: &SessionSource, requested: &SessionSource) -> bool {
    match (prepared, requested) {
        (
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: prepared_parent,
                depth: prepared_depth,
                agent_path: prepared_path,
                agent_role: prepared_role,
                ..
            }),
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: requested_parent,
                depth: requested_depth,
                agent_path: requested_path,
                agent_role: requested_role,
                ..
            }),
        ) => {
            prepared_parent == requested_parent
                && prepared_depth == requested_depth
                && prepared_path == requested_path
                && prepared_role == requested_role
        }
        _ => false,
    }
}

impl AgentControl {
    /// Reserves all bounded logical capacity needed by a typed spawn before any durable
    /// assignment is created.
    pub(crate) async fn prepare_typed_spawn(
        &self,
        session_source: SessionSource,
        parent_thread_id: Option<ThreadId>,
    ) -> CodexResult<PreparedTypedSpawn> {
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: source_parent_thread_id,
            depth,
            agent_path,
            agent_role,
            ..
        }) = session_source
        else {
            return Err(CodexErr::InvalidRequest(
                "typed assignments require a thread-spawn session source".to_string(),
            ));
        };
        if agent_role.is_some() {
            return Err(CodexErr::InvalidRequest(
                "new typed assignments do not accept an agent role".to_string(),
            ));
        }
        if parent_thread_id != Some(source_parent_thread_id) {
            return Err(CodexErr::InvalidRequest(
                "typed spawn parent changed during admission".to_string(),
            ));
        }
        let requested_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: source_parent_thread_id,
            depth,
            agent_path,
            agent_nickname: None,
            agent_role: None,
        });
        let state = self.upgrade()?;
        let cleanup_admission = PendingSpawnCleanupAdmission::try_reserve()?;
        self.check_execution_capacity(&requested_source)?;
        // V2 residency owns the configured resident limit. The registry token still reserves
        // identity/path state, but must not apply that same bound a second time.
        let mut reservation = self.state.reserve_spawn();
        let (prepared_source, agent_metadata) = match requested_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                ..
            }) => self.prepare_thread_spawn(
                &mut reservation,
                parent_thread_id,
                depth,
                agent_path,
                /*preferred_agent_nickname*/ None,
            )?,
            _ => unreachable!("requested source was validated above"),
        };
        let residency_slot = self
            .reserve_v2_residency_slot(&state, /*protected_thread_id*/ None)
            .await?;
        Ok(PreparedTypedSpawn {
            reservation,
            session_source: prepared_source,
            agent_metadata,
            residency_slot,
            cleanup_admission,
        })
    }

    /// Atomically consumes and revalidates a prepared typed reservation immediately before the
    /// caller creates its durable assignment. The consumed value continues to own every logical
    /// capacity token until thread retention succeeds or the operation unwinds.
    pub(crate) fn consume_prepared_typed_spawn(
        &self,
        prepared: PreparedTypedSpawn,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
    ) -> CodexResult<ConsumedTypedSpawn> {
        let _manager = self.upgrade()?;
        prepared.consume(session_source, parent_thread_id)
    }
}
