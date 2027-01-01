//! Observes owned process groups, or the builds and edits of all sessions in this checkout.

mod checkout_build;
mod checkout_edits;

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use codex_code_mode::CHECKOUT_EDITS_TIMEOUT_MS;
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
use crate::unified_exec::MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
use crate::unified_exec::MAX_UNIFIED_EXEC_PROCESSES;
use crate::unified_exec::ProcessEventFilter;
use crate::unified_exec::process_inventory::EventLifecycle;
use crate::unified_exec::process_inventory::ProcessWaitStatus;

const WAIT_PROCESSES_SESSION_ID_DESCRIPTION: &str =
    "Originating exec_command session_id, not an OS PID.";
const WAIT_PROCESSES_INCARNATION_DESCRIPTION: &str =
    "Creation identity from session_capabilities; filled in when omitted.";
const WAIT_PROCESSES_DESCRIPTION: &str =
    "Observe process exit/failure for 1–64 distinct existing exec_command handles. mode any returns after the first settled outcome (including unavailable handles); all (default) waits for every outcome. Nonzero exits and stale/missing handles are independent outcomes, never fail-fast errors that erase siblings. timeout_ms is one total monotonic observation budget for the group, not per process; nested caller deadlines can shorten it. A synchronous history lookup already in progress may overrun the deadline, but late results are not accepted. After a timely any result, ready siblings are included only within the same deadline; unobserved siblings remain pending. Returns status completed, timed_out, deadline_exceeded or cancelled and ordered per-process outcomes (exited, failed, unavailable, pending, timed_out or cancelled). completed describes the wait, not command success; inspect each exit_code/succeeded. This tool never writes input, terminates processes, acknowledges/consumes output, or retires handles. Cancelling or dropping the wait closes only its subscriptions. Collect unread output afterward with ordinary manage_process/interact using each original handle.";
const WAIT_PROCESSES_PROCESSES_DESCRIPTION: &str =
    "Existing process handles in result order; duplicate session_id values are rejected.";
const WAIT_PROCESSES_MODE_DESCRIPTION: &str =
    "Wait for any or all independent outcomes; default all.";
const WAIT_PROCESSES_SUCCEEDED_DESCRIPTION: &str =
    "Null for a stopped process, and for exit 1 of a search or comparison until its output is collected.";

fn wait_processes_timeout_description() -> String {
    format!("Total wait budget; default {DEFAULT_TIMEOUT_MS}, for checkout_edits {CHECKOUT_EDITS_TIMEOUT_MS}, maximum {MAX_BACKGROUND_TERMINAL_TIMEOUT_MS} milliseconds.")
}

