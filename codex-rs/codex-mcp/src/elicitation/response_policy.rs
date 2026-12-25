//! Owns which elicitation responses are acceptable under the approval policy.

use codex_protocol::protocol::AskForApproval;
use codex_rmcp_client::Elicitation;
use codex_rmcp_client::ElicitationResponse;
use rmcp::model::ElicitationAction;

pub(crate) fn elicitation_is_rejected_by_policy(approval_policy: AskForApproval) -> bool {
    match approval_policy {
        AskForApproval::Never => true,
        AskForApproval::OnRequest => false,
        AskForApproval::UnlessTrusted => false,
        AskForApproval::Granular(granular_config) => !granular_config.allows_mcp_elicitations(),
    }
}

pub(super) fn validate_form_response(
    validator: Option<&jsonschema::Validator>,
    mut response: ElicitationResponse,
) -> ElicitationResponse {
    if let Some(validator) = validator
        && response.action == ElicitationAction::Accept
    {
        // Older clients can acknowledge empty forms with an action alone, but
        // filling in an empty object must not bypass required fields.
        let content = response
            .content
            .take()
            .filter(|content| !content.is_null())
            .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        if !validator.is_valid(&content) {
            // The app-server callback is already settled. Decline rather than
            // leaving a pending interaction or logging the user's field values.
            tracing::warn!(target: super::LOG_TARGET, "MCP elicitation form response did not match the requested schema");
            return ElicitationResponse {
                action: ElicitationAction::Decline,
                content: None,
                meta: None,
            };
        }
        response.content = Some(content);
    }
    response
}

pub(super) fn can_auto_accept_elicitation(elicitation: &Elicitation) -> bool {
    match elicitation {
        Elicitation::Mcp(rmcp::model::ElicitRequestParams::FormElicitationParams {
            requested_schema,
            ..
        }) => {
            // Auto-accept confirm/approval elicitations without schema requirements.
            requested_schema.properties.is_empty()
                && requested_schema.required.as_ref().is_none_or(Vec::is_empty)
        }
        Elicitation::Mcp(_) | Elicitation::OpenAiForm { .. } => false,
    }
}
