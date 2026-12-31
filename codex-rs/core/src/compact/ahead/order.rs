//! Recognize a refusal of the order left by an early checkpoint.

use std::sync::LazyLock;

use codex_protocol::error::CodexErr;
use regex_lite::Regex;

/// InvalidRequest also carries local validation, image and policy errors.
/// ProviderFailure includes transport and retry-owner stops. A specific code
/// must itself identify the order problem; never retry it based on its prose.
pub(super) fn refusal_reason(error: &CodexErr) -> Option<&str> {
    let message = match error {
        CodexErr::TerminalResponse { source, .. } => return refusal_reason(source),
        CodexErr::InvalidRequest(message) => message,
        CodexErr::ProviderFailure { code, message } => {
            match code.as_deref() {
                None | Some(
                    "invalid_request_error" | "invalid_request" | "invalid_input"
                    | "invalid_prompt" | "invalid_compaction",
                ) => {}
                Some(code) => return rejects_order(&code.replace('_', " ")).then_some(message),
            }
            message
        }
        _ => return None,
    };
    rejects_order(message).then_some(message)
}

// A provider may give only a message. Require an explicit placement constraint,
// not just a mention of compaction (e.g. a malformed encrypted checkpoint).
fn rejects_order(text: &str) -> bool {
    #[expect(clippy::expect_used, reason = "fixed source literal")]
    static ORDER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)\b(?:(?:compaction|checkpoint)['"\x60]?\s+(?:items?\s+)?"#,
            r"(?:(?:(?:is |are )?out of |invalid )?(?:order(?:ing)?|position)|",
            r"(?:must|should|has to|needs to|may only|can only) (?:be|come|appear) ",
            r"(?:the )?(?:last|final|at the end)|",
            r"(?:cannot|must not|may not) be followed)|",
            r"(?:cannot|must not|may not) (?:follow|appear after|come after) ",
            r#"(?:a |the )?['"\x60]?(?:compaction|checkpoint))\b"#
        ))
        .expect("valid checkpoint order expression")
    });
    ORDER.is_match(text)
}
