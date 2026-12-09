use crate::mcp::RequestId;
use crate::models::AdditionalPermissionProfile;
use crate::parse_command::ParsedCommand;
use crate::protocol::FileChange;
use crate::protocol::ReviewDecision;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use ts_rs::TS;

/// Proposed execpolicy change to allow commands starting with this prefix.
///
/// The `command` tokens form the prefix that would be added as an execpolicy
/// `prefix_rule(..., decision="allow")`, letting the agent bypass approval for
/// commands that start with this token sequence.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(transparent)]
#[ts(type = "Array<string>")]
pub struct ExecPolicyAmendment {
    #[schemars(length(min = 1))]
    pub command: Vec<String>,
}

impl ExecPolicyAmendment {
    pub fn new(command: Vec<String>) -> Self {
        Self { command }
    }

    pub fn command(&self) -> &[String] {
        &self.command
    }
}

impl From<Vec<String>> for ExecPolicyAmendment {
    fn from(command: Vec<String>) -> Self {
        Self { command }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum NetworkApprovalProtocol {
    // TODO(viyatb): Add websocket protocol variants when managed proxy policy
    // decisions expose websocket traffic as a distinct approval context.
    Http,
    Https,
    Socks5Tcp,
    Socks5Udp,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct NetworkApprovalContext {
    pub host: String,
    pub protocol: NetworkApprovalProtocol,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicyRuleAction {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct NetworkPolicyAmendment {
    pub host: String,
    pub action: NetworkPolicyRuleAction,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct ExecApprovalRequestEvent {
    /// Identifier for the associated command execution item.
    pub call_id: String,
    /// Identifier for this specific approval callback.
    ///
    /// When absent, the approval is for the command item itself (`call_id`).
    /// This is present for subcommand approvals (via execve intercept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub approval_id: Option<String>,
    /// Turn ID that this command belongs to.
    /// Uses `#[serde(default)]` for backwards compatibility.
    #[serde(default)]
    pub turn_id: String,
    /// Environment in which the command will run.
    #[serde(
        default,
        rename = "environmentId",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    #[ts(rename = "environmentId")]
    pub environment_id: Option<String>,
    #[ts(type = "number")]
    pub started_at_ms: i64,
    /// The command to be executed.
    pub command: Vec<String>,
    /// The command's working directory.
    ///
    /// This legacy host-native projection is retained for older clients. Use
    /// `cwd_uri` when it is present.
    pub cwd: AbsolutePathBuf,
    /// URI-preserving working directory for commands selected in foreign environments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cwd_uri: Option<PathUri>,
    /// Optional human-readable reason for the approval (e.g. retry without sandbox).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional network context for a blocked request that can be approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub network_approval_context: Option<NetworkApprovalContext>,
    /// Proposed execpolicy amendment that can be applied to allow future runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
    /// Proposed network policy amendments (for example allow/deny this host in future).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub proposed_network_policy_amendments: Option<Vec<NetworkPolicyAmendment>>,
    /// Optional additional filesystem permissions requested for this command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub additional_permissions: Option<AdditionalPermissionProfile>,
    /// Ordered list of decisions the client may present for this prompt.
    ///
    /// An explicit list should be nonempty. An empty list is normalized to
    /// denial/cancellation only. Absence keeps the legacy default choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub available_decisions: Option<Vec<ReviewDecision>>,
    pub parsed_cmd: Vec<ParsedCommand>,
}

impl ExecApprovalRequestEvent {
    pub fn effective_approval_id(&self) -> String {
        self.approval_id
            .clone()
            .unwrap_or_else(|| self.call_id.clone())
    }

    pub fn effective_available_decisions(&self) -> Vec<ReviewDecision> {
        match &self.available_decisions {
            Some(decisions) if decisions.is_empty() => {
                vec![ReviewDecision::Denied, ReviewDecision::Abort]
            }
            Some(decisions) => decisions.clone(),
            None => Self::default_available_decisions(
                self.network_approval_context.as_ref(),
                self.proposed_execpolicy_amendment.as_ref(),
                self.proposed_network_policy_amendments.as_deref(),
                self.additional_permissions.as_ref(),
            ),
        }
    }

    pub fn default_available_decisions(
        network_approval_context: Option<&NetworkApprovalContext>,
        proposed_execpolicy_amendment: Option<&ExecPolicyAmendment>,
        proposed_network_policy_amendments: Option<&[NetworkPolicyAmendment]>,
        additional_permissions: Option<&AdditionalPermissionProfile>,
    ) -> Vec<ReviewDecision> {
        if network_approval_context.is_some() {
            let mut decisions = vec![ReviewDecision::Approved, ReviewDecision::ApprovedForSession];
            if let Some(amendment) = proposed_network_policy_amendments.and_then(|amendments| {
                amendments
                    .iter()
                    .find(|amendment| amendment.action == NetworkPolicyRuleAction::Allow)
            }) {
                decisions.push(ReviewDecision::NetworkPolicyAmendment {
                    network_policy_amendment: amendment.clone(),
                });
            }
            decisions.push(ReviewDecision::Abort);
            return decisions;
        }

        if additional_permissions.is_some_and(|profile| !profile.is_empty()) {
            return vec![ReviewDecision::Approved, ReviewDecision::Abort];
        }

        let mut decisions = vec![ReviewDecision::Approved];
        if let Some(prefix) = proposed_execpolicy_amendment {
            decisions.push(ReviewDecision::ApprovedExecpolicyAmendment {
                proposed_execpolicy_amendment: prefix.clone(),
            });
        }
        decisions.push(ReviewDecision::Abort);
        decisions
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[ts(tag = "mode")]
pub enum ElicitationRequest {
    Form {
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, rename = "_meta")]
        meta: Option<JsonValue>,
        message: String,
        requested_schema: JsonValue,
    },
    #[serde(rename = "openai/form")]
    #[ts(rename = "openai/form")]
    OpenAiForm {
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, rename = "_meta")]
        meta: Option<JsonValue>,
        message: String,
        requested_schema: JsonValue,
    },
    Url {
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, rename = "_meta")]
        meta: Option<JsonValue>,
        message: String,
        url: String,
        elicitation_id: String,
    },
}

impl ElicitationRequest {
    pub fn message(&self) -> &str {
        match self {
            Self::Form { message, .. }
            | Self::OpenAiForm { message, .. }
            | Self::Url { message, .. } => message,
        }
    }

}

/// Check invariants that plain decoding of the restricted MCP form dialect
/// cannot express. Callers still decode the schema's types and omit absent
/// optional keywords; this does not validate arbitrary `openai/form` schemas.
pub fn validate_mcp_elicitation_form_schema(schema: &JsonValue) -> Result<(), String> {
    crate::schema_validation::check_input_schema(schema).map_err(|error| error.to_string())?;
    let properties = schema
        .get("properties")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "MCP form schema must have an object of properties".to_string())?;

    let mut required_names = HashSet::new();
    if let Some(required) = schema.get("required").and_then(JsonValue::as_array) {
        required_names.reserve(required.len());
        for name in required {
            let name = name
                .as_str()
                .ok_or_else(|| "MCP form required property names must be strings".to_string())?;
            if !required_names.insert(name) {
                return Err(format!("MCP form repeats required property {name:?}"));
            }
            if !properties.contains_key(name) {
                return Err(format!("MCP form does not define required property {name:?}"));
            }
        }
    }

    for (name, property) in properties {
        let invalid = |reason| format!("MCP form property {name:?}: {reason}");
        validate_mcp_elicitation_choices(property).map_err(invalid)?;
        let items = property.get("items");
        if let Some(items) = items {
            validate_mcp_elicitation_choices(items).map_err(invalid)?;
        }
        // An optional field can be omitted even when no value satisfies it.
        if !required_names.contains(name.as_str()) {
            continue;
        }
        let field_type = property.get("type").and_then(JsonValue::as_str);
        let bounds = match field_type {
            Some("string") => ("minLength", "maxLength"),
            Some("array") => ("minItems", "maxItems"),
            Some("number" | "integer") => ("minimum", "maximum"),
            _ => continue,
        };
        if let (Some(min), Some(max)) = (
            property.get(bounds.0).and_then(JsonValue::as_number),
            property.get(bounds.1).and_then(JsonValue::as_number),
        ) {
            let min = ElicitationDecimal::parse(min).map_err(invalid)?;
            let max = ElicitationDecimal::parse(max).map_err(invalid)?;
            if min.cmp(&max).is_gt() {
                return Err(format!(
                    "MCP form property {name:?}: {} exceeds {}",
                    bounds.0, bounds.1
                ));
            }
            if field_type == Some("integer") && min.shares_open_integer_interval(&max) {
                return Err(invalid("minimum and maximum leave no valid integer"));
            }
        }
        if let Some(items) = items {
            if property
                .get("minItems")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0)
                > 0
                && items
                    .get("enum")
                    .and_then(JsonValue::as_array)
                    .is_some_and(Vec::is_empty)
            {
                return Err(invalid("minItems is positive but no choices are defined"));
            }
        } else if property
            .get("enum")
            .and_then(JsonValue::as_array)
            .is_some_and(Vec::is_empty)
        {
            return Err(invalid("enum must contain at least one choice"));
        }
    }
    Ok(())
}

