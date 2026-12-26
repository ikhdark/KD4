//! Compose the stable exec description and reference index. Keep each topic's
//! inline guidance and detailed workflow contracts in the same module.

// Keep both public prompts and the helper index on the parser's exact locator.
// concat! requires a literal, not a reference to the public constant.
macro_rules! exec_reference_locator {
    () => {
        "context:exec-reference"
    };
}

// The status line of a running cell. The wait description quotes it.
macro_rules! script_running {
    () => {
        "Script running with cell ID"
    };
}

/// When a deliver cell may print nothing. The plan tool repeats it in its description.
#[macro_export]
macro_rules! empty_delivery_retry {
    () => {
        concat!(
            "After recovering the listed evidence, use an exec containing only // @exec: {\"deliver\": true} ",
            "only if delivery_refused.retained_answer says kept and the answer is still valid to deliver unchanged; otherwise give a new answer."
        )
    };
}

mod batches;
mod cell;
mod edits;
mod output;
mod processes;
mod prototypes;
mod sources;
mod tools;

pub(super) use output::{RECOVER_OUTPUT, SAVE_SELECTED_TEXT};
pub(super) use processes::FINISH_STDIN;

/// The compatibility locator indexes executable helpers and native contracts.
pub const EXEC_REFERENCE_LOCATOR: &str = exec_reference_locator!();

pub const SCRIPT_RUNNING: &str = script_running!();

type WorkflowContract = fn() -> serde_json::Value;

/// The sections of the reference. The exec description lists the same names.
const WORKFLOWS: [(&str, WorkflowContract); 12] = [
    ("retained_output", output::retained_output),
    ("source_evidence", sources::source_evidence),
    ("file_workflows", edits::file_workflows),
    ("processes", processes::processes),
    ("declared_workflows", cell::declared_workflows),
    ("projections", output::projections),
    ("engineering", output::engineering),
    ("source_operations", batches::source_operations),
    ("batch_workflows", batches::batch_workflows),
    ("cell_state", cell::cell_state),
    ("prototypes", prototypes::prototypes),
    ("tool_discovery", tools::tool_discovery),
];

pub fn exec_helper_index() -> String {
    static INDEX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INDEX.get_or_init(build_exec_helper_index).clone()
}

fn build_exec_helper_index() -> String {
    let workflows = WORKFLOWS
        .iter()
        .map(|(name, contract)| {
            // A first-hit search should return usage before a bare inventory name.
            let mut workflow = contract();
            if let Some(fields) = workflow.as_object_mut()
                && let Some(helpers) = fields.shift_remove("helpers")
            {
                fields.insert("helpers".into(), helpers);
            }
            (name.to_string(), workflow)
        })
        .collect::<serde_json::Map<_, _>>();
    let index = serde_json::json!({
        "kind": "exec_helper_index",
        "schema_version": 1,
        "availability": "Helpers use the cell's currently admitted tools. This index grants no permission.",
        "tool_discovery": "Resolve the advertised group name and pass {operation, arguments} to the callable. Use its .description or .section(name) for the current native contract.",
        "workflows": workflows,
    });
    format!("{index:#}\n")
}

/// Native capabilities admitted for the lifetime of this tool surface.
#[derive(Clone, Copy)]
pub struct ExecCapabilities {
    pub commands: bool,
    pub patch: bool,
}

// The original command-only argument predates patch-aware descriptions.
impl From<bool> for ExecCapabilities {
    fn from(commands: bool) -> Self {
        Self { commands, patch: true }
    }
}

pub fn build_exec_tool_description(capabilities: impl Into<ExecCapabilities>) -> String {
    let ExecCapabilities { commands, patch } = capabilities.into();
    let (example, lifecycle) = processes::guidance(commands);
    // Preserve the prompt prefix and separators across source-only section moves.
    let mut description = [
        cell::LANGUAGE,
        &format!("- {example} {}", cell::FIRST_STEPS),
        cell::DELIVERY,
        sources::PATHS,
        if patch { edits::PUBLICATION } else { "" },
        &format!("{lifecycle}{}", cell::SETTLEMENT),
        cell::FAILURES,
        &output::limits(),
        cell::STATE,
        tools::DISCOVERY,
        "",
        &tools::helpers(&WORKFLOWS.map(|(name, _)| name).join(", ")),
        if patch { edits::RECIPES } else { "" },
        output::RECOVERY,
        sources::READS,
        if commands { processes::COLLECTION } else { "" },
        sources::GUIDANCE,
        prototypes::GUIDANCE,
    ]
    .join("\n");
    tools::append_contracts(&mut description);
    description
}

pub fn build_wait_tool_description() -> &'static str {
    processes::WAIT
}
