#[derive(Debug, Clone)]
pub(crate) struct UniversalOutput {
    pub continue_processing: bool,
    pub stop_reason: Option<String>,
    pub suppress_output: bool,
    pub system_message: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionStartOutput {
    pub universal: UniversalOutput,
    pub additional_context: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PreToolUseOutput {
    pub universal: UniversalOutput,
    pub should_block: bool,
    pub block_reason: Option<String>,
    pub additional_context: Option<String>,
    pub updated_input: Option<serde_json::Value>,
    pub invalid_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionRequestDecision {
    Allow,
    Deny { message: String },
}

#[derive(Debug, Clone)]
pub(crate) struct PermissionRequestOutput {
    pub universal: UniversalOutput,
    pub decision: Option<PermissionRequestDecision>,
    pub invalid_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PostToolUseOutput {
    pub universal: UniversalOutput,
    pub should_block: bool,
    pub reason: Option<String>,
    pub invalid_block_reason: Option<String>,
    pub additional_context: Option<String>,
    pub invalid_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct UserPromptSubmitOutput {
    pub universal: UniversalOutput,
    pub should_block: bool,
    pub reason: Option<String>,
    pub invalid_block_reason: Option<String>,
    pub additional_context: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct StopOutput {
    pub universal: UniversalOutput,
    pub should_block: bool,
    pub reason: Option<String>,
    pub invalid_block_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct InterruptOutput {
    pub system_message: Option<String>,
}

use std::fmt;

use crate::schema::BlockDecisionWire;
use crate::schema::HookEventNameWire;
use crate::schema::HookUniversalOutputWire;
use crate::schema::InterruptCommandOutputWire;
use crate::schema::PermissionRequestBehaviorWire;
use crate::schema::PermissionRequestCommandOutputWire;
use crate::schema::PermissionRequestDecisionWire;
use crate::schema::PostCompactCommandOutputWire;
use crate::schema::PostToolUseCommandOutputWire;
use crate::schema::PreCompactCommandOutputWire;
use crate::schema::PreToolUseCommandOutputWire;
use crate::schema::PreToolUseDecisionWire;
use crate::schema::PreToolUsePermissionDecisionWire;
use crate::schema::SessionStartCommandOutputWire;
use crate::schema::StopCommandOutputWire;
use crate::schema::SubagentStartCommandOutputWire;
use crate::schema::SubagentStopCommandOutputWire;
use crate::schema::UserPromptSubmitCommandOutputWire;

#[derive(Debug)]
pub(crate) enum OutputParseError {
    Empty,
    NonJson,
    ExpectedObject,
    Json(serde_json::Error),
    EventMismatch {
        expected: HookEventNameWire,
        actual: HookEventNameWire,
    },
}

impl fmt::Display for OutputParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("received empty stdout"),
            Self::NonJson | Self::ExpectedObject => f.write_str("expected a JSON object"),
            Self::Json(error) => write!(f, "{error}"),
            Self::EventMismatch { expected, actual } => {
                write!(
                    f,
                    "hookSpecificOutput.hookEventName is {actual:?}; expected {expected:?}"
                )
            }
        }
    }
}

pub(crate) fn parse_session_start(stdout: &str) -> Result<SessionStartOutput, OutputParseError> {
    let wire: SessionStartCommandOutputWire = parse_json(stdout)?;
    check_event_name(
        wire.hook_specific_output
            .as_ref()
            .map(|output| &output.hook_event_name),
        HookEventNameWire::SessionStart,
    )?;
    Ok(session_start_output(
        wire.universal,
        wire.hook_specific_output
            .and_then(|output| output.additional_context),
    ))
}

pub(crate) fn parse_subagent_start(stdout: &str) -> Result<SessionStartOutput, OutputParseError> {
    let wire: SubagentStartCommandOutputWire = parse_json(stdout)?;
    check_event_name(
        wire.hook_specific_output
            .as_ref()
            .map(|output| &output.hook_event_name),
        HookEventNameWire::SubagentStart,
    )?;
    Ok(session_start_output(
        wire.universal,
        wire.hook_specific_output
            .and_then(|output| output.additional_context),
    ))
}

fn session_start_output(
    universal: HookUniversalOutputWire,
    additional_context: Option<String>,
) -> SessionStartOutput {
    SessionStartOutput {
        universal: UniversalOutput::from(universal),
        additional_context,
    }
}

pub(crate) fn parse_pre_tool_use(stdout: &str) -> Result<PreToolUseOutput, OutputParseError> {
    let PreToolUseCommandOutputWire {
        universal: universal_wire,
        decision,
        reason,
        hook_specific_output,
    } = match parse_json(stdout) {
        Ok(wire) => wire,
        Err(error @ OutputParseError::Json(_)) => {
            return keep_legacy_block(stdout, error);
        }
        Err(error) => return Err(error),
    };
    let hook_specific_output = hook_specific_output.as_ref();
    if let Err(error) = check_event_name(
        hook_specific_output.map(|output| &output.hook_event_name),
        HookEventNameWire::PreToolUse,
    ) {
        return keep_legacy_block(stdout, error);
    }
    let universal = UniversalOutput::from(universal_wire);
    let additional_context =
        hook_specific_output.and_then(|output| output.additional_context.clone());
    let use_hook_specific_decision = hook_specific_output.is_some_and(|output| {
        output.permission_decision.is_some()
            || output.permission_decision_reason.is_some()
            || output.updated_input.is_some()
    });
    let legacy_block = matches!(decision, Some(PreToolUseDecisionWire::Block));
    let legacy_reason = reason
        .as_deref()
        .filter(|reason| legacy_block && !reason.trim().is_empty());
    let modern_invalid_reason =
        hook_specific_output.and_then(unsupported_pre_tool_use_hook_specific_output);
    // A valid modern decision takes precedence, but a rejected override must not
    // discard a valid legacy block. Never accept a rewrite from a rejected override.
    let use_legacy_block =
        use_hook_specific_decision && modern_invalid_reason.is_some() && legacy_reason.is_some();
    let modern_decision =
        hook_specific_output.and_then(|output| output.permission_decision.as_ref());
    let should_block = if use_hook_specific_decision {
        use_legacy_block || matches!(modern_decision, Some(PreToolUsePermissionDecisionWire::Deny))
    } else {
        legacy_block
    };
    let invalid_reason = unsupported_pre_tool_use_universal(&universal).or_else(|| {
        if use_hook_specific_decision {
            modern_invalid_reason
        } else {
            unsupported_pre_tool_use_legacy_decision(decision.as_ref(), reason.as_deref())
        }
    });
    let block_reason = if use_legacy_block {
        legacy_reason.and_then(trimmed_reason)
    } else if invalid_reason.is_none() {
        if use_hook_specific_decision && should_block {
            hook_specific_output
                .and_then(|output| output.permission_decision_reason.as_deref())
                .and_then(trimmed_reason)
        } else if !use_hook_specific_decision {
            legacy_reason.and_then(trimmed_reason)
        } else {
            None
        }
    } else {
        None
    };
    let updated_input = if invalid_reason.is_none() {
        hook_specific_output.and_then(|output| {
            matches!(
                output.permission_decision,
                Some(PreToolUsePermissionDecisionWire::Allow)
            )
            .then(|| output.updated_input.clone())
            .flatten()
        })
    } else {
        None
    };

    Ok(PreToolUseOutput {
        universal,
        should_block,
        block_reason,
        additional_context,
        updated_input,
        invalid_reason,
    })
}

/// Only a complete, independently valid legacy block survives a rejected
/// modern override. Do not recover its rewrite, context, or universal fields.
fn keep_legacy_block(
    stdout: &str,
    error: OutputParseError,
) -> Result<PreToolUseOutput, OutputParseError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyBlock {
        decision: PreToolUseDecisionWire,
        reason: String,
        hook_specific_output: Option<serde::de::IgnoredAny>,
    }

    if let Ok(legacy) = serde_json::from_str::<LegacyBlock>(stdout)
        && matches!(legacy.decision, PreToolUseDecisionWire::Block)
        && legacy.hook_specific_output.is_some()
        && let Some(reason) = trimmed_reason(&legacy.reason)
    {
        return Ok(PreToolUseOutput {
            universal: UniversalOutput {
                continue_processing: true,
                stop_reason: None,
                suppress_output: false,
                system_message: None,
            },
            should_block: true,
            block_reason: Some(reason),
            additional_context: None,
            updated_input: None,
            invalid_reason: Some(crate::events::common::output_parse_error_message(
                "PreToolUse", &error,
            )),
        });
    }
    Err(error)
}

pub(crate) fn parse_permission_request(
    stdout: &str,
) -> Result<PermissionRequestOutput, OutputParseError> {
    let wire: PermissionRequestCommandOutputWire = parse_json(stdout)?;
    check_event_name(
        wire.hook_specific_output
            .as_ref()
            .map(|output| &output.hook_event_name),
        HookEventNameWire::PermissionRequest,
    )?;
    let universal = UniversalOutput::from(wire.universal);
    let hook_specific_output = wire.hook_specific_output.as_ref();
    let decision = hook_specific_output.and_then(|output| output.decision.as_ref());
    let invalid_reason = unsupported_permission_request_universal(&universal).or_else(|| {
        hook_specific_output.and_then(|output| {
            unsupported_permission_request_hook_specific_output(output.decision.as_ref())
        })
    });
    let decision = decision
        .filter(|decision| invalid_reason.is_none()
            || matches!(decision.behavior, PermissionRequestBehaviorWire::Deny))
        .map(permission_request_decision);

    Ok(PermissionRequestOutput {
        universal,
        decision,
        invalid_reason,
    })
}

pub(crate) fn parse_post_tool_use(stdout: &str) -> Result<PostToolUseOutput, OutputParseError> {
    let wire: PostToolUseCommandOutputWire = parse_json(stdout)?;
    check_event_name(
        wire.hook_specific_output
            .as_ref()
            .map(|output| &output.hook_event_name),
        HookEventNameWire::PostToolUse,
    )?;
    let universal = UniversalOutput::from(wire.universal);
    let invalid_reason = unsupported_post_tool_use_universal(&universal).or_else(|| {
        wire.hook_specific_output
            .as_ref()
            .and_then(unsupported_post_tool_use_hook_specific_output)
    });
    let should_block = matches!(wire.decision, Some(BlockDecisionWire::Block));
    let invalid_block_reason = if should_block
        && match wire.reason.as_deref() {
            Some(reason) => reason.trim().is_empty(),
            None => true,
        } {
        Some(invalid_block_message("PostToolUse"))
    } else if !should_block && universal.continue_processing && wire.reason.is_some() {
        Some("PostToolUse hook returned reason without decision".to_string())
    } else {
        None
    };
    let additional_context = wire
        .hook_specific_output
        .and_then(|output| output.additional_context);

    Ok(PostToolUseOutput {
        universal,
        should_block: should_block && invalid_block_reason.is_none(),
        reason: wire.reason,
        invalid_block_reason,
        additional_context,
        invalid_reason,
    })
}

pub(crate) fn parse_pre_compact(stdout: &str) -> Result<UniversalOutput, OutputParseError> {
    let wire: PreCompactCommandOutputWire = parse_json(stdout)?;
    Ok(UniversalOutput::from(wire.universal))
}

pub(crate) fn parse_post_compact(stdout: &str) -> Result<UniversalOutput, OutputParseError> {
    let wire: PostCompactCommandOutputWire = parse_json(stdout)?;
    Ok(UniversalOutput::from(wire.universal))
}

pub(crate) fn parse_interrupt(stdout: &str) -> Result<InterruptOutput, OutputParseError> {
    let wire: InterruptCommandOutputWire = parse_json(stdout)?;
    Ok(InterruptOutput {
        system_message: wire.system_message,
    })
}

pub(crate) fn parse_user_prompt_submit(
    stdout: &str,
) -> Result<UserPromptSubmitOutput, OutputParseError> {
    let wire: UserPromptSubmitCommandOutputWire = parse_json(stdout)?;
    check_event_name(
        wire.hook_specific_output
            .as_ref()
            .map(|output| &output.hook_event_name),
        HookEventNameWire::UserPromptSubmit,
    )?;
    let should_block = matches!(wire.decision, Some(BlockDecisionWire::Block));
    let invalid_block_reason = if should_block
        && match wire.reason.as_deref() {
            Some(reason) => reason.trim().is_empty(),
            None => true,
        } {
        Some(invalid_block_message("UserPromptSubmit"))
    } else {
        None
    };
    let additional_context = wire
        .hook_specific_output
        .and_then(|output| output.additional_context);
    Ok(UserPromptSubmitOutput {
        universal: UniversalOutput::from(wire.universal),
        should_block: should_block && invalid_block_reason.is_none(),
        reason: wire.reason,
        invalid_block_reason,
        additional_context,
    })
}

pub(crate) fn parse_stop(stdout: &str) -> Result<StopOutput, OutputParseError> {
    let wire: StopCommandOutputWire = parse_json(stdout)?;
    Ok(stop_output(
        wire.universal,
        wire.decision,
        wire.reason,
        "Stop",
    ))
}

pub(crate) fn parse_subagent_stop(stdout: &str) -> Result<StopOutput, OutputParseError> {
    let wire: SubagentStopCommandOutputWire = parse_json(stdout)?;
    Ok(stop_output(
        wire.universal,
        wire.decision,
        wire.reason,
        "SubagentStop",
    ))
}

fn stop_output(
    universal: HookUniversalOutputWire,
    decision: Option<BlockDecisionWire>,
    reason: Option<String>,
    event_name: &str,
) -> StopOutput {
    let should_block = matches!(decision, Some(BlockDecisionWire::Block));
    let invalid_block_reason = if should_block
        && match reason.as_deref() {
            Some(reason) => reason.trim().is_empty(),
            None => true,
        } {
        Some(invalid_block_message(event_name))
    } else {
        None
    };
    StopOutput {
        universal: UniversalOutput::from(universal),
        should_block: should_block && invalid_block_reason.is_none(),
        reason,
        invalid_block_reason,
    }
}

impl From<HookUniversalOutputWire> for UniversalOutput {
    fn from(value: HookUniversalOutputWire) -> Self {
        Self {
            continue_processing: value.r#continue,
            stop_reason: value.stop_reason,
            suppress_output: value.suppress_output,
            system_message: value.system_message,
        }
    }
}

fn parse_json<T>(stdout: &str) -> Result<T, OutputParseError>
where
    T: for<'de> serde::Deserialize<'de>,
{
    let trimmed = stdout.trim();
    match trimmed.as_bytes().first() {
        None => Err(OutputParseError::Empty),
        Some(b'{') => serde_json::from_str(trimmed).map_err(OutputParseError::Json),
        Some(b'[') => Err(OutputParseError::ExpectedObject),
        Some(_) => Err(OutputParseError::NonJson),
    }
}

fn check_event_name(
    actual: Option<&HookEventNameWire>,
    expected: HookEventNameWire,
) -> Result<(), OutputParseError> {
    if let Some(actual) = actual
        && *actual != expected
    {
        return Err(OutputParseError::EventMismatch {
            expected,
            actual: actual.clone(),
        });
    }
    Ok(())
}

fn invalid_block_message(event_name: &str) -> String {
    format!("{event_name} hook returned decision:block without a non-empty reason")
}

fn unsupported_pre_tool_use_universal(universal: &UniversalOutput) -> Option<String> {
    if !universal.continue_processing {
        Some("PreToolUse hook returned unsupported continue:false".to_string())
    } else if universal.stop_reason.is_some() {
        Some("PreToolUse hook returned unsupported stopReason".to_string())
    } else if universal.suppress_output {
        Some("PreToolUse hook returned unsupported suppressOutput".to_string())
    } else {
        None
    }
}

fn unsupported_permission_request_universal(universal: &UniversalOutput) -> Option<String> {
    if !universal.continue_processing {
        Some("PermissionRequest hook returned unsupported continue:false".to_string())
    } else if universal.stop_reason.is_some() {
        Some("PermissionRequest hook returned unsupported stopReason".to_string())
    } else if universal.suppress_output {
        Some("PermissionRequest hook returned unsupported suppressOutput".to_string())
    } else {
        None
    }
}

fn unsupported_post_tool_use_universal(universal: &UniversalOutput) -> Option<String> {
    if universal.suppress_output {
        Some("PostToolUse hook returned unsupported suppressOutput".to_string())
    } else {
        None
    }
}

fn unsupported_permission_request_hook_specific_output(
    decision: Option<&PermissionRequestDecisionWire>,
) -> Option<String> {
    let decision = decision?;
    if decision.updated_input.is_some() {
        Some("PermissionRequest hook returned unsupported updatedInput".to_string())
    } else if decision.updated_permissions.is_some() {
        Some("PermissionRequest hook returned unsupported updatedPermissions".to_string())
    } else if decision.interrupt {
        Some("PermissionRequest hook returned unsupported interrupt:true".to_string())
    } else {
        None
    }
}

fn permission_request_decision(
    decision: &PermissionRequestDecisionWire,
) -> PermissionRequestDecision {
    match decision.behavior {
        PermissionRequestBehaviorWire::Allow => PermissionRequestDecision::Allow,
        PermissionRequestBehaviorWire::Deny => PermissionRequestDecision::Deny {
            message: decision
                .message
                .as_deref()
                .and_then(trimmed_reason)
                .unwrap_or_else(|| "PermissionRequest hook denied approval".to_string()),
        },
    }
}

fn unsupported_post_tool_use_hook_specific_output(
    output: &crate::schema::PostToolUseHookSpecificOutputWire,
) -> Option<String> {
    if output.updated_mcp_tool_output.is_some() {
        Some("PostToolUse hook returned unsupported updatedMCPToolOutput".to_string())
    } else {
        None
    }
}

fn unsupported_pre_tool_use_hook_specific_output(
    output: &crate::schema::PreToolUseHookSpecificOutputWire,
) -> Option<String> {
    if output.updated_input.is_some()
        && !matches!(
            output.permission_decision,
            Some(PreToolUsePermissionDecisionWire::Allow)
        )
    {
        Some("PreToolUse hook returned updatedInput without permissionDecision:allow".to_string())
    } else {
        match output.permission_decision {
            Some(PreToolUsePermissionDecisionWire::Allow) => {
                output.updated_input.is_none().then(|| {
                    "PreToolUse hook returned unsupported permissionDecision:allow".to_string()
                })
            }
            Some(PreToolUsePermissionDecisionWire::Ask) => {
                Some("PreToolUse hook returned unsupported permissionDecision:ask".to_string())
            }
            Some(PreToolUsePermissionDecisionWire::Deny) => {
                if output
                    .permission_decision_reason
                    .as_deref()
                    .and_then(trimmed_reason)
                    .is_none()
                {
                    Some(invalid_pre_tool_use_reason_message())
                } else {
                    None
                }
            }
            None => {
                if output.permission_decision_reason.is_some() {
                    Some("PreToolUse hook returned permissionDecisionReason without permissionDecision".to_string())
                } else {
                    None
                }
            }
        }
    }
}

fn unsupported_pre_tool_use_legacy_decision(
    decision: Option<&PreToolUseDecisionWire>,
    reason: Option<&str>,
) -> Option<String> {
    match decision {
        Some(PreToolUseDecisionWire::Approve) => {
            Some("PreToolUse hook returned unsupported decision:approve".to_string())
        }
        Some(PreToolUseDecisionWire::Block) => {
            if reason.and_then(trimmed_reason).is_none() {
                Some(invalid_block_message("PreToolUse"))
            } else {
                None
            }
        }
        None => {
            if reason.is_some() {
                Some("PreToolUse hook returned reason without decision".to_string())
            } else {
                None
            }
        }
    }
}

fn invalid_pre_tool_use_reason_message() -> String {
    "PreToolUse hook returned permissionDecision:deny without a non-empty permissionDecisionReason"
        .to_string()
}

fn trimmed_reason(reason: &str) -> Option<String> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
