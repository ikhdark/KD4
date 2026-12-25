//! Owns the hook/completed report contract with its inline output limit.

use std::borrow::Cow;

use codex_protocol::protocol::HookRunStatus as CoreHookRunStatus;
use codex_protocol::protocol::HookRunSummary as CoreHookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::HookEventName;
use super::HookExecutionMode;
use super::HookHandlerType;
use super::HookOutputEntryKind;
use super::HookScope;
use super::HookSource;
use super::default_hook_source;
use super::deserialize_hook_duration;
use super::nullable_hook_completion_time_schema;
use super::nullable_hook_duration_schema;
use super::require_turn_id_for_turn_scope;

/// A terminal report can be synthetic (for example, when an abort closes a
/// started lifecycle without observing the hook outcome).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookCompletedRunSummary {
    pub id: String,
    /// Submission inspected by a UserPromptSubmit hook, when keyed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_user_message_id: Option<String>,
    pub event_name: HookEventName,
    /// Command and MCP tool handlers are currently executable. Prompt and agent
    /// are reserved values; they do not designate a model request in this report.
    pub handler_type: HookHandlerType,
    pub execution_mode: HookExecutionMode,
    pub scope: HookScope,
    pub source_path: AbsolutePathBuf,
    #[serde(default = "default_hook_source")]
    pub source: HookSource,
    pub display_order: i64,
    pub status: HookCompletedRunStatus,
    #[schemars(length(max = "MAX_HOOK_COMPLETION_TEXT_CHARS"))]
    pub status_message: Option<String>,
    /// Unix wall-clock timestamp in seconds when the runner began, which can
    /// precede process launch, or the preview time for a synthetic completion.
    pub started_at: i64,
    /// Unix wall-clock timestamp in seconds, or null if the completion time
    /// is unknown. Use durationMs for elapsed time; the system clock may change.
    #[serde(deserialize_with = "deserialize_hook_completion_time")]
    #[schemars(required, schema_with = "nullable_hook_completion_time_schema")]
    pub completed_at: Option<i64>,
    /// Nonnegative monotonic elapsed milliseconds, zero for a pre-execution
    /// serialization failure, or null if elapsed time is unknown.
    #[serde(deserialize_with = "deserialize_hook_duration")]
    #[schemars(required, schema_with = "nullable_hook_duration_schema")]
    pub duration_ms: Option<i64>,
    #[schemars(length(max = "MAX_HOOK_COMPLETION_ENTRIES"))]
    pub entries: Vec<HookCompletedOutputEntry>,
    /// Present only when the completion display exceeds its inline budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_omission: Option<HookCompletionOutputOmission>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum HookCompletedRunStatus {
    Completed,
    Failed,
    Blocked,
    Stopped,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookCompletedOutputEntry {
    pub kind: HookOutputEntryKind,
    #[schemars(length(max = "MAX_HOOK_COMPLETION_TEXT_CHARS"))]
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookCompletionOutputOmission {
    /// Temporary server-local JSON containing the complete captured summary as
    /// it was before omission. Null means recovery could not be retained.
    pub artifact_path: Option<AbsolutePathBuf>,
}

const MAX_HOOK_COMPLETION_ENTRIES: usize = 16;

const MAX_HOOK_COMPLETION_TEXT_CHARS: usize = 4096;

fn hook_completion_text_exceeds_limit(text: &str) -> bool {
    text.len() > MAX_HOOK_COMPLETION_TEXT_CHARS
        && text.chars().nth(MAX_HOOK_COMPLETION_TEXT_CHARS).is_some()
}

impl HookCompletedRunSummary {
    fn entries_exceed_inline_limit(&self) -> bool {
        self.entries.len() > MAX_HOOK_COMPLETION_ENTRIES
            || self
                .entries
                .iter()
                .any(|entry| hook_completion_text_exceeds_limit(&entry.text))
    }

    fn status_message_exceeds_inline_limit(&self) -> bool {
        self.status_message
            .as_deref()
            .is_some_and(hook_completion_text_exceeds_limit)
    }

    pub fn output_exceeds_inline_limit(&self) -> bool {
        self.entries_exceed_inline_limit() || self.status_message_exceeds_inline_limit()
    }

    /// Omit whole fields rather than presenting partial hook instructions.
    pub fn omit_oversized_output(&mut self, artifact_path: Option<AbsolutePathBuf>) {
        let notice = if artifact_path.is_some() {
            "Hook completion output omitted from this notification; see outputOmission for recovery."
        } else {
            "Hook completion output omitted from this notification; recovery is unavailable."
        };
        if self.entries_exceed_inline_limit() {
            self.entries = vec![HookCompletedOutputEntry {
                kind: HookOutputEntryKind::Warning,
                text: notice.to_owned(),
            }];
        }
        if self.status_message_exceeds_inline_limit() {
            self.status_message = Some(notice.to_owned());
        }
        self.output_omission = Some(HookCompletionOutputOmission { artifact_path });
    }
}

impl TryFrom<CoreHookRunSummary> for HookCompletedRunSummary {
    type Error = &'static str;

    fn try_from(run: CoreHookRunSummary) -> Result<Self, Self::Error> {
        let status = match run.status {
            CoreHookRunStatus::Running => return Err("hook completion has a running status"),
            CoreHookRunStatus::Completed => HookCompletedRunStatus::Completed,
            CoreHookRunStatus::Failed => HookCompletedRunStatus::Failed,
            CoreHookRunStatus::Blocked => HookCompletedRunStatus::Blocked,
            CoreHookRunStatus::Stopped => HookCompletedRunStatus::Stopped,
        };
        Ok(Self {
            id: run.id,
            client_user_message_id: run.client_user_message_id,
            event_name: run.event_name.into(),
            handler_type: run.handler_type.into(),
            execution_mode: run.execution_mode.into(),
            scope: run.scope.into(),
            source_path: run.source_path,
            source: run.source.into(),
            display_order: run.display_order,
            status,
            status_message: run.status_message,
            started_at: run.started_at,
            completed_at: run.completed_at,
            duration_ms: run.duration_ms.filter(|duration| *duration >= 0),
            entries: run
                .entries
                .into_iter()
                .map(|entry| HookCompletedOutputEntry {
                    kind: entry.kind.into(),
                    text: entry.text,
                })
                .collect(),
            output_omission: None,
        })
    }
}

fn deserialize_hook_completion_time<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<i64>::deserialize(deserializer)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(rename_all = "camelCase", try_from = "HookCompletedNotificationWire")]
#[ts(export_to = "v2/")]
pub struct HookCompletedNotification {
    pub thread_id: String,
    /// Required and nonempty for turn-scoped runs. Thread-scoped runs can
    /// omit it or optionally identify the turn during which they ran.
    pub turn_id: Option<String>,
    pub run: HookCompletedRunSummary,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "HookCompletedNotification")]
