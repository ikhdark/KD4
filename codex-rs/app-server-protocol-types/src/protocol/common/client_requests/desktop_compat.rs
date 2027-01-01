//! Owns which request fields KD4 does not support, which of their values are harmless, and how they are dropped, translated or rejected before decoding.

use serde_json::Value;

use crate::protocol::v2;

/// The wire method and the name of its params type in the exported schemas.
type RequestType = (&'static str, &'static str);

const THREAD_START: RequestType = ("thread/start", "ThreadStartParams");
const THREAD_RESUME: RequestType = ("thread/resume", "ThreadResumeParams");
const THREAD_FORK: RequestType = ("thread/fork", "ThreadForkParams");
const THREAD_SETTINGS_UPDATE: RequestType = ("thread/settings/update", "ThreadSettingsUpdateParams");
const THREAD_METADATA_UPDATE: RequestType = ("thread/metadata/update", "ThreadMetadataUpdateParams");
const TURN_START: RequestType = ("turn/start", "TurnStartParams");
const TURN_STEER: RequestType = ("turn/steer", "TurnSteerParams");
const REMOTE_CONTROL_ENABLE: RequestType = ("remoteControl/enable", "RemoteControlEnableParams");
const MCP_RESOURCE_READ: RequestType = ("mcpServer/resource/read", "McpResourceReadParams");
const REMOTE_CONTROL_ENABLE: RequestType = ("remoteControl/enable", "RemoteControlEnableParams");
const REMOTE_CONTROL_DISABLE: RequestType = ("remoteControl/disable", "RemoteControlDisableParams");

const PERMISSION_REQUESTS: &[RequestType] =
    &[THREAD_START, THREAD_RESUME, THREAD_FORK, THREAD_SETTINGS_UPDATE, TURN_START];

/// The values of an unsupported field that a client may send.
pub enum HarmlessValues {
    Null,
    NullOrFalse,
    NullOrEmptyArray,
    /// A sandbox field. The exports name `value`, the only one that
    /// describes KD4. Unless `enforced`, every other value is dropped as well.
    SandboxWord { value: fn() -> Value, enforced: bool },
    /// The default collaboration mode; its settings are translated.
    DefaultCollaborationMode,
}

impl HarmlessValues {
    fn admits(&self, value: &Value) -> bool {
        value.is_null()
            || match self {
                Self::Null => false,
                Self::NullOrFalse => value == &Value::Bool(false),
                Self::NullOrEmptyArray => value.as_array().is_some_and(Vec::is_empty),
                Self::SandboxWord { value: harmless, enforced } => !enforced || *value == harmless(),
                Self::DefaultCollaborationMode => {
                    value["mode"] == serde_json::json!(v2::ModeKind::Default)
                        && value["settings"].is_object()
                }
            }
    }
}

pub struct UnsupportedField {
    pub name: &'static str,
    requests: &'static [RequestType],
    pub harmless: HarmlessValues,
    refusal: &'static str,
}

