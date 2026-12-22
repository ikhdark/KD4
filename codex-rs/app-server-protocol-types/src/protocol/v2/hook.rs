use std::borrow::Cow;
use std::path::PathBuf;

use super::shared::v2_enum_from_core;
use crate::protocol::serde_helpers::constant_schema;
use crate::protocol::serde_helpers::required_property;
use codex_protocol::protocol::HookEventName as CoreHookEventName;
use codex_protocol::protocol::HookExecutionMode as CoreHookExecutionMode;
use codex_protocol::protocol::HookHandlerType as CoreHookHandlerType;
use codex_protocol::protocol::HookOutputEntry as CoreHookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind as CoreHookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus as CoreHookRunStatus;
use codex_protocol::protocol::HookRunSummary as CoreHookRunSummary;
use codex_protocol::protocol::HookScope as CoreHookScope;
use codex_protocol::protocol::HookSource as CoreHookSource;
use codex_protocol::protocol::HookTrustStatus as CoreHookTrustStatus;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HooksListParams {
    /// When empty, defaults to the current session working directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cwds: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HooksListResponse {
    pub data: Vec<HooksListEntry>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HooksListEntry {
    pub cwd: PathBuf,
    pub hooks: Vec<HookMetadata>,
    pub warnings: Vec<String>,
    pub errors: Vec<HookErrorInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookMetadata {
    pub key: String,
    pub event_name: HookEventName,
    pub handler_type: HookHandlerType,
    pub matcher: Option<String>,
    pub command: Option<String>,
    pub timeout_sec: u64,
    pub status_message: Option<String>,
    pub source_path: AbsolutePathBuf,
    pub source: HookSource,
    pub plugin_id: Option<String>,
    pub display_order: i64,
    pub enabled: bool,
    pub is_managed: bool,
    pub current_hash: String,
    pub trust_status: HookTrustStatus,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookErrorInfo {
    pub path: PathBuf,
    pub message: String,
}

v2_enum_from_core!(
    pub enum HookEventName from CoreHookEventName {
        PreToolUse, PermissionRequest, PostToolUse, PreCompact, PostCompact, SessionStart, UserPromptSubmit, SubagentStart, SubagentStop, Stop, Interrupt
    }
);

v2_enum_from_core!(
    pub enum HookHandlerType from CoreHookHandlerType {
        Command, Prompt, Agent, McpTool
    }
);

v2_enum_from_core!(
    pub enum HookExecutionMode from CoreHookExecutionMode {
        Sync, Async
    }
);

v2_enum_from_core!(
    pub enum HookScope from CoreHookScope {
        Thread, Turn
    }
);

impl HookScope {
    fn accepts_turn_id(self, turn_id: Option<&str>) -> bool {
        match self {
            Self::Thread => true,
            Self::Turn => turn_id.is_some_and(|id| !id.is_empty()),
        }
    }
}

v2_enum_from_core!(
    pub enum HookSource from CoreHookSource {
        System,
        User,
        Project,
        Mdm,
        SessionFlags,
        Plugin,
        CloudRequirements,
        CloudManagedConfig,
        LegacyManagedConfigFile,
        LegacyManagedConfigMdm,
        Unknown,
    }
);

v2_enum_from_core!(
    pub enum HookTrustStatus from CoreHookTrustStatus {
        Managed, Untrusted, Trusted, Modified
    }
);

fn default_hook_source() -> HookSource {
    HookSource::Unknown
}

v2_enum_from_core!(
    pub enum HookRunStatus from CoreHookRunStatus {
        Running, Completed, Failed, Blocked, Stopped
    }
);

v2_enum_from_core!(
    pub enum HookOutputEntryKind from CoreHookOutputEntryKind {
        Warning, Stop, Feedback, Context, Error
    }
);

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookOutputEntry {
    pub kind: HookOutputEntryKind,
    pub text: String,
}

impl From<CoreHookOutputEntry> for HookOutputEntry {
    fn from(value: CoreHookOutputEntry) -> Self {
        Self {
            kind: value.kind.into(),
            text: value.text,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HookRunSummary {
    pub id: String,
    pub event_name: HookEventName,
    pub handler_type: HookHandlerType,
    pub execution_mode: HookExecutionMode,
    pub scope: HookScope,
    pub source_path: AbsolutePathBuf,
    #[serde(default = "default_hook_source")]
    pub source: HookSource,
    pub display_order: i64,
    pub status: HookRunStatus,
    pub status_message: Option<String>,
    /// Unix wall-clock timestamp in seconds. In a start report this is the
    /// preview time; a measured completion reports when the runner began.
    pub started_at: i64,
    /// Unix wall-clock timestamp in seconds, or null if unknown.
    /// Use durationMs for elapsed time; the system clock may change.
    pub completed_at: Option<i64>,
    /// Nonnegative elapsed milliseconds measured with a monotonic clock,
    /// zero for a pre-execution serialization failure, or null if unknown.
    #[serde(default, deserialize_with = "deserialize_hook_duration")]
    #[schemars(schema_with = "nullable_hook_duration_schema")]
    pub duration_ms: Option<i64>,
    pub entries: Vec<HookOutputEntry>,
}

impl From<CoreHookRunSummary> for HookRunSummary {
    fn from(value: CoreHookRunSummary) -> Self {
        Self {
            id: value.id,
            event_name: value.event_name.into(),
            handler_type: value.handler_type.into(),
            execution_mode: value.execution_mode.into(),
            scope: value.scope.into(),
            source_path: value.source_path,
            source: value.source.into(),
            display_order: value.display_order,
            status: value.status.into(),
            status_message: value.status_message,
            started_at: value.started_at,
            completed_at: value.completed_at,
            duration_ms: value.duration_ms,
            entries: value.entries.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(rename_all = "camelCase", try_from = "HookStartedNotificationWire")]
#[ts(export_to = "v2/")]
pub struct HookStartedNotification {
    pub thread_id: String,
    /// Required and nonempty for turn-scoped runs. Thread-scoped runs can
    /// omit it or optionally identify the turn during which they started.
    pub turn_id: Option<String>,
    /// Running preview with empty entries and no completion timing.
    /// Hook-produced output is reported by hook/completed.
    pub run: HookRunSummary,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "HookStartedNotification")]
struct HookStartedNotificationWire {
    thread_id: String,
    /// Required and nonempty for turn-scoped runs. Thread-scoped runs can
    /// omit it or optionally identify the turn during which they started.
    turn_id: Option<String>,
    /// Running preview with empty entries and no completion timing.
    /// Hook-produced output is reported by hook/completed.
    #[schemars(schema_with = "hook_started_run_schema")]
    run: HookRunSummary,
}

impl HookStartedNotification {
    pub fn new(
        thread_id: String,
        turn_id: Option<String>,
        run: CoreHookRunSummary,
    ) -> Result<Self, &'static str> {
        HookStartedNotificationWire {
            thread_id,
            turn_id,
            run: run.into(),
        }
        .try_into()
    }
}

impl TryFrom<HookStartedNotificationWire> for HookStartedNotification {
    type Error = &'static str;

    fn try_from(value: HookStartedNotificationWire) -> Result<Self, Self::Error> {
        if !value.run.scope.accepts_turn_id(value.turn_id.as_deref()) {
            return Err("turn-scoped hook start requires a nonempty turn id");
        }
        if value.run.status != HookRunStatus::Running {
            return Err("hook start must have a running status");
        }
        if !value.run.entries.is_empty() {
            return Err("hook start cannot contain output entries");
        }
        if value.run.completed_at.is_some() || value.run.duration_ms.is_some() {
            return Err("hook start cannot contain completion timing");
        }
        Ok(Self {
            thread_id: value.thread_id,
            turn_id: value.turn_id,
            run: value.run,
        })
    }
}

impl JsonSchema for HookStartedNotification {
    fn schema_name() -> String {
        HookStartedNotificationWire::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        HookStartedNotificationWire::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = HookStartedNotificationWire::json_schema(generator).into_object();
        require_turn_id_for_turn_scope(generator, &mut schema);
        schema.into()
    }
}

fn hook_started_run_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = SchemaObject::default();
    schema.subschemas().all_of = Some(vec![generator.subschema_for::<HookRunSummary>()]);

    let mut empty_entries = SchemaObject::default();
    empty_entries.array().max_items = Some(0);
    let null = generator.subschema_for::<()>();
    schema.object().properties.extend([
        ("status".to_owned(), constant_schema(serde_json::json!(HookRunStatus::Running))),
        ("entries".to_owned(), empty_entries.into()),
        ("completedAt".to_owned(), null.clone()),
        ("durationMs".to_owned(), null),
    ]);
    schema.into()
}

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

fn deserialize_hook_duration<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let duration = Option::<i64>::deserialize(deserializer)?;
    if duration.is_some_and(|duration| duration < 0) {
        return Err(serde::de::Error::custom("hook duration must be nonnegative"));
    }
    Ok(duration)
}

fn nullable_hook_completion_time_schema(generator: &mut SchemaGenerator) -> Schema {
    generator.subschema_for::<Option<i64>>()
}

fn nullable_hook_duration_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = nullable_hook_completion_time_schema(generator).into_object();
    // JSON Schema applies minimum only to numbers; null remains an explicit
    // unknown timing, not a fabricated zero.
    schema.number().minimum = Some(0.0);
    schema.into()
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

fn require_turn_id_for_turn_scope(generator: &mut SchemaGenerator, schema: &mut SchemaObject) {
    let scope = required_property("scope", constant_schema(serde_json::json!(HookScope::Turn)));
    let condition = required_property("run", scope);
    let mut turn_id = generator.subschema_for::<String>().into_object();
    turn_id.string().min_length = Some(1);
    let subschemas = schema.subschemas();
    subschemas.if_schema = Some(Box::new(condition.into()));
    subschemas.then_schema = Some(Box::new(required_property("turnId", turn_id).into()));
}
