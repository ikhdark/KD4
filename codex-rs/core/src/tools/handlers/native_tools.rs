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

const SPAWN: &str = "spawn";
const SET_GATE: &str = "set_gate";
const ROOT_TASK_DESCRIPTION: &str = "Read tasks and evidence, group findings and set gates.";
const WORKER_TASK_DESCRIPTION: &str =
    "Read tasks and evidence, group findings, publish results and submit receipts.";
const ROOT_CONTROL_DESCRIPTION: &str =
    "Spawn or interrupt agents, amend or abandon tasks, or waive pending soft gates.";
const CONTROL_WITHOUT_SPAWN: &str =
    "Interrupt agents, amend or abandon tasks, or waive pending soft gates.";

// Group related operations, never different authority classes or namespaces.
// Interactive answers/grants, encrypted messages, command launch, source acquisition,
// retained recovery and structured edits retain their dedicated front doors.
const GROUPS: &[Group] = &[
    (
        "inspect_files",
        "List/search paths, wait for local file state, and inspect checksums, line endings, freshness, classification and prior read coverage.",
        TypedToolClass::ReadSearch,
        &[
            ("list", "list_files"),
            ("search", "file_search"),
            ("wait", "wait_for_file"),
            ("paths", "canonical_paths"),
            ("checksum", "checksum_file"),
            ("query_structured", "query_structured"),
            ("verification", "observe_verification"),
            ("line_endings", "line_ending_diagnostics"),
            ("freshness", "check_snapshot_freshness"),
            ("read_history", "read_status"),
            ("classify", "classify_paths"),
        ],
    ),
    (
        "inspect_environment",
        "Inspect backend capabilities, executable resolution and host process inventory.",
        TypedToolClass::ReadSearch,
        &[
            ("capabilities", "backend_capabilities"),
            ("executable", "lookup_executable"),
            ("processes", "list_processes"),
        ],
    ),
    (
        "inspect_git",
        "Inspect Git differences/history, working-tree status, conflicts and line attribution.",
        TypedToolClass::ReadSearch,
        &[
            ("diff", "git_diff"),
            ("status", "git_status"),
            ("conflicts", "git_conflicts"),
            ("blame", "git_blame"),
        ],
    ),
    (
        "inspect_artifacts",
        "Compare retained artifact bytes or align authenticated source lines.",
        TypedToolClass::ReadSearch,
        &[
            ("compare", "compare_artifacts"),
            ("align_lines", "line_map"),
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
        "Interact with one owned process or wait for a group of owned processes.",
        TypedToolClass::Shell,
        &[("interact", "write_stdin"), ("wait", "wait_processes")],
    ),
    (
        "agent_team",
        "List or wait for agents and manage cooperation locks.",
        TypedToolClass::AgentCommunication,
        &[
            ("list", "list_agents"),
            ("wait", "wait_agent"),
            ("lock", "agent_lock"),
        ],
    ),
    (
        "agent_task",
        ROOT_TASK_DESCRIPTION,
        TypedToolClass::OwnTask,
        &[
            ("get", "get_agent_task"),
            ("partial_result", "get_agent_partial_result"),
            ("group_findings", "group_agent_findings"),
            (SET_GATE, "set_agent_gate"),
            ("publish", "publish_agent_partial_result"),
            ("submit_receipt", "submit_agent_receipt"),
            ("edit_intents", "declare_edit_intents"),
        ],
    ),
    (
        "agent_control",
        ROOT_CONTROL_DESCRIPTION,
        TypedToolClass::RootTaskControl,
        &[
            (SPAWN, "spawn_agent"),
            ("interrupt", "interrupt_agent"),
            ("amend", "amend_agent_task"),
            ("waive_gate", "waive_agent_gate"),
            ("abandon", "abandon_agent_task"),
        ],
    ),
];

/// Runtimes that a thread from an older build may still call through its group.
/// The group accepts them without offering them.
const ACCEPTED_ONLY: &[&str] = &["declare_edit_intents"];

fn is_offered(tool: &ToolName) -> bool {
    !ACCEPTED_ONLY.contains(&tool.name.as_str())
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
                TypedToolClass::OwnTask if !offers(SET_GATE) => WORKER_TASK_DESCRIPTION,
                TypedToolClass::RootTaskControl if !offers(SPAWN) => CONTROL_WITHOUT_SPAWN,
                _ => description,
            };
            let group = NativeToolGroup::new(identity.clone(), description, &selected)
                .ok_or_else(|| format!("cannot construct the current native schema for {identity}"))?;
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
        }
    }
    Ok(())
}

struct NativeToolGroup {
    name: ToolName,
    spec: ToolSpec,
    code_mode_schema: Value,
    operations: BTreeMap<String, (ToolName, Arc<dyn CoreToolRuntime>)>,
    parallel: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    operation: String,
    arguments: serde_json::Map<String, Value>,
}

impl NativeToolGroup {
    fn new(name: ToolName, description: &str, members: &[(&str, &RegisteredTool)]) -> Option<Self> {
        let mut direct = Vec::new();
        let mut nested = Vec::new();
        let mut outputs = Vec::new();
        let mut operations = BTreeMap::new();
        let mut parallel = true;
        let mut offered = 0;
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
            if !is_offered(tool.tool_name()) {
                continue;
            }
            offered += 1;
            direct.push((
                operation,
                function.description.as_str(),
                serde_json::to_value(&function.parameters).ok()?,
            ));
            nested.push((
                operation,
                function.description.as_str(),
                tool.effective_input_schema()?.clone(),
            ));
            if let Some(schema) = &function.output_schema {
                outputs.push(schema.to_value());
            }
        }
        let function = ResponsesApiTool {
            name: name.name.clone(),
            description: description.to_string(),
            strict: false,
            defer_loading: None,
            parameters: serde_json::from_value(group_schema(direct)?).ok()?,
            // No new result envelope: retain the union of declared original
            // shapes, or unknown when any operation has no output contract.
            // Use anyOf, not oneOf: valid operation outputs may overlap.
            output_schema: if outputs.len() == offered {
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
            operations,
            parallel,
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
                    .iter()
                    .filter(|(_, (name, _))| is_offered(name))
                    .map(|(operation, _)| operation.as_str())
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
