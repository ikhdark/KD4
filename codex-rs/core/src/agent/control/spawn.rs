//! Launching a typed child agent from consumed capacity.

mod cleanup;
mod cold_load;
mod reservation;

use super::*;
use crate::session::PendingDelegation;
use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_extension_api::ExtensionDataInit;
use codex_turn_timing::CausalAgentKind;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use crate::agent::registry::AgentMetadata;
use crate::config::Config;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::thread_manager::ThreadManagerState;
use std::collections::HashMap;
use std::sync::Arc;
use super::AgentControl;
use super::spawn;
use tokio::sync::watch;
use tracing::warn;
pub(crate) use reservation::ConsumedTypedSpawn;
pub(crate) use reservation::PreparedTypedSpawn;
use cleanup::PendingSpawnCleanup;
use cleanup::PendingSpawnCleanupAction;
use cleanup::PendingSpawnCleanupAdmission;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const AGENT_NAMES: &str = include_str!("../agent_names.txt");

struct SpawnAgentThreadInheritance {
    environments: Option<TurnEnvironmentSnapshot>,
    exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
}

// Only a confirmed refusal of the initial UserInput can release parent
// coverage for a bound worker. The same Fatal error variant can represent
// either a pre-submit failure or a lost rollback result.
pub(crate) enum TypedSpawnFailure {
    NotSubmitted(CodexErr),
    Unconfirmed(CodexErr),
}

impl From<CodexErr> for TypedSpawnFailure {
    fn from(error: CodexErr) -> Self {
        Self::Unconfirmed(error)
    }
}

impl TypedSpawnFailure {
    pub(crate) fn into_error(self) -> CodexErr {
        match self {
            Self::NotSubmitted(error) | Self::Unconfirmed(error) => error,
        }
    }
}

pub(super) fn default_agent_nickname_list() -> Vec<&'static str> {
    AGENT_NAMES
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

impl AgentControl {

    pub(crate) async fn spawn_agent_with_prepared_typed_task_capsule(
        &self,
        config: Config,
        payload: String,
        binding: AgentTaskBindingDraft,
        options: SpawnAgentOptions,
        prepared: ConsumedTypedSpawn,
        coverage: PendingDelegation,
    ) -> Result<LiveAgent, TypedSpawnFailure> {
        Box::pin(self.launch_typed_spawn(config, payload, binding, options, prepared, coverage)).await
    }

