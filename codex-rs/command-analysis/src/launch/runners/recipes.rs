//! Owns which file of a folder holds the recipes of a runner.

use super::justfile;
use super::makefile;
use codex_shell_command::launch::RecipeCommand;
use std::path::Path;

/// What the named recipes start, with what they depend on. Nothing when one of them is unknown.
pub(super) fn recipe(folder: &Path, runner: &str, words: &[String]) -> Option<Vec<RecipeCommand>> {
    if runner == "just" {
        let (folder_of_file, text) = folder.ancestors().find_map(|parent| {
            let read = |name| std::fs::read_to_string(parent.join(name)).ok();
            Some((parent, read("justfile").or_else(|| read(".justfile"))?))
        })?;
        return justfile::commands(&text.replace("\r\n", "\n"), folder_of_file, folder, words);
    }
    let text = ["GNUmakefile", "makefile", "Makefile"]
        .iter()
        .find_map(|name| std::fs::read_to_string(folder.join(name)).ok())?;
    makefile::commands(&text.replace("\r\n", "\n"), folder, words)
}

/// Lines that end with a backslash go on in the next one.
pub(super) fn joined_lines(lines: &[&str]) -> Vec<String> {
    let mut joined = Vec::<String>::new();
    let mut continues = false;
    for line in lines {
        let line = line.trim();
        let (text, goes_on) = line.strip_suffix('\\').map_or((line, false), |text| (text, true));
        match joined.last_mut().filter(|_| continues) {
            Some(last) => {
                last.push(' ');
                last.push_str(text);
            }
            None => joined.push(text.to_owned()),
        }
        continues = goes_on;
    }
    joined.retain(|line| !line.trim().is_empty());
    joined
}
