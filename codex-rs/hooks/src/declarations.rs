use std::collections::HashMap;

use codex_config::HookHandlerConfig;
use codex_config::TomlValue;
use codex_config::version_for_toml;
use codex_plugin::PluginHookSource;
use codex_protocol::protocol::HookEventName;

/// Returns the hook event label used in persisted hook-state keys.
pub fn hook_event_key_label(event_name: HookEventName) -> &'static str {
    match event_name {
        HookEventName::PreToolUse => "pre_tool_use",
        HookEventName::PermissionRequest => "permission_request",
        HookEventName::PostToolUse => "post_tool_use",
        HookEventName::PreCompact => "pre_compact",
        HookEventName::PostCompact => "post_compact",
        HookEventName::SessionStart => "session_start",
        HookEventName::UserPromptSubmit => "user_prompt_submit",
        HookEventName::SubagentStart => "subagent_start",
        HookEventName::SubagentStop => "subagent_stop",
        HookEventName::Stop => "stop",
        HookEventName::Interrupt => "interrupt",
    }
}

/// Count only identical declarations, so inserting a different handler or
/// matcher group never changes the key of an existing hook.
#[derive(Default)]
pub(crate) struct HookKeyBuilder {
    occurrences: HashMap<String, usize>,
}

impl HookKeyBuilder {
    /// The identity stays TOML-based so persisted keys do not change. JSON
    /// declarations can hold values TOML cannot represent (a `timeout` above
    /// `i64::MAX`); those return an error and callers must skip the handler.
    pub(crate) fn next(
        &mut self,
        key_source: &str,
        event_name: HookEventName,
        matcher: Option<&str>,
        handler: &HookHandlerConfig,
    ) -> Result<String, String> {
        // Match MatcherGroup's serialized fields and ordering without cloning
        // the matcher or handler.
        #[derive(serde::Serialize)]
        struct Identity<'a> {
            matcher: Option<&'a str>,
            hooks: [&'a HookHandlerConfig; 1],
        }
        let identity = Identity {
            matcher: crate::matcher::matcher_pattern_for_event(event_name, matcher),
            hooks: [handler],
        };
        let version = if matches!(handler, HookHandlerConfig::McpTool { .. }) {
            // MCP inputs include JSON null/arrays that TOML cannot represent.
            codex_config::version_for_json(&serde_json::to_value(&identity).map_err(|err| err.to_string())?)
        } else {
            version_for_toml(&TomlValue::try_from(identity).map_err(|err| err.to_string())?)
        };
        let base = format!(
            "{key_source}:{}:v2:{}",
            hook_event_key_label(event_name),
            version,
        );
        let occurrence = self.occurrences.entry(base.clone()).or_default();
        let key = format!("{base}:{occurrence}");
        *occurrence += 1;
        Ok(key)
    }
}

/// Minimal declaration metadata for one bundled plugin hook handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginHookDeclaration {
    pub key: String,
    pub event_name: HookEventName,
}

/// Return the hook handlers declared by plugin bundles without projecting live runtime state.
pub fn plugin_hook_declarations(hook_sources: &[PluginHookSource]) -> Vec<PluginHookDeclaration> {
    let mut declarations = Vec::new();

    for source in hook_sources {
        let mut keys = HookKeyBuilder::default();
        let key_source = plugin_hook_key_source(
            source.plugin_id.as_key().as_str(),
            source.source_relative_path.as_str(),
        );
        for (event_name, groups) in source.hooks.matcher_groups() {
            for group in groups {
                for handler in &group.hooks {
                    // Discovery skips the same unkeyable handlers, so both
                    // enumerations keep identical occurrence counts.
                    let Ok(key) =
                        keys.next(&key_source, event_name, group.matcher.as_deref(), handler)
                    else {
                        continue;
                    };
                    declarations.push(PluginHookDeclaration { key, event_name });
                }
            }
        }
    }

    declarations
}

pub(crate) fn plugin_hook_key_source(plugin_id: &str, source_relative_path: &str) -> String {
    format!("{plugin_id}:{source_relative_path}")
}
