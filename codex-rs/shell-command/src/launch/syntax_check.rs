//! Owns whether a PowerShell text looks at the syntax of a script without running it.

use super::source::Syntax;
use super::source::mask;
use super::source::pattern;

/// A script block that the text builds can also be invoked, which is no command of its own.
pub(super) fn only_parses(script: &str) -> bool {
    let code = mask(script, Syntax::PowerShell);
    let parses = pattern!(
        r"(?i)\[(?:[\w.]+\.)?(?:Parser\]\s*::\s*Parse(?:File|Input)|PSParser\]\s*::\s*Tokenize|scriptblock\]\s*::\s*Create)\s*\("
    );
    let starts = pattern!(r"(?i)\.\s*(?:Begin)?Invoke\w*\s*\(|\bProcess\]\s*::\s*Start\s*\(");
    parses.is_some_and(|parses| parses.is_match(&code)) && !starts.is_some_and(|starts| starts.is_match(&code))
}
