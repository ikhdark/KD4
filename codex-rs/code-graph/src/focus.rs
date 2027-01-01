//! Decides which references can mean one of a few names, so that a question about them
//! does not have to link the whole tree.

use std::collections::HashSet;

use crate::facts::NameId;
use crate::graph::Family;
use crate::graph::File;

pub(crate) struct Focus {
    /// The names asked about and every alias that an import gives them.
    names: HashSet<Box<str>>,
    /// The same for PowerShell, which compares names without case.
    lowercase: HashSet<String>,
}

/// The name that a path ends with.
pub(crate) fn last_segment(path: &str) -> &str {
    path.rsplit(['.', ':']).next().unwrap_or(path)
}

impl Focus {
    pub(crate) fn new(names: &HashSet<String>, files: &[File]) -> Self {
        let mut names: HashSet<Box<str>> = names.iter().map(|name| name.as_str().into()).collect();
        let in_javascript = files.iter().filter(|file| file.family == Family::JavaScript).any(|file| {
            file.facts.symbols.iter().any(|symbol| names.contains(file.facts.name(symbol.name)))
        });
        // An alias can be imported under yet another one.
        loop {
            let mut aliases = Vec::new();
            for file in files {
                let facts = &file.facts;
                for import in &facts.imports {
                    let alias = facts.name(import.alias);
                    if alias.is_empty() || names.contains(alias) {
                        continue;
                    }
                    let target = import.item.map_or_else(|| last_segment(facts.name(import.source)), |item| facts.name(item));
                    // A module or its default export can stand for any symbol of that file.
                    let any = in_javascript
                        && file.family == Family::JavaScript
                        && (import.item.is_none() || target == "default");
                    if any || names.contains(target) {
                        aliases.push(Box::<str>::from(alias));
                    }
                }
            }
            if aliases.is_empty() {
                break;
            }
            names.extend(aliases);
        }
        let lowercase = names.iter().map(|name| name.to_lowercase()).collect();
        Self { names, lowercase }
    }

    pub(crate) fn has(&self, name: &str, family: Family) -> bool {
        if family == Family::PowerShell {
            self.lowercase.contains(&name.to_lowercase())
        } else {
            self.names.contains(name)
        }
    }

    /// For each name of the file whether it, or the end of it as a path, is in focus.
    /// `None` when the file never mentions one.
    pub(crate) fn of_file(&self, file: &File) -> Option<InFile> {
        let marks: Vec<bool> =
            file.facts.names.iter().map(|name| self.has(last_segment(name), file.family)).collect();
        marks.contains(&true).then_some(InFile(marks))
    }
}

pub(crate) struct InFile(Vec<bool>);

impl InFile {
    pub(crate) fn has(&self, name: NameId) -> bool {
        self.0.get(name as usize).copied().unwrap_or(false)
    }
}