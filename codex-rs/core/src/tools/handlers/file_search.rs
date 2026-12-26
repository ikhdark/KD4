//! Fixed read-only ripgrep operation. Unlike exec_command, this contract cannot
//! select a program, shell, environment overrides, preprocessors or write flags.
use std::collections::BTreeMap;
use std::time::Duration;

use codex_code_mode::command_outcome::ExecutionState;
use codex_tools::{JsonSchema, JsonToolOutput, ResponsesApiTool, ToolName, ToolSpec};
use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use codex_utils_pty::environment_receipt::SearchRoot;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::{ToolInvocation, ToolPayload, boxed_tool_output};
use crate::tools::handlers::{parse_arguments, wait_for_tool_environment};
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::{CoreToolRuntime, ToolExecutor};

mod arguments;
mod capture;
mod launch_proof;

use arguments::Arguments;
pub(crate) use launch_proof::cancelled_before_launch;
use capture::CaptureFailure;
use capture::retain_search_streams;
use launch_proof::SearchLaunch;

const FILE_SEARCH_COUNT_STATS_DESCRIPTION: &str =
    "Count mode only: append ripgrep's final traversal statistics.";
const FILE_SEARCH_MAX_COUNT_DESCRIPTION: &str =
    "JSON mode only: 1..1001 matching lines per file, including any caller lookahead.";
const FILE_SEARCH_DESCRIPTION: &str =
    "Read-only search backend for search_files. Prefer that helper for parsed counts, coverage, hydration and pagination. Fixed ripgrep argv: nonempty paths, 1-64 patterns (none for inventory), and ordered globs; original helper path/glob cardinality is preserved. No shell, caller-selected executable, preprocessing, config file, or write options. Returns exact stdout/stderr and exit_code (0 matches, 1 no match, 2 partial/error), not a command handle. Requires bundled ripgrep and a local full-disk-read environment. Capture is bounded to 8 MiB per stream and 60 seconds; overflow, invalid UTF-8, cancellation and unsupported environments fail explicitly, never as complete search coverage. Does not grant worker command execution.";
const FILE_SEARCH_ENVIRONMENT_RECEIPT_DESCRIPTION: &str =
    "Actual execution environment and resolution of the requested search roots.";
const FILE_SEARCH_NEEDS_FULL_DISK_READ: &str =
    "file_search requires local full-disk read access; use read_file search selectors for known files";
const FILE_SEARCH_OVER_CAPTURE: &str = "file search exceeded exact capture";
const FILE_SEARCH_INVALID_UTF8: &str =
    "file search captured both streams, but did not produce valid UTF-8 text; search coverage is unverified";
const INSPECT_RETAINED_SEARCH_BYTES: &str = concat!(
    "For needed retained bytes, pass details.captures[].recovery.arguments to read_tool_output when present. ",
    "For further bytes, use the same capture's artifact_id and bytes selectors within captured_bytes. Retained bytes alone do not establish complete search coverage. ",
    "For further authorized acquisition, partition the original scope into bounded path/glob searches preserving matching and path eligibility. ",
    "Keep the original output requirements and track uncovered scope. Do not automatically replay this search.",
);
const FILE_SEARCH_PATTERN_REPAIR: &str =
    "Pattern rejected before matching. Correct Rust regex syntax without changing the matching rules or search scope. For rules that require unsupported lookaround or backreferences, use an authorized read-only search workflow that evaluates those same rules over the original scope.";

fn bundled_ripgrep_unavailable(error: impl std::fmt::Display) -> String {
    format!(
        "file_search requires ripgrep bundled with this Windows installation ({error}); use read_file search selectors for known files"
    )
}

fn file_search_prefix_recovery(reason: impl std::fmt::Display) -> String {
    format!("{reason}; search coverage is incomplete. See details.captures for retained-prefix availability.")
}

pub(crate) struct FileSearchHandler;

pub(crate) const FILE_SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;
const TIMEOUT_REASON: &str = "file search timed out";
const SEARCH_BACKEND: &str = "native_file_search";

