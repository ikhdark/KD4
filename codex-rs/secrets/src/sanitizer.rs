use regex::Regex;
use std::sync::LazyLock;

static OPENAI_KEY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(r"sk-(?:(?:proj|svcacct|admin)-)?[A-Za-z0-9_-]{20,}")
});
static AWS_ACCESS_KEY_ID_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile_regex(r"\bAKIA[0-9A-Z]{16}\b"));
static BEARER_TOKEN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile_regex(r"(?i)\bBearer\s+[A-Za-z0-9._\-]{16,}\b"));
static SECRET_ASSIGNMENT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(r#"(?i)\b(api[_-]?key|token|secret|password)\b(\s*[:=]\s*)(["']?)[^\s"']{8,}"#)
});

/// Remove secret and keys from a String. This is done on best effort basis following some
/// well-known REGEX.
pub fn redact_secrets(input: String) -> String {
    let mut redacted = input;
    replace_matches(&mut redacted, &OPENAI_KEY_REGEX, "[REDACTED_SECRET]");
    replace_matches(&mut redacted, &AWS_ACCESS_KEY_ID_REGEX, "[REDACTED_SECRET]");
    replace_matches(
        &mut redacted,
        &BEARER_TOKEN_REGEX,
        "Bearer [REDACTED_SECRET]",
    );
    replace_matches(
        &mut redacted,
        &SECRET_ASSIGNMENT_REGEX,
        "$1$2$3[REDACTED_SECRET]",
    );
    redacted
}

fn replace_matches(input: &mut String, regex: &Regex, replacement: &str) {
    if let std::borrow::Cow::Owned(redacted) = regex.replace_all(input, replacement) {
        *input = redacted;
    }
}

fn compile_regex(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        // An invalid built-in pattern is a programming error.
        Err(err) => panic!("invalid regex pattern `{pattern}`: {err}"),
    }
}

