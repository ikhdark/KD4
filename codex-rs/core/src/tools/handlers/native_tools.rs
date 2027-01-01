//! Consolidated native front doors. Original runtimes remain the execution owners.
mod schema_merge;

use std::collections::BTreeMap;
use std::sync::Arc;

use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;

use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::architecture;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::NativeOperationRoute;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use schema_merge::group_schema;
use schema_merge::merge_output_schemas;

type Operation = (&'static str, &'static str);
type Group = (
    &'static str,
    &'static str,
    TypedToolClass,
    &'static [Operation],
);

pub(crate) const AGENT_TEAM: &str = "agent_team";
pub(crate) const AGENT_TASK: &str = "agent_task";
const SPAWN: &str = "spawn";
const PUBLISH: &str = "publish";
const ROOT_TASK_DESCRIPTION: &str = "Read tasks and their evidence.";
const WORKER_TASK_DESCRIPTION: &str =
    "Hand in your result.";
const ROOT_CONTROL_DESCRIPTION: &str =
    "Spawn or interrupt agents, or abandon tasks.";
const CONTROL_WITHOUT_SPAWN: &str =
    "Interrupt agents or abandon tasks.";

// Group related operations, never different authority classes or namespaces.
// Interactive answers/grants, encrypted messages, command launch, source acquisition,
// retained recovery and structured edits retain their dedicated front doors.
const GROUPS: &[Group] = &[
    (
        "inspect_files",
        "List/search paths, wait until a path exists or is absent, query structured files, list undeclared names across Rust sources, search earlier work in this project, and inspect checksums, freshness and verification evidence.",
        TypedToolClass::ReadSearch,
        &[
            ("list", "list_files"),
            ("search", "file_search"),
            ("wait", "wait_for_file"),
            ("checksum", "checksum_file"),
            ("query_structured", "query_structured"),
            ("rust_graph", "rust_graph"),
            ("verification", "observe_verification"),
            ("freshness", "check_snapshot_freshness"),
            ("project_history", "project_history"),
        ],
    ),
    (
        "inspect_code",
        "Ask about symbols of the checkout: declarations and uses, outlines, call paths, change impact, value flow, dependencies, unused code and what a run executed.",
        TypedToolClass::ReadSearch,
        &[
            ("usages", "code_usages"),
            ("outline", "code_outline"),
            ("paths", "code_paths"),
            ("impact", "code_impact"),
            ("flow", "code_flow"),
            ("dependencies", "code_dependencies"),
            ("unused", "code_unused"),
            ("runs", "code_runs"),
        ],
    ),
    (
        "inspect_git",
        "Inspect Git line history and compare tracked changes in the index, working tree or revisions.",
        TypedToolClass::ReadSearch,
        &[("blame", "git_blame"), ("diff", "git_diff")],
    ),
    (
        "inspect_architecture",
        "Read the packages of the repository and their layers, one published dependency, what takes in a change to a file, or what a change does to the architecture.",
        TypedToolClass::ReadSearch,
        &[
            ("survey", architecture::SURVEY),
            ("dependency", architecture::DEPENDENCY),
            ("impact", architecture::IMPACT),
            ("compare", architecture::COMPARE),
        ],
    ),
    (
        "mcp_resources",
        "List authorized MCP resources or URI templates and read a known resource.",
        TypedToolClass::DynamicExternal,
        &[
            ("list", "list_mcp_resources"),
            ("read", "read_mcp_resource"),
        ],
    ),
    (
        "manage_process",
        "Interact with an owned process, wait for a group or observe managed builds in the current checkout.",
        TypedToolClass::Shell,
        &[("interact", "write_stdin"), ("wait", "wait_processes")],
    ),
    (
        AGENT_TEAM,
        "Wait for agents.",
        TypedToolClass::AgentCommunication,
        &[
            ("list", "list_agents"),
            ("wait", "wait_agent"),
        ],
    ),
    (
        AGENT_TASK,
        ROOT_TASK_DESCRIPTION,
        TypedToolClass::OwnTask,
        &[
            ("get", "get_agent_task"),
            ("partial_result", "get_agent_partial_result"),
            (PUBLISH, "publish_agent_partial_result"),
            ("submit_receipt", "submit_agent_receipt"),
        ],
    ),
    (
        "agent_control",
        ROOT_CONTROL_DESCRIPTION,
        TypedToolClass::RootTaskControl,
        &[
            (SPAWN, "spawn_agent"),
            ("interrupt", "interrupt_agent"),
            ("abandon", "abandon_agent_task"),
        ],
    ),
];

/// Agent operations that are offered in cells only, under the name without the namespace. Each one
/// reads or records shared state and returns at once, and a top-level call would be the only call
/// of its response. Operations that wait, start a turn or end the worker's turn are top-level. A
/// resumed session still shows earlier top-level calls, so those keep working.
const CELL_OPERATIONS: &[(&str, &str, &[&str])] = &[
    (AGENT_TEAM, "List agents and their tasks.", &["list"]),
    (AGENT_TASK, "Read tasks and evidence, and record results.", &["get", "partial_result", PUBLISH]),
];

