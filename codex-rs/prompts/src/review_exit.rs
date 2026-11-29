const SUCCESS_CONTEXT: &str = "User initiated a review task. Here's the full review output from reviewer model. The parent owns each finding's disposition under the original task: finish obtainable repairs and verification, and distinguish unverified behavior from verified fixes. The review verdict is not task completion.";
const INTERRUPTED_CONTEXT: &str = "User initiated a review task, but it produced no completed verdict (blocked, interrupted, failed, or invalid output). Resolve any reported blocker before re-initiating `/review` and waiting for it to complete.";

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

pub fn render_review_exit_interrupted() -> String {
    render_review_exit(INTERRUPTED_CONTEXT, "None.", "</user_action>\n\n")
}
