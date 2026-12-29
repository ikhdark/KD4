//! Owns which managed build directory a launch could write to although it hides its own.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use super::AdmissionConfig;
use super::Launch;
use super::Obstacle;
use super::configuration::managed_target;
use super::resolve;

const MAX_WORDS: usize = 256;
const MAX_FOLDERS: usize = 16;

/// A managed directory that the launch names, or that a plain build uses in a folder it names.
pub(super) fn named(command: &[String], launch: Launch<'_>) -> Option<PathBuf> {
    let mut folders = Vec::new();
    for word in path_words(command).take(MAX_WORDS) {
        let path = launch.cwd.join(word);
        let is_folder = path.is_dir();
        if (is_folder || word.contains(['\\', '/']))
            && let Ok(Some(managed)) = managed_target(&path)
        {
            return Some(managed);
        }
        if is_folder && folders.len() < MAX_FOLDERS && !folders.contains(&path) {
            folders.push(path);
        }
    }
    folders.iter().find_map(|folder| by_default(folder, launch.env))
}

/// The managed directory that a plain `cargo build` uses in this folder.
pub(super) fn by_default(folder: &Path, env: &HashMap<String, String>) -> Option<PathBuf> {
    let build = ["cargo".to_owned(), "build".to_owned()];
    let launch = Launch { cwd: folder, env, depth: 0, aliases: None };
    match resolve(&build, launch, &mut AdmissionConfig::default()) {
        Ok(()) => None,
        Err(Obstacle::Occupied(occupied)) => Some(occupied.managed),
        // The workspace is unclear, so every one that could own the package counts.
        Err(Obstacle::Unresolved(_)) => folder
            .ancestors()
            .filter(|ancestor| ancestor.join("Cargo.toml").is_file())
            .find_map(|ancestor| managed_target(&ancestor.join("target")).ok().flatten()),
    }
}

/// What can name a path: a quoted text as a whole, and the words between blanks and operators.
/// Network paths are left out, because looking at one can block.
fn path_words(command: &[String]) -> impl Iterator<Item = &str> {
    command
        .iter()
        .flat_map(|arg| arg.split(['"', '\'']))
        .flat_map(|part| {
            let words = part.split(|ch: char| ch.is_whitespace() || "=;,|&<>(){}".contains(ch));
            std::iter::once(part.trim()).filter(|part| part.contains(' ')).chain(words)
        })
        .filter(|word| !word.is_empty() && !word.starts_with("\\\\") && !word.starts_with("//"))
}
