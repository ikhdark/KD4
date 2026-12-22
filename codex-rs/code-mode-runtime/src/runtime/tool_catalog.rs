//! Admission, identity and operation routing for the enabled tool snapshot.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_code_mode_protocol::CodeModeToolKind;
use codex_code_mode_protocol::EnabledToolMetadata;
use codex_code_mode_protocol::normalize_code_mode_identifier;
use codex_protocol::ToolName;
use serde_json::Value as JsonValue;

#[derive(Default)]
pub(crate) struct EnabledToolCatalog {
    pub(super) tools: Vec<EnabledToolMetadata>,
    presentation_names: Vec<String>,
    pub(super) namespace_aliases: BTreeMap<(String, String), usize>,
    by_global_name: HashMap<String, usize>,
    by_requested_name: HashMap<String, Option<usize>>,
    native_owners: Vec<bool>,
    operation_semantics: HashMap<usize, BTreeMap<String, ToolName>>,
    pub(super) read_file_full_snapshot: bool,
    input_bytes: usize,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResolutionStatus {
    Ambiguous,
    NotFound,
    InvalidName,
    OperationUnavailable,
    ContractChanged,
}

enum ScriptToolResolution<'a> {
    Resolved(usize),
    Ambiguous { name: &'a str, registered: bool },
    Missing(&'a str),
}

fn admit_short_aliases(
    candidates: &[Option<String>], registered: &HashMap<String, usize>,
    requested: &HashMap<String, Option<usize>>,
) -> Vec<Option<String>> {
    let mut counts = HashMap::new();
    for candidate in candidates.iter().flatten() {
        *counts.entry(candidate.as_str()).or_insert(0usize) += 1;
    }
    candidates.iter().enumerate().map(|(index, candidate)| {
        candidate.as_ref().filter(|name| counts.get(name.as_str()) == Some(&1)
            && registered.get(name.as_str()).is_none_or(|owner| *owner == index)
            && requested.get(name.as_str()).is_none_or(|owner| *owner == Some(index))).cloned()
    }).collect()
}

impl EnabledToolCatalog {
    pub(crate) fn from_definitions(
        definitions: &[codex_code_mode_protocol::ToolDefinition],
    ) -> Result<Self, String> {
        let mut catalog = Self::new(
            definitions
                .iter()
                .map(|definition| EnabledToolMetadata {
                    global_name: match &definition.tool_name.namespace {
                        Some(namespace)
                            if definition.name == format!("{namespace}.{}", definition.tool_name.name)
                                && normalize_code_mode_identifier(namespace) == *namespace
                                && normalize_code_mode_identifier(&definition.tool_name.name)
                                    == definition.tool_name.name =>
                        {
                            definition.name.clone()
                        }
                        _ => normalize_code_mode_identifier(&definition.name),
                    },
                    tool_name: definition.tool_name.clone(),
                    description: Arc::clone(&definition.description),
                    namespace_description: definition.namespace_description.clone(),
                    kind: definition.kind,
                    default_timeout_ms: definition
                        .default_timeout_ms
                        .map(|timeout| timeout.min(codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS)),
                })
                .collect(),
        )?;
        catalog.configure_operation_semantics(definitions)?;
        // The V1 CLI stripped external schemas. Its exact full-snapshot marker
        // identifies the utility catalog, not an arbitrary read_file schema.
        // Never extend this inference to optional command or edit tools.
        let legacy_utilities = catalog.index_of("read_file").is_some_and(|index| {
            let reader = &definitions[index];
            reader.tool_name == ToolName::plain("read_file")
                && reader.name == "read_file"
                && catalog.resolve_requested_name("read_file") == Some(index)
                && reader.kind == CodeModeToolKind::Function
                && reader.input_schema.as_ref().is_some_and(|metadata| {
                    metadata == &serde_json::json!({"properties":{"full_snapshot":{"type":"boolean"}}})
                })
                && !definitions.iter().any(|tool| tool.input_schema.as_ref().is_some_and(|schema| {
                    schema.get(codex_code_mode_protocol::ToolDefinition::NATIVE_OWNER_KEY).is_some()
                }))
        });
        // Never use a normalized alias or namespace leaf for implicit dispatch.
        catalog.native_owners = definitions.iter().enumerate().map(|(index, definition)| {
            let name = definition.tool_name.name.as_str();
            if definition.tool_name.namespace.is_some() || definition.name != name
                || catalog.index_of(name) != Some(index)
                || catalog.resolve_requested_name(name) != Some(index)
            {
                return false;
            }
            match definition.input_schema.as_ref().and_then(|schema| {
                schema.get(codex_code_mode_protocol::ToolDefinition::NATIVE_OWNER_KEY)
            }) {
                Some(owner) => owner.as_str() == Some(name),
                // In V1 these utilities preceded all supplied tools. The limited
                // retrieval fixture admits neither the other utilities nor externals.
                None if matches!(name, "read_file" | "read_tool_output" | "update_plan") => {
                    legacy_utilities && definition.kind == CodeModeToolKind::Function
                        && (name == "read_file" || definition.input_schema.is_none())
                }
                // Other legacy owners must have validated native group routing.
                None => matches!(name, "manage_process" | "inspect_files" | "inspect_git")
                    && catalog.operation_semantics.contains_key(&index),
            }
        }).collect();
        catalog.input_bytes = catalog.input_bytes.saturating_add(catalog.native_owners.capacity());
        // A newer host can serve an older CLI. Check support separately from
        // ownership rather than probing a producer with an unsupported request.
        catalog.read_file_full_snapshot = catalog.native_index("read_file").is_some_and(|index| {
            definitions[index].input_schema.as_ref().is_some_and(|schema| {
                schema.pointer("/properties/full_snapshot/type").and_then(serde_json::Value::as_str)
                    == Some("boolean")
            })
        });
        Ok(catalog)
    }

    fn configure_operation_semantics(
        &mut self,
        definitions: &[codex_code_mode_protocol::ToolDefinition],
    ) -> Result<(), String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Policy {
            operations: BTreeMap<String, ToolName>,
        }

        for (index, definition) in definitions.iter().enumerate() {
            let Some(annotation) = definition
                .input_schema
                .as_ref()
                .and_then(|schema| schema.get("x-codex-native-routing-v1"))
            else {
                continue;
            };
            let policy: Policy = serde_json::from_value(annotation.clone())
                .map_err(|error| format!("invalid native catalog policy: {error}"))?;
            self.input_bytes = self.input_bytes
                .saturating_add(annotation.to_string().len())
                .saturating_add(std::mem::size_of::<Policy>());
            if policy.operations.is_empty() {
                continue;
            }
            if definition.kind != CodeModeToolKind::Function {
                return Err("native operation groups must be function tools".into());
            }
            for (operation, name) in &policy.operations {
                if name == &definition.tool_name || name.namespace != definition.tool_name.namespace
                {
                    return Err("native operation has an incompatible semantic identity".into());
                }
                self.input_bytes = self.input_bytes
                    .saturating_add(operation.len())
                    .saturating_add(name.name.len())
                    .saturating_add(name.namespace.as_ref().map_or(0, String::len))
                    .saturating_add(std::mem::size_of::<(String, ToolName)>());
            }
            // The operation owner is metadata, not a callable catalog entry.
            self.operation_semantics.insert(index, policy.operations);
        }
        Ok(())
    }

    pub(super) fn supports_operation(&self, index: usize, operation: &str) -> bool {
        self.operation_semantics
            .get(&index)
            .is_some_and(|operations| operations.contains_key(operation))
    }

    pub(super) fn max_requested_name_bytes(&self) -> usize {
        self.by_requested_name.keys().map(String::len).max().unwrap_or(0)
    }

    pub(super) fn operation_semantics<'a>(
        &'a self,
        index: usize,
        input: Option<&'a JsonValue>,
    ) -> Result<Option<(&'a ToolName, &'a JsonValue)>, String> {
        let Some(operations) = self.operation_semantics.get(&index) else {
            return Ok(None);
        };
        let Some(JsonValue::Object(fields)) = input else {
            return Err("native groups require { operation, arguments }".into());
        };
        let Some(JsonValue::String(operation)) = fields.get("operation") else {
            if let Some(tool) = fields.get("tool").and_then(JsonValue::as_str)
                && self.native_index(tool) == Some(index)
                && let Some(group) = fields.get("arguments")
                && group["operation"].as_str().is_some_and(|op| operations.contains_key(op))
                && group["arguments"].is_object()
            {
                return Err("This call was not dispatched: received a whole tool handle. \
                    Pass the original continuation.arguments ({ operation, arguments }) instead. \
                    Poll options belong inside continuation.arguments.arguments.".into());
            }
            return Err("native group operation must be a string".into());
        };
        let Some(arguments @ JsonValue::Object(_)) = fields.get("arguments") else {
            return Err("native group arguments must be an object".into());
        };
        if fields.len() != 2 {
            return Err("native groups accept only operation and arguments".into());
        }
        let name = operations.get(operation)
            .ok_or_else(|| format!("native operation {operation:?} is unavailable"))?;
        Ok(Some((name, arguments)))
    }

