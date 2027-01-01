//! Owns the single End event published for a unified exec command.

use std::sync::Arc;

use codex_code_mode::command_outcome::CommandExit;
use codex_code_mode::command_outcome::CommandOutcome;
use codex_command_analysis::command_preflight::is_cargo_build;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_shell_command::bash::extract_bash_command;
use codex_shell_command::powershell::UTF8_OUTPUT_PREFIX;
use codex_shell_command::powershell::extract_powershell_command;
use codex_utils_path_uri::PathUri;
use codex_verification::intervention::TimedCommand;
use tokio::time::Duration;

use crate::session::BackgroundCommandAppendReceipt;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::tools::command_execution::EndAppendObservation;
use crate::tools::command_execution::EndPublication;
use crate::tools::command_execution::RetainedStreams;
use crate::tools::context::CommandExitEvidence;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::events::CommandEvents;
use crate::tools::events::CommandResult;
use crate::tools::events::ToolEventCtx;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::process_manager::BackgroundTerminalAppend;

#[allow(clippy::too_many_arguments)]
pub(super) async fn emit_process_terminal_event(
    process: &Arc<UnifiedExecProcess>,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    call_id: &str,
    command: &[String],
    cwd: &PathUri,
    process_id: u32,
    failure_message: Option<&str>,
    tty: bool,
    classified_search: bool,
    duration: Duration,
    source: &ToolCallSource,
    tracker: Option<&SharedTurnDiffTracker>,
    execution_id: &str,
    append: &BackgroundTerminalAppend,
) -> Result<EndPublication, String> {
    let publication = EndAppendObservation::default();
    let record_append = |receipt: BackgroundCommandAppendReceipt| {
        publication.record(&receipt);
        append.record(receipt);
    };
    emit_exec_end_for_unified_exec(
        Arc::clone(session_ref),
        Arc::clone(turn_ref),
        call_id.to_string(),
        command.to_vec(),
        cwd.clone(),
        process_id,
        process.as_ref(),
        tty,
        classified_search,
        failure_message.map(str::to_owned),
        duration,
        source.clone(),
        tracker.cloned(),
        Some(execution_id),
        &record_append,
    )
    .await;
    publication.settle()
}

