mod sources;

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::HookEventsToml;
use codex_config::HookHandlerConfig;
use codex_config::HookStateToml;
use codex_config::MatcherGroup;
use codex_config::TomlValue;
use codex_config::version_for_toml;
use codex_plugin::PluginHookSource;
use codex_protocol::protocol::HookEventName;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Serialize;

use super::ConfiguredHandler;
use super::HookListEntry;
use super::plugin_trust::PluginHookTrust;
use crate::config_rules::hook_states_from_stack;
use crate::matcher::HookMatcher;
use crate::matcher::matcher_pattern_for_event;
use codex_protocol::protocol::HookHandlerType;
use codex_protocol::protocol::HookSource;
use codex_protocol::protocol::HookTrustStatus;
use sources::append_managed_requirement_handlers;
use sources::append_plugin_hook_sources;
pub(crate) use sources::hook_metadata_for_config_layer_source;
use sources::load_hooks_json;
use sources::load_toml_hooks_from_layer;

pub(crate) struct DiscoveryResult {
    pub handlers: Vec<ConfiguredHandler>,
    pub hook_entries: Vec<HookListEntry>,
    pub warnings: Vec<String>,
}

struct HookHandlerSource<'a> {
    path: &'a AbsolutePathBuf,
    key_source: String,
    source: HookSource,
    is_managed: bool,
    bypass_hook_trust: bool,
    env: HashMap<String, String>,
    plugin_id: Option<String>,
    /// Installed plugin bundle whose contents bind this source's hook approvals.
    plugin: Option<PluginTrustSource>,
}

struct PluginTrustSource {
    root: AbsolutePathBuf,
    version_cache: Arc<super::plugin_trust::PluginVersionCache>,
}

/// Listing reports the live install; execution uses its own approved version.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscoveryMode {
    Runtime,
    Listing,
}

#[derive(Clone, Copy)]
struct HookDiscoveryPolicy {
    allow_managed_hooks_only: bool,
    bypass_hook_trust: bool,
}

pub(crate) fn discover_handlers(
    config_layer_stack: Option<&ConfigLayerStack>,
    plugin_hook_sources: Vec<PluginHookSource>,
    plugin_hook_load_warnings: Vec<String>,
    bypass_hook_trust: bool,
) -> DiscoveryResult {
    discover_handlers_with_cancel(
        config_layer_stack,
        plugin_hook_sources,
        plugin_hook_load_warnings,
        bypass_hook_trust,
        DiscoveryMode::Runtime,
        &|| false,
    )
}

