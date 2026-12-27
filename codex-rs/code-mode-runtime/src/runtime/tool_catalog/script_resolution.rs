//! Owns resolution of a tool spelling written in a script.

use super::EnabledToolCatalog;

const NO_INVOCATION: &str = "No tool was invoked.";
const EMPTY_CATALOG: &str = "No nested tools are enabled.";
const RESOLVE_FROM_NAMES: &str =
    "Check ALL_TOOL_NAMES and resolve an exact candidate with resolve_tool(name).";
const CAPABILITY_SEARCH: &str = " Use tool_search for capability discovery.";

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::runtime) enum ResolutionStatus {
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

impl EnabledToolCatalog {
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

    pub(in crate::runtime) fn resolve_script_spelling(&self, requested_name: &str) -> Option<usize> {
        match self.script_resolution(requested_name) {
            ScriptToolResolution::Resolved(index) => Some(index),
            _ => None,
        }
    }

    pub(in crate::runtime) fn resolution_guidance(&self) -> String {
        let names = if self.tools.is_empty() { EMPTY_CATALOG } else { RESOLVE_FROM_NAMES };
        let search = if self.native_index("tool_search").is_some() { CAPABILITY_SEARCH } else { "" };
        format!("{NO_INVOCATION} {names}{search}")
    }

    pub(in crate::runtime) fn resolution_diagnostic(&self, requested: Option<&str>) -> serde_json::Value {
        let mut helper_guidance = None;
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
            Some(ScriptToolResolution::Missing(name)) => {
                helper_guidance = codex_code_mode_protocol::evidence_helper_guidance(name);
                (ResolutionStatus::NotFound, self.tools.iter()
                    .filter(|tool| !name.is_empty() && tool.global_name.contains(name)).collect())
            }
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
            "recovery": helper_guidance.map(str::to_owned).unwrap_or_else(|| self.resolution_guidance())
        })
    }
}
