//! Owns where a launch finds copies of the edited files, such as those of a project that was staged in
//! a temporary folder before it is served or built there.

use sha2::Digest;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use super::edit::Edit;
use super::edit::WEB;
use super::names::file_key;
use super::names::has_ending;

const MAX_ENTRIES: usize = 4_000;
const MAX_DEPTH: usize = 8;
/// Nobody edits what lies in these.
const SKIPPED: &[&str] = &["node_modules", ".git", "target", ".next", ".venv", "__pycache__"];

/// By the key of the edited file. Its staged copy was current when read.
pub(super) type Copies = BTreeMap<String, Vec<Staged>>;

/// A match is for these exact source and artifact bytes, not all future versions at either path.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Staged {
    path: PathBuf,
    source: String,
    artifact: String,
}

impl Staged {
    pub(super) fn of(&self, edit: &Edit) -> Option<Edit> {
        edit.matches(&self.source).then(|| edit.copied_to(&self.path).left_as(Some(self.artifact.clone())))
    }

    pub(super) fn whole(&self, edit: &Edit) -> Option<Edit> {
        let whole = Edit::of_file(self.path.clone(), None);
        (edit.matches(&self.source) && whole.matches(&self.artifact)).then_some(whole)
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

fn name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// Looks through the places that hold none of the edited files themselves.
pub(super) fn copies<'a>(edited: &[PathBuf], places: impl IntoIterator<Item = &'a Path>) -> Copies {
    let mut originals = BTreeMap::<String, Vec<&PathBuf>>::new();
    for file in edited {
        originals.entry(name(file)).or_default().push(file);
    }
    let mut found = Copies::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut entries = 0;
    for place in places {
        if originals.is_empty() || edited.iter().any(|file| file.starts_with(place)) || !seen.insert(place) {
            continue;
        }
        let mut open = vec![(place.to_path_buf(), 0)];
        while let Some((folder, depth)) = open.pop() {
            for entry in folder.read_dir().into_iter().flatten().flatten() {
                entries += 1;
                if entries > MAX_ENTRIES {
                    return found;
                }
                let path = entry.path();
                let name = name(&path);
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    if depth < MAX_DEPTH && !SKIPPED.contains(&name.as_str()) {
                        open.push((path, depth + 1));
                    }
                    continue;
                }
                let Some(candidates) = originals.get(&name) else { continue };
                let Ok(content) = std::fs::read(&path) else { continue };
                for original in candidates {
                    let Ok(source) = std::fs::read(original) else { continue };
                    if source == content {
                        let source = hash(&source);
                        found.entry(file_key(original)).or_default().push(Staged {
                            path: path.clone(), artifact: source.clone(), source,
                        });
                    }
                }
            }
        }
    }
    found
}

/// Web files written by the command that actually contain the edited code, for example a script
/// embedded into a generated page. Merely reading one file and writing another is not enough.
pub(super) fn wholes(edited: &[PathBuf], changed: &[PathBuf]) -> Vec<(String, Staged)> {
    let mut found = Vec::new();
    let web = |file: &&PathBuf| has_ending(file, WEB);
    let outputs = changed.iter().filter(web).collect::<Vec<_>>();
    if outputs.is_empty() {
        return found;
    }
    for original in edited.iter().filter(web) {
        let key = file_key(original);
        let Ok(source) = std::fs::read_to_string(original) else { continue };
        if source.trim().is_empty() {
            continue;
        }
        for output in &outputs {
            if file_key(output) == key {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(output) else { continue };
            // An inline script is executable; comments, data blocks and unordered matching
            // lines elsewhere in a generated page do not stand for the original code.
            let included = content == source || name(original) != name(output)
                && has_ending(output, &["htm", "html"])
                && !has_ending(original, &["htm", "html"])
                && super::page::scripts(&content).into_iter().any(|script| {
                    matches!(script, super::page::Script::Inline(body) if body.trim() == source.trim() && body.contains(source.as_str()))
                });
            if included {
                found.push((key.clone(), Staged {
                    path: (*output).clone(), source: hash(source.as_bytes()), artifact: hash(content.as_bytes()),
                }));
            }
        }
    }
    found
}