/// When cancellation is requested, the caller must discard the incomplete result.
pub(crate) fn discover_handlers_with_cancel(
    config_layer_stack: Option<&ConfigLayerStack>,
    plugin_hook_sources: Vec<PluginHookSource>,
    plugin_hook_load_warnings: Vec<String>,
    bypass_hook_trust: bool,
    mode: DiscoveryMode,
    cancelled: &dyn Fn() -> bool,
) -> DiscoveryResult {
    let result = DiscoveryResult {
        handlers: Vec::new(),
        hook_entries: Vec::new(),
        warnings: plugin_hook_load_warnings,
    };
    if cancelled() {
        return result;
    }
    let hook_states = hook_states_from_stack(config_layer_stack);
    let mut discovery = Discovery {
        result,
        hook_states: &hook_states,
        display_order: 0,
        mode,
        cancelled,
        listing_hashes: HashMap::new(),
        layer_runs: LayerRuns::default(),
    };
    let mut visited_json_hook_folders = HashSet::new();
    let policy = HookDiscoveryPolicy {
        allow_managed_hooks_only: config_layer_stack.is_some_and(|config_layer_stack| {
            config_layer_stack
                .requirements()
                .allow_managed_hooks_only
                .as_ref()
                .is_some_and(|requirement| requirement.value)
        }),
        bypass_hook_trust,
    };

    if let Some(config_layer_stack) = config_layer_stack {
        append_managed_requirement_handlers(&mut discovery, config_layer_stack);

        for layer in config_layer_stack.get_layers(
            ConfigLayerStackOrdering::LowestPrecedenceFirst,
            /*include_disabled*/ false,
        ) {
            if cancelled() {
                break;
            }
            let (hook_source, is_managed) = hook_metadata_for_config_layer_source(&layer.name);
            if policy.allow_managed_hooks_only && !is_managed {
                continue;
            }
            let json_hooks = match layer.hooks_config_folder() {
                Some(config_folder) if visited_json_hook_folders.insert(config_folder.clone()) => {
                    load_hooks_json(Some(config_folder.as_path()), &mut discovery.result.warnings)
                }
                _ => None,
            };
            let toml_hooks = load_toml_hooks_from_layer(layer, &mut discovery.result.warnings);
            discovery.layer_runs = LayerRuns::default();
            let both = json_hooks.as_ref().zip(toml_hooks.as_ref());
            if let Some(((json_path, _), (toml_path, _))) = both {
                discovery.result.warnings.push(format!(
                    "loading hooks from both {} and {}; prefer a single representation for this layer",
                    json_path.display(),
                    toml_path.display()
                ));
            }

            let mut json_declarations = HashSet::new();
            let mut toml_declarations = HashSet::new();
            let json_path = both.map(|((path, _), _)| AbsolutePathBuf::clone(path));
            let toml_path = both.map(|(_, (path, _))| AbsolutePathBuf::clone(path));
            for (hooks, declarations) in [
                (json_hooks, &mut json_declarations),
                (toml_hooks, &mut toml_declarations),
            ] {
                if let Some((source_path, hook_events)) = hooks {
                    discovery.append_hook_events(
                        HookHandlerSource {
                            path: &source_path,
                            key_source: source_path.display().to_string(),
                            source: hook_source,
                            is_managed,
                            bypass_hook_trust: policy.bypass_hook_trust,
                            env: HashMap::new(),
                            plugin_id: None,
                            plugin: None,
                        },
                        hook_events,
                        json_path.is_some().then_some(declarations),
                    );
                }
            }
            if let (Some(json_path), Some(toml_path)) = (json_path, toml_path) {
                let mut duplicate_events: Vec<_> = json_declarations
                    .intersection(&toml_declarations)
                    .map(|(event, _)| *event)
                    .collect();
                let duplicate_count = duplicate_events.len();
                if duplicate_count > 0 {
                    duplicate_events.sort_unstable();
                    duplicate_events.dedup();
                    discovery.result.warnings.push(format!(
                        "found {duplicate_count} equivalent hook declaration(s) for {} in both {} and {}; each runs once",
                        duplicate_events.join(", "),
                        json_path.display(),
                        toml_path.display()
                    ));
                }
            }
        }
    }

    append_plugin_hook_sources(
        &mut discovery,
        plugin_hook_sources,
        policy,
    );

    discovery.result
}

struct Discovery<'a> {
    result: DiscoveryResult,
    hook_states: &'a HashMap<String, HookStateToml>,
    display_order: i64,
    mode: DiscoveryMode,
    cancelled: &'a dyn Fn() -> bool,
    listing_hashes: HashMap<AbsolutePathBuf, Result<String, String>>,
    layer_runs: LayerRuns,
}