/// The decoder and both schema exporters follow this table. A request with
/// several refused fields reports the first one here.
static UNSUPPORTED_FIELDS: &[UnsupportedField] = &[
    // KD4 has no sandbox, so sandbox values mean nothing here.
    // Discard them. Do not turn them into a named profile override: that
    // can change project trust or replace a managed selection.
    UnsupportedField {
        name: "sandbox",
        requests: PERMISSION_REQUESTS,
        harmless: HarmlessValues::SandboxWord {
            value: || serde_json::json!(v2::SandboxMode::DangerFullAccess),
            enforced: false,
        },
        refusal: "",
    },
    UnsupportedField {
        name: "sandboxPolicy",
        requests: PERMISSION_REQUESTS,
        harmless: HarmlessValues::SandboxWord {
            value: || serde_json::json!(v2::ClientSandboxPolicy::DangerFullAccess),
            enforced: false,
        },
        refusal: "",
    },
    UnsupportedField {
        name: "approvalsReviewer",
        requests: PERMISSION_REQUESTS,
        harmless: HarmlessValues::SandboxWord {
            value: || serde_json::json!(v2::ApprovalsReviewer::User),
            enforced: true,
        },
        refusal: "KD4 supports user approval review only",
    },
    UnsupportedField {
        name: "disabledPluginIds",
        requests: &[THREAD_START, THREAD_SETTINGS_UPDATE, TURN_START],
        harmless: HarmlessValues::NullOrEmptyArray,
        refusal: "KD4 cannot enforce per-thread plugin exclusions",
    },
    UnsupportedField {
        name: "originCallId",
        requests: &[MCP_RESOURCE_READ],
        harmless: HarmlessValues::Null,
        refusal: SCOPED_MCP_REFUSAL,
    },
    UnsupportedField {
        name: "target",
        requests: &[MCP_RESOURCE_READ],
        harmless: HarmlessValues::Null,
        refusal: SCOPED_MCP_REFUSAL,
    },
    UnsupportedField {
        name: "connectorId",
        requests: &[MCP_RESOURCE_READ],
        harmless: HarmlessValues::Null,
        refusal: SCOPED_MCP_REFUSAL,
    },
    UnsupportedField {
        name: "daybreakEnabled",
        requests: &[THREAD_METADATA_UPDATE],
        harmless: HarmlessValues::Null,
        refusal: "KD4 does not support daybreak metadata",
    },
    UnsupportedField {
        name: "collaborationMode",
        requests: &[THREAD_SETTINGS_UPDATE, TURN_START],
        harmless: HarmlessValues::DefaultCollaborationMode,
        refusal: "KD4 requires default collaboration mode with settings",
    },
    UnsupportedField {
        name: "ephemeral",
        requests: &[THREAD_START, THREAD_FORK],
        harmless: HarmlessValues::NullOrFalse,
        refusal: "KD4 cannot create a temporary thread; no persisted thread was created",
    },
    // Enable saves the consent, so a caller that wanted it for this process
    // only must hear that, instead of getting more than it asked for.
    UnsupportedField {
        name: "ephemeral",
        requests: &[REMOTE_CONTROL_ENABLE],
        harmless: HarmlessValues::NullOrFalse,
        refusal: "KD4 saves remote control for the account; it was not turned on for this process only",
    },
    UnsupportedField {
        name: "ephemeral",
        requests: &[REMOTE_CONTROL_ENABLE, REMOTE_CONTROL_DISABLE],
        harmless: HarmlessValues::NullOrFalse,
        refusal: "KD4 keeps the remote control choice until it is changed",
    },
    UnsupportedField {
        name: "history",
        requests: &[THREAD_RESUME],
        harmless: HarmlessValues::Null,
        refusal: "KD4 resumes a thread from its stored history only; send threadId or path",
    },
    UnsupportedField {
        name: "toolOutput",
        requests: &[TURN_START, TURN_STEER],
        harmless: HarmlessValues::Null,
        refusal: "KD4 requires tool output to be sent as text input",
    },
];

const SCOPED_MCP_REFUSAL: &str = "KD4 cannot authenticate scoped MCP resource references";

/// The unsupported fields of an exported params type.
pub fn unsupported_fields(params_type: &str) -> impl Iterator<Item = &'static UnsupportedField> {
    UNSUPPORTED_FIELDS
        .iter()
        .filter(move |field| field.requests.iter().any(|(_, name)| *name == params_type))
}

/// The unsupported field that made a decode error, if one did. The name holds no user data.
pub fn refused_field(method: &str, error: &str) -> Option<&'static str> {
    UNSUPPORTED_FIELDS
        .iter()
        .filter(|field| field.requests.iter().any(|(name, _)| *name == method))
        .find(|field| !field.refusal.is_empty() && error.contains(field.refusal))
        .map(|field| field.name)
}

/// Every exported params type that has an unsupported field, possibly repeated.
pub fn params_types_with_unsupported_fields() -> impl Iterator<Item = &'static str> {
    UNSUPPORTED_FIELDS
        .iter()
        .flat_map(|field| field.requests.iter().map(|(_, params_type)| *params_type))
}

// Match the desktop's KD4 wire contract even for requests that don't pass
// through Electron. Serde otherwise ignores these fields on start/steer,
// potentially persisting a temporary thread or silently discarding input.
pub(super) fn normalize_desktop_params(
    method: &str,
    params: &mut Option<Value>,
) -> serde_json::Result<()> {
    use serde::de::Error as _;

    let Some(Value::Object(fields)) = params else {
        return Ok(());
    };
    let mut collaboration_mode = None;
    for field in UNSUPPORTED_FIELDS
        .iter()
        .filter(|field| field.requests.iter().any(|(name, _)| *name == method))
    {
        let Some(value) = fields.remove(field.name) else { continue };
        if !field.harmless.admits(&value) {
            return Err(serde_json::Error::custom(match field.harmless {
                HarmlessValues::NullOrFalse if !value.is_boolean() => {
                    format!("{} must be a boolean", field.name)
                }
                _ => field.refusal.to_string(),
            }));
        }
        if matches!(field.harmless, HarmlessValues::DefaultCollaborationMode) && !value.is_null() {
            collaboration_mode = Some(value);
        }
    }
    if let Some(mode) = collaboration_mode {
        let settings = &mode["settings"];
        for (flat, nested) in [("model", "model"), ("effort", "reasoning_effort")] {
            if fields.get(flat).is_none_or(Value::is_null) && !settings[nested].is_null() {
                fields.insert(flat.to_owned(), settings[nested].clone());
            }
        }
    }
    Ok(())
}
