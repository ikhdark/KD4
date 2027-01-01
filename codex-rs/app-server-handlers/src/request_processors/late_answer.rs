//! Owns answering a request that waits for a turn without holding up its thread's requests.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::oneshot;
use tracing::Instrument;

use super::Arc;
use super::CancellationToken;
use super::ClientResponsePayload;
use super::ConnectionRequestId;
use super::JSONRPCErrorError;
use super::OutgoingMessageSender;
use super::Result;
use super::TaskTracker;
use super::internal_error;
use super::turn_processor::uncertain_submission;

/// A short wait answers in request order. After this, later requests for the
/// thread may run while the work goes on.
pub(super) const ORDERED_WAIT: Duration = Duration::from_secs(5);

type RequestResult = Result<Option<ClientResponsePayload>, JSONRPCErrorError>;

/// Runs `work` to its end, also if the client disconnects meanwhile. `Ok(None)`
/// means that `work` has waited for longer than `ORDERED_WAIT`, counted from
/// the moment it cancels `waiting`, and answers the request itself later.
pub(super) async fn answer_in_order_or_later(
    background_tasks: &TaskTracker,
    outgoing: &Arc<OutgoingMessageSender>,
    request_id: ConnectionRequestId,
    waiting: CancellationToken,
    work: impl Future<Output = RequestResult> + Send + 'static,
) -> RequestResult {
    let (reply, mut answer) = oneshot::channel();
    let outgoing = Arc::clone(outgoing);
    background_tasks.spawn(
        async move {
            let result = AssertUnwindSafe(work).catch_unwind().await.unwrap_or_else(|_| {
                Err(uncertain_submission(internal_error("the turn start panicked"), None))
            });
            // The handler stopped waiting: its request is still registered, so answer here.
            if let Err(result) = reply.send(result) {
                match result {
                    Ok(Some(response)) => outgoing.send_response_as(request_id, response).await,
                    Ok(None) => {}
                    Err(error) => outgoing.send_error(request_id, error).await,
                }
            }
        }
        .in_current_span(),
    );
    let settled = tokio::select! {
        biased;
        settled = &mut answer => settled.ok(),
        _ = async {
            waiting.cancelled().await;
            tokio::time::sleep(ORDERED_WAIT).await;
        } => {
            // A result sent before the close is still this handler's to return.
            answer.close();
            match answer.try_recv() {
                Ok(result) => Some(result),
                Err(_) => {
                    tracing::info!(target: "codex_task_observation",
                        "the turn start goes on waiting for the turn before it");
                    return Ok(None);
                }
            }
        }
    };
    settled.unwrap_or_else(|| {
        Err(uncertain_submission(internal_error("the turn start was dropped"), None))
    })
}
