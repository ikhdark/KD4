//! Owns the hook/started report contract.

use std::borrow::Cow;

use codex_protocol::protocol::HookRunSummary as CoreHookRunSummary;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::schema_fragments::constant_schema;
use super::HookRunStatus;
use super::HookRunSummary;
use super::require_turn_id_for_turn_scope;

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
