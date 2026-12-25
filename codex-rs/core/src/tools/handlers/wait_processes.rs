use std::collections::BTreeMap;
use std::collections::HashSet;
use std::time::Duration;

use codex_code_mode::command_outcome::{GroupWaitMode as Mode, GroupWaitStatus as WaitStatus};
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::time::Instant;

use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::MAX_UNIFIED_EXEC_PROCESSES;
use crate::unified_exec::ProcessEventFilter;
use crate::unified_exec::process_inventory::EventLifecycle;
use crate::unified_exec::process_inventory::ProcessWaitStatus;

const WAIT_PROCESSES_SESSION_ID_DESCRIPTION: &str =
    "Originating exec_command session_id, not an OS PID.";
const WAIT_PROCESSES_INCARNATION_DESCRIPTION: &str =
    "Creation identity from the originating session_capabilities.";
const WAIT_PROCESSES_DESCRIPTION: &str =
    "Observe process exit/failure for 1–64 distinct existing exec_command handles. mode any returns after the first settled outcome (including unavailable handles); all (default) waits for every outcome. Nonzero exits and stale/missing handles are independent outcomes, never fail-fast errors that erase siblings. timeout_ms is one total monotonic observation budget for the group, not per process; nested caller deadlines can shorten it. A synchronous history lookup already in progress may overrun the deadline, but late results are not accepted. After a timely any result, ready siblings are included only within the same deadline; unobserved siblings remain pending. Returns status completed, timed_out, deadline_exceeded or cancelled and ordered per-process outcomes (exited, failed, unavailable, pending, timed_out or cancelled). completed describes the wait, not command success; inspect each exit_code/succeeded. This tool never writes input, terminates processes, acknowledges/consumes output, or retires handles. Cancelling or dropping the wait closes only its subscriptions. Collect unread output afterward with ordinary manage_process/interact using each original handle.";
const WAIT_PROCESSES_PROCESSES_DESCRIPTION: &str =
    "Existing process handles in result order; duplicate session_id values are rejected.";
const WAIT_PROCESSES_MODE_DESCRIPTION: &str =
    "Wait for any or all independent outcomes; default all.";
const WAIT_PROCESSES_SUCCEEDED_DESCRIPTION: &str =
    "Owner verdict when available; an exit event alone is not a verdict.";

