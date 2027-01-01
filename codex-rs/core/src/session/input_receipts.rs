//! Durable client submission identities and recovery of accepted, unrecorded input.
mod recovery;

use super::*;
use codex_state::InputReceipt;
use serde::Deserialize;
use serde::Serialize;
pub(super) use codex_protocol::user_input::InputReceiptKind as ReceiptKind;
pub(super) use recovery::restore_interrupted_steer_artifacts;
pub(super) use recovery::unhandled_messages_warning;

pub const TURN_START_ID_REUSED: &str =
    "clientUserMessageId was already used with different turn/start contents";
pub const TURN_START_ID_NEEDS_INPUT: &str =
    "turn/start input must not be empty with clientUserMessageId";
pub(crate) const SUBMISSION_OWNED_BY_OTHER_TURN: &str =
    "client submission already belongs to another turn";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Serialize, Deserialize)]
struct ReceiptInput {
    input: Vec<UserInput>,
    additional_context: IndexMap<String, AdditionalContextEntry>,
    item_id_suffix: String,
}

/// The storage key and deterministic history ID of an accepted submission.
#[derive(Debug)]
pub(crate) struct AcceptedInputReceipt {
    key: InputReceipt,
    pub(super) item_id_suffix: String,
}

impl AcceptedInputReceipt {
    pub(super) fn is_steer(&self) -> bool {
        self.key.kind == ReceiptKind::Steer.as_str()
    }

    pub(super) fn new(mut key: InputReceipt, item_id_suffix: String) -> Arc<Self> {
        // Do not keep a second serialized copy of the queued prompt or context.
        key.payload = None;
        Arc::new(Self { key, item_id_suffix })
    }
}

impl PartialEq for AcceptedInputReceipt {
    fn eq(&self, other: &Self) -> bool {
        self.key.kind == other.key.kind
            && self.key.scope == other.key.scope
            && self.key.client_id == other.key.client_id
            && self.key.turn_id == other.key.turn_id
            && self.item_id_suffix == other.item_id_suffix
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UserInputIdentity {
    // An internal submission can carry a UI client ID without having passed
    // durable receipt admission.
    Unreceipted(Option<String>),
    Receipted(Arc<AcceptedInputReceipt>),
}

impl UserInputIdentity {
    pub(crate) fn client_id(&self) -> Option<&str> {
        match self {
            Self::Unreceipted(client_id) => client_id.as_deref(),
            Self::Receipted(receipt) => Some(receipt.key.client_id.as_str()),
        }
    }

    pub(super) fn is_receipted_steering(&self) -> bool {
        self.accepted_receipt().is_some_and(AcceptedInputReceipt::is_steer)
    }

    pub(super) fn accepted_receipt(&self) -> Option<&AcceptedInputReceipt> {
        match self {
            Self::Unreceipted(_) => None,
            Self::Receipted(receipt) => Some(receipt.as_ref()),
        }
    }
}

pub(super) fn fingerprint(value: &impl Serialize) -> std::io::Result<String> {
    fn canonicalize(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for value in map.values_mut() { canonicalize(value); }
                let mut values = std::mem::take(map).into_iter().collect::<Vec<_>>();
                values.sort_by(|a, b| a.0.cmp(&b.0));
                map.extend(values);
            }
            Value::Array(values) => values.iter_mut().for_each(canonicalize),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(value).map_err(std::io::Error::other)?;
    canonicalize(&mut value);
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value).map_err(std::io::Error::other)?)))
}

fn receipt_item_id(suffix: &str) -> ResponseItemId {
    ResponseItemId::with_suffix(crate::event_mapping::USER_INPUT_ITEM_ID_BASE, suffix)
}

