//! Fixed read-only ripgrep operation. Unlike exec_command, this contract cannot
//! select a program, shell, environment overrides, preprocessors or write flags.
use std::collections::BTreeMap;
use std::time::Duration;

use codex_code_mode::command_outcome::ExecutionState;
use codex_tools::{JsonSchema, JsonToolOutput, ResponsesApiTool, SwitchNeed, ToolName, ToolSpec};
use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use codex_utils_pty::environment_receipt::SearchRoot;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::{ToolInvocation, ToolPayload, boxed_tool_output};
use crate::tools::handlers::code_graph;
use crate::tools::handlers::{parse_arguments, wait_for_tool_environment};
use crate::tools::handlers::environment_required;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::{CoreToolRuntime, ToolExecutor};

mod arguments;
mod capture;
mod projection;

use arguments::Arguments;
use capture::CaptureFailure;
use capture::retain_search_streams;

const FILE_SEARCH_COUNT_STATS_DESCRIPTION: &str =
    "Count mode only: append ripgrep's final traversal statistics.";
const FILE_SEARCH_MAX_COUNT_DESCRIPTION: &str =
    "JSON mode only: 1..1001 matching lines per file, including any caller lookahead.";
const FILE_SEARCH_PROJECTION_DESCRIPTION: &str = concat!(
    "Uncapped JSON only: replace stdout with match_records, a bounded JSONL projection. ",
    "Within each begin/end group, text matches are [line, byte offset, exact text, submatch count, first submatch or null for short previews]. ",
    "Other records remain verbatim. Check match_records_complete; streams_complete is false because raw stdout is not returned.",
);
const FILE_SEARCH_PREVIEW_DESCRIPTION: &str = concat!(
    "With project_matches and one pattern: of a long line return only the text around its first submatch, ",
    "with [byte offset of that text in the line, byte length of the line without its terminator] as a sixth field.",
);
const FILE_SEARCH_DESCRIPTION: &str = concat!(
    "Read-only search backend for search_files. Prefer that helper for parsed counts, coverage, hydration and pagination. ",
    "Fixed ripgrep argv: nonempty paths, 1-64 patterns (none for inventory), and ordered globs; original helper path/glob cardinality is preserved. ",
    "No shell, caller-selected executable, preprocessing, config file, or write options. ",
    "Returns exact stdout (or project_matches records), stderr and exit_code (0 matches, 1 no match, 2 partial/error), not a command handle. ",
    "Capture is bounded to 8 MiB per stream or projected output and per input record, and 60 seconds; overflow, invalid UTF-8 and cancellation fail explicitly, never as complete search coverage. ",
    "Does not grant worker command execution.",
);
const FILE_SEARCH_OVER_CAPTURE: &str = "file search exceeded exact capture";
const FILE_SEARCH_INVALID_UTF8: &str =
    "file search captured both streams, but did not produce valid UTF-8 text; search coverage is unverified";
const INSPECT_RETAINED_SEARCH_BYTES: &str =
    "details.captures[].recovery.arguments passed to read_tool_output gives the part that was kept; it does not cover the whole search.";
const SEARCH_BY_FOLDER: &str =
    "details.matching_lines counts the whole search by folder: search the folders that matter, or a narrower pattern. The same search would overflow again.";
const FILE_SEARCH_PATTERN_REPAIR: &str =
    "Pattern rejected before matching. Correct Rust regex syntax without changing the matching rules or search scope. For rules that require unsupported lookaround or backreferences, use an authorized read-only search workflow that evaluates those same rules over the original scope.";

fn bundled_ripgrep_unavailable(error: impl std::fmt::Display) -> String {
    format!(
        "inspect_files/search requires ripgrep bundled with this Windows installation ({error}); use read_file search selectors for known files"
    )
}

fn file_search_prefix_recovery(reason: impl std::fmt::Display) -> String {
    format!("{reason}; search coverage is incomplete. See details.captures for retained-prefix availability.")
}

pub(crate) struct FileSearchHandler;

pub(crate) const FILE_SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;
const TIMEOUT_REASON: &str = "file search timed out";
const CANCELLED_BEFORE_LAUNCH: &str = "file search cancelled before it started";
const CANCELLED_AFTER_LAUNCH: &str = "file search cancelled after launch";
const SEARCH_BACKEND: &str = "native_file_search";