impl FileSearchHandler {
    // Admission and dispatch must agree. Only a local publisher build pins a
    // flat bundle helper. Never trust PATH, a runtime variable or a loose receipt.
    pub(crate) fn bundled_rg() -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
        codex_install_context::InstallContext::current().open_bundled_rg()
    }
}

impl ToolExecutor<ToolInvocation> for FileSearchHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("file_search")
    }
    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let strings = || JsonSchema::array(JsonSchema::string(None), None);
        let mut properties = BTreeMap::from([
            ("paths".into(), JsonSchema { min_items: Some(1), ..strings() }),
            ("patterns".into(), JsonSchema { max_items: Some(64), ..strings() }),
            ("globs".into(), strings()),
            ("count_stats".into(), JsonSchema::boolean(Some(
                FILE_SEARCH_COUNT_STATS_DESCRIPTION.into(),
            ))),
            ("max_count".into(), JsonSchema {
                minimum: Some(1.into()),
                maximum: Some(1001.into()),
                ..JsonSchema::integer(Some(FILE_SEARCH_MAX_COUNT_DESCRIPTION.into()))
            }.allow_null()),
        ]);
        for name in [
            "fixed",
            "ignore_case",
            "ascii_case",
            "hidden",
            "no_ignore",
            "inventory",
            "json",
        ] {
            properties.insert(name.into(), JsonSchema::boolean(None));
        }
        ToolSpec::Function(ResponsesApiTool {
            name: "file_search".into(),
            description: FILE_SEARCH_DESCRIPTION.into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["paths".into()]), Some(false.into())),
            output_schema: Some(json!({
                "oneOf":[{
                    "type":"object",
                    "properties":{
                        "exit_code":{"const":1}, "stdout":{"const":""}, "stderr":{"const":""},
                        "search_backend":{"const":SEARCH_BACKEND}, "streams_complete":{"const":true},
                        "execution_state":{"const":ExecutionState::NotStarted},
                        "empty_manifest_selection":{"const":true}
                    },
                    "required":["exit_code","stdout","stderr","search_backend","streams_complete","execution_state","empty_manifest_selection"],
                    "additionalProperties":false
                }, {
                "type":"object",
                "properties":{
                    "exit_code":{"type":"integer"},
                    "stdout":{"type":"string"},
                    "stderr":{"type":"string"},
                    "regex_rejected":{"const":true},
                    "repair":{"type":"string"},
                    "search_backend":{"const":SEARCH_BACKEND},
                    "streams_complete":{"const":true},
                    "execution_state":{"const":ExecutionState::Exited},
                    "process_exited":{"const":true},
                    "environment_receipt":{
                        "type":"object",
                        "description":FILE_SEARCH_ENVIRONMENT_RECEIPT_DESCRIPTION
                    }
                },
                "required":["exit_code","stdout","stderr","search_backend","streams_complete","execution_state","process_exited","environment_receipt"],
                "additionalProperties":false
                }]
            }).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            // Until ripgrep is launched nothing has run. Later failures may
            // follow a started process and keep unknown effects.
            let settled = super::read_tool_output::settled_recovery_failure;
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(settled(FunctionCallError::RespondToModel(function_arguments_required("file_search"))));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let fixture = codex_sandboxing::retrieval_fixture();
            let argv = args.argv(fixture).map_err(settled)?;
            let environment = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await;
            if invocation.cancellation_token.is_cancelled() {
                return Err(cancelled_before_launch(&invocation, /*handler_entered*/ true));
            }
            let environment = environment
                .map_err(settled)?
                .ok_or_else(|| {
                    settled(FunctionCallError::RespondToModel("file_search requires an environment".into()))
                })?;
            if fixture.is_none() && !invocation
                    .step_context
                    .turn
                    .file_system_sandbox_policy()
                    .has_full_disk_read_access()
            {
                return Err(settled(FunctionCallError::RespondToModel(FILE_SEARCH_NEEDS_FULL_DISK_READ.into())));
            }
            tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => return Err(cancelled_before_launch(&invocation, /*handler_entered*/ true)),
                () = crate::tools::parallel::wait_for_workspace_baseline() => {}
            }
            let cwd = environment
                .cwd()
                .to_abs_path()
                .map_err(|e| settled(FunctionCallError::RespondToModel(e.to_string())))?;
            if fixture.is_some_and(|fixture| cwd.as_path() != fixture.root()) {
                return Err(settled(FunctionCallError::RespondToModel(
                    "file_search requires the leased fixture working directory".into(),
                )));
            }
            if fixture.is_some() && argv.is_empty() {
                let output = JsonToolOutput::new(json!({
                    "exit_code": 1, "stdout": "", "stderr": "",
                    "search_backend": SEARCH_BACKEND, "streams_complete": true,
                    "execution_state": ExecutionState::NotStarted, "empty_manifest_selection": true
                }));
                crate::tools::context::ensure_exact_model_delivery(&output, &invocation)?;
                return Ok(boxed_tool_output(output));
            }
            let mut env = std::collections::HashMap::new();
            for (key, value) in std::env::vars_os() {
                if fixture.is_some() && !key.to_str().is_some_and(|name| name.eq_ignore_ascii_case("SystemRoot")) {
                    continue;
                }
                let key = key.into_string().map_err(|_| {
                    settled(FunctionCallError::RespondToModel(
                        "file_search cannot launch with a non-Unicode environment name".into(),
                    ))
                })?;
                if key == "RIPGREP_CONFIG_PATH"
                    || (cfg!(windows) && key.eq_ignore_ascii_case("RIPGREP_CONFIG_PATH"))
                {
                    continue;
                }
                let value = value.into_string().map_err(|_| {
                    settled(FunctionCallError::RespondToModel(
                        "file_search cannot launch with a non-Unicode environment value".into(),
                    ))
                })?;
                env.insert(key, value);
            }
            let (executable, _executable_lease) = Self::bundled_rg().map_err(|error| settled(
                FunctionCallError::RespondToModel(bundled_ripgrep_unavailable(&error)),
            ))?;
            let executable = executable.as_path().to_str().ok_or_else(|| settled(
                FunctionCallError::RespondToModel("bundled ripgrep path is not Unicode".into()),
            ))?;
            if invocation.cancellation_token.is_cancelled() {
                return Err(cancelled_before_launch(&invocation, /*handler_entered*/ true));
            }
            // Once the spawn future can be polled, cancellation cannot prove
            // that the process was never started.
            // Existing pipe owner contains descendants, drains exact split streams,
            // and retains failed cleanup custody on cancellation/drop. No new tasks
            // or locks outlive that owner, and no model-visible process is created.
            let mut process = codex_utils_pty::NativeLaunch {
                program: executable,
                args: &argv,
                cwd: fixture.map_or(cwd.as_path(), |fixture| fixture.root()),
                env: &env,
                arg0: &None,
                inherited_fds: &[],
                terminal: None,
                pipe_stdin: false,
            }.spawn()
            .await
            .map_err(|e| {
                let message = format!("file search launch failed: {e}");
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(codex_utils_pty::ManagedRootProcess::is_capacity_refusal)
                {
                    FunctionCallError::structured(ToolFailure::no_effects(
                        ToolFailureCode::RetryableFailure, message,
                    ))
                } else {
                    FunctionCallError::RespondToModel(message)
                }
            })?;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut capture_overflowed = false;
            let collect = async {
                let (mut out_open, mut err_open) = (true, true);
                while out_open || err_open {
                    let (packet, target, open) = tokio::select! {
                        packet = process.stdout_rx.recv(), if out_open => (packet, &mut stdout, &mut out_open),
                        packet = process.stderr_rx.recv(), if err_open => (packet, &mut stderr, &mut err_open),
                    };
                    if let Some(packet) = packet {
                        if target.len() + packet.len() > MAX_STREAM_BYTES {
                            let remaining = MAX_STREAM_BYTES - target.len();
                            target.extend_from_slice(&packet[..remaining]);
                            capture_overflowed = true;
                            return Err(FILE_SEARCH_OVER_CAPTURE.to_owned());
                        }
                        target.extend(packet);
                    } else {
                        *open = false;
                    }
                }
                let code = (&mut process.exit_rx).await.map_err(|e| e.to_string())?;
                if !process.session.output_capture().complete() {
                    return Err("file search producer did not certify both stream ends".to_owned());
                }
                Ok(code)
            };
            let result = tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => None,
                result = tokio::time::timeout(FILE_SEARCH_TIMEOUT, collect) => Some(result),
            };
            // Confirm custody settlement even after a successful root exit; a PATH
            // shim must not leave a descendant behind this read-only operation.
            // Job-tree termination waits for the tree to empty (up to seconds on
            // Windows); keep it and the handle's drop off the runtime worker.
            let session = process.session;
            let cleanup_error = tokio::task::spawn_blocking(move || session.terminate())
                .await
                .map_err(|error| format!("file search cleanup worker failed: {error}"))
                .and_then(|result| result.map_err(|error| error.to_string()))
                .err();
            let roots = args.paths.into_iter().map(|requested| {
                let (resolved, error) = match environment.cwd().join(&requested) {
                    Ok(path) => (Some(path.inferred_native_path_string()), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                SearchRoot { requested, resolved, error }
            }).collect::<Vec<_>>();
            let environment_receipt = json!({"roots":[{"environment":{
                "environment_id":environment.environment_id,
                "cwd":environment.cwd(),"search_roots":roots}}]});
            // Preserve the captured prefix without claiming full search coverage.
            // Overflow has its own recovery route even if cleanup also failed;
            // cancellation and empty streams otherwise keep their original errors.
            let cleanup_failure = |error: &str| format!("file search cleanup failed: {error}");
            let capture_failure = match (&cleanup_error, &result) {
                _ if capture_overflowed => Some((
                    CaptureFailure::ExactCaptureOverflow,
                    FILE_SEARCH_OVER_CAPTURE.to_owned(),
                )),
                (_, None) => None,
                _ if stdout.is_empty() && stderr.is_empty() => None,
                (Some(error), _) => Some((
                    CaptureFailure::CleanupFailed,
                    cleanup_failure(error),
                )),
                (None, Some(Err(_))) => Some((CaptureFailure::Timeout, TIMEOUT_REASON.to_owned())),
                (None, Some(Ok(Err(reason)))) => Some((CaptureFailure::CollectionFailed, reason.clone())),
                (None, Some(Ok(Ok(_)))) => None,
            };
            if let Some((capture_failure, reason)) = capture_failure {
                let code = match capture_failure {
                    CaptureFailure::Timeout => ToolFailureCode::TimedOut,
                    CaptureFailure::ExactCaptureOverflow
                    | CaptureFailure::CleanupFailed
                    | CaptureFailure::CollectionFailed
                    | CaptureFailure::InvalidTextEncoding => ToolFailureCode::Failed,
                };
                let native_exit = match &result {
                    Some(Ok(Ok(code))) => Some(*code),
                    _ => None,
                };
                let exact_capture = native_exit.is_some() && !capture_overflowed;
                let captures = retain_search_streams(&invocation, stdout, stderr, exact_capture).await;
                let mut failure = ToolFailure::new(
                    code,
                    file_search_prefix_recovery(&reason),
                );
                // Overflow settles the invocation, not the separate process-exit
                // fact. Other collection errors require confirmed tree cleanup.
                if capture_overflowed || cleanup_error.is_none() {
                    failure = failure.with_completed_execution();
                }
                failure.safe_next_actions = vec![INSPECT_RETAINED_SEARCH_BYTES.into()];
                let observed_exit = native_exit.is_some() || cleanup_error.is_none();
                failure.details = Some(json!({
                    "search_backend":SEARCH_BACKEND,
                    "capture_failure":capture_failure,
                    "streams_complete":exact_capture,
                    "exit_code":native_exit,
                    "execution_state":ExecutionState::observed(observed_exit, false),
                    "process_exited":observed_exit.then_some(true),
                    "cleanup_error":cleanup_error,
                    "environment_receipt":environment_receipt,
                    "coverage":{"complete":false,"lower_bound":true,"scope_exhausted":null,
                        "result_limit_hit":null,"read_errors":{"present":null},
                        "reasons":[if exact_capture {"cleanup_unconfirmed"} else {"exact_capture_incomplete"}]},
                    "delivery":{"complete":false,"truncated":!exact_capture,"exact_capture_complete":exact_capture},
                    "captures":captures,
                }));
                return Err(FunctionCallError::structured(failure));
            }
            if let Some(error) = cleanup_error {
                return Err(FunctionCallError::RespondToModel(cleanup_failure(&error)));
            }
            let Some(result) = result else {
                let mut failure = ToolFailure::new(
                    ToolFailureCode::Cancelled,
                    "file search cancelled after launch",
                );
                failure.details = Some(json!({
                    "call_id": invocation.call_id,
                    "file_search_launch": SearchLaunch::Launched,
                    "handler_entered": true,
                }));
                return Err(FunctionCallError::structured(failure));
            };
            let exit_code = result.unwrap_or_else(|_| Err(TIMEOUT_REASON.to_owned()))
                .map_err(FunctionCallError::RespondToModel)?;
            let (stdout, stderr) = match (String::from_utf8(stdout), String::from_utf8(stderr)) {
                (Ok(stdout), Ok(stderr)) => (stdout, stderr),
                (stdout, stderr) => {
                    let into_bytes = |text: Result<String, std::string::FromUtf8Error>| {
                        text.map_or_else(std::string::FromUtf8Error::into_bytes, String::into_bytes)
                    };
                    let captures = retain_search_streams(
                        &invocation, into_bytes(stdout), into_bytes(stderr), true,
                    ).await;
                    let mut failure = ToolFailure::new(ToolFailureCode::Failed, FILE_SEARCH_INVALID_UTF8)
                        .with_completed_execution();
                    failure.safe_next_actions = vec![INSPECT_RETAINED_SEARCH_BYTES.into()];
                    failure.details = Some(json!({
                        "search_backend":SEARCH_BACKEND,
                        "capture_failure":CaptureFailure::InvalidTextEncoding,
                        "streams_complete":true,"exit_code":exit_code,
                        "execution_state":ExecutionState::Exited,"process_exited":true,
                        "environment_receipt":environment_receipt,
                        "coverage":{"complete":false,"lower_bound":true,"scope_exhausted":null,
                            "result_limit_hit":null,"read_errors":{"present":null},
                            "reasons":["invalid_text_encoding"]},
                        "delivery":{"complete":false,"truncated":false,"exact_capture_complete":true},
                        "captures":captures,
                    }));
                    return Err(FunctionCallError::structured(failure));
                }
            };
            let regex_rejected = exit_code == 2 && stdout.is_empty()
                && stderr.trim_start().trim_start_matches("rg: ").starts_with("regex parse error:");
            let mut result = json!({"exit_code":exit_code,"stdout":stdout,"stderr":stderr,
                "search_backend":SEARCH_BACKEND,
                "streams_complete":true,"execution_state":ExecutionState::Exited,"process_exited":true,
                "environment_receipt":environment_receipt});
            if regex_rejected {
                result["regex_rejected"] = true.into();
                result["repair"] = FILE_SEARCH_PATTERN_REPAIR.into();
            }
            let output = JsonToolOutput::new(result);
            crate::tools::context::ensure_exact_model_delivery(&output, &invocation)?;
            Ok(boxed_tool_output(output))
        })
    }
}

impl CoreToolRuntime for FileSearchHandler {
    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::ProcessTermination
    }
}
