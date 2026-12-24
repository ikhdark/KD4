mod sources;

use std::cell::OnceCell;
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
use super::plugin_trust::LegacyTrustBaseline;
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
    /// Handler run ids whose user hook state limits how often they run.
    pub once_per: HashMap<String, super::OncePerLimit>,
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
    legacy_baseline: Option<Arc<LegacyTrustBaseline>>,
    #[cfg(windows)]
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
    mode: DiscoveryMode,
) -> DiscoveryResult {
    discover_handlers_with_cancel(
        config_layer_stack,
        plugin_hook_sources,
        plugin_hook_load_warnings,
        bypass_hook_trust,
        mode,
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
        once_per: HashMap::new(),
    };
    if cancelled() {
        return result;
    }
    let hook_states = hook_states_from_stack(config_layer_stack);
    let mut discovery = Discovery {
        result,
        hook_states: &hook_states,
        legacy_states: OnceCell::new(),
        display_order: 0,
        mode,
        cancelled,
        listing_hashes: HashMap::new(),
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
                        "found {duplicate_count} equivalent hook declaration(s) for {} in both {} and {}; both sources are retained and can run, so remove the duplicate from one file if unintentional",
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
        config_layer_stack,
    );

    discovery.result
}

struct Discovery<'a> {
    result: DiscoveryResult,
    hook_states: &'a HashMap<String, HookStateToml>,
    /// Avoid building even a transient index unless a lookup needs legacy state.
    legacy_states: OnceCell<HashMap<&'a str, LegacyHookStates<'a>>>,
    display_order: i64,
    mode: DiscoveryMode,
    cancelled: &'a dyn Fn() -> bool,
    listing_hashes: HashMap<AbsolutePathBuf, Result<String, String>>,
}

#[derive(Default)]
struct LegacyHookStates<'a> {
    by_hash: HashMap<&'a str, Option<&'a HookStateToml>>,
    ambiguous_disablement: bool,
}

