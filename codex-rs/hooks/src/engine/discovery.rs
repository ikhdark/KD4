use std::cell::OnceCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::HookEventsToml;
use codex_config::HookHandlerConfig;
use codex_config::HookStateToml;
use codex_config::HooksFile;
use codex_config::ManagedHooksRequirementsToml;
use codex_config::MatcherGroup;
use codex_config::RequirementSource;
use codex_config::TomlValue;
use codex_config::version_for_toml;
use codex_plugin::PluginHookSource;
use codex_protocol::protocol::HookEventName;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;

use super::ConfiguredHandler;
use super::HookListEntry;
use super::plugin_trust::LegacyTrustBaseline;
use super::plugin_trust::PluginHookTrust;
use crate::config_rules::hook_states_from_stack;
use crate::events::common::HookMatcher;
use crate::events::common::matcher_pattern_for_event;
use codex_protocol::protocol::HookHandlerType;
use codex_protocol::protocol::HookSource;
use codex_protocol::protocol::HookTrustStatus;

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

fn append_managed_requirement_handlers(
    discovery: &mut Discovery<'_>,
    config_layer_stack: &ConfigLayerStack,
) {
    let Some(managed_hooks) = config_layer_stack.requirements().managed_hooks.as_ref() else {
        return;
    };
    if (discovery.cancelled)() {
        return;
    }
    let source_path = managed_hooks_source_path(managed_hooks.get(), managed_hooks.source.as_ref());
    discovery.append_hook_events(
        HookHandlerSource {
            path: &source_path,
            key_source: source_path.display().to_string(),
            source: hook_source_for_requirement_source(managed_hooks.source.as_ref()),
            is_managed: true,
            bypass_hook_trust: false,
            env: HashMap::new(),
            plugin_id: None,
            plugin: None,
        },
        managed_hooks.get().hooks.clone(),
        None,
    );
}

fn append_plugin_hook_sources(
    discovery: &mut Discovery<'_>,
    plugin_hook_sources: Vec<PluginHookSource>,
    policy: HookDiscoveryPolicy,
    config_layer_stack: Option<&ConfigLayerStack>,
) {
    if policy.allow_managed_hooks_only {
        return;
    }
    let mut baselines = HashMap::new();
    #[cfg(windows)]
    let mut version_caches = HashMap::<AbsolutePathBuf, Arc<super::plugin_trust::PluginVersionCache>>::new();
    for source in plugin_hook_sources {
        if (discovery.cancelled)() {
            break;
        }
        let PluginHookSource {
            plugin_root,
            plugin_id,
            plugin_data_root,
            source_path,
            source_relative_path,
            hooks,
        } = source;
        let mut env = HashMap::new();
        let plugin_root_value = plugin_root.display().to_string();
        let plugin_data_root_value = plugin_data_root.display().to_string();
        env.insert("PLUGIN_ROOT".to_string(), plugin_root_value.clone());
        // For OOTB compat with existing plugins that use this env var.
        env.insert("CLAUDE_PLUGIN_ROOT".to_string(), plugin_root_value);
        env.insert("PLUGIN_DATA".to_string(), plugin_data_root_value.clone());
        // For OOTB compat with existing plugins that use this env var.
        env.insert("CLAUDE_PLUGIN_DATA".to_string(), plugin_data_root_value);
        let plugin_id = plugin_id.as_key();
        let legacy_baseline = baselines
            .entry(plugin_id.clone())
            .or_insert_with(|| {
                config_layer_stack
                    .and_then(|stack| super::plugin_trust::legacy_trust_path(stack, &plugin_id))
                    .map(LegacyTrustBaseline::new)
                    .map(Arc::new)
            })
            .clone();
        discovery.append_hook_events(
            HookHandlerSource {
                path: &source_path,
                key_source: crate::declarations::plugin_hook_key_source(
                    plugin_id.as_str(),
                    source_relative_path.as_str(),
                ),
                source: HookSource::Plugin,
                is_managed: false,
                bypass_hook_trust: policy.bypass_hook_trust,
                env,
                plugin_id: Some(plugin_id),
                plugin: Some(PluginTrustSource {
                    #[cfg(windows)]
                    version_cache: version_caches.entry(plugin_root.clone()).or_default().clone(),
                    root: plugin_root,
                    legacy_baseline,
                }),
            },
            hooks,
            None,
        );
    }
}

