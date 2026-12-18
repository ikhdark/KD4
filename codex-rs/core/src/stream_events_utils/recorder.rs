use std::collections::BTreeMap;
use std::sync::Arc;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::router::ToolCall;
use codex_protocol::error::CodexErr;
use codex_protocol::models::ResponseItem;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use tokio::sync::Mutex;

use super::FinalizedTurnItemFacts;
use super::completed_item_defers_mailbox_delivery_to_next_turn;

type ResponseItemPersistenceBarrier = Shared<BoxFuture<'static, std::result::Result<(), String>>>;

#[derive(Default)]
pub(super) struct OrderedResponseItemRecorderState {
    required_tail: Option<ResponseItemPersistenceBarrier>,
    auxiliary_tail: Option<ResponseItemPersistenceBarrier>,
    pub(super) accepted_tool_calls: BTreeMap<String, ToolCall>,
    pub(super) rejected_search_arguments: BTreeMap<String, serde_json::Value>,
    prior_call_ids: Option<std::collections::HashSet<String>>,
    call_id_remaps: BTreeMap<String, String>,
}

#[derive(Clone)]
pub(crate) struct OrderedResponseItemRecorder {
    attempt: Option<crate::client_common::ResponseAttemptIdentity>,
    pub(super) state: Arc<Mutex<OrderedResponseItemRecorderState>>,
    capacity: Arc<tokio::sync::Semaphore>,
}

impl OrderedResponseItemRecorder {
    pub(crate) fn new(attempt: Option<crate::client_common::ResponseAttemptIdentity>) -> Self {
        Self {
            attempt,
            state: Arc::default(),
            capacity: Arc::new(tokio::sync::Semaphore::new(32)),
        }
    }

    pub(super) async fn normalize_call_id(&self, sess: &Session, item: &mut ResponseItem) {
        let Some((_, is_call, raw_id)) = crate::tool_occurrence::identity(item) else {
            return;
        };
        let raw_id = raw_id.to_string();
        // Never hold the recorder lock while acquiring session state.
        let needs_history = is_call && self.state.lock().await.prior_call_ids.is_none();
        let prior = if needs_history {
            Some(sess.reserved_tool_call_ids().await)
        } else {
            None
        };
        let mut state = self.state.lock().await;
        if let Some(prior) = prior {
            state.prior_call_ids.get_or_insert(prior);
        }
        let mapped = if let Some(mapped) = state.call_id_remaps.get(&raw_id) {
            mapped.clone()
        } else if is_call {
            let ids = state.prior_call_ids.get_or_insert_default();
            let mut mapped = raw_id.clone();
            while !ids.insert(mapped.clone()) {
                mapped = format!("call_{}", uuid::Uuid::new_v4().simple());
            }
            state.call_id_remaps.insert(raw_id, mapped.clone());
            mapped
        } else {
            return;
        };
        crate::tool_occurrence::set_call_id(item, mapped);
    }

    pub(super) async fn accepted_tool_call_replay(&self, call: &ToolCall) -> Option<bool> {
        self.state
            .lock()
            .await
            .accepted_tool_calls
            .get(&call.call_id)
            .map(|accepted| accepted == call)
    }

    pub(super) async fn record_accepted_tool_call(&self, call: ToolCall) {
        self.state
            .lock()
            .await
            .accepted_tool_calls
            .insert(call.call_id.clone(), call);
    }

    pub(crate) async fn enqueue(
        &self,
        sess: Arc<Session>,
        turn_context: Arc<TurnContext>,
        item: ResponseItem,
        following_items: Vec<ResponseItem>,
        finalized_facts: Option<FinalizedTurnItemFacts>,
    ) -> ResponseItemPersistenceBarrier {
        let permit = Arc::clone(&self.capacity).acquire_owned().await
            .unwrap_or_else(|_| unreachable!("response recorder capacity is never closed"));
        let mut state = self.state.lock().await;
        let preceding_required = state.required_tail.clone();
        let preceding_auxiliary = state.auxiliary_tail.clone();
        let defers_mailbox_delivery = finalized_facts.as_ref().map_or_else(
            || completed_item_defers_mailbox_delivery_to_next_turn(&item),
            |facts| facts.defers_mailbox_delivery_to_next_turn,
        );
        // Bind the call before the queue can overlap another dispatch. Neither
        // this metadata nor the identity of a retry enters model history.
        let origin = matches!(&item, ResponseItem::FunctionCall { .. }
            | ResponseItem::CustomToolCall { .. } | ResponseItem::ToolSearchCall { .. })
            .then(|| {
                let mut origin = codex_protocol::protocol::DiagnosticOrigin::new(
                    sess.thread_id, chrono::Utc::now(),
                );
                origin.turn_id = Some(turn_context.sub_id.clone());
                if let Some(attempt) = &self.attempt {
                    origin.sampling_request_id = Some(attempt.sampling_request_id.clone());
                    origin.physical_attempt_id = Some(attempt.physical_attempt_id.clone());
                }
                origin
            });
        let required_sess = Arc::clone(&sess);
        let required_turn_context = Arc::clone(&turn_context);
        let required_barrier = async move {
            if let Some(preceding) = preceding_required {
                preceding.await?;
            }
            let mut items = Vec::with_capacity(1 + following_items.len());
            items.push(item);
            items.extend(following_items);
            required_sess
                .record_sampled_items_ordered(&required_turn_context, &items, origin)
                .await
                .map_err(|error| error.to_string())
        }
        .boxed()
        .shared();
        let required_for_auxiliary = required_barrier.clone();
        let auxiliary_barrier = async move {
            let _permit = permit;
            let (preceding, required) = tokio::join!(
                async {
                    match preceding_auxiliary {
                        Some(preceding) => preceding.await,
                        None => Ok(()),
                    }
                },
                required_for_auxiliary,
            );
            preceding?;
            required?;
            if defers_mailbox_delivery {
                sess.input_queue
                    .defer_mailbox_delivery_to_next_turn(&sess.active_turn, &turn_context.sub_id)
                    .await;
            }
            Ok(())
        }
        .boxed()
        .shared();
        state.required_tail = Some(required_barrier.clone());
        state.auxiliary_tail = Some(auxiliary_barrier.clone());
        drop(tokio::spawn(auxiliary_barrier));
        required_barrier
    }

    /// Wait only for conversation publication, not auxiliary delivery bookkeeping.
    pub(crate) async fn flush_required(&self) -> codex_protocol::error::Result<()> {
        let tail = self.state.lock().await.required_tail.clone();
        if let Some(tail) = tail {
            tail.await.map_err(CodexErr::Fatal)?;
        }
        Ok(())
    }

    pub(crate) async fn flush(&self) -> codex_protocol::error::Result<()> {
        let tail = self.state.lock().await.auxiliary_tail.clone();
        if let Some(tail) = tail {
            tail.await.map_err(CodexErr::Fatal)?;
        }
        Ok(())
    }

}
