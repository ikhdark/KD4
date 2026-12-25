//! Running and resolving the speculative router build of a new session.

mod code_mode;
mod first_turn_claim;
mod router_handoff;
mod transport_preconnect;

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::info;
use tracing::instrument;
use tracing::warn;

use crate::session::INITIAL_SUBMIT_ID;
use crate::session::session::Session;
use crate::session::turn::built_tools;
use crate::startup_timing::PrewarmStatus;
use crate::startup_timing::StartupPhase;
use crate::startup_timing::StartupTimingState;
use codex_otel::STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC;
use codex_otel::STARTUP_PREWARM_DURATION_METRIC;
use codex_otel::SessionTelemetry;
use codex_protocol::error::Result as CodexResult;
pub(crate) use first_turn_claim::claim_startup_prewarm;
pub(crate) use router_handoff::PreparedStartupRouter;
pub(crate) use router_handoff::StartupPreparedRouterCache;
pub(crate) use transport_preconnect::SessionStartupTransportHandle;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// A local MCP server finishes starting within milliseconds of the capture that
/// spawns it. A router built just before that is rejected by the first turn and
/// built again, so give fast servers this long to enter its catalog snapshot.
const STARTUP_ROUTER_MCP_GRACE: Duration = Duration::from_millis(50);

pub(crate) struct SessionStartupPrewarmHandle {
    task: AbortOnDropHandle<CodexResult<PrewarmStatus>>,
    started_at: Instant,
}

pub(crate) enum SessionStartupPrewarmResolution {
    Cancelled,
    Settled {
        status: PrewarmStatus,
        prewarm_duration: Option<Duration>,
    },
}

async fn abort_and_drain_startup<T>(task: AbortOnDropHandle<T>) {
    task.abort();
    let _ = task.await;
}

impl SessionStartupPrewarmHandle {
    pub(crate) fn new(
        task: JoinHandle<CodexResult<PrewarmStatus>>,
        started_at: Instant,
    ) -> Self {
        Self {
            task: AbortOnDropHandle::new(task),
            started_at,
        }
    }

    pub(crate) async fn abort(self) {
        abort_and_drain_startup(self.task).await;
    }

    #[instrument(name = "startup_prewarm.resolve", level = "trace", skip_all)]
    pub(crate) async fn resolve(
        self,
        session_telemetry: &SessionTelemetry,
        startup_timing: &Arc<StartupTimingState>,
        cancellation_token: &CancellationToken,
    ) -> SessionStartupPrewarmResolution {
        let _startup_wait = startup_timing.begin_phase(StartupPhase::FirstTurnPrewarmWait);
        let resolve_started_at = Instant::now();
        let Self { task, started_at } = self;
        let age_at_first_turn = started_at.elapsed();

        let resolution = if cancellation_token.is_cancelled() {
            startup_timing.cutoff_router_prewarm(PrewarmStatus::Cancelled);
            abort_and_drain_startup(task).await;
            SessionStartupPrewarmResolution::Cancelled
        } else if task.is_finished() {
            Self::resolution_from_join_result(task.await, started_at)
        } else {
            // Closing speculative router preparation must not end observation of the
            // separately owned WebSocket dial, which the ordinary turn can still adopt.
            startup_timing.cutoff_router_prewarm(PrewarmStatus::NotReady);
            task.abort();
            drop(task);
            info!("startup router prewarm was not ready at first-turn handoff");
            SessionStartupPrewarmResolution::Settled {
                status: PrewarmStatus::NotReady,
                prewarm_duration: Some(started_at.elapsed()),
            }
        };
        let (status, duration_metric) = match &resolution {
            SessionStartupPrewarmResolution::Cancelled => {
                (PrewarmStatus::Cancelled, Some(started_at.elapsed()))
            }
            SessionStartupPrewarmResolution::Settled { status, prewarm_duration } => {
                (*status, *prewarm_duration)
            }
        };
        startup_timing.record_prewarm_status(status);
        session_telemetry.record_startup_phase(
            "startup_prewarm_resolve",
            resolve_started_at.elapsed(),
            Some(status.as_str()),
        );
        session_telemetry.record_duration(
            STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC,
            age_at_first_turn,
            &[("status", status.as_str())],
        );
        if let Some(duration) = duration_metric {
            session_telemetry.record_duration(
                STARTUP_PREWARM_DURATION_METRIC,
                duration,
                &[("status", status.as_str())],
            );
        }
        resolution
    }

