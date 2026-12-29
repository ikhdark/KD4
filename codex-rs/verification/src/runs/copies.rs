//! Owns where a launch finds copies of the edited files, such as those of a project that was staged in
//! a temporary folder before it is served or built there.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use super::edit::WEB;
use super::names::file_key;
use super::names::has_ending;

const MAX_ENTRIES: usize = 4_000;
const MAX_DEPTH: usize = 8;
/// Nobody edits what lies in these.
const SKIPPED: &[&str] = &["node_modules", ".git", "target", ".next", ".venv", "__pycache__"];

/// By the key of the edited file. Its staged copy was current when read.
pub(super) type Copies = BTreeMap<String, Vec<PathBuf>>;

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
                    if is_copy(original, &source, &path, &content) {
                        found.entry(file_key(original)).or_default().push(path.clone());
                    }
                }
            }
        }
    }
    found
}

/// An old copy can differ in just the edited line. Only accept a near match written since the edit.
fn is_copy(original: &Path, source: &[u8], copy: &Path, content: &[u8]) -> bool {
    if source == content {
        return true;
    }
    let modified = |file: &Path| file.metadata().ok()?.modified().ok();
    if !matches!((modified(original), modified(copy)), (Some(edit), Some(staged)) if edit <= staged) {
        return false;
    }
    let (Ok(source), Ok(content)) = (std::str::from_utf8(source), std::str::from_utf8(content)) else { return false };
    let lines = source.lines().count().max(content.lines().count());
    let same = source.lines().zip(content.lines()).filter(|(a, b)| a == b).count();
    lines > 0 && same * 10 >= lines * 9
}

/// Web files written by the command that actually contain the edited code, for example a script
/// embedded into a generated page. Merely reading one file and writing another is not enough.
pub(super) fn wholes(edited: &[PathBuf], changed: &[PathBuf]) -> Vec<(String, PathBuf)> {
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
            // A staging command can also report the copy as a changed file. Do not weaken
            // the copy threshold just because the command named its destination.
            let included = if name(original) == name(output) {
                is_copy(original, source.as_bytes(), output, content.as_bytes())
            } else {
                content.contains(source.trim()) || contains_most(&source, &content)
            };
            if included {
                found.push((key.clone(), (*output).clone()));
            }
        }
    }
    found
}

fn contains_most(source: &str, content: &str) -> bool {
    // Repeated lines count at most as often as they occur in the output.
    let mut counts = BTreeMap::<&str, usize>::new();
    for line in content.lines().map(str::trim) {
        *counts.entry(line).or_default() += 1;
    }
    let mut total = 0;
    let mut matches = 0;
    for line in source.lines().map(str::trim).filter(|line| !line.is_empty()) {
        total += 1;
        if let Some(left) = counts.get_mut(line).filter(|left| **left > 0) {
            *left -= 1;
            matches += 1;
        }
    }
    matches * 2 > total
}