/// A JSON number viewed as sign, decimal point position, and significant digits.
/// Comparing the retained digits avoids rounding mixed bounds through `f64`.
struct ElicitationDecimal<'a> {
    sign: i8,
    point: i128,
    significant: &'a str,
}

impl<'a> ElicitationDecimal<'a> {
    fn parse(number: &'a serde_json::Number) -> Result<Self, &'static str> {
        let text = number.as_str();
        let (sign, text) = text.strip_prefix('-').map_or((1, text), |text| (-1, text));
        let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
        let Some(first) = mantissa.find(|digit| matches!(digit, '1'..='9')) else {
            return Ok(Self {
                sign: 0,
                point: 0,
                significant: "",
            });
        };
        let dot = mantissa.find('.').unwrap_or(mantissa.len());
        // When significance starts after the dot, don't count the dot as a digit.
        let shift = dot as i128 - first as i128 + i128::from(first > dot);
        let point = exponent
            .parse::<i128>()
            .ok()
            .and_then(|exponent| exponent.checked_add(shift))
            .ok_or("numeric bound exponent is out of range")?;
        let significant = mantissa[first..].trim_end_matches(['0', '.']);
        Ok(Self {
            sign,
            point,
            significant,
        })
    }

    fn digits(&self) -> impl Iterator<Item = u8> + '_ {
        self.significant.bytes().filter(|digit| *digit != b'.')
    }