/// Which file of a configuration layer supplied each hook that runs. The same hook in the
/// other file is a copy; twice in one file is meant.
#[derive(Default)]
struct LayerRuns(HashMap<(&'static str, String), AbsolutePathBuf>);

impl LayerRuns {
    fn admit(&mut self, identity: (&'static str, String), file: &AbsolutePathBuf) -> bool {
        self.0.entry(identity).or_insert_with(|| file.clone()) == file
    }
}

impl<'a> Discovery<'a> {
    fn append_hook_events(
        &mut self,
        source: HookHandlerSource<'_>,
        hook_events: HookEventsToml,
        mut declarations: Option<&mut HashSet<(&'static str, String)>>,
    ) {
        for (event_name, groups) in hook_events.into_matcher_groups() {
            if (self.cancelled)() {
                break;
            }
            self.append_matcher_groups(&source, event_name, groups, declarations.as_deref_mut());
        }
    }

    fn append_matcher_groups(
        &mut self,
        source: &HookHandlerSource<'_>,
        event_name: HookEventName,
        groups: Vec<MatcherGroup>,
        mut declarations: Option<&mut HashSet<(&'static str, String)>>,
    ) {
        if groups.is_empty() {
            return;
        }
        let cancelled = self.cancelled;
        let mut keys = crate::declarations::HookKeyBuilder::default();
        let event_label = crate::hook_event_key_label(event_name);
        for group in groups {
            if (self.cancelled)() {
                return;
            }
            let matcher = matcher_pattern_for_event(event_name, group.matcher.as_deref());
            let compiled_matcher = match matcher.map(HookMatcher::new).transpose() {
                Ok(matcher) => matcher,
                Err(err) => {
                    self.result.warnings.push(format!(
                        "invalid matcher {:?} in {}: {err}",
                        matcher.unwrap_or_default(),
                        source.path.display()
                    ));
                    continue;
                }
            };
            for handler in group.hooks {
                if (self.cancelled)() {
                    return;
                }
                let key = match keys.next(&source.key_source, event_name, matcher, &handler) {
                    Ok(key) => key,
                    Err(err) => {
                        self.result.warnings.push(format!(
                            "skipping unsupported hook in {}: {err}",
                            source.path.display()
                        ));
                        continue;
                    }
                };
                let is_async = matches!(&handler, HookHandlerConfig::Command { r#async: true, .. });
                let (command, mcp_tool, timeout_sec, status_message, normalized_handler, handler_type) =
                    match handler {
                        HookHandlerConfig::Command {
                            command,
                            command_windows,
                            timeout_sec,
                            r#async,
                            status_message,
                        } => {
                            let command = command_windows.unwrap_or(command);
                            if r#async {
                                self.result.warnings.push(format!(
                                    "async hook in {}: KD4 waits for it, and its output decides nothing",
                                    source.path.display()
                                ));
                            }
                            if command.trim().is_empty() {
                                self.result.warnings.push(format!(
                                    "skipping empty hook command in {}",
                                    source.path.display()
                                ));
                                continue;
                            }
                            let (timeout_sec, approval_timeout_sec) = normalized_timeouts(
                                event_name, timeout_sec, source.path, &mut self.result.warnings,
                            );
                            let normalized = HookHandlerConfig::Command {
                                command: command.clone(),
                                command_windows: None,
                                timeout_sec: Some(approval_timeout_sec),
                                r#async,
                                status_message: status_message.clone(),
                            };
                            (command, None, timeout_sec, status_message, normalized, HookHandlerType::Command)
                        }
                        HookHandlerConfig::McpTool {
                            server,
                            tool,
                            input,
                            timeout_sec,
                            status_message,
                        } => {
                            if server.trim().is_empty() || tool.trim().is_empty() {
                                self.result.warnings.push(format!(
                                    "skipping MCP hook with an empty server/tool in {}",
                                    source.path.display()
                                ));
                                continue;
                            }
                            let (timeout_sec, approval_timeout_sec) = normalized_timeouts(
                                event_name, timeout_sec, source.path, &mut self.result.warnings,
                            );
                            let normalized = HookHandlerConfig::McpTool {
                                server: server.clone(),
                                tool: tool.clone(),
                                input: input.clone(),
                                timeout_sec: Some(approval_timeout_sec),
                                status_message: status_message.clone(),
                            };
                            let display = format!("{server}/{tool}");
                            let target = crate::mcp::McpHookTarget { server, tool, input };
                            (display, Some(target), timeout_sec, status_message, normalized, HookHandlerType::McpTool)
                        }
                        HookHandlerConfig::Prompt {} => {
                            self.result.warnings.push(format!(
                                "skipping prompt hook in {}: prompt hooks are not supported yet",
                                source.path.display()
                            ));
                            continue;
                        }
                        HookHandlerConfig::Agent {} => {
                            self.result.warnings.push(format!(
                                "skipping agent hook in {}: agent hooks are not supported yet",
                                source.path.display()
                            ));
                            continue;
                        }
                    };
                // Compute an effective runtime identity for cross-representation
                // duplicates without changing persisted declaration approvals.
                let mut identity = None;
                if let Some(declarations) = declarations.as_deref_mut() {
                    let mut effective = normalized_handler.clone();
                    match &mut effective {
                        HookHandlerConfig::Command { timeout_sec: timeout, .. }
                        | HookHandlerConfig::McpTool { timeout_sec: timeout, .. } => {
                            *timeout = Some(timeout_sec);
                        }
                        _ => unreachable!("only executable handlers are normalized"),
                    }
                    let effective = (event_label, command_hook_hash(event_name, matcher, effective));
                    declarations.insert(effective.clone());
                    identity = Some(effective);
                }
                let declaration_hash = command_hook_hash(event_name, matcher, normalized_handler);
                let state = if source.is_managed {
                    None
                } else {
                    self.hook_states.get(&key)
                };
                if cancelled() {
                    return;
                }
                let enabled = hook_enabled(source.is_managed, state);
                let trusted_hash = hook_trusted_hash(source.is_managed, state);
                let trust_status = hook_trust_status(source.is_managed, &declaration_hash, trusted_hash);
                if self.mode == DiscoveryMode::Listing {
                    // A bundle with no supported, valid declarations never
                    // reaches the fingerprint walk. Each root is scanned once.
                    let content_hash = match &source.plugin {
                        Some(plugin) => match self
                            .listing_hashes
                            .entry(plugin.root.clone())
                            .or_insert_with(|| {
                                super::plugin_trust::fingerprint::plugin_content_hash(
                                    &plugin.root,
                                    cancelled,
                                )
                                .map_err(|err| err.to_string())
                            }) {
                            Ok(hash) => Some(hash.as_str()),
                            Err(err) if !source.bypass_hook_trust => {
                                if (self.cancelled)() {
                                    return;
                                }
                                self.result.warnings.push(format!(
                                    "skipping plugin hook in {}: failed to fingerprint plugin contents: {err}",
                                    source.path.display()
                                ));
                                continue;
                            }
                            Err(_) => None,
                        },
                        None => None,
                    };
                    if (self.cancelled)() {
                        return;
                    }
                    let trust_status = if let Some(content_hash) = content_hash
                        && let Some(trust) = plugin_trust_for(source, state, &declaration_hash)
                    {
                        if trust.matches(content_hash) {
                            HookTrustStatus::Trusted
                        } else {
                            HookTrustStatus::Modified
                        }
                    } else {
                        trust_status
                    };
                    // The config writer persists declaration and content hashes
                    // separately; the listing carries their opaque approval value.
                    let current_hash = match content_hash {
                        Some(hash) => format!("{declaration_hash}/{hash}"),
                        None => declaration_hash,
                    };
                    self.result.hook_entries.push(HookListEntry {
                        key,
                        event_name,
                        handler_type,
                        matcher: matcher.map(ToOwned::to_owned),
                        command: Some(command),
                        timeout_sec,
                        status_message,
                        source_path: source.path.clone(),
                        source: source.source,
                        plugin_id: source.plugin_id.clone(),
                        display_order: self.display_order,
                        enabled,
                        is_managed: source.is_managed,
                        current_hash,
                        trust_status,
                    });
                } else if enabled
                    && (source.bypass_hook_trust
                        || matches!(trust_status, HookTrustStatus::Managed | HookTrustStatus::Trusted))
                    && identity.is_none_or(|identity| self.layer_runs.admit(identity, source.path))
                {
                    // Listing fingerprints never authorize runtime execution.
                    // A matching declaration still requires per-execution verification.
                    let plugin_trust = if source.bypass_hook_trust {
                        None
                    } else {
                        plugin_trust_for(source, state, &declaration_hash)
                    };
                    self.result.handlers.push(ConfiguredHandler {
                        event_name,
                        matcher: compiled_matcher.clone(),
                        command,
                        mcp_tool,
                        timeout_sec,
                        status_message,
                        source_path: source.path.clone(),
                        source: source.source,
                        display_order: self.display_order,
                        env: source.env.clone(),
                        plugin_trust,
                        workspace_access: None,
                        decides: !is_async,
                    });
                }
                self.display_order += 1;
            }
        }
    }
}

fn plugin_trust_for(
    source: &HookHandlerSource<'_>,
    state: Option<&HookStateToml>,
    declaration_hash: &str,
) -> Option<PluginHookTrust> {
    let plugin = source.plugin.as_ref()?;
    let state = state?;
    Some(PluginHookTrust {
        root: plugin.root.clone(),
        declaration_hash: declaration_hash.to_owned(),
        trusted_hash: state.trusted_hash.clone()?,
        trusted_content_hash: state.trusted_content_hash.clone(),
        version_cache: Arc::clone(&plugin.version_cache),
    })
}

/// The user waits for an interrupt, so its hooks get no more. It is also their default.
const INTERRUPT_MAX_SECONDS: u64 = 3;

fn normalized_timeouts(
    event: HookEventName,
    requested: Option<u64>,
    source: &AbsolutePathBuf,
    warnings: &mut Vec<String>,
) -> (u64, u64) {
    let execution_timeout = match event {
        HookEventName::Interrupt => {
            // One second was the default that approvals were given for.
            let Some(requested) = requested else {
                return (INTERRUPT_MAX_SECONDS, 1);
            };
            if requested > INTERRUPT_MAX_SECONDS {
                warnings.push(format!("clamping Interrupt hook timeout to {INTERRUPT_MAX_SECONDS}s in {}", source.display()));
            }
            let timeout = requested.clamp(1, INTERRUPT_MAX_SECONDS);
            return (timeout, timeout);
        }
        HookEventName::PreToolUse
        | HookEventName::PermissionRequest
        | HookEventName::PostToolUse
        | HookEventName::UserPromptSubmit
        | HookEventName::SubagentStart
        | HookEventName::SubagentStop
        | HookEventName::Stop => 30,
        HookEventName::PreCompact | HookEventName::PostCompact | HookEventName::SessionStart => 60,
    };
    if let Some(timeout) = requested {
        let timeout = timeout.max(1);
        return (timeout, timeout);
    }
    // The original normalized default is part of persisted trust identities.
    // Keep old approvals valid while shortening only implicit execution budgets.
    (execution_timeout, 600)
}

/// Hash a normalized, config-derived identity instead of source text so equivalent
/// hooks from config TOML and hooks.json converge on the same trust identity.
#[derive(Serialize)]
struct NormalizedHookIdentity {
    event_name: &'static str,
    #[serde(flatten)]
    group: MatcherGroup,
}

fn command_hook_hash(
    event_name: codex_protocol::protocol::HookEventName,
    matcher: Option<&str>,
    normalized_handler: HookHandlerConfig,
) -> String {
    let group = MatcherGroup {
        matcher: matcher.map(ToOwned::to_owned),
        hooks: vec![normalized_handler],
    };
    let identity = NormalizedHookIdentity {
        event_name: crate::hook_event_key_label(event_name),
        group,
    };
    if identity.group.hooks.iter().any(|handler| matches!(handler, HookHandlerConfig::McpTool { .. })) {
        let value = serde_json::to_value(&identity).unwrap_or_else(|_| unreachable!("JSON hook identity"));
        return codex_config::version_for_json(&value);
    }
    let Ok(value) = TomlValue::try_from(identity) else {
        unreachable!("normalized hook identity should serialize to TOML");
    };
    version_for_toml(&value)
}

fn hook_trust_status(
    is_managed: bool,
    current_hash: &str,
    trusted_hash: Option<&str>,
) -> HookTrustStatus {
    if is_managed {
        HookTrustStatus::Managed
    } else {
        match trusted_hash {
            Some(trusted_hash) if trusted_hash == current_hash => HookTrustStatus::Trusted,
            Some(_) => HookTrustStatus::Modified,
            None => HookTrustStatus::Untrusted,
        }
    }
}

fn hook_enabled(is_managed: bool, state: Option<&HookStateToml>) -> bool {
    is_managed || state.and_then(|state| state.enabled) != Some(false)
}

fn hook_trusted_hash(is_managed: bool, state: Option<&HookStateToml>) -> Option<&str> {
    (!is_managed)
        .then(|| state.and_then(|state| state.trusted_hash.as_deref()))
        .flatten()
}
