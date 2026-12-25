//! Helpers for truncating tool and exec output using [`TruncationPolicy`](codex_protocol::protocol::TruncationPolicy).

use codex_protocol::models::FunctionCallOutputContentItem;
pub use codex_utils_string::approx_bytes_for_tokens;
pub use codex_utils_string::approx_token_count;
pub use codex_utils_string::approx_token_count_exceeds;
pub use codex_utils_string::approx_tokens_from_byte_count;
use std::borrow::Cow;

mod diagnostics;
mod display;
mod tokenizer;

pub use diagnostics::PYTHON_TRACEBACK_HEADER;
pub use diagnostics::classify_diagnostic;
pub use diagnostics::looks_like_validation_command;
pub use display::DisplayedSourceSpans;
pub use display::LineMarkedTruncation;
pub use display::OMITTED_LINES_START;
pub use display::first_omitted_line_range;
pub use display::formatted_truncate_text_with_line_markers;
pub use display::formatted_truncate_text_with_output_limit;
pub use display::formatted_truncate_text_with_recovery;
use display::formatted_truncate_text_to_token_ceiling;
use display::truncate_over_budget_text;
pub use display::truncate_text_with_line_markers;
pub use tokenizer::OutputAttribution;
pub use tokenizer::SOURCE_LABEL_START;
pub use tokenizer::SearchRecord;
pub use tokenizer::SourceFrame;
pub use tokenizer::model_token_count;
pub use tokenizer::model_token_count_capped;
pub use tokenizer::truncate_model_text_at_lines_with_limits;
pub use tokenizer::truncate_model_text_at_lines_with_recovery;
pub use tokenizer::truncate_model_text_with_attribution;
pub use tokenizer::warm_model_tokenizer;

pub use codex_protocol::protocol::TruncationPolicy;

/// Conservative coherent-packet model-projection defaults. Formation happens before token
/// minimization, and explicit requests remain bounded by the caller-supplied
/// model hard limit.
///
/// Successful output carries the evidence a turn is built on. Repository
/// discovery routinely produces several hundred lines of it, so the success
/// budget matches the failure budget rather than sitting below it; a stack
/// trace is not worth more room than the search results that answer the task.
pub const DEFAULT_SUCCESS_OUTPUT_TOKENS: usize = 10_000;
pub const DEFAULT_FAILURE_OUTPUT_TOKENS: usize = 10_000;
/// Nested consumers apply their own ceiling independently.
pub const DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputOutcome {
    Success,
    Failure,
    TimedOut,
    Skipped,
}

/// Starts every notice that a producer dropped output it could not keep.
pub const OUTPUT_TRUNCATED_START: &str = "[output truncated";

/// Classification supplied by the producing tool before model projection.
///
/// A shared projector can choose a ceiling without inspecting rendered output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputDiagnosticClass {
    Normal,
    HighSignal,
}

