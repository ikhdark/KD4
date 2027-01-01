//! Owns publishing the final output while the client shuts down.

use codex_app_server::in_process::InProcessClientHandle;
use codex_core::StateDbHandle;
use codex_file_system::BoundOutput;
use tracing::warn;

use super::ExecSession;
use crate::server::request_shutdown;

pub(super) struct Settlement {
    pub(super) shutdown_error: Option<String>,
    pub(super) cleanup_finished: bool,
}

impl ExecSession {
    pub(super) async fn settle(
        &mut self,
        client: InProcessClientHandle,
        state_db: Option<StateDbHandle>,
        last_message_output: Option<BoundOutput>,
    ) -> Settlement {
        let Self { output, interrupts, request_ids, thread_id, outcome, .. } = self;
        if !outcome.terminal_notification_seen && outcome.stream_error.is_none() {
            outcome.stream_error = Some(
                "in-process app-server event stream closed before the turn reached a terminal state"
                    .to_owned(),
            );
        }
        if let Some(message) = outcome.stream_error.clone()
            && let Ok(((), error)) = interrupts.wait_for(
                output.run(move |processor| processor.process_event_stream_error(message)),
                || None
            ).await.and_then(std::convert::identity)
        {
            outcome.output_errors.extend(error);
        }

        // Canonical stdout does not depend on unsubscribe or persistence cleanup.
        // Keep the bound artifact behind client shutdown so surviving tool work
        // does not get an earlier opportunity to overwrite the published file.
        match interrupts.wait_for(output.run(|processor| processor.print_final_stdout()), || None).await
            .and_then(std::convert::identity)
        {
            Ok((result, error)) => {
                outcome.output_errors.extend(result.err());
                outcome.output_errors.extend(error);
            }
            Err(message) => {
                outcome.stream_error.get_or_insert(message);
            }
        }
        if outcome.unsubscribe {
            match interrupts.wait_for(request_shutdown(&client, request_ids, thread_id), || None).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!(target: crate::EXEC_LOG_TARGET, "during shutdown: {error}"),
                Err(error) => warn!(target: crate::EXEC_LOG_TARGET, "thread/unsubscribe interrupted during shutdown: {error}"),
            }
        }

        // Submit cleanup exactly once and retain its owner even if observation
        // expires. Dropping the observer never claims server or DB settlement.
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let cleanup = tokio::spawn(async move {
            let result = client.shutdown_until_complete().await;
            let _ = shutdown_tx.send(result);
            if let Some(state_db) = state_db {
                state_db.stop_backfill_worker().await;
            }
        });
        let shutdown_error = match interrupts.wait_for(shutdown_rx, || None).await {
            Ok(Ok(result)) => result.err().map(|error| error.to_string()),
            Ok(Err(error)) => Some(format!("session cleanup owner stopped early: {error}")),
            Err(_) => None,
        };
        match interrupts.wait_for(
            output.run(move |processor| processor.print_final_output(last_message_output)),
            || None
        ).await.and_then(std::convert::identity) {
            Ok((result, error)) => {
                outcome.output_errors.extend(result.err());
                outcome.output_errors.extend(error);
            }
            Err(message) => {
                outcome.stream_error.get_or_insert(message);
            }
        }
        let (shutdown_error, cleanup_finished) = match interrupts.wait_for(cleanup, || None).await {
            Ok(Ok(())) => (shutdown_error, true),
            Ok(Err(error)) => (shutdown_error.or_else(|| Some(format!("session cleanup failed: {error}"))), false),
            Err(_) => (shutdown_error, false),
        };
        if let Some(error) = shutdown_error.clone() {
            outcome.error_seen = true;
            match interrupts.wait_for(
                output.run(move |processor| processor.process_invocation_error(error)),
                || None
            ).await.and_then(std::convert::identity) {
                Ok(((), error)) => outcome.output_errors.extend(error),
                Err(message) => {
                    outcome.stream_error.get_or_insert(message);
                }
            }
        }
        Settlement { shutdown_error, cleanup_finished }
    }
}
