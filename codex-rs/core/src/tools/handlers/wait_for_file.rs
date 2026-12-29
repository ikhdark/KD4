//! Waits until a local path exists or is absent.

use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_file_system::ExecutorFileSystem;
use codex_file_watcher::WaitOutcome;
use codex_file_watcher::WatchPath;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::environment_required;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const WAIT_FOR_FILE_TIMEOUT_DESCRIPTION: &str =
    "Total wait budget in milliseconds, including environment startup and registration; default 30000, maximum 300000. Nested Code Mode deadlines may shorten it.";
const WAIT_FOR_FILE_DESCRIPTION: &str =
    "Wait until a local file or directory exists or is absent, without polling or shell sleeps, using the shared filesystem watcher. Notifications, duplicates and overflow only trigger state checks; they never establish success. Returns status matched, timed_out, deadline_exceeded or cancelled, plus elapsed_ms. A timeout whose latest check was still failing transiently (e.g. a sharing/lock violation or concurrent patch capture) also returns that error as last_probe_error. Timeouts/cancellation do not prove the condition. The observed state can change after return.";
const WAIT_FOR_FILE_PATH_DESCRIPTION: &str =
    "Path, absolute or relative to cwd.";
const WAIT_FOR_FILE_CONDITION_DESCRIPTION: &str = "Requested state of the path.";
const MAX_TIMEOUT_MS: u64 = 300_000;
const BUSY_RECHECK_INITIAL: Duration = Duration::from_millis(25);
const BUSY_RECHECK_MAX: Duration = Duration::from_millis(500);

pub(crate) struct WaitForFileHandler;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Condition {
    Exists,
    Absent,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitStatus {
    Matched,
    Cancelled,
    DeadlineExceeded,
    TimedOut,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: String,
    condition: Condition,
    timeout_ms: Option<u64>,
}

/// Windows sharing/lock violations: another handle excludes this read.
pub(super) fn sharing_violation(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(32 | 33))
}

// Busy states hide the path's state without describing it: native patch
// capture and Windows sharing/lock violations.
fn transient(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy)
        || sharing_violation(error)
}

// Releasing a busy state may produce no notification, so recheck on a bounded
// backoff. The caller's absolute deadline and cancellation bound every attempt,
// so `last_busy` keeps an unresolved busy error for a timeout to report.
async fn observe(
    filesystem: &dyn ExecutorFileSystem,
    path: &PathUri,
    last_busy: &Mutex<Option<String>>,
) -> io::Result<Condition> {
    let mut delay = BUSY_RECHECK_INITIAL;
    loop {
        let probe = match filesystem.get_metadata(path).await {
            Ok(_) => Ok(Condition::Exists),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Condition::Absent),
            Err(error) => Err(error),
        };
        match probe {
            Err(error) if transient(&error) => {
                *last_busy.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.to_string());
            }
            result => {
                *last_busy.lock().unwrap_or_else(PoisonError::into_inner) = None;
                return result;
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(BUSY_RECHECK_MAX);
    }
}

impl ToolExecutor<ToolInvocation> for WaitForFileHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("wait_for_file")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let condition = JsonSchema {
            enum_values: Some(vec![json!(Condition::Exists), json!(Condition::Absent)]),
            ..JsonSchema::string(Some(WAIT_FOR_FILE_CONDITION_DESCRIPTION.into()))
        };
        let timeout = JsonSchema {
            minimum: Some(1.into()),
            maximum: Some(MAX_TIMEOUT_MS.into()),
            ..JsonSchema::integer(Some(WAIT_FOR_FILE_TIMEOUT_DESCRIPTION.into()))
        };
        ToolSpec::Function(ResponsesApiTool {
            name: "wait_for_file".into(),
            description: WAIT_FOR_FILE_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("path".into(), JsonSchema::string(Some(WAIT_FOR_FILE_PATH_DESCRIPTION.into()))),
                ("condition".into(), condition),
                ("timeout_ms".into(), timeout),
            ]), Some(vec!["path".into(), "condition".into()]), Some(false.into())),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let waited = async move {
            let error = |message: String| FunctionCallError::RespondToModel(message);
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(error(function_arguments_required("inspect_files/wait")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let timeout_ms = args.timeout_ms.unwrap_or(30_000);
            if !(1..=MAX_TIMEOUT_MS).contains(&timeout_ms) || args.path.is_empty() {
                return Err(error(format!(
                    "inspect_files/wait requires a nonempty path and timeout_ms from 1 to {MAX_TIMEOUT_MS}"
                )));
            }
            let started = Instant::now();
            let crate::unified_exec::BoundedWait { deadline, cut_by_caller } = crate::unified_exec::bounded_wait(
                started + Duration::from_millis(timeout_ms),
                invocation.source.nested_deadline(),
            );
            let last_busy = Mutex::new(None);
            let operation = async {
                let environment = wait_for_tool_environment(
                    &invocation.step_context.environments,
                    &invocation.cancellation_token,
                )
                .await?
                .ok_or_else(|| {
                    error(environment_required("inspect_files/wait"))
                })?;
                let filesystem = environment.environment.get_filesystem();
                let path = environment
                    .cwd()
                    .join(&args.path)
                    .map_err(|err| error(err.to_string()))?;
                let native = path.to_abs_path().map_err(|err| error(err.to_string()))?;
                codex_file_watcher::wait_until(
                    vec![WatchPath {
                        path: native.to_path_buf(),
                        recursive: false,
                    }],
                    deadline,
                    invocation.cancellation_token.cancelled(),
                    || async {
                        Ok(observe(filesystem.as_ref(), &path, &last_busy).await? == args.condition)
                    },
                )
                .await
                .map_err(|err| {
                    error(format!(
                        "unable to wait for {}: {err}",
                        path.inferred_native_path_string()
                    ))
                })
            };
            let outcome = tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => WaitOutcome::Cancelled,
                _ = tokio::time::sleep_until(deadline) => WaitOutcome::TimedOut,
                result = operation => result?,
            };
            let outcome = if invocation.cancellation_token.is_cancelled() {
                WaitOutcome::Cancelled
            } else if Instant::now() >= deadline {
                WaitOutcome::TimedOut
            } else {
                outcome
            };
            let status = match outcome {
                WaitOutcome::Satisfied => WaitStatus::Matched,
                WaitOutcome::Cancelled => WaitStatus::Cancelled,
                WaitOutcome::TimedOut if cut_by_caller => WaitStatus::DeadlineExceeded,
                WaitOutcome::TimedOut => WaitStatus::TimedOut,
            };
            let mut value = json!({
                "path": args.path,
                "status": status,
                "elapsed_ms": started.elapsed().as_millis(),
            });
            // A bare expiry would hide why the latest check never resolved.
            let last_probe_error = last_busy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if outcome == WaitOutcome::TimedOut
                && let Some(message) = last_probe_error
            {
                value["last_probe_error"] = json!(message);
            }
            Ok(boxed_tool_output(JsonToolOutput::new(value)))
        };
        // Watching and probing only observe the path; expiry and cancellation
        // are results, not errors. A failure leaves no effects.
        Box::pin(async move {
            waited
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for WaitForFileHandler {
    fn waits_for_workspace_changes(&self, _payload: &ToolPayload) -> bool {
        // The watcher performs independent, non-atomic probes.
        // Producers must remain able to change the state being awaited.
        true
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
