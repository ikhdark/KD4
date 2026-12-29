//! Keep comments and quoted examples out of source policy decisions. Offsets
//! refer to the original bytes so consumers can compare exact source spans.

/// A pattern, built once.
macro_rules! pattern {
    ($pattern:expr) => {{
        static PATTERN: std::sync::LazyLock<Option<regex::Regex>> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).ok());
        PATTERN.as_ref()
    }};
}
pub(super) use pattern;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Syntax {
    Rust,
    Python,
    Script,
    Ruby,
    Elixir,
    PowerShell,
    JavaScript,
    CFamily,
    VisualBasic,
}

fn javascript_regex_len(before: &[u8], rest: &[u8]) -> Option<usize> {
    if rest.starts_with(b"//") || rest.starts_with(b"/*") { return None; }
    let mut prefix = before;
    while prefix.last().is_some_and(u8::is_ascii_whitespace) {
        prefix = &prefix[..prefix.len() - 1];
    }
    if prefix.last().is_some_and(|b| !b"=([{,:;!?&|+-*%^~<>".contains(b)) {
        let word = prefix.rsplit(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'$')).next()?;
        if !matches!(word, b"return" | b"throw" | b"case" | b"yield" | b"await"
            | b"typeof" | b"void" | b"delete" | b"in" | b"of" | b"instanceof") {
            return None;
        }
    }
    let mut class = false;
    let mut escaped = false;
    for (i, &byte) in rest.iter().enumerate().skip(1) {
        match byte {
            b'\n' | b'\r' => break,
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return Some(i + 1),
            _ => {}
        }
    }
    None
}

// Shield script literal contents before comment and keyword recognition.
// A bare Ruby slash is ambiguous with division: never pair it across lines.
fn script_literal_len(before: &[u8], rest: &[u8], syntax: Syntax) -> Option<usize> {
    let prefix = match (syntax, rest) {
        (Syntax::JavaScript, [b'/', ..]) => return javascript_regex_len(before, rest),
        (Syntax::Ruby, [b'/', ..]) => {
            // Division after an operand must not consume the next literal's
            // opening slash. Ruby also allows a command argument without ().
            let previous = before.iter().rev().find(|&&b| !matches!(b, b' ' | b'\t' | b'\r'));
            let expression_start = previous.is_none_or(|&b| b"\n;=~([{:,!&|?+-*%^<>".contains(&b));
            let command_argument = before.last().is_some_and(u8::is_ascii_whitespace)
                && previous.is_some_and(u8::is_ascii_alphabetic)
                && rest.get(1).is_some_and(|b| !b.is_ascii_whitespace());
            if !expression_start && !command_argument { return None; }
            0
        }
        (Syntax::Ruby, [b'%', b'r' | b'q' | b'Q' | b'w' | b'W', ..])
        | (Syntax::Elixir, [b'~', b'a'..=b'z' | b'A'..=b'Z', ..]) => 2,
        _ => return None,
    };
    let open = *rest.get(prefix)?;
    let close = match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        b'/' | b'|' | b'"' | b'\'' => open,
        _ => return None,
    };
    let mut depth = 1usize;
    let mut i = prefix + 1;
    while let Some(&byte) = rest.get(i) {
        i += 1;
        if byte == b'\\' {
            i += 1;
        } else if byte == b'\n' && prefix == 0 {
            break;
        } else if byte == close {
            depth -= 1;
            if depth == 0 { return Some(i); }
        } else if byte == open {
            depth += 1;
        }
    }
    None
}

pub(super) fn mask(source: &str, syntax: Syntax) -> String {
    mask_literals(source, syntax, false)
}

/// JavaScript, where the code inside `${ }` of a template stays: it runs like any other.
pub(super) fn mask_javascript(source: &str) -> String {
    mask_literals(source, Syntax::JavaScript, true)
}

