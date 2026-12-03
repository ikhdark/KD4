use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::protocol::HookEventName;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HooksFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub hooks: HookEventsToml,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "HooksTomlWire")]
#[schemars(deny_unknown_fields)]
pub struct HooksToml {
    #[serde(flatten)]
    pub events: HookEventsToml,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub state: BTreeMap<String, HookStateToml>,
}

/// Codex extension: how often a matched hook handler may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookRunScope {
    /// Run once per turn; later matched dispatches in that turn are skipped.
    Turn,
    /// Run once per session; later matched dispatches in that session are skipped.
    Session,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HookStateToml {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_hash: Option<String>,
    /// Approved plugin contents; kept separate for declaration-only clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_content_hash: Option<String>,
    /// Codex extension: run the handler at most once per scope. Later matched
    /// dispatches in that scope are skipped without spawning the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub once_per: Option<HookRunScope>,
}

// Keep the common event keys in one place while giving the flattened TOML
// layouts their own wire types. Serde does not support deny_unknown_fields
// with flattened input fields.
macro_rules! hook_event_config_types {
    ($($field:ident => $event:literal),+ $(,)?) => {
        #[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        pub struct HookEventsToml {
            $(
                #[serde(rename = $event, default)]
                pub $field: Vec<MatcherGroup>,
            )+
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct HooksTomlWire {
            $(
                #[serde(rename = $event, default)]
                $field: Vec<MatcherGroup>,
            )+
            #[serde(default)]
            state: BTreeMap<String, HookStateToml>,
        }

        impl From<HooksTomlWire> for HooksToml {
            fn from(wire: HooksTomlWire) -> Self {
                Self {
                    events: HookEventsToml { $($field: wire.$field,)+ },
                    state: wire.state,
                }
            }
        }

        // Requirements have a separate, forward-compatible top-level wire
        // format. Recognized handlers and matcher groups still use the same
        // typed fields as local hooks.
        #[derive(Deserialize)]
        struct ManagedHooksRequirementsTomlWire {
            managed_dir: Option<PathBuf>,
            windows_managed_dir: Option<PathBuf>,
            $(
                #[serde(rename = $event, default)]
                $field: Vec<MatcherGroup>,
            )+
        }

        impl From<ManagedHooksRequirementsTomlWire> for ManagedHooksRequirementsToml {
            fn from(wire: ManagedHooksRequirementsTomlWire) -> Self {
                Self {
                    managed_dir: wire.managed_dir,
                    windows_managed_dir: wire.windows_managed_dir,
                    hooks: HookEventsToml { $($field: wire.$field,)+ },
                }
            }
        }
    };
}

hook_event_config_types! {
    pre_tool_use => "PreToolUse",
    permission_request => "PermissionRequest",
    post_tool_use => "PostToolUse",
    pre_compact => "PreCompact",
    post_compact => "PostCompact",
    session_start => "SessionStart",
    user_prompt_submit => "UserPromptSubmit",
    subagent_start => "SubagentStart",
    subagent_stop => "SubagentStop",
    stop => "Stop",
    interrupt => "Interrupt",
}

impl HookEventsToml {
    pub fn is_empty(&self) -> bool {
        let Self {
            pre_tool_use,
            permission_request,
            post_tool_use,
            pre_compact,
            post_compact,
            session_start,
            user_prompt_submit,
            subagent_start,
            subagent_stop,
            stop,
            interrupt,
        } = self;
        pre_tool_use.is_empty()
            && permission_request.is_empty()
            && post_tool_use.is_empty()
            && pre_compact.is_empty()
            && post_compact.is_empty()
            && session_start.is_empty()
            && user_prompt_submit.is_empty()
            && subagent_start.is_empty()
            && subagent_stop.is_empty()
            && stop.is_empty()
            && interrupt.is_empty()
    }

    pub fn handler_count(&self) -> usize {
        let Self {
            pre_tool_use,
            permission_request,
            post_tool_use,
            pre_compact,
            post_compact,
            session_start,
            user_prompt_submit,
            subagent_start,
            subagent_stop,
            stop,
            interrupt,
        } = self;
        [
            pre_tool_use,
            permission_request,
            post_tool_use,
            pre_compact,
            post_compact,
            session_start,
            user_prompt_submit,
            subagent_start,
            subagent_stop,
            stop,
            interrupt,
        ]
        .into_iter()
        .flatten()
        .map(|group| group.hooks.len())
        .sum()
    }

