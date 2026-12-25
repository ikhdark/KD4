//! Owns replies a turn is still waiting for.

use std::collections::HashMap;
use std::sync::Arc;

use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_rmcp_client::ElicitationResponse;
use codex_utils_absolute_path::AbsolutePathBuf;
use rmcp::model::RequestId;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::session::PendingApproval;
use crate::state::turn::TurnState;

pub(crate) type ElicitationReply = Result<ElicitationResponse, ElicitationReplyFailure>;

pub(crate) enum UserInputOutcome {
    /// Only a persisted native answer has a decision item identity.
    Response(RequestUserInputResponse, Option<String>),
    Dismissed,
}

type UserInputResponseSender = oneshot::Sender<std::io::Result<UserInputOutcome>>;

pub(crate) struct UserInputDismissal {
    question_id: String,
    index: u32,
    label: String,
}

impl UserInputDismissal {
    pub(crate) fn append_to(question: &mut RequestUserInputQuestion) -> Option<Self> {
        let options = question.options.as_mut()?;
        // Keep every artifact label selectable even when it matches the usual
        // dismissal label. Native clients may match display choices by label.
        let base = "Dismiss picker";
        let mut label = base.to_owned();
        let mut suffix = 2;
        while options.iter().any(|option| option.label.trim() == label) {
            label = format!("{base} ({suffix})");
            suffix += 1;
        }
        let index = u32::try_from(options.len()).ok()?;
        options.push(RequestUserInputQuestionOption {
            label: label.clone(),
            description: "Close without selecting or running anything.".to_owned(),
        });
        Some(Self {
            question_id: question.id.clone(),
            index,
            label,
        })
    }

    pub(crate) fn proves_dismissal(&self, reply: &RequestUserInputResponse) -> bool {
        !reply.interrupted
            && matches!(reply.disposition, None | Some(RequestUserInputDisposition::Answered))
            && reply.answers.len() == 1
            && reply.answers.get(&self.question_id).is_some_and(|answer| {
                answer.selected_option_index == Some(self.index)
                    && matches!(answer.answers.as_slice(), [label] if label == &self.label)
            })
    }

    pub(crate) fn is_dismissal_candidate(&self, reply: &RequestUserInputResponse) -> bool {
        reply.answers.get(&self.question_id).is_some_and(|answer| {
            answer.selected_option_index == Some(self.index)
                || answer.answers.contains(&self.label)
        })
    }
}

pub(crate) struct PendingUserInput {
    pub(crate) call_id: String,
    pub(crate) response_key: String,
    pub(crate) args: RequestUserInputArgs,
    pub(crate) dismissal: Option<UserInputDismissal>,
    pub(crate) tx_response: UserInputResponseSender,
}

pub(crate) struct PendingRequestPermissions {
    pub(crate) tx_response: oneshot::Sender<RequestPermissionsResponse>,
    pub(crate) cancellation_token: Arc<CancellationToken>,
    pub(crate) requested_permissions: RequestPermissionProfile,
    pub(crate) cwd: AbsolutePathBuf,
    pub(crate) approval_scope_id: String,
}

// A late response or cleanup must not consume a replacement under the same key.
fn remove_pending_if<T>(
    pending: &mut HashMap<String, T>,
    key: &str,
    predicate: impl FnOnce(&T) -> bool,
) -> Option<T> {
    if !pending.get(key).is_some_and(predicate) {
        return None;
    }
    pending.remove(key)
}

impl TurnState {
    pub(crate) fn insert_pending_approval(
        &mut self,
        key: String,
        approval: PendingApproval,
    ) -> Option<PendingApproval> {
        self.pending_approvals.insert(key, approval)
    }

    pub(crate) fn remove_pending_approval_if(
        &mut self,
        key: &str,
        predicate: impl FnOnce(&PendingApproval) -> bool,
    ) -> Option<PendingApproval> {
        remove_pending_if(&mut self.pending_approvals, key, predicate)
    }

    pub(crate) fn remove_closed_pending_approval(&mut self, key: &str) {
        let _ = self.remove_pending_approval_if(key, PendingApproval::is_closed);
    }

    pub(crate) fn clear_pending_waiters(&mut self) {
        self.pending_approvals.clear();
        self.pending_request_permissions.clear();
        self.pending_user_input.clear();
        self.pending_elicitations.clear();
        self.pending_dynamic_tools.clear();
    }

    pub(crate) fn remove_pending_request_permissions(
        &mut self,
        key: &str,
    ) -> Option<PendingRequestPermissions> {
        self.pending_request_permissions.remove(key)
    }

    pub(crate) fn insert_pending_user_input(
        &mut self,
        key: String,
        pending: PendingUserInput,
    ) -> Option<UserInputResponseSender> {
        let count = self
            .user_input_request_counts
            .entry(key.clone())
            .or_default();
        *count = count.saturating_add(1);
        self.pending_user_input
            .insert(key, pending)
            .map(|pending| pending.tx_response)
    }

    pub(crate) fn remove_matching_user_input(
        &mut self,
        key: &str,
        reply_id: &str,
        call_id: Option<&str>,
    ) -> Option<PendingUserInput> {
        let counts = &self.user_input_request_counts;
        remove_pending_if(&mut self.pending_user_input, key, |pending| match call_id {
            Some(call_id) => reply_id == key && call_id == pending.call_id,
            None => reply_id == pending.response_key
                || (reply_id == key && counts.get(key) == Some(&1)),
        })
    }

    pub(crate) fn remove_closed_pending_user_input(&mut self, key: &str) {
        let _ = remove_pending_if(&mut self.pending_user_input, key, |pending| {
            pending.tx_response.is_closed()
        });
    }

    pub(crate) fn insert_pending_elicitation(
        &mut self,
        server_name: String,
        request_id: RequestId,
        tx: oneshot::Sender<ElicitationReply>,
    ) -> Option<oneshot::Sender<ElicitationReply>> {
        self.pending_elicitations
            .insert((server_name, request_id), tx)
    }

    pub(crate) fn remove_pending_elicitation(
        &mut self,
        server_name: &str,
        request_id: &RequestId,
    ) -> Option<oneshot::Sender<ElicitationReply>> {
        self.pending_elicitations
            .remove(&(server_name.to_string(), request_id.clone()))
    }

    pub(crate) fn try_insert_pending_dynamic_tool(
        &mut self,
        key: String,
        turn_id: String,
        tx: oneshot::Sender<DynamicToolOutcome>,
    ) -> Result<(), oneshot::Sender<DynamicToolOutcome>> {
        match self.pending_dynamic_tools.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((turn_id, tx));
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(_) => Err(tx),
        }
    }

    pub(crate) fn remove_pending_dynamic_tool(
        &mut self,
        key: &str,
        turn_id: &str,
    ) -> Option<oneshot::Sender<DynamicToolOutcome>> {
        remove_pending_if(&mut self.pending_dynamic_tools, key, |(owner, _)| owner == turn_id)
            .map(|(_, sender)| sender)
    }

    pub(crate) fn remove_closed_pending_dynamic_tool(&mut self, key: &str) {
        let _ = remove_pending_if(&mut self.pending_dynamic_tools, key, |(_, sender)| {
            sender.is_closed()
        });
    }
}