impl OutputOutcome {
    pub fn from_exit_status(exit_code: Option<i32>, timed_out: bool) -> Self {
        if timed_out {
            Self::TimedOut
        } else if exit_code == Some(0) {
            Self::Success
        } else {
            Self::Failure
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimitResolution {
    pub requested_limit: Option<usize>,
    pub default_limit: usize,
    pub hard_limit: usize,
    pub applied_limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedTextOutput {
    pub text: String,
    pub was_truncated: bool,
}

pub fn adaptive_output_budget_description() -> String {
    // Naming three identical ceilings tells the model nothing.
    if DEFAULT_FAILURE_OUTPUT_TOKENS == DEFAULT_SUCCESS_OUTPUT_TOKENS
        && DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS == DEFAULT_SUCCESS_OUTPUT_TOKENS
    {
        return format!("Defaults to up to {DEFAULT_SUCCESS_OUTPUT_TOKENS} tokens");
    }
    format!(
        "Defaults to a coherent packet of up to {DEFAULT_SUCCESS_OUTPUT_TOKENS} tokens; \
         failure/timeout and high-signal diagnostics use up to \
         {DEFAULT_FAILURE_OUTPUT_TOKENS} and {DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS} tokens respectively"
    )
}

pub fn resolve_output_limits(
    requested_limit: Option<usize>,
    outcome: OutputOutcome,
    command_text: Option<&str>,
    output_text: &str,
    hard_limit: usize,
) -> OutputLimitResolution {
    let normal = resolve_projected_output_limits(
        requested_limit,
        outcome,
        OutputDiagnosticClass::Normal,
        hard_limit,
    );
    // Classification remains available to producers that actually consume it.
    // Here it matters only if it can change the reported default/ceiling.
    if normal.default_limit == DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS {
        normal
    } else {
        resolve_projected_output_limits(
            requested_limit, outcome, classify_diagnostic(command_text, output_text), hard_limit,
        )
    }
}

/// Resolves a model-visible projection using producer-supplied metadata.
///
/// This intentionally does not inspect output text. Text classification, if a
/// producer needs it, belongs at the producer boundary before rendering.
pub fn resolve_projected_output_limits(
    requested_limit: Option<usize>,
    outcome: OutputOutcome,
    diagnostic_class: OutputDiagnosticClass,
    hard_limit: usize,
) -> OutputLimitResolution {
    let default_limit = match diagnostic_class {
        OutputDiagnosticClass::HighSignal => DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS,
        OutputDiagnosticClass::Normal => match outcome {
            OutputOutcome::Success | OutputOutcome::Skipped => DEFAULT_SUCCESS_OUTPUT_TOKENS,
            OutputOutcome::Failure | OutputOutcome::TimedOut => DEFAULT_FAILURE_OUTPUT_TOKENS,
        },
    };

    OutputLimitResolution {
        requested_limit,
        default_limit,
        hard_limit,
        applied_limit: requested_limit.unwrap_or(default_limit).min(hard_limit),
    }
}

pub fn truncate_text_with_output_limit(
    content: &str,
    limits: OutputLimitResolution,
) -> TruncatedTextOutput {
    let text = truncate_text_to_token_ceiling_cow(content, limits.applied_limit);
    let was_truncated = matches!(text, Cow::Owned(_));
    TruncatedTextOutput {
        text: text.into_owned(),
        was_truncated,
    }
}

/// Truncates text while ensuring the returned value itself does not exceed the
/// requested approximate-token ceiling, including any truncation marker.
pub fn truncate_text_to_token_ceiling(content: &str, max_tokens: usize) -> String {
    truncate_text_to_token_ceiling_cow(content, max_tokens).into_owned()
}

fn truncate_text_to_token_ceiling_cow(content: &str, max_tokens: usize) -> Cow<'_, str> {
    if !approx_token_count_exceeds(content, max_tokens) {
        return Cow::Borrowed(content);
    }
    if max_tokens == 0 {
        return Cow::Owned(String::new());
    }
    Cow::Owned(truncate_over_budget_text(content, max_tokens))
}

fn truncation_warning(original_tokens: usize, total_lines: usize) -> String {
    format!(
        "Warning: truncated output (estimated original tokens: {original_tokens})\nTotal output lines: {total_lines}\n\n"
    )
}

pub fn formatted_truncate_text(content: &str, policy: TruncationPolicy) -> String {
    if let TruncationPolicy::Tokens(max_tokens) = policy {
        return formatted_truncate_text_to_token_ceiling(content, max_tokens, false, false)
            .0
            .text;
    }
    let budget = policy.byte_budget();
    if content.len() <= budget {
        return content.to_string();
    }
    if budget == 0 {
        return String::new();
    }
    let warning = truncation_warning(approx_token_count(content), content.lines().count());
    if warning.len() <= budget / 2 {
        let body = truncate_to_byte_ceiling(content, budget - warning.len());
        return warning + &body;
    }
    truncate_to_byte_ceiling(content, budget)
}

/// The public byte policy budgets source bytes, excluding its marker. Use a
/// separate helper for packets whose entire serialized text must fit.
fn truncate_to_byte_ceiling(content: &str, budget: usize) -> String {
    if content.len() <= budget {
        return content.to_owned();
    }
    let marker_bytes = format!("…{} chars truncated…", content.len()).len();
    if budget > marker_bytes {
        return truncate_text(content, TruncationPolicy::Bytes(budget - marker_bytes));
    }
    let marker = if budget >= "…".len() { "…" } else { "" };
    let retain = budget - marker.len();
    let head = content.floor_char_boundary(retain.div_ceil(2));
    let tail = content.ceil_char_boundary(content.len() - (retain - head));
    format!("{}{marker}{}", &content[..head], &content[tail..])
}

pub fn truncate_text(content: &str, policy: TruncationPolicy) -> String {
    policy.truncate_text(content)
}


/// Spend the text budget in source order, including any omission notice.
/// A zero budget emits no text. Non-text items keep their relative order.
pub fn truncate_function_output_items_with_policy(
    items: &[FunctionCallOutputContentItem],
    policy: TruncationPolicy,
) -> Vec<FunctionCallOutputContentItem> {
    let mut out = Vec::with_capacity(items.len());
    let (mut remaining, cost) = match policy {
        TruncationPolicy::Bytes(budget) => (budget, str::len as fn(&str) -> usize),
        TruncationPolicy::Tokens(budget) => (budget, approx_token_count as fn(&str) -> usize),
    };
    let mut exhausted = remaining == 0;
    let mut omitted = 0;

    for item in items {
        match item {
            FunctionCallOutputContentItem::InputText { text } => {
                if exhausted {
                    omitted += usize::from(!text.is_empty());
                    continue;
                }
                let text_cost = cost(text);
                if text_cost <= remaining {
                    remaining -= text_cost;
                    out.push(item.clone());
                    exhausted = remaining == 0;
                } else {
                    let snippet = match policy {
                        TruncationPolicy::Bytes(_) => truncate_to_byte_ceiling(text, remaining),
                        TruncationPolicy::Tokens(_) => {
                            truncate_text(text, TruncationPolicy::Tokens(remaining))
                        }
                    };
                    if snippet.is_empty() {
                        omitted += 1;
                    } else {
                        remaining -= cost(&snippet);
                        out.push(FunctionCallOutputContentItem::InputText { text: snippet });
                    }
                    exhausted = true;
                }
            }
            FunctionCallOutputContentItem::InputImage { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => out.push(item.clone()),
        }
    }

    if omitted > 0 {
        let notice = format!("[omitted {omitted} text items ...]");
        if cost(&notice) <= remaining {
            out.push(FunctionCallOutputContentItem::InputText { text: notice });
        }
    }

    out
}

pub fn approx_tokens_from_byte_count_i64(bytes: i64) -> i64 {
    if bytes <= 0 {
        return 0;
    }

    let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
    i64::try_from(approx_tokens_from_byte_count(bytes)).unwrap_or(i64::MAX)
}