    fn resolution_from_join_result(
        result: std::result::Result<
            CodexResult<PrewarmStatus>,
            tokio::task::JoinError,
        >,
        started_at: Instant,
    ) -> SessionStartupPrewarmResolution {
        match result {
            Ok(Ok(status)) => SessionStartupPrewarmResolution::Settled {
                status,
                prewarm_duration: None,
            },
            Ok(Err(err)) => {
                warn!("startup router prewarm setup failed: {err:#}");
                SessionStartupPrewarmResolution::Settled {
                    status: PrewarmStatus::Failed,
                    prewarm_duration: None,
                }
            }
            Err(err) => {
                warn!("startup router prewarm setup join failed: {err:#}");
                SessionStartupPrewarmResolution::Settled {
                    status: PrewarmStatus::JoinFailed,
                    prewarm_duration: Some(started_at.elapsed()),
                }
            }
        }
    }
}

impl Session {
    pub(crate) async fn schedule_startup_prewarm(self: &Arc<Self>) {
        let session_telemetry = self.services.session_telemetry.clone();
        let started_at = Instant::now();
        let startup_prewarm_session = Arc::clone(self);
        let cancellation = self.startup_cancellation.clone();
        let router_build = self.startup_prepared_router.begin_build();
        // The startup transport stays session-owned: the first turn adopts its dial,
        // and cutting off this speculative preparation must not abort it.
        let startup_prewarm = tokio::spawn(async move {
            let _router_build = router_build;
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Ok(PrewarmStatus::Cancelled),
                result = schedule_startup_prewarm_inner(startup_prewarm_session) => result,
            };
            let status = match &result {
                Ok(status) => *status,
                Err(_) => PrewarmStatus::Failed,
            };
            session_telemetry.record_startup_phase(
                "startup_prewarm_total",
                started_at.elapsed(),
                Some(status.as_str()),
            );
            session_telemetry.record_duration(
                STARTUP_PREWARM_DURATION_METRIC,
                started_at.elapsed(),
                &[("status", status.as_str())],
            );
            // The speculative router and the optional model transport have
            // independent owners. Do not claim a prewarmed model session here.
            result
        });
        self.set_session_startup_prewarm(SessionStartupPrewarmHandle::new(
            startup_prewarm,
            started_at,
        ))
        .await;
    }

}

async fn schedule_startup_prewarm_inner(
    session: Arc<Session>,
) -> CodexResult<PrewarmStatus> {
    let _preparation = session
        .startup_timing
        .begin_phase(StartupPhase::PrewarmPreparation);
    let prewarm_started_at = Instant::now();
    let startup_turn_context = session
        .new_startup_prewarm_turn_with_sub_id(INITIAL_SUBMIT_ID.to_owned())
        .await?;
    // Every model executes tools through Code Mode, so the host is warmed
    // whenever it is available, independent of the resolved model.
    session.schedule_code_mode_prewarm();
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_create_turn_context",
        prewarm_started_at.elapsed(),
        /*status*/ None,
    );

    let startup_cancellation_token = CancellationToken::new();
    let tools_preparation = session.startup_timing.begin_tool_preparation();
    let mut planning_generation = session.services.planning_generation();
    let built_tools_started_at = Instant::now();
    // Startup prewarm runs before run_turn and needs its own tool-building snapshot.
    let mut step_context = session
        .capture_step_context(Arc::clone(&startup_turn_context))
        .await?;
    let captured_generation = session.services.planning_generation();
    if captured_generation != planning_generation {
        // The first capture may publish the MCP runtime's selected scope,
        // advancing the generation. Like pending-turn planning, recapture once
        // so the router is built from a snapshot taken wholly within the
        // generation it is keyed to.
        planning_generation = captured_generation;
        step_context = session
            .capture_step_context(Arc::clone(&startup_turn_context))
            .await?;
    }
    let _ = tokio::time::timeout(
        STARTUP_ROUTER_MCP_GRACE,
        step_context.mcp.manager().wait_for_startup(),
    )
    .await;
    let startup_router = built_tools(
        session.as_ref(),
        &step_context,
        &startup_cancellation_token,
    )
    .await?;
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_build_tools",
        built_tools_started_at.elapsed(),
        /*status*/ None,
    );
    let published = if session.services.planning_generation() == planning_generation {
        session
            .startup_prepared_router
            .publish(PreparedStartupRouter {
                planning_generation,
                config: Arc::clone(&startup_turn_context.config),
                dynamic_tools: startup_turn_context.dynamic_tools.clone(),
                router: Arc::clone(&startup_router),
            })
            .await
    } else {
        false
    };
    drop(tools_preparation);
    // Startup is handshake-only. An optional generate=false request would
    // hold a ready socket until its response drained and force first-turn
    // handoff to discard it. Never transfer a socket with in-flight output.
    Ok(if published { PrewarmStatus::RouterPrepared } else { PrewarmStatus::RouterDiscarded })
}
