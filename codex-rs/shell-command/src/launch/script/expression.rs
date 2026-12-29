//! Owns the values that the text of a call shows: its arguments, the elements of a list, and
//! strings with computed parts.

use super::ScriptLanguage;
use std::ops::Range;

/// Stands around a computed part, so that it is never taken for a program.
const COMPUTED: char = '\u{1}';

/// Source beside its masked form, which keeps the offsets.
#[derive(Clone, Copy)]
pub(super) struct Text<'a> {
    pub language: ScriptLanguage,
    pub source: &'a str,
    pub code: &'a str,
}

/// A value as far as the text shows it.
#[derive(Clone, Debug)]
pub(super) struct Value {
    text: String,
}

impl Value {
    fn computed(source: &str) -> Self {
        Self { text: format!("{COMPUTED}{source}{COMPUTED}") }
    }

    pub(super) fn is_literal(&self) -> bool {
        !self.text.contains(COMPUTED)
    }

    /// The last complete folder before the first computed part.
    pub(super) fn folder(&self) -> Option<&str> {
        let (prefix, _) = self.text.split_once(COMPUTED)?;
        let (folder, _) = prefix.rsplit_once(['/', '\\'])?;
        (!folder.is_empty()).then_some(folder)
    }

    /// With computed parts in their source form.
    pub(super) fn plain(&self) -> String {
        self.text.replace(COMPUTED, "")
    }

    /// The same for a shell line, where a computed part must stay one word.
    pub(super) fn line(&self) -> String {
        let mut inside = false;
        let fits = |character: char| character.is_alphanumeric() || matches!(character, '_' | '.' | '$' | '-' | '/');
        self.text.chars().filter(|character| {
            inside ^= *character == COMPUTED;
            !inside || *character == COMPUTED || fits(*character)
        }).collect()
    }

    /// The words of `line` again, or nothing for a program that is computed.
    pub(super) fn command(words: Vec<String>) -> Option<Vec<String>> {
        let is_known = words.first().is_some_and(|program| !program.contains(COMPUTED));
        is_known.then(|| words.into_iter().map(|word| word.replace(COMPUTED, "")).collect())
    }
}

impl<'a> Text<'a> {
    /// The parts between commas from `at` to the bracket that closes there, and where that stands.
    pub(super) fn list(self, at: usize) -> (Vec<Range<usize>>, usize) {
        let (parts, end) = self.split(at..self.code.len(), b',');
        (parts.into_iter().filter(|part| !self.code[part.clone()].trim().is_empty()).collect(), end)
    }

    fn split(self, range: Range<usize>, separator: u8) -> (Vec<Range<usize>>, usize) {
        let (mut depth, mut start, mut parts) = (0usize, range.start, Vec::new());
        let bytes = self.code.as_bytes();
        let mut quote = None;
        for at in range.clone() {
            match (bytes[at], quote) {
                (byte, Some(open)) => if byte == open { quote = None },
                (byte @ (b'"' | b'\'' | b'`'), None) => quote = Some(byte),
                (b'(' | b'[' | b'{', _) => depth += 1,
                (b')' | b']' | b'}', _) if depth == 0 => {
                    parts.push(start..at);
                    return (parts, at);
                }
                (b')' | b']' | b'}', _) => depth -= 1,
                (byte, _) if byte == separator && depth == 0 => {
                    parts.push(start..at);
                    start = at + 1;
                }
                _ => {}
            }
        }
        parts.push(start..range.end);
        (parts, range.end)
    }

    fn trim(self, range: Range<usize>) -> Range<usize> {
        let code = &self.code[range.clone()];
        let start = range.start + code.len() - code.trim_start().len();
        start..start + code.trim().len()
    }

    /// The elements of a list that opens the range, and what is added behind it as one more. A
    /// value that is no list gives only itself.
    pub(super) fn elements(self, range: Range<usize>) -> Vec<Value> {
        let range = self.trim(range);
        if !self.code[range.clone()].starts_with(['[', '(']) {
            return vec![self.value(range)];
        }
        let (parts, end) = self.list(range.start + 1);
        let mut elements = parts.into_iter().map(|part| self.value(part)).collect::<Vec<_>>();
        let rest = self.source.get(end + 1..range.end).unwrap_or_default().trim().trim_start_matches('+').trim();
        if !rest.is_empty() {
            elements.push(Value::computed(rest));
        }
        elements
    }

    pub(super) fn value(self, range: Range<usize>) -> Value {
        let range = self.trim(range);
        let (parts, _) = self.split(range, b'+');
        let text = parts.into_iter().map(|part| self.part(self.trim(part)).text).collect::<String>();
        Value { text }
    }

    fn part(self, range: Range<usize>) -> Value {
        let source = &self.source[range.clone()];
        match source {
            // The running interpreter.
            "process.execPath" | "process.argv0" | "process.argv[0]" => return Value { text: "node".to_owned() },
            "sys.executable" => return Value { text: "python".to_owned() },
            _ => {}
        }
        let code = &self.code[range.clone()];
        let Some(open) = code.find(['"', '\'', '`']).filter(|at| code[..*at].chars().all(|prefix| "bBfFrRuU".contains(prefix))) else {
            return Value::computed(source);
        };
        let (prefix, quoted) = (code[..open].to_ascii_lowercase(), &code[open..]);
        let mark = if quoted.starts_with("\"\"\"") || quoted.starts_with("'''") { 3 } else { 1 };
        let text = range.start + open + mark..range.end.saturating_sub(mark);
        // One string and nothing beside it.
        let is_whole = quoted.len() >= 2 * mark && quoted.ends_with(&quoted[..mark])
            && (quoted.starts_with('`') || !quoted[mark..quoted.len() - mark].contains(&quoted[..mark]));
        if !is_whole {
            return Value::computed(source);
        }
        if quoted.starts_with('`') {
            return self.template(text);
        }
        let text = &self.source[text];
        if prefix.contains('f') {
            return Value { text: text.replace(['{', '}'], "\u{1}") };
        }
        Value { text: if prefix.contains('r') { text.to_owned() } else { unescaped(text) } }
    }

    /// The masked form of a template still shows its `${` and the code in it.
    fn template(self, range: Range<usize>) -> Value {
        let (mut text, mut at) = (String::new(), range.start);
        while let Some(found) = self.code[at..range.end].find("${") {
            let start = at + found + 2;
            let (_, end) = self.list(start);
            text.push_str(&unescaped(&self.source[at..at + found]));
            text.push_str(&Value::computed(&self.source[start..end.min(range.end)]).text);
            at = (end + 1).min(range.end);
        }
        text.push_str(&unescaped(&self.source[at..range.end]));
        Value { text }
    }
}

fn unescaped(text: &str) -> String {
    let (mut plain, mut characters) = (String::new(), text.chars());
    while let Some(character) = characters.next() {
        plain.push(match character {
            '\\' => match characters.next() {
                Some('n') => '\n',
                Some(escaped) => escaped,
                None => break,
            },
            character => character,
        });
    }
    plain
}
