//! Owns what a script calls the modules that it loads, and whether it uses these names again.

use super::ScriptLanguage;
use super::expression::Text;
use crate::launch::source::pattern;
use std::collections::HashMap;
use std::ops::Range;

/// One name that a script gives to a module or to a part of it.
#[derive(Clone, Debug)]
pub(super) struct Binding {
    pub local: String,
    /// The part of the module, or nothing for the module itself.
    pub part: Option<String>,
}

/// How a script treats a module that it loads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Use {
    /// It names nothing of it: the module is loaded for what it does by itself.
    ForEffect,
    Unused,
    Used,
}

pub(super) fn is_word(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$')
}

/// The names in `a`, `* as a`, `{ a, b as c, d: e }` or `a, { b }`. Nothing for any other form.
pub(super) fn bindings(names: &str) -> Option<Vec<Binding>> {
    let names = names.trim();
    let (whole, listed) = match names.split_once('{') {
        Some((whole, listed)) => (whole.trim().trim_end_matches(',').trim(), listed.strip_suffix('}')?),
        None => (names, ""),
    };
    let whole = whole.split(',').map(str::trim).filter(|name| !name.is_empty()).map(|name| {
        let local = name.strip_prefix('*').map_or(name, |name| name.trim_start().trim_start_matches("as ").trim());
        Binding { local: local.to_owned(), part: None }
    });
    let listed = listed.split(',').map(str::trim).filter(|name| !name.is_empty() && !name.starts_with("type ")).map(|name| {
        // `d = 1` gives a default.
        let name = name.split('=').next().unwrap_or(name).trim().trim_start_matches("...");
        let (part, local) = name.split_once(" as ").or_else(|| name.split_once(':')).unwrap_or((name, name));
        Binding { local: local.trim().to_owned(), part: Some(part.trim().to_owned()) }
    });
    let bindings = whole.chain(listed).collect::<Vec<_>>();
    bindings.iter().all(|binding| !binding.local.is_empty() && binding.local.chars().all(is_word)).then_some(bindings)
}

/// Where a script uses each name, other than as a member of something else.
pub(super) struct Names<'a>(HashMap<&'a str, Vec<usize>>);

impl<'a> Names<'a> {
    pub(super) fn of(code: &'a str) -> Self {
        let mut names = HashMap::<_, Vec<_>>::new();
        for word in pattern!(r"[\w$]+").into_iter().flat_map(|words| words.find_iter(code)) {
            let before = code[..word.start()].trim_end();
            if !before.ends_with('.') || before.ends_with("...") {
                names.entry(word.as_str()).or_default().push(word.start());
            }
        }
        Self(names)
    }

    pub(super) fn all(&self) -> impl Iterator<Item = (&'a str, usize)> {
        self.0.iter().flat_map(|(name, places)| places.iter().map(|place| (*name, *place)))
    }

    /// Looking at the shape or origin of an import does not exercise its behavior.
    pub(super) fn uses_import(&self, text: Text<'_>, name: &str, except: &[Range<usize>]) -> bool {
        self.uses(name, except).any(|at| !inspects(text, at..at + name.len()))
    }

    /// In the order of the text, outside the given places.
    pub(super) fn uses(&self, name: &str, except: &[Range<usize>]) -> impl Iterator<Item = usize> {
        let places = self.0.get(name).into_iter().flatten().copied();
        places.filter(|place| !except.iter().any(|except| except.contains(place)))
    }
}

pub(super) fn inspects(text: Text<'_>, place: Range<usize>) -> bool {
    let before = text.code[..place.start].trim_end();
    let after = text.code[place.end..].trim_start();
    let matches = |text: &str, pattern: Option<&regex::Regex>| pattern.is_some_and(|pattern| pattern.is_match(text));
    if let Some(member) = after.strip_prefix('.') {
        let member = member.trim_start();
        let end = member.find(|ch| !is_word(ch)).unwrap_or(member.len());
        let tail = member[end..].trim_start();
        let metadata = match (text.language, &member[..end]) {
            (ScriptLanguage::JavaScript, "name" | "length") => true,
            (ScriptLanguage::JavaScript, "toString") => return matches(tail, pattern!(r"^\(\s*\)")),
            (ScriptLanguage::Python, "__file__" | "__name__" | "__doc__") => true,
            _ => false,
        };
        return metadata && !tail.starts_with(['(', '.', '[']);
    }
    if after.starts_with(['(', '[']) || after.starts_with("?.") {
        return false;
    }
    if text.language == ScriptLanguage::JavaScript && matches(before, pattern!(r"\btypeof(?:\s*\()?$")) {
        return true;
    }
    if !after.starts_with([')', ',']) {
        return false;
    }
    match text.language {
        ScriptLanguage::JavaScript => matches(before, pattern!(r"(?:^|[^.\w$])Object\s*\.\s*(?:keys|getOwnPropertyNames)\s*\($")),
        ScriptLanguage::Python => matches(before, pattern!(
            r"(?:^|[^.\w])(?:dir|hasattr|callable|type|(?:inspect\s*\.\s*)?(?:getsource|signature))\s*\($"
        )),
    }
}