fn index_legacy_states<'a>(
    states: &'a HashMap<String, HookStateToml>,
    cancelled: &dyn Fn() -> bool,
) -> HashMap<&'a str, LegacyHookStates<'a>> {
    let mut index: HashMap<&str, LegacyHookStates<'_>> = HashMap::new();
    for (key, state) in states {
        if cancelled() {
            break;
        }
        // Parse from the end because sources (e.g. Windows paths) can contain colons.
        let mut parts = key.rsplitn(3, ':');
        let (Some(handler), Some(group), Some(source_event)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if handler.parse::<usize>().is_err() || group.parse::<usize>().is_err() {
            continue;
        }
        let legacy = index.entry(source_event).or_default();
        if let Some(hash) = state.trusted_hash.as_deref() {
            let selected = legacy.by_hash.entry(hash).or_insert(Some(state));
            if selected.is_some_and(|previous| previous != state) {
                // Conflicting positional entries cannot establish which
                // scheduling or approval state moved with this declaration.
                *selected = None;
            }
        } else if state.enabled == Some(false) {
            legacy.ambiguous_disablement = true;
        }
    }
    index
}

fn command_for_platform(
    command: String,
    command_windows: Option<String>,
    is_windows: bool,
) -> String {
    if is_windows {
        command_windows.unwrap_or(command)
    } else {
        command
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

    fn legacy_state(
        &self,
        source_event: &str,
        declaration_hash: &str,
    ) -> (Option<&'a HookStateToml>, bool) {
        let states = self
            .legacy_states
            .get_or_init(|| index_legacy_states(self.hook_states, self.cancelled));
        let Some(states) = states.get(source_event) else {
            return (None, false);
        };
        match states.by_hash.get(declaration_hash) {
            Some(Some(state)) => (Some(*state), false),
            Some(None) => (None, true),
            None => (None, states.ambiguous_disablement),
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
        let mut source_event = None;
        let mut warned_about_legacy_disablement = false;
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
                let (command, mcp_tool, timeout_sec, status_message, normalized_handler, handler_type) =
                    match handler {
                        HookHandlerConfig::Command {
                            command,
                            command_windows,
                            timeout_sec,
                            r#async,
                            status_message,
                        } => {
                            let command = command_for_platform(command, command_windows, cfg!(windows));
                            if r#async {
                                self.result.warnings.push(format!(
                                    "skipping async hook in {}: async hooks are not supported yet",
                                    source.path.display()
                                ));
                                continue;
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
                // diagnostics without changing persisted declaration approvals.
                if let Some(declarations) = declarations.as_deref_mut() {
                    let mut effective = normalized_handler.clone();
                    match &mut effective {
                        HookHandlerConfig::Command { timeout_sec: timeout, .. }
                        | HookHandlerConfig::McpTool { timeout_sec: timeout, .. } => {
                            *timeout = Some(timeout_sec);
                        }
                        _ => unreachable!("only executable handlers are normalized"),
                    }
                    declarations.insert((event_label, command_hook_hash(event_name, matcher, effective)));
                }
                let declaration_hash = command_hook_hash(event_name, matcher, normalized_handler);
                // Modern state wins outright. A legacy hash locates a moved
                // handler, but a bare positional disablement cannot identify one.
                let (state, unresolved_legacy_disablement) = if source.is_managed {
                    (None, false)
                } else if let Some(state) = self.hook_states.get(&key) {
                    (Some(state), false)
                } else {
                    let source_event =
                        source_event.get_or_insert_with(|| format!("{}:{event_label}", source.key_source));
                    let (state, ambiguous) = self.legacy_state(source_event, &declaration_hash);
                    (state, state.is_none() && ambiguous)
                };
                if cancelled() {
                    return;
                }
                if unresolved_legacy_disablement && !warned_about_legacy_disablement {
                    self.result.warnings.push(format!(
                        "ambiguous legacy {} hook state in {}; unresolved hooks are paused until their enabled state is saved again",
                        crate::hook_event_key_label(event_name),
                        source.path.display(),
                    ));
                    warned_about_legacy_disablement = true;
                }

                let enabled = !unresolved_legacy_disablement && hook_enabled(source.is_managed, state);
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
                        match trust.matches_for_listing(content_hash) {
                            Ok(true) => HookTrustStatus::Trusted,
                            Ok(false) => HookTrustStatus::Modified,
                            Err(err) => {
                                self.result.warnings.push(format!(
                                    "skipping plugin hook in {}: failed to read legacy hook trust: {err}",
                                    source.path.display()
                                ));
                                continue;
                            }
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
                {
                    if let Some(scope) = state.and_then(|state| state.once_per) {
                        self.result.once_per.insert(
                            super::hook_run_id(event_name, self.display_order, source.path),
                            super::OncePerLimit { scope, key },
                        );
                    }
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
        legacy_baseline: plugin.legacy_baseline.clone(),
        #[cfg(windows)]
        version_cache: Arc::clone(&plugin.version_cache),
    })
}

fn normalized_timeouts(
    event: HookEventName,
    requested: Option<u64>,
    source: &AbsolutePathBuf,
    warnings: &mut Vec<String>,
) -> (u64, u64) {
    if event == HookEventName::Interrupt {
        let timeout = requested.unwrap_or(1).max(1);
        if timeout > 3 {
            warnings.push(format!("clamping Interrupt hook timeout to 3s in {}", source.display()));
        }
        let timeout = timeout.min(3);
        return (timeout, timeout);
    }
    if let Some(timeout) = requested {
        let timeout = timeout.max(1);
        return (timeout, timeout);
    }
    let execution_timeout = match event {
        HookEventName::PreToolUse
        | HookEventName::PermissionRequest
        | HookEventName::PostToolUse
        | HookEventName::UserPromptSubmit
        | HookEventName::SubagentStart
        | HookEventName::SubagentStop
        | HookEventName::Stop => 30,
        HookEventName::PreCompact | HookEventName::PostCompact | HookEventName::SessionStart => 60,
        HookEventName::Interrupt => unreachable!("Interrupt timeout is normalized separately"),
    };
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