impl Session {
    pub(crate) async fn reject_unaccepted_start_receipt(&self, turn_id: &str) -> CodexResult<()> {
        self.receipt_db()?.reject_unaccepted_start_receipt(self.thread_id, turn_id)
            .await.map_err(std::io::Error::other)?;
        Ok(())
    }
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize receipt cancellation with admission of new input"
    )]
    pub(crate) async fn cancel_turn_receipts(&self, turn_id: &str) -> CodexResult<()> {
        let _gate = self.input_receipt_gate.lock().await;
        if let Some(state) = self.input_queue.stop_steering(&self.active_turn, turn_id).await {
            return self.revoke_pending_turn_input(turn_id, &state).await;
        }
        if let Some(db) = self.state_db() {
            db.cancel_pending_turn_input(self.thread_id, turn_id, &[]).await.map_err(std::io::Error::other)?;
        }
        Ok(())
    }
    pub(crate) async fn revoke_pending_turn_input(
        &self,
        turn_id: &str,
        turn_state: &tokio::sync::Mutex<crate::state::TurnState>,
    ) -> CodexResult<()> {
        let Some(db) = self.state_db() else { return Ok(()) };
        let steers = self.input_queue.revoke_steers(turn_state).await;
        let keys = steers.iter().filter(|receipt| receipt.key.turn_id != turn_id)
            .map(|receipt| &receipt.key).collect::<Vec<_>>();
        db.cancel_pending_turn_input(self.thread_id, turn_id, &keys).await.map_err(std::io::Error::other)?;
        for receipt in steers {
            self.note_input_receipt_consumed(&receipt.key, &receipt.item_id_suffix);
        }
        Ok(())
    }

    pub(super) fn receipt_db(&self) -> std::io::Result<state_integration::StateDbHandle> {
        self.state_db().ok_or_else(|| std::io::Error::other("durable client submission identities require the state database"))
    }

    pub(crate) async fn find_start_receipt(&self, client_id: &str, fingerprint: &str) -> CodexResult<Option<String>> {
        let receipt = self.receipt_db()?.input_receipt(self.thread_id, ReceiptKind::Start.as_str(), "", client_id)
            .await.map_err(std::io::Error::other)?;
        if let Some(receipt) = receipt {
            if receipt.fingerprint.is_empty() {
                return Err(CodexErr::InvalidRequest(
                    "clientUserMessageId was previously admitted but its request fingerprint could not be recovered; inspect the existing turn before submitting new work".into(),
                ));
            }
            if receipt.fingerprint != fingerprint {
                return Err(CodexErr::InvalidRequest(TURN_START_ID_REUSED.into()));
            }
            return Ok(Some(receipt.turn_id));
        }
        Ok(None)
    }

    pub(crate) async fn reserve_start_receipt(&self, client_id: &str, fingerprint: &str, turn_id: &str) -> CodexResult<String> {
        self.reserve_start_receipt_with_mode(client_id, fingerprint, turn_id, /*replay_only*/ false).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize receipt lookup and reservation for one client submission identity"
    )]
    pub(crate) async fn reserve_start_receipt_with_mode(&self, client_id: &str, fingerprint: &str, turn_id: &str, replay_only: bool) -> CodexResult<String> {
        let _gate = self.input_receipt_gate.lock().await;
        if let Some(original) = self.find_start_receipt(client_id, fingerprint).await? { return Ok(original); }
        let receipt = InputReceipt { kind: ReceiptKind::Start.as_str().into(), scope: String::new(), client_id: client_id.into(),
            fingerprint: fingerprint.into(), turn_id: turn_id.into(), payload: None, repair_only: false };
        let db = self.receipt_db()?;
        let inserted = if replay_only {
            db.insert_input_replay_alias(self.thread_id, &receipt).await
        } else {
            db.reserve_input_receipt(self.thread_id, &receipt).await
        }.map_err(std::io::Error::other)?;
        if inserted {
            tracing::debug!(target: "codex_input_custody", phase = "reserved", thread_id = %self.thread_id, turn_id, receipt_kind = ReceiptKind::Start.as_str(), "input custody boundary");
            Ok(turn_id.into())
        } else {
            self.find_start_receipt(client_id, fingerprint).await?.ok_or_else(|| CodexErr::Fatal("input receipt disappeared".into()))
        }
    }

    pub(super) async fn accept_start_receipt(
        &self,
        turn_id: &str,
        client_id: Option<&str>,
        input: &[UserInput],
        additional_context: &IndexMap<String, AdditionalContextEntry>,
    ) -> CodexResult<Option<Arc<AcceptedInputReceipt>>> {
        let Some(client_id) = client_id else { return Ok(None); };
        let db = self.receipt_db()?;
        let Some(receipt) = db.input_receipt(self.thread_id, ReceiptKind::Start.as_str(), "", client_id).await.map_err(std::io::Error::other)? else { return Ok(None); };
        if receipt.turn_id != turn_id {
            return Err(CodexErr::InvalidRequest(SUBMISSION_OWNED_BY_OTHER_TURN.into()));
        }
        let (payload, item_id_suffix) = self.receipt_payload(&receipt, input, additional_context)?;
        db.accept_input_receipt(self.thread_id, ReceiptKind::Start.as_str(), "", client_id, turn_id, &payload).await.map_err(std::io::Error::other)?;
        tracing::debug!(target: "codex_input_custody", phase = "accepted", thread_id = %self.thread_id, turn_id, payload_bytes = payload.len(), "input custody boundary");
        self.input_queue.remember_input_receipt(&item_id_suffix);
        Ok(Some(AcceptedInputReceipt::new(receipt, item_id_suffix)))
    }

    // Cold recovery must derive the same item identity without the request payload.
    fn receipt_item_suffix(
        &self,
        kind: &str,
        scope: &str,
        client_id: &str,
    ) -> std::io::Result<String> {
        codex_protocol::user_input::input_receipt_suffix(self.thread_id, kind, scope, client_id)
    }

    pub(super) fn receipt_payload(
        &self,
        receipt: &InputReceipt,
        input: &[UserInput],
        additional_context: &IndexMap<String, AdditionalContextEntry>,
    ) -> std::io::Result<(String, String)> {
        let item_id_suffix =
            self.receipt_item_suffix(&receipt.kind, &receipt.scope, &receipt.client_id)?;
        let payload = serde_json::to_string(&ReceiptInput {
            input: input.to_vec(),
            additional_context: additional_context.clone(),
            item_id_suffix: item_id_suffix.clone(),
        }).map_err(std::io::Error::other)?;
        Ok((payload, item_id_suffix))
    }

    // No model record is owed on rejection. The durable key, not a rollout
    // flush or the result of inspecting a later prompt, is the disposition.
    pub(super) async fn reject_input(self: &Arc<Self>, identity: &UserInputIdentity) -> std::io::Result<()> {
        let UserInputIdentity::Receipted(receipt) = identity else { return Ok(()) };
        let receipt = Arc::clone(receipt);
        let session = Arc::clone(self);
        self.terminal_tasks.spawn(async move {
            session.receipt_db()?.consume_input_receipt(session.thread_id, &receipt.key)
                .await.map_err(std::io::Error::other)?;
            session.note_input_receipt_consumed(&receipt.key, &receipt.item_id_suffix);
            Ok::<_, std::io::Error>(())
        }).await.map_err(std::io::Error::other)?
    }

    pub(super) async fn complete_accepted_input_receipt(&self, receipt: &AcceptedInputReceipt) -> std::io::Result<()> {
        let AcceptedInputReceipt {
            key: receipt,
            item_id_suffix: suffix,
            ..
        } = receipt;
        // Never mark consumed before the corresponding model-visible history is
        // on stable storage; recovery also recognizes its deterministic item ID.
        self.live_thread().flush_durable().await.map_err(std::io::Error::other)?;
        tracing::debug!(target: "codex_input_custody", phase = "rollout_barrier", thread_id = %self.thread_id, turn_id = %receipt.turn_id, receipt_kind = %receipt.kind, "input custody boundary");
        self.receipt_db()?.consume_input_receipt(self.thread_id, receipt).await.map_err(std::io::Error::other)?;
        self.note_input_receipt_consumed(receipt, suffix);
        Ok(())
    }

    fn note_input_receipt_consumed(&self, receipt: &InputReceipt, suffix: &str) {
        tracing::debug!(target: "codex_input_custody", phase = "consumed", thread_id = %self.thread_id, turn_id = %receipt.turn_id, receipt_kind = %receipt.kind, "input custody boundary");
        self.input_queue.forget_input_receipt(suffix);
    }

}
