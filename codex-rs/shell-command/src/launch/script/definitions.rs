//! Recognizes entry files that declare names but do no other top-level work.

use super::expression::Text;
use crate::launch::source::pattern;

fn matches(text: &str, pattern: Option<&regex::Regex>) -> bool {
    pattern.is_some_and(|pattern| pattern.is_match(text))
}

/// The source is masked: quoted contents and comments are already blank.
pub(super) fn python(code: &str) -> bool {
    for line in code.lines() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        if matches(line, pattern!(r"^(?:async\s+def|def|class)\s+\w+")) {
            // Default arguments and base classes are evaluated when the definition is made.
            let header = line.split_once(':').map_or(line, |(header, _)| header);
            if header.matches('(').count() > 1 {
                return false;
            }
            continue;
        }
        for statement in line.split(';').map(str::trim).filter(|part| !part.is_empty()) {
            if statement.starts_with("import ") || statement.starts_with("from ") || statement.starts_with("type ") {
                continue;
            }
            if statement.starts_with(['"', '\'']) && !statement.contains('(') {
                continue;
            }
            let Some((name, value)) = statement.split_once('=') else { return false };
            let value = value.trim();
            if !matches(name, pattern!(r"^\w+\s*(?::[^=()]+)?$"))
                || !(value.starts_with("lambda ") || value.starts_with("lambda:") || literal(value))
            {
                return false;
            }
        }
    }
    true
}

fn literal(value: &str) -> bool {
    if value.contains('(') || value.contains("${") || matches(value, pattern!(r"\b(?:new|await|if|for|while|yield)\b")) {
        return false;
    }
    matches!(value, "true" | "false" | "null" | "undefined" | "True" | "False" | "None")
        || value.starts_with(['"', '\'', '`', '[', '{'])
        || matches(value, pattern!(r"^[+-]?(?:\d[\w.]*|\.\d+)$"))
}

/// A statement ends at a separator outside brackets, or after the body of a declaration.
pub(super) fn javascript(text: Text<'_>) -> bool {
    let code = text.code;
    let mut at = 0;
    while at < code.len() {
        let rest = code[at..].trim_start_matches(|ch: char| ch == ';' || ch.is_whitespace());
        if rest.is_empty() {
            break;
        }
        at = code.len() - rest.len();
        let start = at;
        let block = matches(rest, pattern!(
            r"^(?:export\s+)?(?:default\s+)?(?:(?:async\s+)?function|class|interface)\b"
        ));
        while let Some(byte) = code.as_bytes().get(at) {
            match byte {
                b'(' | b'[' | b'{' => {
                    let end = text.list(at + 1).1;
                    if end == code.len() {
                        return false;
                    }
                    at = end + 1;
                    if block && *byte == b'{' {
                        break;
                    }
                }
                b';' | b'\n' => break,
                _ => at += 1,
            }
        }
        let statement = code[start..at].trim();
        if block {
            if !statement.ends_with('}') || matches(statement, pattern!(r"\bextends\s+\w+\s*\(|\bstatic\s*(?:\{|\w+\s*=)")) {
                return false;
            }
        } else if !declaration(statement) {
            return false;
        }
    }
    true
}

fn declaration(statement: &str) -> bool {
    if matches(statement, pattern!(r#"^(?:import\s*[\w{}$*,"']|export\s*[{*]|(?:export\s+)?(?:declare|type)\s+)"#)) {
        return !statement.contains('(') && !statement.contains("await ");
    }
    let value = if let Some((name, value)) = statement.split_once('=') {
        if !matches(name.trim(), pattern!(r"^(?:(?:export\s+)?(?:const|let|var)\s+[\w$]+(?:\s*:[^=]+)?|(?:module\.)?exports(?:\.[\w$]+)?)$")) {
            return false;
        }
        value.trim()
    } else if let Some(value) = statement.strip_prefix("export default ") {
        value.trim()
    } else {
        return statement.starts_with(['"', '\'']) && literal(statement);
    };
    if matches(value, pattern!(r"^(?:async\s+)?(?:[\w$]+|\([^()]*\))\s*(?::[^=]+)?=>")) {
        return true;
    }
    if matches(value, pattern!(r"^(?:async\s+)?function\b")) {
        return value.ends_with('}');
    }
    literal(value) || matches(value, pattern!(r"^[\w$]+$"))
}