    async fn launch_typed_spawn(
        &self,
        mut config: Config,
        payload: String,
        mut binding: AgentTaskBindingDraft,
        mut options: SpawnAgentOptions,
        ConsumedTypedSpawn(consumed): ConsumedTypedSpawn,
        mut coverage: PendingDelegation,
    ) -> Result<LiveAgent, TypedSpawnFailure> {
        let state = self.upgrade()?;
        let parent = consumed.session_source.parent_thread_id().ok_or_else(|| {
            CodexErr::InvalidRequest("task capsule launch requires a parent thread".into())
        })?;
        let mut child_control = self.clone();
        {
            let current = match state.get_thread(parent).await {
                Ok(thread) => {
                    let active = thread.codex.session.active_turn.lock().await;
                    active.as_ref().and_then(|active| active.task.as_ref()).map(|task| {
                        let turn = &task.turn_context;
                        options.parent_turn_id.get_or_insert_with(|| turn.sub_id.clone());
                        super::super::task_coordinator::ValidationTurnContext {
                            scope: turn.validation_root_turn.clone(),
                            mode: turn.validation_mode,
                            budget: Arc::clone(&turn.full_suite_budget),
                        }
                    })
                }
                Err(_) => None,
            };
            child_control.inherited_validation_context = current
                .or_else(|| self.inherited_validation_context.clone());
        }
        if let Some(validation) = child_control.inherited_validation_context.as_ref() {
            config.validation_mode = validation.mode;
        }
        let PreparedTypedSpawn {
            reservation,
            session_source,
            mut agent_metadata,
            residency_slot,
            cleanup_admission,
        } = consumed;
        let path = agent_metadata.agent_path.as_ref().map(ToString::to_string);
        if path.as_deref() != Some(binding.agent_path.as_str()) {
            return Err(CodexErr::InvalidRequest(format!(
                "typed task binding path {} does not match spawned agent path {}",
                binding.agent_path,
                path.as_deref().unwrap_or("<missing>")
            )).into());
        }

        let graph = Self::require_agent_graph(&state)?;
        let notification_source = session_source.clone();
        let inheritance = SpawnAgentThreadInheritance {
            environments: match &options.captured_environments {
                Some(captured) => Some(captured.clone()),
                None => self.inherited_environments_for_parent(&state, parent).await,
            },
            exec_policy: self.inherited_exec_policy_for_parent(&state, parent, &config).await,
        };

        // The admitted capsule starts with no conversation history. Parent
        // identity and capability roots describe lineage and authority.
        let parent_thread = state.get_thread(parent).await?;
        let mut extension_init = ExtensionDataInit::default();
        extension_init.insert(parent_thread.codex.session.services.selected_capability_roots.clone());
        drop(parent_thread);
        let new_thread = Box::pin(state.spawn_new_thread_with_source(
            config,
            child_control,
            session_source,
            Some(parent),
            /*thread_source*/ Some(ThreadSource::Subagent),
            /*metrics_service_name*/ None,
            inheritance.environments,
            inheritance.exec_policy,
            extension_init,
        ))
        .await?;
        let mut pending_cleanup = PendingSpawnCleanup::new(
            self.clone(),
            Arc::clone(&new_thread.thread),
            new_thread.thread_id,
            Some(reservation),
            residency_slot,
            cleanup_admission,
        );
        // Cold reattachment has no new dispatch. Only a fresh child transfers
        // pre-submission coverage to the rollback owner before binding.
        coverage.transfer_to_launch();
        pending_cleanup.pre_submission = Some(coverage);
        agent_metadata.agent_id = Some(new_thread.thread_id);

        if let Err(error) = graph
            .upsert_thread_spawn_edge(
                parent,
                new_thread.thread_id,
                codex_agent_graph_store::ThreadSpawnEdgeStatus::Open,
            )
            .await
        {
            return Err(pending_cleanup
                .rollback(CodexErr::Fatal(format!("failed to persist thread-spawn edge: {error}")))
                .await);
        }

        binding.thread_id = Some(new_thread.thread_id.to_string());
        if let Err(error) = self.task_coordinator().bind_agent_task(binding).await {
            return Err(pending_cleanup
                .rollback(CodexErr::Fatal(format!(
                    "failed to bind typed task before starting spawned agent: {error}"
                )))
                .await);
        }
        if let Some(agent_path) = agent_metadata.agent_path.clone() {
            self.start_typed_actor_heartbeat_watcher(
                agent_path,
                new_thread.thread_id,
                &new_thread.thread,
            );
        }

        if let Some(turn_id) = options.parent_turn_id.as_deref() {
            match graph.set_thread_spawn_turn_owner(parent, new_thread.thread_id, turn_id).await {
                Ok(true) => {}
                result => return Err(pending_cleanup.rollback(CodexErr::Fatal(format!(
                    "failed to retain child creation-turn ownership: {result:?}"
                ))).await),
            }
        }
        let snapshot = match crate::thread_manager::capture_inherited_user_instructions(
            parent, new_thread.thread.codex.session.user_instructions().await,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => return Err(pending_cleanup.rollback(error).await),
        };
        match graph.retain_thread_spawn_instruction_snapshot(parent, new_thread.thread_id, &snapshot).await {
            Ok(true) => {}
            result => return Err(pending_cleanup.rollback(CodexErr::Fatal(format!(
                "failed to retain child inherited instructions: {result:?}"
            ))).await),
        }

        let causal_spawn = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state().map(|turn| {
                let at = turn.monotonic_offset_ms();
                (turn, timing.execution_id().0.clone(), at)
            }));
        agent_metadata.last_task_message = Some("TaskCapsuleV1".to_string());
        // Publish identity and its rooted lineage before delivering initial
        // input. Once admitted, a concurrent close can find and stop this
        // exact child; a parent already closing never receives new work.
        let published = state.with_current_thread_generation(
            new_thread.thread_id,
            &new_thread.thread,
            |lease| {
                let execution_guard = self.reserve_execution_capacity(&notification_source)?;
                #[expect(
                    clippy::expect_used,
                    reason = "PendingSpawnCleanup owns the reservation until this commit consumes it"
                )]
                let reservation = pending_cleanup
                    .capacity
                    .reservation
                    .as_mut()
                    .expect("created child retains its uncommitted spawn reservation");
                reservation.try_commit(agent_metadata.clone())?;
                drop(pending_cleanup.capacity.reservation.take());
                if let Some(slot) = pending_cleanup.capacity.residency_slot.take() {
                    slot.commit(lease, new_thread.thread_id, &new_thread.thread);
                }
                CodexResult::Ok(execution_guard)
            },
        ).await;
        let execution_guard = match published {
            Some(Ok(guard)) => guard,
            Some(Err(err)) => return Err(pending_cleanup.rollback(err).await),
            None => {
                // The old generation may have been replaced under the same
                // ID. Do not run ID-keyed rollback against the replacement.
                let refused = pending_cleanup.pre_submission.take();
                pending_cleanup.dispatch(PendingSpawnCleanupAction::ConfirmDetach);
                if let Some(coverage) = refused && let Err(error) = coverage.refused().await {
                    warn!(%error, "could not settle detached spawn coverage");
                }
                return Err(TypedSpawnFailure::NotSubmitted(CodexErr::InvalidRequest(format!(
                    "agent {} stopped before spawn publication",
                    new_thread.thread_id
                ))));
            }
        };

        let input = vec![UserInput::Text {
            text: TaskCapsuleFragment::new(payload).render(),
            text_elements: Vec::new(),
        }];
        // Initial UserInput has no mailbox ACK: successful enqueue and return
        // share a poll. Keep refusal custody across every pre-enqueue await.
        if let Err(error) = new_thread.thread
            .submit_with_preacquired_execution_guard(input.into(), execution_guard).await
        {
            return Err(pending_cleanup.rollback(error).await);
        }
        drop(pending_cleanup.pre_submission.take());
        if let Some((turn, execution, at)) = &causal_spawn {
            turn.record_causal_agent(
                CausalAgentKind::Spawn.as_str(),
                &new_thread.thread_id.to_string(),
                execution,
                *at,
            );
        }
        // Notify only after the initial work is queued and the child becomes path-addressable.
        state
            .notify_thread_created(new_thread.thread_id, &new_thread.thread)
            .await;

        if let SessionSource::SubAgent(
            subagent_source @ SubAgentSource::ThreadSpawn { parent_thread_id, .. },
        ) = &notification_source
        {
            let client_metadata = match state.get_thread(*parent_thread_id).await {
                Ok(parent_thread) => {
                    parent_thread
                        .codex
                        .session
                        .app_server_client_metadata()
                        .await
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        parent_thread_id = %parent_thread_id,
                        "skipping subagent thread analytics: failed to load parent thread metadata"
                    );
                    crate::session::session::AppServerClientMetadata {
                        client_name: None,
                        client_version: None,
                    }
                }
            };
            let thread_config = new_thread.thread.codex.thread_config_snapshot().await;
            let parent_thread_id = thread_config.parent_thread_id;
            emit_subagent_session_started(
                &new_thread
                    .thread
                    .codex
                    .session
                    .services
                    .analytics_events_client,
                client_metadata,
                new_thread.thread.codex.session.session_id(),
                new_thread.thread_id,
                parent_thread_id,
                thread_config,
                subagent_source.clone(),
            );
        }
        // Metadata collection can still suspend after publication.
        // Retain rollback ownership until the completed result is handed back.
        pending_cleanup.disarm();
        Ok(LiveAgent {
            thread_id: new_thread.thread_id,
            metadata: agent_metadata,
        })
    }

}

