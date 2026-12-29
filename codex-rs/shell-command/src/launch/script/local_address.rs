//! Owns whether a script names an address of this machine that it does not serve itself.

use super::expression::Text;
use crate::launch::source::pattern;

/// For a script that loads or starts something which could send the request.
pub(super) fn asks_this_machine(text: Text<'_>) -> bool {
    let addresses = pattern!(r"(?:^|[^\w.-])(?:localhost|127\.0\.0\.1|\[::1\])(?:$|[^\w.-])");
    let listens = pattern!(concat!(
        r"\.\s*(?:listen|serve_forever)\s*\(|\b(?:createServer|runserver|start_server)\b|\b\w*HTTPServer\s*\(",
        r"|\b(?:app|uvicorn)\s*\.\s*run\s*\(|\b(?:Bun|Deno)\s*\.\s*serve\b",
    ));
    let mut found = addresses.iter().flat_map(|addresses| addresses.find_iter(text.source));
    found.any(|address| is_in_string(text.code, address.start() + 1)) && !listens.is_some_and(|listens| listens.is_match(text.code))
}

/// The masked code shows the quotes of a string and nothing of a comment. Python's texts in three
/// quotes explain more often than they name anything.
fn is_in_string(code: &str, at: usize) -> bool {
    let (Some(before), Some(after)) = (code.get(..at), code.get(at..)) else { return false };
    let (before, after) = (before.trim_end_matches(' '), after.trim_start_matches(' '));
    let opens = |quote: char| before.ends_with(quote) && !before.ends_with(&quote.to_string().repeat(3));
    ['"', '\'', '`'].iter().any(|quote| {
        let closes = after.starts_with(*quote) || *quote == '`' && after.starts_with("${");
        closes && (opens(*quote) || *quote == '`' && before.ends_with('}'))
    })
}
