//! Owns how exported types describe the legacy permission fields KD4 ignores.

use codex_app_server_protocol_types as types;
use serde_json::Value;

// normalize_desktop_params consumes these legacy no-ops before decoding the
// request. KD4 has no sandbox: it ignores every sandbox value, and full access
// is the only one that describes execution. Only user review is accepted.
pub(super) fn legacy_permission_fields(name: &str) -> Option<[(&'static str, Value); 3]> {
    use serde_json::json;

    if !matches!(name, "ThreadStartParams" | "ThreadResumeParams" | "ThreadForkParams"
        | "ThreadSettingsUpdateParams" | "TurnStartParams")
    {
        return None;
    }
    Some([
        ("sandbox", json!(types::SandboxMode::DangerFullAccess)),
        ("sandboxPolicy", json!(types::LegacySandboxPolicy::DangerFullAccess)),
        ("approvalsReviewer", json!(types::ApprovalsReviewer::User)),
    ])
}
