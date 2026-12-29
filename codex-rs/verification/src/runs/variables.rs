//! Owns what a word of a PowerShell or cmd text stands for, where the text or the environment says it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

/// Variables that are set from variables.
const MAX_DEPTH: usize = 5;

pub(super) struct Variables<'a> {
    /// The command line or the script that sets them.
    pub(super) text: &'a str,
    /// Where relative paths start.
    pub(super) folder: &'a Path,
    /// The folder of the script, if the text is one.
    pub(super) home: Option<&'a Path>,
    pub(super) environment: &'a HashMap<String, String>,
    /// The variables whose own value is being looked up. `$env:PATH = "x;$env:PATH"` means the one before.
    pub(super) open: RefCell<Vec<(String, usize)>>,
}

/// What a path object is asked for.
const PATH_PROPERTIES: &[&str] = &[".fullname", ".path", ".providerpath", ".source"];

fn without_property(word: &str) -> &str {
    let ends = |property: &&&str| {
        word.len().checked_sub(property.len()).and_then(|at| word.get(at..)).is_some_and(|end| end.eq_ignore_ascii_case(property))
    };
    PATH_PROPERTIES.iter().find(ends).map_or(word, |property| &word[..word.len() - property.len()])
}

pub(super) fn is_computed(word: &str) -> bool {
    word.contains('$') || word.starts_with(['(', '@']) || word.contains("]::")
        || word.matches('%').count() > 1 || word.to_ascii_lowercase().contains("%~dp0")
}

/// The words of a call, with quoted ones and those in parentheses kept whole.
fn words(text: &str) -> Vec<&str> {
    let (mut words, mut start, mut quote, mut open) = (Vec::new(), None, None, 0_usize);
    for (at, char) in text.char_indices() {
        let ends = quote.is_none() && open == 0 && (char.is_whitespace() || char == ',');
        match (start, ends) {
            (Some(from), true) => {
                words.push(&text[from..at]);
                start = None;
            }
            (None, false) => start = Some(at),
            _ => {}
        }
        match char {
            '"' | '\'' if quote == Some(char) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(char),
            '(' if quote.is_none() => open += 1,
            ')' if quote.is_none() => open = open.saturating_sub(1),
            _ => {}
        }
    }
    words.extend(start.map(|from| &text[from..]));
    words
}

/// A top-level expression, stopping before the surrounding delimiter.
pub(super) fn expression<'a>(text: &'a str, stops: &[char]) -> &'a str {
    let (mut quote, mut open) = (None, 0_usize);
    for (at, char) in text.char_indices() {
        match char {
            '"' | '\'' if quote == Some(char) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(char),
            '(' | '{' if quote.is_none() => open += 1,
            ')' | '}' if quote.is_none() && open == 0 => return &text[..at],
            ')' | '}' if quote.is_none() => open -= 1,
            _ if quote.is_none() && open == 0 && stops.contains(&char) => return &text[..at],
            _ => {}
        }
    }
    text
}

