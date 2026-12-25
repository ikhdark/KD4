//! Owns folding one completed request's outcomes into the turn's evidence.

use std::future::Future;

pub(super) async fn collect_post_sampling_state<A, B>(
    pending_input: impl Future<Output = A> + Send,
    token_status: impl Future<Output = B> + Send,
) -> (A, B) {
    tokio::join!(pending_input, token_status)
}