/// Emit a unified exec completion using the process-owned output snapshot.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn emit_exec_end_for_unified_exec(
    session_ref: Arc<Session>,
    turn_ref: Arc<TurnContext>,
    call_id: String,
    command: Vec<String>,
    cwd: PathUri,
    process_id: u32,
    process: &UnifiedExecProcess,
    tty: bool,
    classified_search: bool,
    failure_cause: Option<String>,
    duration: Duration,
    source: ToolCallSource,
    tracker: Option<SharedTurnDiffTracker>,
    execution_id: Option<&str>,
    record_append: &(dyn Fn(BackgroundCommandAppendReceipt) + Sync),
) {
    // Public command lifetime uses the same process-owned host observations for
    // quick and background completion, not collection/drain/publication time.
    // Without a confirmed exit, keep the caller's interval, which is marked as such.
    let lifetime = process.observed_lifetime();
    let duration = lifetime.unwrap_or(duration);
    let shutdown_receipt = process.observe_shutdown(&session_ref, process_id);
    process.settle_shutdown().await;
    process.settle_search().await;
    let snapshot = process.snapshot_completion_output().await;
    let exit_code = process.exit_code();
    let process_exited = process.has_exited();
    // The delta relay can finish its grace window before the pipe reader reaches EOF.
    // Only the process-owned reader can attest that capture has drained.
    let output_drained = process.output_is_closed();
    let failure_cause = failure_cause.or_else(|| process.failure_message());
    let streams_are_exact = snapshot.streams_are_exact && !tty;
    let shutdown = process.shutdown_status();
    // One producer for direct and yielded commands. Polls, cached receipts and
    // unconfirmed termination must not create additional slow-command signals.
    if !tty && process_exited && shutdown.is_none() && let Some(elapsed) = lifetime {
        let script = extract_bash_command(&command).or_else(|| extract_powershell_command(&command))
            .map(|(_, script)| script.strip_prefix(UTF8_OUTPUT_PREFIX).unwrap_or(script));
        let wrote_program = exit_code == Some(0) && is_cargo_build(&command);
        turn_ref.interventions.observe_command(TimedCommand::new(
            process.launch_observed_at, elapsed, &command, script, wrote_program,
        ));
    }
    let failure = failure_cause.is_some();
    let eligible = process_exited && output_drained && !tty && !failure && shutdown.is_none();
    let evidence = CommandExitEvidence {
        code: exit_code,
        classified_search: classified_search && exit_code == Some(1) && process.search_missed(),
        snapshot: eligible.then_some(&snapshot),
    };
    let result = evidence.result(process.result_scope.get().map(Arc::as_ref));
    let facts = CommandOutcome {
        exit: evidence.classify(result),
        result,
        exited: process_exited,
        has_handle: false,
        drained: Some(output_drained),
        failure,
        shutdown,
        pending: false,
    };
    // A drained terminal result must not lose its recovery locator to a busy
    // artifact mutex or an unfinished EOF publication. Reuse the process owner's
    // bounded readiness wait; events that precede drain remain nonblocking.
    let raw_output_artifact = if output_drained {
        process.raw_output_artifact().await
    } else {
        process.try_raw_output_artifact()
    };
    let ledger = turn_ref.extension_data.get::<codex_verification::ledger::Ledger>();
    let expected_case = match (&source, &ledger) {
        (ToolCallSource::CodeMode { cell_id, .. }, Some(ledger)) => ledger.expected_case(cell_id, &call_id),
        _ => None,
    };
    // Capture wakes the workload owner, which can immediately request uncovered edits.
    // A case needs its complete native receipt, even when its exit was as expected.
    let changed = match &tracker {
        Some(tracker) => crate::tools::command_edits::ended(&session_ref, &turn_ref, tracker, &call_id).await,
        None => Vec::new(),
    };
    crate::tools::runs::ended(
        &session_ref,
        &call_id,
        &command,
        exit_code.filter(|_| process_exited && shutdown.is_none() && (expected_case.is_none()
            || (eligible && snapshot.stream_digests.is_some() && lifetime.is_some()))),
        expected_case,
        &snapshot.aggregated_output,
        changed,
    ).await;
    let has_result = eligible && expected_case.is_none();
    crate::tools::check_history::ended(
        &session_ref, &call_id, facts.validation_passed().filter(|_| has_result), exit_code, &snapshot.aggregated_output,
    ).await;
    crate::tools::source_graph::command_ended(
        &session_ref, &command, &cwd, exit_code.filter(|_| process_exited && shutdown.is_none()), &snapshot.aggregated_output,
    );
    let failed = eligible && expected_case.is_none() && exit_code.is_some_and(|code| code != 0);
    crate::tools::handlers::workspace::failed_on_others::ended(
        &session_ref, &call_id, failed.then_some(snapshot.aggregated_output.as_slice()),
    ).await;
    let observed = match &source {
        ToolCallSource::CodeMode { cell_id, .. } => ledger
            .is_some_and(|ledger| ledger.capture(cell_id, &call_id, process.launch_observed_at, || {
                if !eligible {
                    return Err("unsettled, interrupted or terminal capture unavailable".into());
                }
                let [out, err] = snapshot.stream_digests.ok_or("native stream digests unavailable")?;
                Ok(codex_verification::workload::Observation {
                    call_id: call_id.clone(),
                    exit_code: exit_code.ok_or("unknown exit")?,
                    elapsed_ms: lifetime.ok_or("unknown duration")?.as_secs_f64() * 1000.0,
                    cpu_time_ms: snapshot.process_resources.and_then(|r| r.cpu_time_ms),
                    peak_working_set_bytes: snapshot.process_resources.and_then(|r| r.peak_working_set_bytes),
                    stdout_sha256: hex::encode(out.sha256),
                    stderr_sha256: hex::encode(err.sha256),
                    stdout_bytes: out.bytes,
                    stderr_bytes: err.bytes,
                    stdout: streams_are_exact.then(|| snapshot.stdout.clone()),
                    artifact: crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
                        raw_output_artifact.as_ref(),
                    )["artifact_id"].as_str().map(str::to_owned),
                })
            })),
        _ => false,
    };
    if !observed && eligible && streams_are_exact && exit_code == Some(0) {
        turn_ref.interventions.inspect_report(&command, &snapshot.stdout);
    }
    crate::tools::reruns::finished(
        &session_ref,
        &turn_ref,
        &call_id,
        expected_case,
        exit_code.zip(lifetime).filter(|_| eligible && (expected_case.is_none() || observed)),
        &snapshot,
        || process.environment_receipt(),
    );
    let mut metadata = codex_protocol::items::CommandExecutionOutputMetadata {
        incarnation: Some(process.incarnation().to_string()),
        process_exited,
        output_drained,
        shutdown,
        aggregated_output_is_exact: snapshot.aggregated_output_is_exact,
        streams_are_exact,
        decoding_lossy: false,
        display_reduced: false,
        search_no_match: facts.exit == CommandExit::SearchMiss,
        outcome: facts.result.map(|result| result.as_str().to_owned()),
        failure_cause,
        // Preserve a readable partial command-log locator too. Recovery
        // still reports incomplete capture; the id is not a completeness claim.
        raw_output_artifact_id: raw_output_artifact
            .and_then(|artifact| artifact.model_projection().0)
            .map(|id| id.to_string()),
    };
    if let Some(parent) = execution_id {
        // The mixed log cannot authenticate the original stream routing.
        // Retain only the terminal owner's exact bounded separate snapshot.
        let exact_streams = if process_exited && output_drained && !tty && snapshot.output_closed {
            snapshot.stream_chunks(Some(&[
                0..snapshot.stdout.len() as u64,
                0..snapshot.stderr.len() as u64,
            ])).map(|streams| RetainedStreams::new(streams, || snapshot.transcript()))
        } else {
            None
        };
        // Storing native observations does not settle End publication. The
        // append callback updates that separate receipt before live dispatch.
        session_ref
            .services
            .command_execution
            .record_terminal_facts(
                (process_id, parent, process.session_capabilities(tty).incarnation),
                facts,
                shutdown_receipt,
                &metadata,
                exact_streams,
            )
            .await;
        if process_exited && output_drained {
            let outcome = SamplingToolOutcomeKind::from_control_success(facts.control_succeeded());
            let mut signal = serde_json::json!({"outcome": outcome.as_str()});
            if let Some(passed) = facts.validation_passed() {
                signal["collected_command_passed"] = passed.into();
            }
            crate::tools::context::attach_checks(
                &mut signal, snapshot.aggregated_output.as_slice(), process.checks(), exit_code, facts,
            );
            session_ref.services.command_execution.retain_terminal_validation_signal(
                process_id, parent, process.session_capabilities(tty).incarnation, signal).await;
        }
    }
    let display = snapshot.display_output();
    let raw = [&snapshot.aggregated_output, &snapshot.stdout, &snapshot.stderr];
    metadata.decoding_lossy = display.iter().zip(raw).any(|(bytes, raw)| {
        bytes.as_ref() != raw.as_slice() || std::str::from_utf8(bytes).is_err()
    });
    let [aggregated_output, stdout, stderr] =
        display.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    // The formatting helper requires a number. Never publish that sentinel as
    // process evidence: canonical items and their events are nullable.
    let output = ExecToolCallOutput {
        exit_code: exit_code.unwrap_or(-1),
        stdout: StreamOutput::new(stdout),
        stderr: StreamOutput::new(stderr),
        aggregated_output: StreamOutput::new(aggregated_output),
        duration,
        timed_out: false,
    };
    let projected =
        crate::tools::project_exec_output_for_model(&output, turn_ref.model_info.truncation_policy.into());
    metadata.display_reduced = projected.reduced;
    let mut formatted_output = projected.text;
    if exit_code.is_none() {
        formatted_output = formatted_output.replacen("Exit code: -1", "Exit code: unavailable", 1);
    }
    if let Some(failure) = &metadata.failure_cause {
        formatted_output = append_failure_message(formatted_output, failure);
    }
    if process_exited && let Some(trace) = process.take_cargo() {
        let (parent_call_id, cell_id, runtime_tool_call_id) = match &source {
            ToolCallSource::Direct => (None, None, None),
            ToolCallSource::CodeMode { cell_id, parent_call_id, runtime_tool_call_id, .. } =>
                (parent_call_id.as_deref(), Some(cell_id), Some(runtime_tool_call_id)),
        };
        session_ref.record_diagnostic("cargo_execution", serde_json::json!({
            "turn_id": turn_ref.sub_id, "call_id": call_id, "process_id": process_id.to_string(),
            "parent_call_id": parent_call_id, "cell_id": cell_id,
            "runtime_tool_call_id": runtime_tool_call_id,
            "exit_code": exit_code, "output_drained": output_drained,
            "process_us": process.observed_lifetime().map(|t| t.as_micros() as u64),
            "trace": trace,
        })).await;
    }
    CommandEvents {
        ctx: ToolEventCtx {
            session: session_ref.as_ref(),
            turn: turn_ref.as_ref(),
            call_id: &call_id,
            turn_diff_tracker: tracker.as_ref(),
        },
        source: &source,
        execution_id,
        environment: process.environment.get(),
        command: &command,
        cwd: &cwd,
        process_id,
    }
    .ended(CommandResult { output, exit_code, formatted_output, metadata: &metadata }, record_append)
    .await;
}

fn append_failure_message(mut output: String, message: &str) -> String {
    if output.is_empty() {
        return message.to_string();
    }
    output.push('\n');
    output.push_str(message);
    output
}