fn mask_literals(source: &str, syntax: Syntax, keeps_template_code: bool) -> String {
    use Syntax::*;
    let bytes = source.as_bytes();
    let mut result = bytes.to_vec();
    let mut index = 0;
    // The braces that each open `${` of a template holds.
    let mut templates: Vec<usize> = Vec::new();
    while index < bytes.len() {
        let rest = &bytes[index..];
        let mut resumes = false;
        if let Some(braces) = templates.last_mut() {
            match rest[0] {
                b'{' => *braces += 1,
                b'}' if *braces > 0 => *braces -= 1,
                b'}' => {
                    templates.pop();
                    resumes = true;
                }
                _ => {}
            }
        }
        let hash_comments = matches!(syntax, Python | Script | Ruby | Elixir | PowerShell);
        let mut start = index;
        let mut end;
        if let Some(len) = script_literal_len(&bytes[..index], rest, syntax) {
            index += len;
            end = index;
        } else if (syntax == VisualBasic && rest[0] == b'\'')
            || (hash_comments && rest[0] == b'#') || (!hash_comments && rest.starts_with(b"//")) {
            end = index + rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            index = end;
        } else if (!hash_comments && rest.starts_with(b"/*"))
            || (syntax == PowerShell && rest.starts_with(b"<#"))
        {
            let close = if syntax == PowerShell { b"#>" } else { b"*/" };
            index += 2;
            let mut depth = 1;
            while index < bytes.len() {
                if bytes[index..].starts_with(close) {
                    index += 2;
                    depth -= 1;
                    if depth == 0 { break; }
                } else if syntax == Rust && bytes[index..].starts_with(b"/*") {
                    index += 2;
                    depth += 1;
                } else {
                    index += 1;
                }
            }
            end = index;
        } else if resumes || matches!(rest[0], b'\'' | b'"') || (rest[0] == 96 && matches!(syntax, JavaScript | Script | Ruby)) {
            if syntax == Rust && rest[0] == b'\''
                && rest.get(1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                && rest.get(2) != Some(&b'\'')
            {
                // A lifetime, not the beginning of a character literal.
                index += 1;
                continue;
            }
            let hashes = bytes[..index].iter().rev().take_while(|b| **b == b'#').count();
            let raw = syntax == Rust && rest[0] == b'"' && index > hashes
                && bytes[index - hashes - 1] == b'r';
            let width = if syntax == Python && rest.starts_with(&[rest[0]; 3]) { 3 } else { 1 };
            let quote = if resumes { &b"`"[..] } else { &rest[..width] };
            index += width;
            start = index;
            let escape = if syntax == PowerShell { 96 } else { b'\\' };
            loop {
                end = index;
                if index == bytes.len() { break; }
                if syntax == JavaScript && quote != b"`" && matches!(bytes[index], b'\n' | b'\r') {
                    break;
                }
                if keeps_template_code && quote == b"`" && bytes[index..].starts_with(b"${") {
                    index += 2;
                    templates.push(0);
                    break;
                }
                if syntax == VisualBasic && bytes[index..].starts_with(b"\"\"") {
                    index += 2;
                    continue;
                }
                if bytes[index..].starts_with(quote)
                    && (!raw || bytes[index + width..].starts_with(&bytes[start - width - hashes..start - width]))
                {
                    index += width;
                    break;
                }
                if syntax != VisualBasic && !raw && bytes[index] == escape && index + 1 < bytes.len() {
                    index += 1;
                    if syntax == JavaScript && bytes[index..].starts_with(b"\r\n") { index += 1; }
                }
                index += 1;
            }
        } else {
            index += 1;
            continue;
        }
        for byte in &mut result[start..end] {
            if !matches!(*byte, b'\r' | b'\n') { *byte = b' '; }
        }
    }
    // Every replaced span is delimited by ASCII syntax or the end of input.
    String::from_utf8(result).unwrap_or_else(|_| source.to_owned())
}
