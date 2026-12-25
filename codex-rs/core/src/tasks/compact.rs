use std::sync::Arc;

use super::SessionTask;
use super::SessionTaskResult;
use crate::compact::analytics::emit_compact_metric;
use crate::session::TurnInput;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Default)]
pub(crate) struct CompactTask;

impl SessionTask for CompactTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Compact
    }

    fn span_name(&self) -> &'static str {
        "session_task.compact"
    }

    fn run(
        self: Arc<Self>,
        session: Arc<crate::session::session::Session>,
        ctx: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult> {
        Box::pin(async move {
            emit_compact_metric(&session.services.session_telemetry, /*manual*/ true);
            crate::compact::remote::run_remote_compact_task(session, ctx, &cancellation_token)
                .await?;
            Ok(super::TurnTaskResult::default())
        })
    }
}