#[derive(Clone, Copy, Serialize)]
struct ProcessHandle {
    session_id: u32,
    incarnation: uuid::Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestedProcess {
    session_id: u32,
    incarnation: Option<uuid::Uuid>,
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
    processes: Option<Vec<RequestedProcess>>,
    mode: Option<Mode>,
    checkout_build: Option<checkout_build::Request>,
    checkout_edits: Option<checkout_edits::Request>,
    paths: Option<Vec<PathBuf>>,
    timeout_ms: Option<u64>,
}

const CHECKOUT_EXCLUSIVE: &str =
    "checkout_build and checkout_edits cannot be combined with each other, processes or mode, and paths belongs to checkout_edits.";

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

pub(crate) struct WaitProcessesHandler;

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
                // The process owner's verdict of a plain exit is joined below.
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
            Some(vec!["session_id".into()]),
            Some(false.into()),
        );
        let timeout = JsonSchema {
            minimum: Some(1.into()),
            maximum: Some(MAX_BACKGROUND_TERMINAL_TIMEOUT_MS.into()),
            ..JsonSchema::integer(Some(wait_processes_timeout_description()))
        };
        ToolSpec::Function(ResponsesApiTool {
            name: "wait_processes".into(),
            description: format!(
                "{} {} {WAIT_PROCESSES_DESCRIPTION}", checkout_build::DESCRIPTION, checkout_edits::DESCRIPTION,
            ),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::one_of(vec![JsonSchema::object(BTreeMap::from([
                ("processes".into(), JsonSchema {
                    min_items: Some(1),
                    max_items: Some(MAX_UNIFIED_EXEC_PROCESSES as u64),
                    ..JsonSchema::array(handle, Some(WAIT_PROCESSES_PROCESSES_DESCRIPTION.into()))
                }),
                ("mode".into(), JsonSchema {
                    enum_values: Some(Mode::ALL.iter().map(|mode| json!(mode)).collect()),
                    ..JsonSchema::string(Some(WAIT_PROCESSES_MODE_DESCRIPTION.into()))
                }),
                ("timeout_ms".into(), timeout.clone()),
            ]), Some(vec!["processes".into()]), Some(false.into())),
                checkout_build::parameters(timeout.clone()),
                checkout_edits::parameters(timeout),
            ], None),
            output_schema: Some(json!({
                "type": "object",
                "required": ["status", "elapsed_ms"],
                "oneOf": [
                    {"required": ["mode", "outcomes"]},
                    {"required": ["checkout_build", "builds"]},
                    {"required": ["checkout_edits", "others"]}
                ],
                "properties": {
                    "mode": {"enum": Mode::ALL},
                    "checkout_build": {"enum": checkout_build::BuildStatus::ALL},
                    "builds": {"type": "array", "items": {"type": "object"}},
                    "checkout_edits": {"enum": checkout_edits::EditStatus::ALL},
                    "others": {"type": "array", "items": {"type": "object"}},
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
                return Err(refuse(function_arguments_required("manage_process/wait")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let default = if args.checkout_edits.is_some() { CHECKOUT_EDITS_TIMEOUT_MS } else { DEFAULT_TIMEOUT_MS };
            let timeout_ms = args.timeout_ms.unwrap_or(default);
            if !(1..=MAX_BACKGROUND_TERMINAL_TIMEOUT_MS).contains(&timeout_ms) {
                return Err(refuse(wait_processes_timeout_description()));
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
            let observes_processes = args.processes.is_some() || args.mode.is_some();
            let observes_builds = args.checkout_build.is_some();
            if (observes_builds && (observes_processes || args.checkout_edits.is_some()))
                || (args.checkout_edits.is_some() && observes_processes)
                || (args.paths.is_some() && args.checkout_edits.is_none())
            {
                return Err(refuse(CHECKOUT_EXCLUSIVE.into()));
            }
            if let Some(request) = args.checkout_build {
                return Ok(checkout_build::observe(
                    &invocation, request, started, deadline, timeout_status,
                ).await);
            }
            if let Some(request) = args.checkout_edits {
                return checkout_edits::observe(
                    &invocation, request, args.paths.unwrap_or_default(), started, deadline, timeout_status,
                ).await.map_err(refuse);
            }
            let requested = args.processes.unwrap_or_default();
            let mode = args.mode.unwrap_or_default();
            if requested.is_empty() || requested.len() > MAX_UNIFIED_EXEC_PROCESSES {
                return Err(refuse(format!(
                    "manage_process/wait requires 1–{MAX_UNIFIED_EXEC_PROCESSES} handles, checkout_build or checkout_edits"
                )));
            }
            let mut ids = HashSet::new();
            if requested.iter().any(|handle| !ids.insert(handle.session_id)) {
                return Err(refuse(
                    "manage_process/wait requires distinct session_id values; nothing was waited for".into(),
                ));
            }
            let manager = &invocation.session.services.unified_exec_manager;
            let session = &invocation.session;
            let mut processes = Vec::with_capacity(requested.len());
            for RequestedProcess { session_id, incarnation } in requested {
                let incarnation = match incarnation {
                    Some(incarnation) => Some(incarnation),
                    None => manager.receipt_incarnation(session_id).await,
                };
                let Some(incarnation) = incarnation else {
                    return Err(refuse(format!("no process with session_id {session_id} was started here; nothing was waited for")));
                };
                processes.push(ProcessHandle { session_id, incarnation });
            }
            let handles = processes.iter()
                .map(|handle| (handle.session_id, handle.incarnation))
                .collect();
            let durable_records = session.durable_process_records(&handles).shared();
            let filter = ProcessEventFilter::exit_only(timeout_ms);
            let mut pending = FuturesUnordered::new();
            for (index, handle) in processes.iter().copied().enumerate() {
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
                        let verdict = match manager.exit_success(handle.session_id, handle.incarnation).await {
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
            let mut outcomes = vec![None; processes.len()];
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
                        if matches!(mode, Mode::Any) {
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
            let outcomes: Vec<Value> = processes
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
                "mode": mode,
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
    fn only_observes(&self, _payload: &ToolPayload) -> bool {
        true
    }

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