fn managed_hooks_source_path(
    managed_hooks: &ManagedHooksRequirementsToml,
    requirement_source: Option<&RequirementSource>,
) -> AbsolutePathBuf {
    if let Some(source_path) = managed_hooks.managed_dir_for_current_platform()
        && source_path.is_absolute()
        && let Ok(source_path) = AbsolutePathBuf::from_absolute_path(source_path)
    {
        return source_path;
    }

    fallback_managed_hooks_source_path(requirement_source)
}

fn fallback_managed_hooks_source_path(
    requirement_source: Option<&RequirementSource>,
) -> AbsolutePathBuf {
    match requirement_source {
        Some(RequirementSource::SystemRequirementsToml { file })
        | Some(RequirementSource::LegacyManagedConfigTomlFromFile { file }) => file.clone(),
        Some(RequirementSource::MdmManagedPreferences { domain, key }) => {
            synthetic_layer_path(&format!("<mdm:{domain}:{key}>/requirements.toml"))
        }
        Some(RequirementSource::Composite { .. }) => {
            synthetic_layer_path("<requirements-composition>/requirements.toml")
        }
        Some(RequirementSource::CloudBaseline { id, name }) => {
            cloud_requirements_hook_path("cloud-baseline", id, name)
        }
        Some(RequirementSource::EnterpriseManaged { id, name }) => {
            cloud_requirements_hook_path("enterprise-managed", id, name)
        }
        Some(RequirementSource::CloudSystemOverlay { id, name }) => {
            cloud_requirements_hook_path("cloud-system-overlay", id, name)
        }
        Some(RequirementSource::LegacyManagedConfigTomlFromMdm) => {
            synthetic_layer_path("<legacy-managed-config.toml-mdm>/managed_config.toml")
        }
        Some(RequirementSource::Unknown) | None => {
            synthetic_layer_path("<managed-requirements>/requirements.toml")
        }
    }
}

fn cloud_requirements_hook_path(tier: &str, id: &str, name: &str) -> AbsolutePathBuf {
    let name = escape_xml_text(name);
    let id = escape_xml_text(id);
    synthetic_layer_path(&format!("<{tier}:{name}:{id}>/requirements.toml"))
}

fn load_hooks_json(
    config_folder: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Option<(AbsolutePathBuf, HookEventsToml)> {
    let source_path = config_folder?.join("hooks.json");
    match fs::metadata(&source_path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warnings.push(format!("failed to inspect hooks config {}: {error}", source_path.display()));
            return None;
        }
    }

    let contents = match fs::read_to_string(source_path.as_path()) {
        Ok(contents) => contents,
        Err(err) => {
            warnings.push(format!(
                "failed to read hooks config {}: {err}",
                source_path.display()
            ));
            return None;
        }
    };

    let parsed: HooksFile = match serde_json::from_str(&contents) {
        Ok(parsed) => parsed,
        Err(err) => {
            warnings.push(format!(
                "failed to parse hooks config {}: {err}",
                source_path.display()
            ));
            return None;
        }
    };

    let source_path = AbsolutePathBuf::from_absolute_path(&source_path)
        .inspect_err(|err| {
            warnings.push(format!(
                "failed to normalize hooks config path {}: {err}",
                source_path.display()
            ));
        })
        .ok()?;

    (!parsed.hooks.is_empty()).then_some((source_path, parsed.hooks))
}

fn load_toml_hooks_from_layer(
    layer: &ConfigLayerEntry,
    warnings: &mut Vec<String>,
) -> Option<(AbsolutePathBuf, HookEventsToml)> {
    let source_path = config_toml_source_path(layer);
    let mut hook_value = layer.config.get("hooks")?.clone();
    if let Some(table) = hook_value.as_table_mut() {
        // State is merged separately and must not be parsed as an event name.
        table.remove("state");
    }
    let parsed = match HookEventsToml::deserialize(hook_value) {
        Ok(parsed) => parsed,
        Err(err) => {
            warnings.push(format!(
                "failed to parse TOML hooks in {}: {err}",
                source_path.display()
            ));
            return None;
        }
    };

    (!parsed.is_empty()).then_some((source_path, parsed))
}