struct HookCompletedNotificationWire {
    thread_id: String,
    /// Required and nonempty for turn-scoped runs. Thread-scoped runs can
    /// omit it or optionally identify the turn during which they ran.
    turn_id: Option<String>,
    run: HookCompletedRunSummary,
}

impl HookCompletedNotification {
    pub fn new(
        thread_id: String,
        turn_id: Option<String>,
        run: CoreHookRunSummary,
    ) -> Result<Self, &'static str> {
        HookCompletedNotificationWire {
            thread_id,
            turn_id,
            run: run.try_into()?,
        }
        .try_into()
    }
}

impl TryFrom<HookCompletedNotificationWire> for HookCompletedNotification {
    type Error = &'static str;

    fn try_from(value: HookCompletedNotificationWire) -> Result<Self, Self::Error> {
        if !value.run.scope.accepts_turn_id(value.turn_id.as_deref()) {
            return Err("turn-scoped hook completion requires a nonempty turn id");
        }
        Ok(Self {
            thread_id: value.thread_id,
            turn_id: value.turn_id,
            run: value.run,
        })
    }
}

impl JsonSchema for HookCompletedNotification {
    fn schema_name() -> String {
        HookCompletedNotificationWire::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        HookCompletedNotificationWire::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = HookCompletedNotificationWire::json_schema(generator).into_object();
        require_turn_id_for_turn_scope(generator, &mut schema);
        schema.into()
    }
}