    pub fn matcher_groups(&self) -> [(HookEventName, &[MatcherGroup]); 11] {
        [
            (HookEventName::PreToolUse, self.pre_tool_use.as_slice()),
            (HookEventName::PermissionRequest, self.permission_request.as_slice()),
            (HookEventName::PostToolUse, self.post_tool_use.as_slice()),
            (HookEventName::PreCompact, self.pre_compact.as_slice()),
            (HookEventName::PostCompact, self.post_compact.as_slice()),
            (HookEventName::SessionStart, self.session_start.as_slice()),
            (HookEventName::UserPromptSubmit, self.user_prompt_submit.as_slice()),
            (HookEventName::SubagentStart, self.subagent_start.as_slice()),
            (HookEventName::SubagentStop, self.subagent_stop.as_slice()),
            (HookEventName::Stop, self.stop.as_slice()),
            (HookEventName::Interrupt, self.interrupt.as_slice()),
        ]
    }


    pub fn into_matcher_groups(self) -> [(HookEventName, Vec<MatcherGroup>); 11] {
        [
            (HookEventName::PreToolUse, self.pre_tool_use),
            (HookEventName::PermissionRequest, self.permission_request),
            (HookEventName::PostToolUse, self.post_tool_use),
            (HookEventName::PreCompact, self.pre_compact),
            (HookEventName::PostCompact, self.post_compact),
            (HookEventName::SessionStart, self.session_start),
            (HookEventName::UserPromptSubmit, self.user_prompt_submit),
            (HookEventName::SubagentStart, self.subagent_start),
            (HookEventName::SubagentStop, self.subagent_stop),
            (HookEventName::Stop, self.stop),
            (HookEventName::Interrupt, self.interrupt),
        ]
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MatcherGroup {
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub hooks: Vec<HookHandlerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum HookHandlerConfig {
    #[serde(rename = "command")]
    Command {
        command: String,
        #[serde(default, rename = "commandWindows", alias = "command_windows")]
        #[schemars(flatten, schema_with = "windows_command_aliases_schema")]
        command_windows: Option<String>,
        #[serde(default, rename = "timeout")]
        timeout_sec: Option<u64>,
        #[serde(default)]
        r#async: bool,
        #[serde(default, rename = "statusMessage")]
        status_message: Option<String>,
    },
    #[serde(rename = "mcp_tool")]
    McpTool {
        server: String,
        tool: String,
        #[serde(default)]
        input: serde_json::Map<String, serde_json::Value>,
        #[serde(default, rename = "timeout")]
        timeout_sec: Option<u64>,
        #[serde(default, rename = "statusMessage")]
        status_message: Option<String>,
    },
    #[serde(rename = "prompt")]
    Prompt {},
    #[serde(rename = "agent")]
    Agent {},
}

// Schemars does not infer serde aliases. Keep both supported spellings
// visible in the closed command-handler schema.
#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
struct WindowsCommandAliasesSchema {
    #[schemars(default, rename = "commandWindows")]
    _command_windows: Option<String>,
    #[schemars(default, rename = "command_windows")]
    _command_windows_alias: Option<String>,
}

fn windows_command_aliases_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    use schemars::schema::{ObjectValidation, Schema, SchemaObject};

    let mut schema = WindowsCommandAliasesSchema::json_schema(generator).into_object();
    schema.subschemas().not = Some(Box::new(Schema::Object(SchemaObject {
        object: Some(Box::new(ObjectValidation {
            required: ["commandWindows".to_string(), "command_windows".to_string()].into(),
            ..Default::default()
        })),
        ..Default::default()
    })));
    Schema::Object(schema)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ManagedHooksRequirementsTomlWire")]
pub struct ManagedHooksRequirementsToml {
    pub managed_dir: Option<PathBuf>,
    pub windows_managed_dir: Option<PathBuf>,
    #[serde(flatten)]
    pub hooks: HookEventsToml,
}

impl ManagedHooksRequirementsToml {
    pub fn is_empty(&self) -> bool {
        let Self {
            managed_dir,
            windows_managed_dir,
            hooks,
        } = self;
        managed_dir.is_none() && windows_managed_dir.is_none() && hooks.is_empty()
    }

    pub fn handler_count(&self) -> usize {
        self.hooks.handler_count()
    }

    pub fn managed_dir_for_current_platform(&self) -> Option<&Path> {
        self.managed_dir_for_platform(cfg!(windows))
    }

    fn managed_dir_for_platform(&self, is_windows: bool) -> Option<&Path> {
        if is_windows {
            self.windows_managed_dir.as_deref()
        } else {
            self.managed_dir.as_deref()
        }
    }
}