    pub(crate) fn input_bytes(&self) -> usize {
        self.input_bytes
    }

    fn new(mut tools: Vec<EnabledToolMetadata>) -> Result<Self, String> {
        let mut by_global_name: HashMap<String, usize> = HashMap::with_capacity(tools.len());
        for (index, tool) in tools.iter().enumerate() {
            if let Some(existing_index) = by_global_name.get(&tool.global_name) {
                let existing = &tools[*existing_index];
                return Err(format!(
                    "code mode tool identifier collision: `{}` and `{}` both normalize to `{}`",
                    existing.tool_name, tool.tool_name, tool.global_name
                ));
            }
            by_global_name.insert(tool.global_name.clone(), index);
        }
        let mut by_requested_name = HashMap::new();
        for (index, tool) in tools.iter().enumerate() {
            let mut aliases = vec![tool.global_name.clone()];
            // Explicit qualified registrations are namespace-only, not a
            // projection over the generated flat and short aliases.
            if !tool.global_name.contains('.') {
                aliases.push(tool.tool_name.to_string());
                if let Some(namespace) = &tool.tool_name.namespace
                    && !namespace.contains('.')
                {
                    aliases.push(format!("{namespace}.{}", tool.tool_name.name));
                }
            }
            for alias in aliases {
                by_requested_name
                    .entry(alias)
                    .and_modify(|existing| {
                        if *existing != Some(index) {
                            *existing = None;
                        }
                    })
                    .or_insert(Some(index));
            }
        }
        let namespace_roots = tools
            .iter()
            .filter_map(|tool| tool.tool_name.namespace.as_deref())
            .collect::<HashSet<_>>();
        let candidates = tools.iter().map(|tool| {
            if tool.tool_name.namespace.is_none()
                && normalize_code_mode_identifier(&tool.tool_name.name) == tool.tool_name.name
            { return None; }
            // Only shorten the generated canonical name, never arbitrary
            // registration names. A digest prefix is presentation, not identity.
            if tool.global_name != codex_code_mode_protocol::canonical_code_mode_identifier(&tool.tool_name) {
                return None;
            }
            let (prefix, digest) = tool.global_name.rsplit_once("__")?;
            (digest.len() == 64).then(|| format!("{}__{}", &prefix[..prefix.len().min(24)], &digest[..12]))
                .filter(|alias| !namespace_roots.contains(alias.as_str()))
        }).collect::<Vec<_>>();
        let short_aliases = admit_short_aliases(&candidates, &by_global_name, &by_requested_name);
        for (index, alias) in short_aliases.iter().enumerate() {
            if let Some(alias) = alias { by_requested_name.insert(alias.clone(), Some(index)); }
        }
        // Discovery and installation share the same registered namespace paths.
        // A separator inside a flat name does not create a namespace.
        let mut aliases = BTreeMap::new();
        for (index, tool) in tools.iter().enumerate() {
            let member = &tool.tool_name.name;
            let Some(namespace) = &tool.tool_name.namespace else {
                continue;
            };
            if namespace.is_empty() || member.is_empty() {
                continue;
            }
            aliases.entry((namespace.clone(), member.clone()))
                .and_modify(|owner| { if *owner != Some(index) { *owner = None; } })
                .or_insert(Some(index));
        }
        let namespace_aliases = aliases.into_iter().filter_map(|((namespace, member), owner)| {
            owner.filter(|_| !by_global_name.contains_key(&namespace))
                .map(|index| ((namespace, member), index))
        }).collect::<BTreeMap<_, _>>();
        let mut presentation_names = Vec::with_capacity(tools.len());
        for (index, tool) in tools.iter_mut().enumerate() {
            let mut presentation = tool.global_name.clone();
            if let Some(namespace) = &tool.tool_name.namespace {
                let member = &tool.tool_name.name;
                let safe = |name: &str| !name.is_empty()
                    && normalize_code_mode_identifier(name) == name;
                let qualified = format!("{namespace}.{member}");
                if tool.global_name == qualified
                    && (namespace_aliases.get(&(namespace.clone(), member.clone())) != Some(&index)
                        || by_requested_name.get(&qualified) != Some(&Some(index)))
                {
                    return Err(format!("code mode namespace identity collision: {qualified}"));
                }
                if tool.global_name != qualified && safe(namespace) && safe(member)
                    && short_aliases[index].as_ref().is_none_or(|alias| qualified.len() <= alias.len())
                    && namespace_aliases.get(&(namespace.clone(), member.clone())) == Some(&index)
                    && by_requested_name.get(&qualified) == Some(&Some(index))
                {
                    // Rewrite only the generated declaration, not tool prose or
                    // canonical identity. Unknown contract layouts fail closed.
                    // The declaration lives in the core; sections hold bare types.
                    let needle = format!("declare const tools: {{ {}(", tool.global_name);
                    let core = codex_code_mode_protocol::contract_core(&tool.description);
                    let sections = &tool.description[core.len()..];
                    if let Some((before, rest)) = core.rsplit_once(&needle)
                        && let Some((body, after)) = rest.rsplit_once(" };")
                    {
                        tool.description = format!("{before}declare const tools: {{ {namespace}: {{ {member}({body} }} }};{after}{sections}").into();
                        presentation = qualified;
                    }
                }
            }
            if presentation == tool.global_name
                && let Some(short) = &short_aliases[index]
            {
                let needle = format!("declare const tools: {{ {}(", tool.global_name);
                let core = codex_code_mode_protocol::contract_core(&tool.description);
                let sections = &tool.description[core.len()..];
                if let Some((before, rest)) = core.rsplit_once(&needle) {
                    tool.description = format!("{before}declare const tools: {{ {short}({rest}{sections}").into();
                    presentation = short.clone();
                }
            }
            presentation_names.push(presentation);
        }
        let alias_bytes = by_requested_name.keys().fold(
            by_requested_name
                .capacity()
                .saturating_mul(std::mem::size_of::<(String, Option<usize>)>()),
            |bytes, name| bytes.saturating_add(name.len()),
        );
        let input_bytes = tools.iter().fold(alias_bytes, |bytes, tool| {
            bytes
                .saturating_add(std::mem::size_of::<EnabledToolMetadata>())
                .saturating_add(tool.global_name.len().saturating_mul(2))
                .saturating_add(tool.tool_name.name.len())
                .saturating_add(tool.tool_name.namespace.as_ref().map_or(0, String::len))
                .saturating_add(tool.description.len())
                .saturating_add(tool.namespace_description.as_ref().map_or(0, |description| description.len()))
        });
        let input_bytes = presentation_names.iter().fold(input_bytes, |bytes, name|
            bytes.saturating_add(std::mem::size_of::<String>()).saturating_add(name.len()));
        let input_bytes = namespace_aliases.keys().fold(input_bytes, |bytes, (namespace, member)|
            bytes.saturating_add(std::mem::size_of::<((String, String), usize)>())
                .saturating_add(namespace.len()).saturating_add(member.len()));
        Ok(Self {
            tools,
            presentation_names,
            namespace_aliases,
            by_global_name,
            by_requested_name,
            native_owners: Vec::new(),
            operation_semantics: HashMap::new(),
            read_file_full_snapshot: false,
            input_bytes,
        })
    }