#[derive(Clone, Debug, Default)]
pub(crate) struct SpawnAgentOptions {
    pub(crate) parent_turn_id: Option<String>,
    pub(crate) captured_environments: Option<TurnEnvironmentSnapshot>,
}

#[derive(Clone, Debug)]
pub(crate) struct LiveAgent {
    pub(crate) thread_id: ThreadId,
    pub(crate) metadata: AgentMetadata,
}

impl AgentControl {
    pub(super) fn prepare_thread_spawn(
        &self,
        reservation: &mut crate::agent::registry::SpawnReservation,
        parent_thread_id: ThreadId,
        depth: i32,
        agent_path: Option<AgentPath>,
        preferred_agent_nickname: Option<String>,
    ) -> CodexResult<(SessionSource, AgentMetadata)> {
        if depth == 1 {
            self.state.register_root_thread(parent_thread_id);
        }
        reservation.reserve_parent_thread(parent_thread_id)?;
        if let Some(agent_path) = agent_path.as_ref() {
            reservation.reserve_agent_path(agent_path)?;
        }
        let candidate_names = if preferred_agent_nickname.is_some() {
            Vec::new()
        } else {
            spawn::default_agent_nickname_list()
        };
        let agent_nickname = Some(reservation.reserve_agent_nickname_with_preference(
            &candidate_names,
            preferred_agent_nickname.as_deref(),
        )?);
        let session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth,
            agent_path: agent_path.clone(),
            agent_nickname: agent_nickname.clone(),
            agent_role: None,
        });
        let agent_metadata = AgentMetadata {
            agent_id: None,
            agent_path,
            agent_nickname,
            agent_role: None,
            last_task_message: None,
        };
        Ok((session_source, agent_metadata))
    }

    pub(super) async fn inherited_environments_for_parent(
        &self,
        state: &Arc<ThreadManagerState>,
        parent_thread_id: ThreadId,
    ) -> Option<TurnEnvironmentSnapshot> {
        let parent_thread = state.get_thread(parent_thread_id).await.ok()?;
        Some(
            parent_thread
                .codex
                .session
                .services
                .turn_environments
                .snapshot()
                .await,
        )
    }

    pub(super) async fn inherited_exec_policy_for_parent(
        &self,
        state: &Arc<ThreadManagerState>,
        parent_thread_id: ThreadId,
        child_config: &Config,
    ) -> Option<Arc<crate::exec_policy::ExecPolicyManager>> {
        let parent_thread = state.get_thread(parent_thread_id).await.ok()?;
        let parent_config = parent_thread.codex.session.get_config().await;
        if !crate::exec_policy::child_uses_parent_exec_policy(&parent_config, child_config) {
            return None;
        }

        Some(Arc::clone(
            &parent_thread.codex.session.services.exec_policy,
        ))
    }
}
