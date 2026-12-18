const SUCCESS_CONTEXT: &str = "The following assistant message contains the formatted review. The parent owns each finding's disposition under the original task: report only for a review-only request; otherwise finish authorized repairs and verification, and distinguish unverified behavior from verified fixes. The review verdict is not task completion.";

#[derive(Clone, Copy)]
pub enum IncompleteReviewStatus {
    Blocked,
    Failed,
    Invalid,
    Interrupted,
    Cancelled,
}

impl IncompleteReviewStatus {
    pub fn summary(self) -> &'static str {
        match self {
            Self::Blocked => "Review blocked",
            Self::Failed => "Review failed",
            Self::Invalid => "Review returned invalid output",
            Self::Interrupted => "Review interrupted",
            Self::Cancelled => "Review cancelled on request",
        }
    }
}

fn render_review_exit(context: &str, results: &str, closing: &str) -> String {
    // Reviewer output is raw text, not markup belonging to the user-action envelope.
    let results = codex_utils_string::xml_text(results);
    format!(
        "<user_action>\n  <context>{context}</context>\n  <action>review</action>\n  <results>\n  {results}\n  </results>\n{closing}"
    )
}

pub fn render_review_exit_success(results: &str) -> String {
    render_review_exit(SUCCESS_CONTEXT, results, "  </user_action>\n")
}

/// Legacy formatter for callers without a structured review outcome.
/// The review task uses `render_review_exit_incomplete` and records a recovery handoff.
pub fn render_review_exit_interrupted() -> String {
    const CONTEXT: &str = "User initiated a review task, but it produced no completed verdict (blocked, interrupted, failed, or invalid output). Resolve any reported blocker before re-initiating `/review` and waiting for it to complete.";
    render_review_exit(CONTEXT, "None.", "</user_action>\n\n")
}

pub fn render_review_exit_incomplete(status: IncompleteReviewStatus) -> String {
    let context = format!(
        "The user initiated a review task. {}; no completed verdict.",
        status.summary(),
    );
    render_review_exit(
        &context,
        "The following assistant message contains recovery information, not a verdict.",
        "</user_action>\n\n",
    )
}