    pub(super) fn get(&self, index: usize) -> Option<&EnabledToolMetadata> {
        self.tools.get(index)
    }

    pub(super) fn presentation_name(&self, index: usize) -> &str {
        &self.presentation_names[index]
    }

    pub(super) fn index_of(&self, global_name: &str) -> Option<usize> {
        self.by_global_name.get(global_name).copied()
    }

    pub(super) fn native_index(&self, name: &str) -> Option<usize> {
        self.index_of(name).filter(|&index| self.native_owners[index])
    }

    /// Resolves a global name or the `namespace.name` identity that tool
    /// discovery reports for a namespaced tool. Ambiguous identities stay
    /// unresolved rather than dispatching to an arbitrary tool.
    pub(super) fn resolve_requested_name(&self, requested_name: &str) -> Option<usize> {
        self.by_requested_name
            .get(requested_name)
            .copied()
            .flatten()
    }

    /// `resolve_tool` also accepts the spellings scripts copy from call sites
    /// (`tools.x`) and provider namespaces (`functions.x`), and the bare local
    /// name a provider uses for a namespaced tool when
    /// exactly one tool has it. Registered and ambiguous identities keep their
    /// exact meaning.
    fn script_resolution<'a>(&self, requested_name: &'a str) -> ScriptToolResolution<'a> {
        let name = if self.by_requested_name.contains_key(requested_name) {
            requested_name
        } else {
            requested_name
                .strip_prefix("tools.")
                .or_else(|| {
                    requested_name.strip_prefix("functions.").filter(|name| {
                        !self.resolve_requested_name(name)
                            .is_some_and(|index| self.tools[index].global_name.contains('.'))
                    })
                })
                .unwrap_or(requested_name)
        };
        match self.by_requested_name.get(name) {
            Some(Some(index)) => return ScriptToolResolution::Resolved(*index),
            Some(None) => return ScriptToolResolution::Ambiguous { name, registered: true },
            None => {}
        }
        let mut local_matches = self
            .tools
            .iter()
            .enumerate()
            .filter(|(_, tool)| !tool.global_name.contains('.') && tool.tool_name.name == name)
            .map(|(index, _)| index);
        match (local_matches.next(), local_matches.next()) {
            (Some(index), None) => ScriptToolResolution::Resolved(index),
            (Some(_), Some(_)) => ScriptToolResolution::Ambiguous { name, registered: false },
            _ => ScriptToolResolution::Missing(name),
        }
    }

    pub(super) fn resolve_script_spelling(&self, requested_name: &str) -> Option<usize> {
        match self.script_resolution(requested_name) {
            ScriptToolResolution::Resolved(index) => Some(index),
            _ => None,
        }
    }

    pub(super) fn resolution_diagnostic(&self, requested: Option<&str>) -> serde_json::Value {
        let (status, candidates) = match requested
            .filter(|name| !name.trim().is_empty() && name.len() <= 4096)
            .map(|name| self.script_resolution(name))
        {
            Some(ScriptToolResolution::Ambiguous { name, registered }) => {
                let matches = self.tools.iter().filter(|tool| {
                    if !registered {
                        return !tool.global_name.contains('.') && tool.tool_name.name == name;
                    }
                    tool.global_name == name
                        || (!tool.global_name.contains('.') && tool.tool_name.to_string() == name)
                        || name.split_once('.').is_some_and(|(namespace, local_name)| {
                            tool.tool_name.namespace.as_deref() == Some(namespace)
                                && tool.tool_name.name == local_name
                        })
                }).collect();
                (ResolutionStatus::Ambiguous, matches)
            }
            Some(ScriptToolResolution::Missing(name)) => (ResolutionStatus::NotFound, self.tools.iter()
                .filter(|tool| !name.is_empty() && tool.global_name.contains(name)).collect()),
            // An error rendering a property call can refer to an enabled
            // name that is callable through resolve_tool instead.
            Some(ScriptToolResolution::Resolved(index)) => (ResolutionStatus::NotFound, vec![&self.tools[index]]),
            None => (ResolutionStatus::InvalidName, Vec::new()),
        };
        let total = candidates.len();
        let mut bytes = 0;
        let candidates = candidates
            .into_iter()
            .filter_map(|tool| {
                let size = serde_json::to_string(&tool.global_name).ok()?.len();
                if bytes + size > 2048 {
                    return None;
                }
                bytes += size;
                Some(tool.global_name.clone())
            })
            .take(8)
            .collect::<Vec<_>>();
        serde_json::json!({
            "status": status,
            "omitted_candidate_count": total.saturating_sub(candidates.len()),
            "candidates": candidates,
            "recovery": if self.native_index("tool_search").is_some() {
                "Resolve an exact candidate with resolve_tool(name); check ALL_TOOL_NAMES or use tool_search for discovery. No tool was invoked."
            } else {
                "Check ALL_TOOL_NAMES and resolve an exact candidate with resolve_tool(name). No tool was invoked."
            }
        })
    }
}
