pub(crate) mod code_mode;
pub(crate) mod command_execution;
pub(crate) use codex_tool_artifacts as command_output_artifact;
pub(crate) mod context;
pub(crate) mod events;
pub(crate) use codex_tool_artifacts::exact_reuse;
pub(crate) mod exposure;
pub(crate) mod handlers;
pub(crate) mod hook_names;
pub(crate) mod lifecycle;
pub(crate) mod operation_history;
pub(crate) mod orchestrator;
pub(crate) mod parallel;
pub(crate) mod registry;
pub(crate) mod router;
pub(crate) mod runtimes;
pub(crate) mod sandboxing;
pub(crate) use codex_command_analysis::shell_output_summary;
pub(crate) mod reruns;
pub(crate) mod source_changes;
pub(crate) mod source_path_repair;
pub(crate) mod spec_plan;
pub(crate) use codex_turn_timing::tool_dispatch_trace;

use std::borrow::Cow;

pub(crate) use codex_command_analysis::run_blocking_command_analysis;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_tools::ToolName;
use codex_utils_output_truncation::OutputLimitResolution;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::approx_token_count_exceeds;
use codex_utils_output_truncation::formatted_truncate_text_with_output_limit;
use codex_utils_output_truncation::resolve_output_limits;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
use codex_utils_output_truncation::truncate_text_with_output_limit;
pub use router::ToolRouter;
use shell_output_summary::ShellOutputSummaryOptions;
use shell_output_summary::summarize_shell_output_with_source;

pub(crate) const EXEC_COMMAND_TOOL_NAME: &str = "exec_command";

/// Legacy boundaries such as hook payloads, telemetry tags, and Responses tool
/// names still require a single flattened string. Keep comparisons and sorting
/// on `ToolName` itself; use this only when crossing those boundaries.
pub(crate) fn flat_tool_name(tool_name: &ToolName) -> Cow<'_, str> {
    match tool_name.namespace.as_deref() {
        Some(namespace) => {
            let mut name = String::with_capacity(namespace.len() + tool_name.name.len());
            name.push_str(namespace);
            name.push_str(&tool_name.name);
            Cow::Owned(name)
        }
        None => Cow::Borrowed(tool_name.name.as_str()),
    }
}

pub(crate) fn project_exec_output_for_model_with_budget(
    exec_output: &ExecToolCallOutput,
    truncation_policy: TruncationPolicy,
    requested_limit: Option<usize>,
    command_text: Option<&str>,
) -> FormattedExecOutput {
    let duration_seconds = ((exec_output.duration.as_secs_f32()) * 10.0).round() / 10.0;
    let envelope_header = format!(
        "Exit code: {}\nWall time: {duration_seconds} seconds\nOutput:\n",
        exec_output.exit_code
    );
    let (content, limits, summarized) = exec_output_content(
        exec_output, truncation_policy, requested_limit, command_text, approx_token_count(&envelope_header),
    );
    let truncated = truncate_text_with_output_limit(&content, limits);
    let total_lines = content.lines().count();

    let mut sections = vec![
        format!("Exit code: {}", exec_output.exit_code),
        format!("Wall time: {duration_seconds} seconds"),
    ];
    if truncated.was_truncated {
        sections.push(format!("Total output lines: {total_lines}"));
    }
    sections.push("Output:".to_string());
    sections.push(truncated.text);

    let rendered = sections.join("\n");
    let text = truncate_text_to_token_ceiling(&rendered, limits.applied_limit);
    FormattedExecOutput {
        reduced: summarized || truncated.was_truncated || text != rendered,
        text,
    }
}

pub fn format_exec_output_str(
    exec_output: &ExecToolCallOutput,
    truncation_policy: TruncationPolicy,
) -> String {
    project_exec_output_text(exec_output, truncation_policy).text
}

pub(crate) struct FormattedExecOutput {
    pub(crate) text: String,
    pub(crate) reduced: bool,
}

pub(crate) fn project_exec_output_text(
    exec_output: &ExecToolCallOutput,
    truncation_policy: TruncationPolicy,
) -> FormattedExecOutput {
    project_exec_output_text_with_budget(
        exec_output,
        truncation_policy,
        /*requested_limit*/ None,
        /*command_text*/ None,
    )
}

pub(crate) fn project_exec_output_text_with_budget(
    exec_output: &ExecToolCallOutput,
    truncation_policy: TruncationPolicy,
    requested_limit: Option<usize>,
    command_text: Option<&str>,
) -> FormattedExecOutput {
    let (content, limits, summarized) = exec_output_content(
        exec_output, truncation_policy, requested_limit, command_text, /*reserved_tokens*/ 0,
    );
    let truncated = formatted_truncate_text_with_output_limit(&content, limits);
    FormattedExecOutput {
        reduced: summarized || truncated.was_truncated,
        text: truncated.text,
    }
}

// Both projections choose the same source and summary. Only the model envelope
// reserves header space, and each caller retains its own final truncation.
fn exec_output_content<'a>(
    exec_output: &'a ExecToolCallOutput,
    truncation_policy: TruncationPolicy,
    requested_limit: Option<usize>,
    command_text: Option<&str>,
    reserved_tokens: usize,
) -> (Cow<'a, str>, OutputLimitResolution, bool) {
    let raw_content = build_content_with_timeout(exec_output);
    let limits = resolve_output_limits(
        requested_limit,
        OutputOutcome::from_exit_status(Some(exec_output.exit_code), exec_output.timed_out),
        command_text,
        &raw_content,
        truncation_policy.token_budget(),
    );
    let content_limit = limits.applied_limit.saturating_sub(reserved_tokens);
    let summarized = approx_token_count_exceeds(&raw_content, content_limit)
        .then(|| {
            summarize_shell_output_with_source(
                &exec_output.aggregated_output.text,
                exec_output.exit_code,
                exec_output.timed_out,
                ShellOutputSummaryOptions {
                    enabled: true,
                    applied_token_limit: Some(content_limit),
                    command_text,
                },
                complete_exec_output_streams(exec_output),
            )
        })
        .flatten();
    match summarized {
        Some(summary) => (
            with_timeout_notice(exec_output, Cow::Owned(summary.text), summary.is_structured),
            limits,
            true,
        ),
        None => (raw_content, limits, false),
    }
}

fn complete_exec_output_streams(output: &ExecToolCallOutput) -> Option<(&str, &str)> {
    let streams = [&output.stdout, &output.stderr, &output.aggregated_output];
    (streams
        .iter()
        .all(|stream| !stream.truncated && stream.truncated_after_lines.is_none())
        && output
            .stdout
            .text
            .len()
            .checked_add(output.stderr.text.len())
            == Some(output.aggregated_output.text.len()))
    .then_some((output.stdout.text.as_str(), output.stderr.text.as_str()))
}

fn with_timeout_notice<'a>(
    exec_output: &ExecToolCallOutput,
    text: Cow<'a, str>,
    is_structured: bool,
) -> Cow<'a, str> {
    // Compiler JSON carries its own timed_out field and must remain parseable.
    if exec_output.timed_out && !is_structured {
        Cow::Owned(format!("command timed out after {} milliseconds\n{text}", exec_output.duration.as_millis()))
    } else {
        text
    }
}

fn build_content_with_timeout(exec_output: &ExecToolCallOutput) -> Cow<'_, str> {
    with_timeout_notice(exec_output, Cow::Borrowed(&exec_output.aggregated_output.text), false)
}