fn wait_processes_timeout_description(
    default_timeout_ms: impl std::fmt::Display,
    max_timeout_ms: impl std::fmt::Display,
) -> String {
    format!("Total group wait budget; default {default_timeout_ms}, maximum {max_timeout_ms} milliseconds.")
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProcessHandle {
    session_id: u32,
    incarnation: uuid::Uuid,
}

fn unresolved(status: WaitStatus) -> ProcessWaitStatus {
    match status {
        WaitStatus::Completed => ProcessWaitStatus::Pending,
        WaitStatus::Cancelled => ProcessWaitStatus::Cancelled,
        WaitStatus::TimedOut | WaitStatus::DeadlineExceeded => ProcessWaitStatus::TimedOut,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    processes: Vec<ProcessHandle>,
    #[serde(default)]
    mode: Mode,
    timeout_ms: Option<u64>,
}

pub(crate) struct WaitProcessesHandler {
    max_timeout_ms: u64,
}

impl WaitProcessesHandler {
    pub(crate) fn new(max_timeout_ms: u64) -> Self {
        Self { max_timeout_ms }
    }

    fn default_timeout_ms(&self) -> u64 {
        30_000_u64.min(self.max_timeout_ms)
    }
}

fn outcome(
    handle: ProcessHandle,
    result: Result<(EventLifecycle, Value), String>,
) -> (ProcessWaitStatus, Value) {
    let mut value = json!(handle);
    let status = match result {
        Ok((lifecycle, observation)) => {
            let status = lifecycle.wait_status();
            value["status"] = status.as_str().into();
            if lifecycle.exited {
                value["exit_code"] = json!(lifecycle.exit_code);
                // Exit-only evidence cannot classify an exceptional exit or
                // certify a clean shutdown. A retained verdict is joined below.
                value["succeeded"] = if lifecycle.failure.is_some() { json!(false) } else { Value::Null };
            }
            if let Some(message) = lifecycle.failure {
                value["error"] = json!(message);
            } else if lifecycle.history_expired {
                value["error"] = json!("process event history expired; exit status is unavailable");
            }
            value["observation"] = observation;
            status
        }
        Err(error) => {
            value["status"] = ProcessWaitStatus::Unavailable.as_str().into();
            value["error"] = json!(error);
            ProcessWaitStatus::Unavailable
        }
    };
    (status, value)
}

impl ToolExecutor<ToolInvocation> for WaitProcessesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("wait_processes")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let handle = JsonSchema::object(
            BTreeMap::from([
                (
                    "session_id".into(),
                    JsonSchema::integer(Some(WAIT_PROCESSES_SESSION_ID_DESCRIPTION.into())),
                ),
                (
                    "incarnation".into(),
                    JsonSchema::string(Some(WAIT_PROCESSES_INCARNATION_DESCRIPTION.into())),
                ),
            ]),
            Some(vec!["session_id".into(), "incarnation".into()]),
            Some(false.into()),
        );
        ToolSpec::Function(ResponsesApiTool {
            name: "wait_processes".into(),
            description: WAIT_PROCESSES_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("processes".into(), JsonSchema {
                    min_items: Some(1),
                    max_items: Some(MAX_UNIFIED_EXEC_PROCESSES as u64),
                    ..JsonSchema::array(handle, Some(WAIT_PROCESSES_PROCESSES_DESCRIPTION.into()))
                }),
                ("mode".into(), JsonSchema {
                    enum_values: Some(Mode::ALL.iter().map(|mode| json!(mode)).collect()),
                    ..JsonSchema::string(Some(WAIT_PROCESSES_MODE_DESCRIPTION.into()))
                }),
                ("timeout_ms".into(), JsonSchema {
                    minimum: Some(1.into()),
                    maximum: Some(self.max_timeout_ms.into()),
                    ..JsonSchema::integer(Some(wait_processes_timeout_description(self.default_timeout_ms(), self.max_timeout_ms)))
                }),
            ]), Some(vec!["processes".into()]), Some(false.into())),
            output_schema: Some(json!({
                "type": "object",
                "required": ["mode", "status", "elapsed_ms", "outcomes"],
                "properties": {
                    "mode": {"enum": Mode::ALL},
                    "status": {"enum": WaitStatus::ALL},
                    "elapsed_ms": {"type": "integer", "minimum": 0},
                    "outcomes": {"type": "array", "items": {
                        "type": "object",
                        "required": ["session_id", "incarnation", "status"],
                        "properties": {
                            "session_id": {"type": "integer"},
                            "incarnation": {"type": "string"},
                            "status": {"enum": ProcessWaitStatus::ALL},
                            "exit_code": {"type": ["integer", "null"]},
                            "succeeded": {"type": ["boolean", "null"], "description": WAIT_PROCESSES_SUCCEEDED_DESCRIPTION},
                            "error": {"type": ["string", "null"]}
                        }
                    }}
                }
            }).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let started = Instant::now();
            // Reject before creating any subscriptions; keep the decoder's
            // field diagnostics separate from accepted-but-invalid handles.
            let refuse = |message: String| {
                crate::tools::handlers::argument_refusal(message, "wait_processes_arguments")
            };
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(refuse(function_arguments_required("wait_processes")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let timeout_ms = args.timeout_ms.unwrap_or_else(|| self.default_timeout_ms());
            if args.processes.is_empty()
                || args.processes.len() > MAX_UNIFIED_EXEC_PROCESSES
                || !(1..=self.max_timeout_ms).contains(&timeout_ms)
            {
                return Err(refuse(format!(
                    "wait_processes requires 1–{MAX_UNIFIED_EXEC_PROCESSES} handles and timeout_ms from 1 to {}",
                    self.max_timeout_ms
                )));
            }
            let mut ids = HashSet::new();
            if args
                .processes
                .iter()
                .any(|handle| !ids.insert(handle.session_id))
            {
                return Err(refuse(
                    "wait_processes requires distinct session_id values; no subscriptions created".into(),
                ));
            }
            let crate::unified_exec::BoundedWait { deadline, cut_by_caller } = crate::unified_exec::bounded_wait(
                started + Duration::from_millis(timeout_ms),
                invocation.source.nested_deadline(),
            );
            let timeout_status = if cut_by_caller {
                WaitStatus::DeadlineExceeded
            } else {
                WaitStatus::TimedOut
            };
            let manager = &invocation.session.services.unified_exec_manager;
            let session = &invocation.session;
            let handles = args.processes.iter()
                .map(|handle| (handle.session_id, handle.incarnation))
                .collect();
            let durable_records = session.durable_process_records(&handles).shared();
            let filter = ProcessEventFilter::exit_only(timeout_ms);
            let mut pending = FuturesUnordered::new();
            for (index, handle) in args.processes.iter().copied().enumerate() {
                let filter = &filter;
                let durable_records = durable_records.clone();
                pending.push(async move {
                    let mut durable_error = None;
                    if manager.process_incarnation(handle.session_id).await.is_none() {
                        let receipt = match session.services.command_execution
                            .completed_process_result(handle.session_id, handle.incarnation).await
                        {
                            Some(receipt) => Some(receipt),
                            None => {
                                let lookup = match durable_records.await {
                                    Ok(Some(records)) => records.lookup(handle.session_id, handle.incarnation),
                                    Ok(None) => Ok(None),
                                    Err(cause) => Err(cause),
                                };
                                match lookup {
                                    Ok(receipt) => receipt,
                                    // Incomplete or unreadable history cannot prove
                                    // absence; keep the fallback observation.
                                    Err(cause) => {
                                        durable_error = Some(cause);
                                        None
                                    }
                                }
                            }
                        };
                        if let Some(receipt) = receipt {
                            let status = if receipt["process_exited"] == true {
                                ProcessWaitStatus::Exited
                            } else {
                                ProcessWaitStatus::Unavailable
                            };
                            return (index, status, json!({
                                "session_id": handle.session_id, "incarnation": handle.incarnation,
                                "status": status,
                                "exit_code": receipt["exit_code"], "succeeded": receipt["success"],
                                "error": receipt["error"], "completion_provenance": receipt["completion_provenance"],
                                "output_drained": receipt["output_drained"], "output_reference": receipt["output_reference"],
                            }));
                        }
                    }
                    let (status, mut value) = outcome(
                        handle,
                        manager
                            .filtered_process_events(
                                handle.session_id,
                                handle.incarnation,
                                filter,
                                Some(deadline),
                                None,
                            )
                            .await,
                    );
                    if status == ProcessWaitStatus::Exited {
                        let verdict = match manager.finished_success(handle.session_id, handle.incarnation).await {
                            Some(verdict) => Some(verdict),
                            None => session.services.command_execution
                                .observed_verdict(handle.session_id, handle.incarnation).await,
                        };
                        value["succeeded"] = json!(verdict);
                    }
                    if let Some(cause) = durable_error {
                        value["durable_evidence_error"] = json!(cause);
                    }
                    (index, status, value)
                });
            }
            // Reuse call-scoped observers, never consuming write_stdin/racing
            // collectors. No spawned task, interaction lock, or output cursor
            // acknowledgment survives cancellation or an early any return.
            let mut outcomes = vec![None; args.processes.len()];
            let status = loop {
                tokio::select! {
                    biased;
                    _ = invocation.cancellation_token.cancelled() => break WaitStatus::Cancelled,
                    _ = tokio::time::sleep_until(deadline) => break timeout_status,
                    next = pending.next() => {
                        // A ready poll can spend the remaining budget scanning
                        // cold history synchronously, without yielding to the timer.
                        if Instant::now() >= deadline {
                            break timeout_status;
                        }
                        let Some((index, observed, value)) = next else {
                            break WaitStatus::Completed;
                        };
                        outcomes[index] = Some(value);
                        if !observed.is_settled() {
                            break timeout_status;
                        }
                        if pending.is_empty() {
                            break WaitStatus::Completed;
                        }
                        if matches!(args.mode, Mode::Any) {
                            // Keep the timely winner and any timely ready siblings,
                            // but do not start another poll or accept a late result
                            // after the original group deadline.
                            while Instant::now() < deadline {
                                let Some(Some((index, _, value))) = pending.next().now_or_never() else {
                                    break;
                                };
                                if Instant::now() >= deadline {
                                    break;
                                }
                                outcomes[index] = Some(value);
                            }
                            break WaitStatus::Completed;
                        }
                    }
                }
            };
            drop(pending);
            let outcomes: Vec<Value> = args
                .processes
                .into_iter()
                .zip(outcomes)
                .map(|(handle, value)| {
                    value.unwrap_or_else(|| {
                        json!({
                            "session_id": handle.session_id,
                            "incarnation": handle.incarnation,
                            "status": unresolved(status),
                        })
                    })
                })
                .collect();
            let result = JsonToolOutput::new(json!({
                "mode": args.mode,
                "status": status,
                "elapsed_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "outcomes": outcomes,
            }));
            // A completed group (including an any winner) is an observation,
            // not command collection. Keep elapsed time out of repeat identity.
            let result = if status == WaitStatus::Completed {
                result.with_sampling_request_signal(json!({"settled_process_wait": outcomes}))
            } else {
                result
            };
            Ok(boxed_tool_output(result))
        })
    }
}

impl CoreToolRuntime for WaitProcessesHandler {
    fn is_workspace_independent(&self) -> bool {
        // A process can hold the workspace lease while this observer awaits exit.
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        // Let the handler return per-handle cancellation outcomes. This observer
        // deliberately does not own processes or request process cleanup.
        true
    }
}
