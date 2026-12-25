//! Owns recording which tool results a completed response has read.

use std::sync::Arc;

use crate::client::ModelClientSession;
use crate::session::session::Session;
use crate::session::turn::prepared_prompt::ProviderReadOffers;
use crate::session::turn_context::TurnContext;
use crate::tool_history::ModelGenerationId;

pub(super) async fn acknowledge_consumed_history(
    sess: &Session,
    turn_context: &TurnContext,
    client_session: &ModelClientSession,
    generation_id: &ModelGenerationId,
) {
    if let Some(input) = client_session.effective_consumption_input() {
        let offers = turn_context.extension_data.get::<ProviderReadOffers>();
        let consumed = offers.as_ref().map_or(std::borrow::Cow::Borrowed(input), |offers| {
            offers.observe_completion(
                input,
                client_session.effective_history().map(Arc::as_ref),
                &turn_context.turn_timing_state,
            )
        });
        sess.mark_tool_history_consumed(
            turn_context,
            &consumed,
            client_session.effective_history().map_or(input, Arc::as_ref),
            generation_id.clone(),
        )
        .await;
    }
}
