//! Owns the diagnosis of a cell that does not compile.

use super::ILLEGAL_RETURN;
use super::INVALID_REGEX;
use super::MAIN_MODULE;
use super::script_origin;

const TOP_LEVEL_RETURN_HINT: &str =
    "This cell is an ES module and does not compile as a function body either. Use if/else to guard the remaining work, or return inside an awaited async function.";
const REGEX_CLASS_HINT: &str =
    r"Check the closing / and any open character class. In a regex literal, \[ matches [; \\[ can open a class that hides the closing /.";
const REGEX_GROUP_HINT: &str =
    r"In a regex literal, \( and \) match parentheses. Outside a class, \\( matches a backslash and opens a group.";
const REGEX_SLASH_HINT: &str =
    r"Check the / after the opening parenthesis. An unescaped / ends a regex literal; use \/\/ to match //.";

/// Verify a local diagnostic with the same parser, not a bracket counter
/// (strings, regex literals and template expressions have different rules).
/// Never instantiate a candidate or silently choose between valid edits.
pub(super) fn missing_closer(
    scope: &mut v8::PinScope<'_, '_>,
    source: &str,
    offset: usize,
    error: &str,
) -> Option<char> {
    let token = match error.lines().next()? {
        "SyntaxError: Unexpected token ')'" => ')',
        "SyntaxError: Unexpected token ']'" => ']',
        "SyntaxError: Unexpected token '}'" => '}',
        _ => return None,
    };
    if source.len() > 128 * 1024 {
        return None;
    }
    let mut units = source.encode_utf16().collect::<Vec<_>>();
    if units.get(offset).copied()? != token as u16 {
        return None;
    }
    units.insert(offset, 0);
    let mut found = None;
    for closing in [')', ']', '}'] {
        if closing == token {
            continue;
        }
        units[offset] = closing as u16;
        let tc = std::pin::pin!(v8::TryCatch::new(scope));
        let mut tc = tc.init();
        let candidate = v8::String::new_from_two_byte(&tc, &units, v8::NewStringType::Normal)?;
        let origin = script_origin(&mut tc, MAIN_MODULE, 0).ok()?;
        let mut candidate = v8::script_compiler::Source::new(candidate, Some(&origin));
        if v8::script_compiler::compile_module(&tc, &mut candidate).is_some()
            && found.replace(closing).is_some()
        {
            return None;
        }
    }
    found
}

pub(super) fn compile_error_hint(message: &str) -> Option<&'static str> {
    if message == ILLEGAL_RETURN {
        return Some(TOP_LEVEL_RETURN_HINT);
    }
    // Literals with one possible reading have already compiled. Explain the rest
    // from V8's diagnostic without rewriting or re-evaluating the cell.
    let regex = message.strip_prefix(INVALID_REGEX)?;
    match regex {
        _ if regex == "missing /" || regex.contains(r"\\[") => Some(
            REGEX_CLASS_HINT,
        ),
        _ if regex.contains(r"\\(") || regex.contains(r"\\)") => Some(
            REGEX_GROUP_HINT,
        ),
        _ if regex.ends_with("(/: Unterminated group") => Some(
            REGEX_SLASH_HINT,
        ),
        _ => None,
    }
}

/// `exec_main.mjs:line:column` plus a bounded excerpt of the line with a caret.
pub(super) fn compile_error_location(line: usize, utf16_column: usize, source: &str) -> String {
    const CONTEXT_CHARS: usize = 80;
    // Find the reported line in the existing source using JavaScript line
    // terminators. CRLF is one terminator. Don't scan past the visible suffix.
    let is_line_end = |ch| matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}');
    let mut source_chars = source.chars().peekable();
    for _ in 1..line {
        match source_chars.find(|&ch| is_line_end(ch)) {
            Some('\r') if source_chars.peek() == Some(&'\n') => {
                source_chars.next();
            }
            Some(_) => {}
            None => break,
        }
    }
    let mut chars = source_chars.take_while(|&ch| !is_line_end(ch)).peekable();
    // Keep V8's UTF-16 location and align the caret to a complete scalar,
    // including when the reported column falls inside a surrogate pair.
    let mut remaining = utf16_column;
    let mut prefix = std::collections::VecDeque::with_capacity(CONTEXT_CHARS);
    while let Some(&ch) = chars.peek() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            break;
        };
        remaining = next;
        chars.next();
        if prefix.len() == CONTEXT_CHARS {
            prefix.pop_front();
        }
        prefix.push_back(ch);
    }
    let caret = " ".repeat(prefix.len());
    let excerpt: String = prefix.into_iter().chain(chars.take(CONTEXT_CHARS)).collect();
    format!(
        "\n    at exec_main.mjs:{line}:{}\n{excerpt}\n{caret}^",
        utf16_column + 1,
    )
}