/// The name a model calls a grouped runtime by. Refusals name this, never the runtime.
pub(crate) fn operation_name(runtime: &str) -> Option<String> {
    GROUPS.iter()
        .find_map(|(group, _, _, operations)| operations.iter()
            .find(|(_, name)| *name == runtime)
            .map(|(operation, _)| format!("{group}/{operation}")))
}

pub(crate) fn consolidate_native_tools(
    runtimes: &mut Vec<RegisteredTool>,
    deferred: bool,
) -> Result<(), String> {
    for &(name, description, class, operations) in GROUPS {
        let mut namespaces = BTreeMap::<Option<String>, Vec<(Operation, usize)>>::new();
        for (index, tool) in runtimes.iter().enumerate() {
            if tool.authorization_class() != class
                || tool.exposure() == ToolExposure::Hidden
            {
                continue;
            }
            if let Some(&operation) = operations
                .iter()
                .find(|(_, old)| *old == tool.tool_name().name)
            {
                namespaces
                    .entry(tool.tool_name().namespace.clone())
                    .or_default()
                    .push((operation, index));
            }
        }
        for (namespace, mut members) in namespaces {
            let identity = ToolName::new(namespace, name.to_string());
            if runtimes.iter().any(|tool| tool.tool_name() == &identity) {
                return Err(format!("native group identity {identity} is already registered"));
            }
            let direct_only = members
                .iter()
                .all(|(_, i)| runtimes[*i].exposure() == ToolExposure::DirectModelOnly);
            if !direct_only
                && members
                    .iter()
                    .any(|(_, i)| runtimes[*i].exposure() == ToolExposure::DirectModelOnly)
            {
                return Err(format!("native group {identity} has incompatible exposures"));
            }
            // Both input and output schemas use positional references. Keep
            // their indices stable for equivalent registry memberships.
            members.sort_by_key(|(operation, _)| *operation);
            let selected = members
                .iter()
                .map(|((operation, _), i)| (*operation, &runtimes[*i]))
                .collect::<Vec<_>>();
            // Describe the registered surface after worker and environment filtering.
            let offers = |name: &str| selected.iter().any(|(operation, _)| *operation == name);
            let description = match class {
                TypedToolClass::OwnTask if offers(PUBLISH) => WORKER_TASK_DESCRIPTION,
                TypedToolClass::RootTaskControl if !offers(SPAWN) => CONTROL_WITHOUT_SPAWN,
                _ => description,
            };
            let cells = direct_only
                .then(|| CELL_OPERATIONS.iter().find(|(group, ..)| *group == name))
                .flatten();
            let in_cells_only = cells.map_or(&[][..], |(.., operations)| *operations);
            let group = NativeToolGroup::new(identity.clone(), description, &selected, in_cells_only)
                .ok_or_else(|| format!("cannot construct the current native schema for {identity}"))?;
            let in_cells = cells
                .map(|(_, description, offered)| (description, selected.iter().copied()
                    .filter(|(operation, _)| offered.contains(operation))
                    .collect::<Vec<_>>()))
                .filter(|(_, members)| !members.is_empty())
                .map(|(description, members)| {
                    let identity = ToolName::plain(name);
                    NativeToolGroup::new(identity.clone(), description, &members, &[])
                        .ok_or_else(|| format!("cannot construct the current native schema for {identity}"))
                })
                .transpose()?;
            let exposure = if direct_only {
                ToolExposure::DirectModelOnly
            } else if deferred && class != TypedToolClass::Shell {
                ToolExposure::Deferred
            } else {
                ToolExposure::Direct
            };
            for (_, index) in members {
                runtimes[index].set_exposure(ToolExposure::Hidden);
            }
            runtimes.push(RegisteredTool::with_exposure(
                Arc::new(group),
                exposure,
                class,
            ));
            if let Some(group) = in_cells {
                runtimes.push(RegisteredTool::with_exposure(
                    Arc::new(group),
                    ToolExposure::Direct,
                    class,
                ));
            }
        }
    }
    Ok(())
}

struct NativeToolGroup {
    name: ToolName,
    spec: ToolSpec,
    code_mode_schema: Value,
    /// Each operation's own declared result, which the merged output schema cannot attribute.
    results: BTreeMap<String, Value>,
    operations: BTreeMap<String, (ToolName, Arc<dyn CoreToolRuntime>)>,
    parallel: bool,
    /// Every operation is offered in cells. The top-level form only serves earlier habits.
    only_in_cells: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    operation: String,
    arguments: serde_json::Map<String, Value>,
}

