//! Matcher policy shared by declaration identity, discovery and dispatch.

use codex_protocol::protocol::HookEventName;

/// Whether this event dispatches against a matcher value.
/// Keep this exhaustive so new events explicitly choose their matcher behavior.
pub fn hook_event_supports_matcher(event: HookEventName) -> bool {
    match event {
        HookEventName::PreToolUse
        | HookEventName::PermissionRequest
        | HookEventName::PostToolUse
        | HookEventName::PreCompact
        | HookEventName::PostCompact
        | HookEventName::SessionStart
        | HookEventName::SubagentStart
        | HookEventName::SubagentStop => true,
        HookEventName::UserPromptSubmit | HookEventName::Stop | HookEventName::Interrupt => false,
    }
}

pub(crate) fn matcher_pattern_for_event(
    event_name: HookEventName,
    matcher: Option<&str>,
) -> Option<&str> {
    if hook_event_supports_matcher(event_name) {
        matcher
    } else {
        None
    }
}

/// Match-all (`*` or empty), whole-name literal alternatives (ASCII letters, digits,
/// underscores and `|`), or a regex search for other patterns. Keep the two
/// modes distinct: treating a simple name as an unanchored regex would broaden
/// existing hook policies.
/// A compiled regex shares the handler's lifetime.
#[derive(Debug, Clone)]
pub(crate) struct HookMatcher {
    pattern: String,
    regex: Option<regex::Regex>,
    match_all: bool,
}

impl HookMatcher {
    pub(crate) fn new(pattern: &str) -> Result<Self, regex::Error> {
        let match_all = is_match_all_matcher(pattern);
        let regex = if match_all || is_exact_matcher(pattern) {
            None
        } else {
            Some(regex::Regex::new(pattern)?)
        };
        Ok(Self {
            pattern: pattern.to_owned(),
            regex,
            match_all,
        })
    }

    pub(crate) fn matches(&self, input: Option<&str>) -> bool {
        if self.match_all {
            return true;
        }
        input.is_some_and(|input| match &self.regex {
            Some(regex) => regex.is_match(input),
            None => self.pattern.split('|').any(|candidate| candidate == input),
        })
    }
}

impl PartialEq for HookMatcher {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

impl Eq for HookMatcher {}

fn is_match_all_matcher(matcher: &str) -> bool {
    matcher.is_empty() || matcher == "*"
}

fn is_exact_matcher(matcher: &str) -> bool {
    matcher
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '|')
}