    fn cmp(&self, other: &Self) -> Ordering {
        self.sign.cmp(&other.sign).then_with(|| {
            let magnitude = self
                .point
                .cmp(&other.point)
                .then_with(|| self.digits().cmp(other.digits()));
            if self.sign < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        })
    }

    fn has_fraction(&self) -> bool {
        let digits = self.significant.len() - usize::from(self.significant.contains('.'));
        self.sign != 0 && self.point < digits as i128
    }

    /// Two ordered fractional bounds exclude every integer exactly when they
    /// have the same sign and the same integer part.
    fn shares_open_integer_interval(&self, other: &Self) -> bool {
        self.sign == other.sign
            && self.has_fraction()
            && other.has_fraction()
            && ((self.point <= 0 && other.point <= 0)
                || (self.point == other.point
                    && self.point > 0
                    && self
                        .digits()
                        .take(self.point as usize)
                        .eq(other.digits().take(self.point as usize))))
    }
}

fn validate_mcp_elicitation_choices(schema: &JsonValue) -> Result<(), &'static str> {
    if let Some(options) = schema.get("oneOf").and_then(JsonValue::as_array) {
        if options.is_empty() {
            return Err("oneOf must contain at least one choice");
        }
        let mut constants = HashSet::with_capacity(options.len());
        for option in options {
            if let Some(constant) = option.get("const").and_then(JsonValue::as_str)
                && !constants.insert(constant)
            {
                return Err("oneOf choices must have distinct constants");
            }
        }
    }
    if schema
        .get("anyOf")
        .and_then(JsonValue::as_array)
        .is_some_and(Vec::is_empty)
    {
        return Err("anyOf must contain at least one choice");
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
pub struct ElicitationRequestEvent {
    /// Turn ID that this elicitation belongs to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_id: Option<String>,
    pub server_name: String,
    #[ts(type = "string | number")]
    pub id: RequestId,
    pub request: ElicitationRequest,
}

/// App-server settlement when no usable client decision was received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElicitationReplyFailure {
    ClientUnavailable,
    MissingResponse,
    InvalidResponse,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct ApplyPatchApprovalRequestEvent {
    /// Responses API call id for the associated patch apply call, if available.
    pub call_id: String,
    /// Turn ID that this patch belongs to.
    /// Uses `#[serde(default)]` for backwards compatibility with older senders.
    #[serde(default)]
    pub turn_id: String,
    #[ts(type = "number")]
    pub started_at_ms: i64,
    pub changes: HashMap<PathBuf, FileChange>,
    /// Optional explanatory reason (e.g. request for extra write access).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Legacy root hint. Current patch approvals do not grant writes under
    /// this root; session reuse is keyed by the approved files and approval scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_root: Option<PathBuf>,
}