impl NativeToolGroup {
    fn new(
        name: ToolName,
        description: &str,
        members: &[(&str, &RegisteredTool)],
        in_cells_only: &[&str],
    ) -> Option<Self> {
        let offered = members.iter().filter(|(operation, _)| !in_cells_only.contains(operation)).count();
        let mut direct = Vec::new();
        let mut nested = Vec::new();
        let mut outputs = Vec::new();
        let mut results = BTreeMap::new();
        let mut operations = BTreeMap::new();
        let mut parallel = true;
        let mut namespace_description: &str = "";
        for &(operation, tool) in members {
            let function = match tool.spec() {
                ToolSpec::Function(function) => function,
                ToolSpec::Namespace(namespace) => {
                    // Group descriptions belong on the callable, not on its
                    // shared namespace. Preserve genuine conflicts for the
                    // existing registry quarantine instead of inventing one.
                    if !namespace.description.trim().is_empty() {
                        if !namespace_description.is_empty()
                            && namespace_description != namespace.description
                        {
                            return None;
                        }
                        namespace_description = namespace.description.as_str();
                    }
                    match namespace.tools.as_slice() {
                        [ResponsesApiNamespaceTool::Function(function)] => function,
                        _ => return None,
                    }
                }
                _ => return None,
            };
            if operations.insert(operation.to_string(), (
                tool.tool_name().clone(), Arc::clone(tool.runtime()),
            )).is_some() {
                return None;
            }
            parallel &= tool.runtime().supports_parallel_tool_calls();
            // A group without any offered operation is never shown, so its contract stays whole.
            let is_offered = offered == 0 || !in_cells_only.contains(&operation);
            if is_offered {
                direct.push((
                    operation,
                    function.description.as_str(),
                    serde_json::to_value(&function.parameters).ok()?,
                ));
            }
            nested.push((
                operation,
                function.description.as_str(),
                tool.effective_input_schema()?.clone(),
            ));
            if let Some(schema) = &function.output_schema {
                let schema = schema.to_value();
                results.insert(operation.to_string(), schema.clone());
                if is_offered {
                    outputs.push(schema);
                }
            }
        }
        let shown = direct.len();
        let function = ResponsesApiTool {
            name: name.name.clone(),
            description: description.to_string(),
            strict: false,
            defer_loading: None,
            parameters: serde_json::from_value(group_schema(direct)?).ok()?,
            // No new result envelope: retain the union of declared original
            // shapes, or unknown when any operation has no output contract.
            // Use anyOf, not oneOf: valid operation outputs may overlap.
            output_schema: if outputs.len() == shown {
                Some(merge_output_schemas(outputs)?.into())
            } else {
                None
            },
        };
        let spec = if let Some(namespace) = &name.namespace {
            ToolSpec::Namespace(ResponsesApiNamespace {
                name: namespace.clone(),
                description: namespace_description.to_string(),
                tools: vec![ResponsesApiNamespaceTool::Function(function)],
            })
        } else {
            ToolSpec::Function(function)
        };
        Some(Self {
            name,
            spec,
            code_mode_schema: group_schema(nested)?,
            results,
            operations,
            parallel,
            only_in_cells: offered == 0,
        })
    }
}

impl ToolExecutor<ToolInvocation> for NativeToolGroup {
    fn tool_name(&self) -> ToolName {
        self.name.clone()
    }
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn supports_parallel_tool_calls(&self) -> bool {
        self.parallel
    }

    fn handle(&self, _invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async {
            Err(FunctionCallError::RespondToModel(
                "native tool groups must resolve through the registered operation runtime".into(),
            ))
        })
    }
}

impl CoreToolRuntime for NativeToolGroup {
    fn operation_routes(&self) -> BTreeMap<String, ToolName> {
        self.operations.iter()
            .map(|(operation, (name, _))| (operation.clone(), name.clone()))
            .collect()
    }

    fn code_mode_input_schema(&self) -> Option<Value> {
        Some(self.code_mode_schema.clone())
    }

    fn hidden_from_model(&self) -> bool {
        self.only_in_cells
    }

    fn operation_results(&self) -> BTreeMap<String, Value> {
        self.results.clone()
    }

    fn resolve_call(
        &self,
        payload: &ToolPayload,
    ) -> Result<Option<NativeOperationRoute>, FunctionCallError> {
        let parsed = ParsedFunctionArguments::from_payload(payload).ok_or_else(|| {
            super::argument_refusal("native tool groups require JSON function arguments", "group_arguments")
        })?;
        let input = parsed.checked_value().map_err(|failure| FunctionCallError::structured(failure.clone()))?;
        if !input.is_object() {
            return Err(super::argument_refusal(
                "native tool groups require an object with operation and arguments", "group_arguments",
            ));
        }
        let args: Arguments = super::deserialize_argument_value(input)
            .map_err(super::before_launch(|message| super::argument_refusal(message, "group_arguments")))?;
        let (name, runtime) = self.operations.get(&args.operation).ok_or_else(|| {
            super::argument_refusal(format!(
                "operation {:?} is unavailable for {}; available operations: {}",
                args.operation,
                self.name,
                self.operations
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ), "group_operation")
        })?;
        Ok(Some(NativeOperationRoute {
            name: name.clone(),
            runtime: Arc::clone(runtime),
            payload: ToolPayload::Function {
                arguments: Value::Object(args.arguments).to_string(),
            },
        }))
    }
}
