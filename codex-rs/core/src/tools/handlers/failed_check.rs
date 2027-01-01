//! The failed_check tool: what the Code Mode helpers need to narrow a failed check or to go back to
//! the files that passed. It writes only the private copy. Commands and edits stay with their owners.

mod originals;
mod rerun;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use codex_git_utils::CopyLease;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::check_history::Author;
use crate::tools::check_history::Role;
use crate::tools::check_history::Run;
use crate::tools::check_history::Suspects;
use crate::tools::check_history::failed_run;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const NAME: &str = "failed_check";
const DESCRIPTION: &str = "Native operations of the Code Mode helpers isolate_failure and restore_last_pass. Call those, not this. They need a check that failed in this session and a recorded earlier pass of it.";
const OPERATION_DESCRIPTION: &str = "plan lists what changed since the last pass. lease reserves the private copy for one call. prepare writes those files to the private copy. judge compares a run there with the original failure. release ends the use of the copy. originals returns the contents that passed.";
const CALL_ID_DESCRIPTION: &str = "The failed command call. Default: the newest failed check.";
const PATHS_DESCRIPTION: &str = "For prepare: the changed files to take from the failed state. All others stay as they passed.";
const LEASE_DESCRIPTION: &str = "For prepare and release: the number that lease returned.";
const EXIT_CODE_DESCRIPTION: &str = "For judge: the exit code of the run.";
const OUTPUT_DESCRIPTION: &str = "For judge: the output of the run.";

const NO_FAILED_CHECK: &str = "No failed build, check or test of this session matches. Commands that were stopped, or that run in a folder outside of a Git checkout, are not recorded.";
const NO_LEASE: &str = "prepare needs the number of a lease for this checkout that was not released.";
const NO_PASS: &str = "No earlier pass of this check is recorded for this checkout, so there is nothing to compare with.";

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Plan,
    Lease,
    Prepare,
    Judge,
    Release,
    Originals,
}

const OPERATIONS: [Operation; 6] = [
    Operation::Plan, Operation::Lease, Operation::Prepare, Operation::Judge, Operation::Release, Operation::Originals,
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    operation: Operation,
    call_id: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    lease: Option<u64>,
    exit_code: Option<i32>,
    #[serde(default)]
    output: String,
}

/// The uses of private copies, each by one call. They end with the turn at the latest.
#[derive(Default)]
struct Leases(Mutex<State>);

#[derive(Default)]
struct State {
    given: u64,
    held: BTreeMap<u64, Arc<CopyLease>>,
}

impl Leases {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn keep(&self, lease: CopyLease) -> u64 {
        let mut state = self.lock();
        state.given += 1;
        let number = state.given;
        state.held.insert(number, Arc::new(lease));
        number
    }

    fn held(&self, number: Option<u64>) -> Option<Arc<CopyLease>> {
        self.lock().held.get(&number?).cloned()
    }

    /// A write that still goes on keeps the copy until it is done.
    fn release(&self, number: Option<u64>) -> Value {
        json!({"released": number.is_some_and(|number| self.lock().held.remove(&number).is_some())})
    }
}

fn refusal(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::RespondToModel(message.into())
}

/// Git and file work blocks.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, FunctionCallError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| refusal(error.to_string()))?.map_err(refusal)
}

pub(crate) struct FailedCheckHandler;

impl FailedCheckHandler {
    async fn run(invocation: &ToolInvocation) -> Result<Value, FunctionCallError> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return Err(refusal(function_arguments_required(NAME)));
        };
        let args: Arguments = parse_arguments(arguments)?;
        let leases = invocation.step_context.turn.extension_data.get_or_init(Leases::default);
        if matches!(args.operation, Operation::Release) {
            return Ok(leases.release(args.lease));
        }
        let session = &invocation.session;
        let run = failed_run(session, args.call_id.as_deref()).ok_or_else(|| refusal(NO_FAILED_CHECK))?;
        let Some(suspects) = run.suspects(session).await else { return Ok(json!({"reason": NO_PASS})) };
        match args.operation {
            Operation::Judge => {
                let copy = suspects.snapshots.copy_folder();
                Ok(json!({"result": rerun::judge(&run, copy, args.exit_code, args.output).await?}))
            }
            Operation::Plan => Ok(plan(&run, &suspects)),
            Operation::Originals => originals::read(&run, suspects).await,
            Operation::Prepare => {
                let home = invocation.step_context.turn.config.codex_home.to_path_buf();
                let lease = leases.held(args.lease)
                    .filter(|lease| lease.root() == suspects.snapshots.copy_folder())
                    .ok_or_else(|| refusal(NO_LEASE))?;
                rerun::prepare(&run, suspects, lease, home, args.paths).await
            }
            Operation::Release => Ok(leases.release(args.lease)),
            Operation::Lease => {
                let snapshots = suspects.snapshots.clone();
                let lease = blocking(move || snapshots.lease_copy()).await?;
                Ok(json!({"lease": leases.keep(lease)}))
            }
        }
    }
}

fn plan(run: &Run, suspects: &Arc<Suspects>) -> Value {
    let paths = |own: bool| suspects.files.iter().filter(|file| (file.author == Author::Own) == own)
        .map(|file| json!({"path": file.path, "change": file.change, "in_output": file.role != Role::Silent})).collect::<Vec<_>>();
    json!({
        "call_id": run.launch.call_id, "command": run.launch.command, "passed_at": suspects.passed_at,
        "can_rerun": run.launch.work.is_some(), "yours": paths(true), "others": paths(false),
        "unsettled": suspects.unsettled,
    })
}

impl ToolExecutor<ToolInvocation> for FailedCheckHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        let operation = JsonSchema {
            enum_values: Some(OPERATIONS.iter().map(|operation| json!(operation)).collect()),
            ..JsonSchema::string(Some(OPERATION_DESCRIPTION.into()))
        };
        ToolSpec::Function(ResponsesApiTool {
            name: NAME.into(),
            description: DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("operation".into(), operation),
                ("call_id".into(), JsonSchema::string(Some(CALL_ID_DESCRIPTION.into()))),
                ("paths".into(), JsonSchema::array(JsonSchema::string(None), Some(PATHS_DESCRIPTION.into()))),
                ("lease".into(), JsonSchema::integer(Some(LEASE_DESCRIPTION.into()))),
                ("exit_code".into(), JsonSchema::integer(Some(EXIT_CODE_DESCRIPTION.into()))),
                ("output".into(), JsonSchema::string(Some(OUTPUT_DESCRIPTION.into()))),
            ]), Some(vec!["operation".into()]), Some(false.into())),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { Ok(boxed_tool_output(JsonToolOutput::new(Self::run(&invocation).await?))) })
    }
}

impl CoreToolRuntime for FailedCheckHandler {
    /// It reads snapshots, and the one folder that it writes belongs to KD4.
    fn is_workspace_independent(&self) -> bool {
        true
    }
}