// A fixed read-only search can finish without yielding complete results.
fn settled_search_failure(code: ToolFailureCode, reason: impl Into<String>) -> ToolFailure {
    if crate::tools::parallel::dispatch_hook_entered() {
        return ToolFailure::new(code, reason).with_completed_execution();
    }
    let mut failure = ToolFailure::no_effects(code, reason).with_completed_execution();
    failure.retry_safe = matches!(code, ToolFailureCode::TimedOut | ToolFailureCode::Cancelled);
    failure
}

fn capture_recovery(failure: &mut ToolFailure) {
    failure.safe_next_actions.push(INSPECT_RETAINED_SEARCH_BYTES.into());
}

const COUNT_LIMIT: Duration = Duration::from_secs(10);
const MAX_COUNTED_FOLDERS: usize = 32;

/// How many lines the whole search matches, for the folders with the most of them.
async fn matching_lines_by_folder(args: &Arguments, cwd: &std::path::Path) -> Option<serde_json::Value> {
    let argv = args.count_argv()?;
    let count = super::unified_exec::search_follow_up::search(&argv, cwd, 8 * 1024 * 1024);
    let (_, output) = tokio::time::timeout(COUNT_LIMIT, count).await.ok()??;
    let output = String::from_utf8_lossy(&output);
    let (mut folders, mut files, mut lines) = (std::collections::HashMap::<&str, u64>::new(), 0_u64, 0_u64);
    for row in output.lines() {
        let Some((path, count)) = row.split_once('\0') else { continue };
        let count = count.parse::<u64>().ok()?;
        // Two levels tell the parts of a workspace apart. A file there stands for itself.
        let path = path.strip_prefix("./").unwrap_or(path);
        let folder = path.match_indices('/').nth(1).map_or(path, |(end, _)| &path[..end]);
        *folders.entry(folder).or_default() += count;
        files += 1;
        lines += count;
    }
    let mut folders = folders.into_iter().collect::<Vec<_>>();
    folders.sort_by_key(|(folder, count)| (std::cmp::Reverse(*count), *folder));
    let omitted = folders.len().saturating_sub(MAX_COUNTED_FOLDERS);
    folders.truncate(MAX_COUNTED_FOLDERS);
    Some(json!({"files": files, "lines": lines, "folders": folders, "omitted_folders": omitted}))
}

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
            ("count_stats".into(), JsonSchema::switch(SwitchNeed::HostSet, Some(
                FILE_SEARCH_COUNT_STATS_DESCRIPTION.into(),
            ))),
            ("project_matches".into(), JsonSchema::switch(SwitchNeed::HostSet, Some(
                FILE_SEARCH_PROJECTION_DESCRIPTION.into(),
            ))),
            ("preview_matches".into(), JsonSchema::switch(SwitchNeed::HostSet, Some(
                FILE_SEARCH_PREVIEW_DESCRIPTION.into(),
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
            properties.insert(name.into(), JsonSchema::switch(SwitchNeed::HostSet, None));
        }
        ToolSpec::Function(ResponsesApiTool {
            name: "file_search".into(),
            description: FILE_SEARCH_DESCRIPTION.into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["paths".into()]), Some(false.into())),
            output_schema: Some(json!({
                "type":"object",
                "properties":{
                    "exit_code":{"type":"integer"},
                    "stdout":{"type":"string"},
                    "match_records":{"type":"string"},
                    "match_records_complete":{"const":true},
                    "stderr":{"type":"string"},
                    "regex_rejected":{"const":true},
                    "repair":{"type":"string"},
                    "search_backend":{"const":SEARCH_BACKEND},
                    "streams_complete":{"type":"boolean"},
                    "execution_state":{"const":ExecutionState::Exited},
                    "process_exited":{"const":true},
                    "environment_receipt":{"type":"object"}
                },
                "required":["exit_code","stderr","search_backend","streams_complete","execution_state","process_exited","environment_receipt"],
                "oneOf":[
                    {"required":["stdout"],"properties":{"streams_complete":{"const":true}}},
                    {"required":["match_records","match_records_complete"],"properties":{"streams_complete":{"const":false}}}
                ],
                "additionalProperties":false
            }).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            // Before launch there is no process to account for.
            let settled = super::read_tool_output::settled_recovery_failure;
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(settled(FunctionCallError::RespondToModel(function_arguments_required("inspect_files/search"))));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let argv = args.argv().map_err(settled)?;
            let environment = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await;
            if invocation.cancellation_token.is_cancelled() {
                return Err(FunctionCallError::cancelled_before_execution(CANCELLED_BEFORE_LAUNCH));
            }
            let environment = environment
                .map_err(settled)?
                .ok_or_else(|| {
                    settled(FunctionCallError::RespondToModel(environment_required("inspect_files/search")))
                })?;
            tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::cancelled_before_execution(CANCELLED_BEFORE_LAUNCH)),
                () = crate::tools::parallel::wait_for_workspace_baseline() => {}
            }
            let cwd = environment
                .cwd()
                .to_abs_path()
                .map_err(|e| settled(FunctionCallError::RespondToModel(e.to_string())))?;
            let mut env = std::collections::HashMap::new();
            for (key, value) in std::env::vars_os() {
                let key = key.into_string().map_err(|_| {
                    settled(FunctionCallError::RespondToModel(
                        "inspect_files/search cannot launch with a non-Unicode environment name".into(),
                    ))
                })?;
                if key.eq_ignore_ascii_case("RIPGREP_CONFIG_PATH") {
                    continue;
                }
                let value = value.into_string().map_err(|_| {
                    settled(FunctionCallError::RespondToModel(
                        "inspect_files/search cannot launch with a non-Unicode environment value".into(),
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
                return Err(FunctionCallError::cancelled_before_execution(CANCELLED_BEFORE_LAUNCH));
            }
            // Once the spawn future can be polled, cancellation cannot prove
            // that the process was never started.
            // Existing pipe owner contains descendants, drains exact split streams,
            // and retains failed cleanup custody on cancellation/drop. No new tasks
            // or locks outlive that owner, and no model-visible process is created.
            let mut process = codex_utils_pty::NativeLaunch {
                program: executable,
                args: &argv,
                cwd: cwd.as_path(),
                env: &env,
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
            let searched = cwd.as_path().join(args.paths.first().map_or(".", String::as_str));
            // Goes on behind this search when it is not ready in time.
            let declarations = tokio::spawn(code_graph::declarations(args.patterns.clone(), searched));
            let mut projection = args.project_matches.then(|| projection::Projection::new(args.preview_matches));
            let output_key = if args.project_matches { "match_records" } else { "stdout" };
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut capture_overflowed = false;
            let collect = async {
                let (mut out_open, mut err_open) = (true, true);
                while out_open || err_open {
                    let accepted = tokio::select! {
                        packet = process.stdout_rx.recv(), if out_open => match packet {
                            Some(packet) => match projection.as_mut() {
                                Some(project) => project.push(&packet, &mut stdout),
                                None => projection::append(&mut stdout, &packet),
                            },
                            None => {
                                out_open = false;
                                projection.as_ref().is_none_or(|project| project.finish(&mut stdout))
                            }
                        },
                        packet = process.stderr_rx.recv(), if err_open => match packet {
                            Some(packet) => projection::append(&mut stderr, &packet),
                            None => {
                                err_open = false;
                                true
                            }
                        },
                    };
                    if !accepted {
                        capture_overflowed = true;
                        return Err(FILE_SEARCH_OVER_CAPTURE.to_owned());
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
            let roots = args.paths.iter().cloned().map(|requested| {
                let (resolved, error) = match environment.cwd().join(&requested) {
                    Ok(path) => (Some(path.inferred_native_path_string()), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                SearchRoot { requested, resolved, error }
            }).collect::<Vec<_>>();
            let environment_receipt = json!({"roots":[{"environment":{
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
                let captures = retain_search_streams(&invocation, (output_key, stdout), stderr, exact_capture).await;
                let matching_lines = if capture_overflowed {
                    matching_lines_by_folder(&args, cwd.as_path()).await
                } else {
                    None
                };
                let message = file_search_prefix_recovery(&reason);
                let mut failure = if cleanup_error.is_none() {
                    settled_search_failure(code, message)
                } else {
                    // Overflow settles the capture, not the outstanding process cleanup.
                    let failure = ToolFailure::new(code, message);
                    if capture_overflowed { failure.with_completed_execution() } else { failure }
                };
                capture_recovery(&mut failure);
                if matching_lines.is_some() {
                    failure.safe_next_actions.insert(0, SEARCH_BY_FOLDER.into());
                }
                let observed_exit = native_exit.is_some() || cleanup_error.is_none();
                failure.details = Some(json!({
                    "search_backend":SEARCH_BACKEND,
                    "capture_failure":capture_failure,
                    "streams_complete":exact_capture && !args.project_matches,
                    "capture_kind":output_key,
                    "exit_code":native_exit,
                    "execution_state":ExecutionState::observed(observed_exit, false),
                    "process_exited":observed_exit.then_some(true),
                    "cleanup_error":cleanup_error,
                    "environment_receipt":environment_receipt,
                    "coverage":{"complete":false,"lower_bound":true,"scope_exhausted":null,
                        "result_limit_hit":null,"read_errors":{"present":null},
                        "reasons":[if exact_capture {"cleanup_unconfirmed"} else {"exact_capture_incomplete"}]},
                    "delivery":{"complete":false,"truncated":!exact_capture,
                        "exact_capture_complete":exact_capture && !args.project_matches},
                    "captures":captures,
                    "matching_lines":matching_lines,
                }));
                return Err(FunctionCallError::structured(failure));
            }
            if let Some(error) = cleanup_error {
                return Err(FunctionCallError::RespondToModel(cleanup_failure(&error)));
            }
            let exit_code = match result {
                None => Err(settled_search_failure(ToolFailureCode::Cancelled, CANCELLED_AFTER_LAUNCH)),
                Some(Err(_)) => Err(settled_search_failure(ToolFailureCode::TimedOut, TIMEOUT_REASON)),
                Some(Ok(result)) => result.map_err(|reason| settled_search_failure(ToolFailureCode::Failed, reason)),
            }.map_err(FunctionCallError::structured)?;
            let (stdout, stderr) = match (String::from_utf8(stdout), String::from_utf8(stderr)) {
                (Ok(stdout), Ok(stderr)) => (stdout, stderr),
                (stdout, stderr) => {
                    let into_bytes = |text: Result<String, std::string::FromUtf8Error>| {
                        text.map_or_else(std::string::FromUtf8Error::into_bytes, String::into_bytes)
                    };
                    let captures = retain_search_streams(
                        &invocation, (output_key, into_bytes(stdout)), into_bytes(stderr), true,
                    ).await;
                    let mut failure = settled_search_failure(ToolFailureCode::Failed, FILE_SEARCH_INVALID_UTF8);
                    capture_recovery(&mut failure);
                    failure.details = Some(json!({
                        "search_backend":SEARCH_BACKEND,
                        "capture_failure":CaptureFailure::InvalidTextEncoding,
                        "streams_complete":!args.project_matches,"capture_kind":output_key,"exit_code":exit_code,
                        "execution_state":ExecutionState::Exited,"process_exited":true,
                        "environment_receipt":environment_receipt,
                        "coverage":{"complete":false,"lower_bound":true,"scope_exhausted":null,
                            "result_limit_hit":null,"read_errors":{"present":null},
                            "reasons":["invalid_text_encoding"]},
                        "delivery":{"complete":false,"truncated":false,"exact_capture_complete":!args.project_matches},
                        "captures":captures,
                    }));
                    return Err(FunctionCallError::structured(failure));
                }
            };
            let regex_rejected = exit_code == 2 && stdout.is_empty()
                && stderr.trim_start().trim_start_matches("rg: ").starts_with("regex parse error:");
            let mut result = json!({"exit_code":exit_code,(output_key):stdout,"stderr":stderr,
                "search_backend":SEARCH_BACKEND,
                "streams_complete":!args.project_matches,"execution_state":ExecutionState::Exited,"process_exited":true,
                "environment_receipt":environment_receipt});
            if args.project_matches {
                result["match_records_complete"] = true.into();
            }
            if regex_rejected {
                result["regex_rejected"] = true.into();
                result["repair"] = FILE_SEARCH_PATTERN_REPAIR.into();
            } else if let Ok(Ok(Some(declarations))) =
                tokio::time::timeout(code_graph::DECLARATIONS_WAIT, declarations).await
            {
                result["repair"] = declarations.into();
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