impl Variables<'_> {
    /// `None` when nothing says it.
    pub(super) fn value(&self, word: &str) -> Option<String> {
        self.expand(word, 0)
    }

    fn expand(&self, word: &str, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut word = word.trim();
        for _ in 0..MAX_DEPTH {
            let Some(inner) = without_property(word).strip_prefix('(').and_then(|s| s.strip_suffix(')')) else { break };
            if expression(inner, &[]).len() != inner.len() {
                break;
            }
            word = inner.trim();
        }
        if let Some(array) = word.strip_prefix("@(").and_then(|s| s.strip_suffix(')')) {
            let values = words(array);
            return (values.len() == 1).then(|| self.expand(values[0], depth + 1)).flatten();
        }
        if let Some(name) = word.strip_prefix('@') {
            return self.variable(name, depth);
        }
        // A plus inside a quoted path is part of the name.
        if word.starts_with(['$', '\'', '"', '(', '[']) && word.contains('+') {
            let mut rest = word;
            let mut value = String::new();
            loop {
                let part = expression(rest, &['+']);
                if part.len() == rest.len() {
                    if rest.len() != word.len() {
                        value.push_str(&self.expand(rest, depth + 1)?);
                        return Some(value);
                    }
                    break;
                }
                value.push_str(&self.expand(part, depth + 1)?);
                rest = &rest[part.len() + 1..];
            }
        }
        if let Some(inner) = word.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            return Some(inner.to_owned());
        }
        if let Some(inner) = word.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return self.filled(inner, depth);
        }
        if let Some((method, arguments)) = word.strip_suffix(')').and_then(|s| s.split_once('(')) {
            let method = method.trim().to_ascii_lowercase();
            if let Some(method) = method.strip_prefix("[io.path]::").or_else(|| method.strip_prefix("[system.io.path]::")) {
                let arguments = words(arguments);
                let mut paths = arguments.iter().map(|part| self.expand(part, depth + 1));
                let mut path = PathBuf::from(paths.next()??);
                match method {
                    "combine" => {
                        for part in paths {
                            path.push(part?);
                        }
                    }
                    "getfullpath" => {
                        let base = match paths.next() {
                            Some(base) => PathBuf::from(base?),
                            None => self.folder.to_path_buf(),
                        };
                        path = std::path::absolute(base.join(path)).ok()?;
                    }
                    _ => return None,
                }
                return Some(path.to_string_lossy().into_owned());
            }
        }
        // In a batch substring the comma is not an argument separator.
        if word.contains(":~0,-1%") && !word.contains(char::is_whitespace) {
            return self.filled(word, depth);
        }
        let piped = expression(word, &['|']);
        let (input, call) = match word[piped.len()..].strip_prefix('|') {
            Some(call) => (Some(piped), call),
            None => (None, word),
        };
        let words = words(call);
        let (command, arguments) = words.split_first()?;
        let mut paths = arguments.iter().copied().filter(|word| !word.starts_with('-'));
        match command.to_ascii_lowercase().as_str() {
            "join-path" => {
                let mut path = PathBuf::from(self.expand(paths.next()?, depth + 1)?);
                for part in paths {
                    path.push(self.expand(part, depth + 1)?);
                }
                Some(path.to_string_lossy().into_owned())
            }
            "split-path" => {
                let path = PathBuf::from(self.expand(paths.next().or(input)?, depth + 1)?);
                let leaf = arguments.iter().any(|arg| arg.eq_ignore_ascii_case("-leaf"));
                let part = if leaf { path.file_name()? } else { path.parent()?.as_os_str() };
                Some(part.to_string_lossy().into_owned())
            }
            "resolve-path" | "rvpa" | "convert-path" | "get-item" | "gi" | "get-command" | "gcm" => {
                self.expand(paths.next()?, depth + 1)
            }
            "get-location" | "gl" | "pwd" => Some(self.folder.to_string_lossy().into_owned()),
            _ if arguments.is_empty() && input.is_none() && !word.contains("]::") => self.filled(word, depth),
            _ => None,
        }
    }

    /// With every variable in it replaced.
    fn filled(&self, text: &str, depth: usize) -> Option<String> {
        let mut filled = String::new();
        let mut rest = text;
        while let Some(at) = rest.find(['$', '%']) {
            filled.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            let is_name = |char: char| char.is_alphanumeric() || matches!(char, '_' | ':');
            if rest[at..].starts_with('%') {
                if after.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("~dp0")) {
                    filled.push_str(&self.home?.join("").to_string_lossy());
                    rest = &after[4..];
                    continue;
                }
                let Some((name, tail)) = after.split_once('%') else {
                    filled.push('%');
                    rest = after;
                    continue;
                };
                let key = name.strip_suffix(":~0,-1").unwrap_or(name);
                let mut value = self.batch(key, depth).or_else(|| self.environment(key))?;
                if key != name {
                    value.pop()?;
                }
                filled.push_str(&value);
                rest = tail;
                continue;
            }
            // `$($env:NAME)` inside of a text.
            if let Some((inner, tail)) = after.strip_prefix('(').and_then(|inner| inner.split_at_checked(expression(inner, &[]).len())) {
                filled.push_str(&self.expand(inner, depth + 1)?);
                rest = tail.strip_prefix(')')?;
                continue;
            }
            let (name, tail) = match after.strip_prefix('{') {
                Some(braced) => braced.split_once('}')?,
                None => after.split_at(after.find(|char| !is_name(char)).unwrap_or(after.len())),
            };
            // `$` at the end of a pattern is no variable.
            if name.is_empty() {
                filled.push('$');
                rest = tail;
                continue;
            }
            filled.push_str(&self.variable(name, depth)?);
            // `$script.FullName` is a path as well.
            let starts = |property: &&&str| tail.get(..property.len()).is_some_and(|start| start.eq_ignore_ascii_case(property));
            rest = &tail[PATH_PROPERTIES.iter().find(starts).map_or(0, |property| property.len())..];
        }
        filled.push_str(rest);
        Some(filled)
    }

    fn environment(&self, name: &str) -> Option<String> {
        let found = self.environment.iter().find(|(key, _)| key.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.clone())
    }

    fn variable(&self, name: &str, depth: usize) -> Option<String> {
        let folder = |folder: &Path| folder.to_string_lossy().into_owned();
        let name = match name.split_once(':') {
            Some((scope, name)) if !scope.eq_ignore_ascii_case("env") => name,
            _ => name,
        };
        match name.to_ascii_lowercase().as_str() {
            "psscriptroot" => self.home.map(folder),
            "pwd" => Some(folder(self.folder)),
            _ => self.assigned(name, depth).or_else(|| {
                let (scope, name) = name.split_once(':')?;
                scope.eq_ignore_ascii_case("env").then(|| self.environment(name)).flatten()
            }),
        }
    }

    /// A reference on the right of an assignment means the preceding value, not itself.
    fn before(&self, name: &str) -> &str {
        let open = self.open.borrow();
        let limit = open.iter().rev().find(|(key, _)| key == name).map_or(self.text.len(), |(_, at)| *at);
        &self.text[..limit]
    }

    fn batch(&self, name: &str, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let key = format!("%{}", name.to_ascii_lowercase());
        let text = self.before(&key);
        for (at, _) in text.to_ascii_lowercase().rmatch_indices("set ") {
            if text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let rest = text[at + 4..].trim_start();
            let line = expression(rest, &['\r', '\n', '&', '|']).trim_end();
            let assignment = line.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(line);
            let Some((var, value)) = assignment.split_once('=') else { continue };
            if !var.eq_ignore_ascii_case(name) {
                continue;
            }
            self.open.borrow_mut().push((key.clone(), at));
            let value = self.filled(value, depth + 1);
            self.open.borrow_mut().pop();
            if value.is_some() {
                return value;
            }
        }
        name.eq_ignore_ascii_case("cd").then(|| self.folder.to_string_lossy().into_owned())
    }

    /// The latest assignment whose value can be resolved.
    fn assigned(&self, name: &str, depth: usize) -> Option<String> {
        let key = format!("${}", name.to_ascii_lowercase());
        let text = self.before(&key);
        for (at, _) in text.to_ascii_lowercase().rmatch_indices(&key) {
            let rest = text[at + key.len()..].trim_start();
            let Some(rest) = rest.strip_prefix('=') else { continue };
            if rest.starts_with('=') {
                continue;
            }
            let rest = rest.trim_start();
            let value = expression(rest, &['\n', ';', '#', '|']).trim_end();
            let pipe = rest[value.len()..].trim_start().strip_prefix('|').map(str::trim_start);
            let value = match pipe {
                Some(call) if call.get(..10).is_some_and(|s| s.eq_ignore_ascii_case("split-path")) => {
                    expression(rest, &['\n', ';', '#'])
                }
                _ => value,
            };
            // A bare command like Get-Random has no known value. A parameter default
            // ends where the next parameter begins.
            let value = match words(value).as_slice() {
                [first, second, ..] if first.starts_with(['"', '\'']) && !second.starts_with(['+', '-', '|']) => *first,
                [only] if !only.starts_with(['"', '\'', '$', '(', '[', '@'])
                    && !matches!(only.to_ascii_lowercase().as_str(), "pwd" | "gl" | "get-location") => continue,
                _ => value,
            };
            self.open.borrow_mut().push((key.clone(), at));
            let value = self.expand(value, depth + 1);
            self.open.borrow_mut().pop();
            if value.is_some() {
                return value;
            }
        }
        None
    }
}
