use codex_extension_api::ExtensionFuture;
use codex_extension_api::ThreadLifecycleContributor;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnStartedEvent;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

impl Session {
    pub(crate) async fn emit_turn_started(&self, turn_context: &TurnContext) {
        let event = EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: turn_context.sub_id.clone(),
            trace_id: turn_context.trace_id.clone(),
            started_at: turn_context.turn_timing_state.started_at_unix_secs().await,
            model_context_window: turn_context.model_context_window(),
        });
        self.send_event(turn_context, event).await;
    }

    pub(crate) async fn run_thread_start_lifecycle(
        phase: impl std::future::Future<Output = ()>,
    ) -> Result<(), codex_protocol::error::CodexErr> {
        // One deadline for the ordered phase; dropping the caller or timing
        // out drops the active callback, not a detached initialization task.
        bounded_lifecycle(phase).await.map_err(|_| {
            codex_protocol::error::CodexErr::Fatal(
                "Extension thread startup failed or exceeded its 30 second phase deadline."
                    .to_string(),
            )
        })
    }

    pub(crate) async fn emit_thread_idle_lifecycle_if_idle(&self) {
        if self.active_turn.lock().await.is_some()
            || self.input_queue.has_pending_turn_start_work().await
        {
            return;
        }

        self.notify_thread_lifecycle(
            |contributor| {
                contributor.on_thread_idle(codex_extension_api::ThreadIdleInput {
                    session_store: &self.services.session_extension_data,
                    thread_store: &self.services.thread_extension_data,
                })
            },
            || {
                tracing::warn!(
                    "thread idle lifecycle contributor panicked or exceeded its phase deadline"
                )
            },
        )
        .await;
    }

    pub(crate) async fn emit_thread_stop_lifecycle(&self) {
        self.notify_thread_lifecycle(
            |contributor| {
                contributor.on_thread_stop(codex_extension_api::ThreadStopInput {
                    session_store: &self.services.session_extension_data,
                    thread_store: &self.services.thread_extension_data,
                })
            },
            || {
                tracing::warn!(
                    "thread stop lifecycle contributor panicked or exceeded its phase deadline"
                )
            },
        )
        .await;
    }

    // Idle and stop are best-effort notifications, unlike mandatory startup.
    async fn notify_thread_lifecycle<'a>(
        &'a self,
        notify: impl Fn(
            &'a dyn ThreadLifecycleContributor<crate::config::Config>,
        ) -> ExtensionFuture<'a, ()>,
        on_failure: impl Fn(),
    ) {
        let deadline = tokio::time::Instant::now() + LIFECYCLE_BUDGET;
        for contributor in self.services.extensions.thread_lifecycle_contributors() {
            if bounded_lifecycle_until(deadline, async {
                notify(contributor.as_ref()).await;
            })
            .await
            .is_err()
            {
                on_failure();
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
        }
    }
}

// Callbacks may be dropped at the deadline.
const LIFECYCLE_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

fn lifecycle_timeout() -> Box<dyn std::any::Any + Send> {
    Box::new("lifecycle phase exceeded its 30 second deadline".to_string())
}

async fn bounded_lifecycle(
    future: impl std::future::Future<Output = ()>,
) -> Result<(), Box<dyn std::any::Any + Send>> {
    bounded_lifecycle_until(tokio::time::Instant::now() + LIFECYCLE_BUDGET, future).await
}

async fn bounded_lifecycle_until(
    deadline: tokio::time::Instant,
    future: impl std::future::Future<Output = ()>,
) -> Result<(), Box<dyn std::any::Any + Send>> {
    if tokio::time::Instant::now() >= deadline {
        return Err(lifecycle_timeout());
    }
    tokio::time::timeout_at(deadline, AssertUnwindSafe(future).catch_unwind())
        .await
        .map_err(|_| lifecycle_timeout())?
}

