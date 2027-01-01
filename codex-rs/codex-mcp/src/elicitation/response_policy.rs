//! Owns which elicitation responses are acceptable under the approval policy.

use codex_protocol::approvals::ElicitationRequest;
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

/// How often the user sees the same form when an answer does not fit it. Then it is declined.
pub(super) const MAX_FORM_ROUNDS: usize = 5;

const ANSWER_DID_NOT_FIT: &str = "Your last answer did not fit this form:";

/// The error says what does not fit, without the value.
pub(super) fn validate_form_response(
    validator: Option<&jsonschema::Validator>,
    mut response: ElicitationResponse,
) -> Result<ElicitationResponse, String> {
    if let Some(validator) = validator
        && response.action == ElicitationAction::Accept
    {
        // An empty form can be accepted with the action alone. Filling in an
        // empty object must not bypass required fields.
        let content = response
            .content
            .take()
            .filter(|content| !content.is_null())
            .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        if let Some(error) = validator.iter_errors(&content).next() {
            tracing::warn!(target: super::LOG_TARGET, "MCP elicitation form response did not match the requested schema");
            let field = error.instance_path().to_string();
            let field = field.trim_start_matches('/');
            let problem = error.masked();
            return Err(if field.is_empty() { problem.to_string() } else { format!("`{field}`: {problem}") });
        }
        response.content = Some(content);
    }
    Ok(response)
}

/// Put the problem above the question, in place of an earlier one.
pub(super) fn name_problem_in_form(request: &mut ElicitationRequest, problem: &str) {
    if let ElicitationRequest::Form { message, .. } = request {
        let question = message
            .strip_prefix(ANSWER_DID_NOT_FIT)
            .and_then(|rest| rest.split_once("\n\n"))
            .map_or(message.as_str(), |(_, question)| question);
        *message = format!("{ANSWER_DID_NOT_FIT} {problem}\n\n{question}");
    }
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