fn config_toml_source_path(layer: &ConfigLayerEntry) -> AbsolutePathBuf {
    match &layer.name {
        ConfigLayerSource::System { file }
        | ConfigLayerSource::User { file, .. }
        | ConfigLayerSource::LegacyManagedConfigTomlFromFile { file } => file.clone(),
        ConfigLayerSource::Project { dot_codex_folder } => layer
            .hooks_config_folder()
            .unwrap_or_else(|| dot_codex_folder.clone())
            .join(CONFIG_TOML_FILE),
        ConfigLayerSource::Mdm { domain, key } => {
            synthetic_layer_path(&format!("<mdm:{domain}:{key}>/{CONFIG_TOML_FILE}"))
        }
        ConfigLayerSource::CloudBaseline { id, name } => {
            synthetic_layer_path(&format!("<cloud-baseline:{name}:{id}>/{CONFIG_TOML_FILE}"))
        }
        ConfigLayerSource::EnterpriseManaged { id, name } => synthetic_layer_path(&format!(
            "<enterprise-managed:{name}:{id}>/{CONFIG_TOML_FILE}"
        )),
        ConfigLayerSource::CloudSystemOverlay { id, name } => synthetic_layer_path(&format!(
            "<cloud-system-overlay:{name}:{id}>/{CONFIG_TOML_FILE}"
        )),
        ConfigLayerSource::LegacyManagedConfigTomlFromMdm => {
            synthetic_layer_path("<legacy-managed-config.toml-mdm>/managed_config.toml")
        }
        ConfigLayerSource::SessionFlags => synthetic_layer_path("<session-flags>/config.toml"),
    }
}

fn synthetic_layer_path(path: &str) -> AbsolutePathBuf {
    #[cfg(windows)]
    {
        AbsolutePathBuf::resolve_path_against_base(path, r"C:\")
    }
    #[cfg(not(windows))]
    {
        AbsolutePathBuf::resolve_path_against_base(path, "/")
    }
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

fn escape_xml_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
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
                                super::plugin_fingerprint::plugin_content_hash(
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

pub(crate) fn hook_metadata_for_config_layer_source(source: &ConfigLayerSource) -> (HookSource, bool) {
    match source {
        ConfigLayerSource::System { .. } => (HookSource::System, true),
        ConfigLayerSource::User { .. } => (HookSource::User, false),
        ConfigLayerSource::Project { .. } => (HookSource::Project, false),
        ConfigLayerSource::Mdm { .. } => (HookSource::Mdm, true),
        ConfigLayerSource::CloudBaseline { .. }
        | ConfigLayerSource::EnterpriseManaged { .. }
        | ConfigLayerSource::CloudSystemOverlay { .. } => (HookSource::CloudManagedConfig, true),
        ConfigLayerSource::SessionFlags => (HookSource::SessionFlags, false),
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. } => {
            (HookSource::LegacyManagedConfigFile, true)
        }
        ConfigLayerSource::LegacyManagedConfigTomlFromMdm => {
            (HookSource::LegacyManagedConfigMdm, true)
        }
    }
}

fn hook_source_for_requirement_source(source: Option<&RequirementSource>) -> HookSource {
    match source {
        Some(RequirementSource::MdmManagedPreferences { .. }) => HookSource::Mdm,
        Some(RequirementSource::SystemRequirementsToml { .. }) => HookSource::System,
        Some(RequirementSource::LegacyManagedConfigTomlFromFile { .. }) => {
            HookSource::LegacyManagedConfigFile
        }
        Some(RequirementSource::LegacyManagedConfigTomlFromMdm) => {
            HookSource::LegacyManagedConfigMdm
        }
        Some(RequirementSource::Composite { sources }) => {
            // Requirements hook composition preserves contributing sources in
            // priority order, but discovery only carries one source for the
            // whole merged hooks field. Use the primary contributor as the best
            // available coarse attribution.
            hook_source_for_requirement_source(sources.first())
        }
        Some(
            RequirementSource::CloudBaseline { .. }
            | RequirementSource::EnterpriseManaged { .. }
            | RequirementSource::CloudSystemOverlay { .. },
        ) => HookSource::CloudRequirements,
        Some(RequirementSource::Unknown) | None => HookSource::Unknown,
    }
}
