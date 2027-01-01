//! Looks for the names of unused declarations in all text of the checkout, where no syntax shows a use.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use codex_git_utils::GitReadPrefix;
use codex_git_utils::read_git_prefix;
use serde_json::Value;
use serde_json::json;

const TIME: Duration = Duration::from_secs(5);
const OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const LISTED: usize = 5;
/// Whole words in tracked and untracked text, as `path NUL line NUL text`.
const SEARCH: [&str; 10] = ["grep", "--untracked", "--no-color", "-I", "-n", "-z", "-w", "-F", "-f", "-"];

/// Each row is `kind symbol path:lines`, where the symbol can be qualified.
fn parts(row: &str) -> Option<(&str, &str, std::ops::RangeInclusive<u32>)> {
    let mut words = row.splitn(3, ' ');
    let (_, symbol, place) = (words.next()?, words.next()?, words.next()?);
    let (path, lines) = place.rsplit_once(':')?;
    let (first, last) = lines.split_once('-').unwrap_or((lines, lines));
    let name = symbol.rsplit([':', '.']).next()?;
    Some((name, path, first.parse().ok()?..=last.parse().ok()?))
}

/// Adds `mentioned_in_text`: for each row whose name stands outside its own lines, where. It stays
/// out when the search did not finish, and then says so.
pub(super) fn add(root: &Path, answer: &mut Value) {
    let rows = ["unreachable", "public_without_users"].iter()
        .flat_map(|list| answer[*list].as_array().into_iter().flatten())
        .filter_map(|row| row.as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let wanted = rows.iter().filter_map(|row| Some((row, parts(row)?))).collect::<Vec<_>>();
    if wanted.is_empty() {
        return;
    }
    let names = wanted.iter().map(|(_, (name, ..))| format!("{name}\n")).collect::<String>();
    // Git fails when nothing matches, but each declaration contains its own name.
    let found = read_git_prefix(root, &SEARCH, names.as_bytes(), OUTPUT_BYTES, Instant::now() + TIME);
    let Some(GitReadPrefix::Complete(found)) = found else {
        answer["text_search"] = json!("not finished");
        return;
    };
    let mut by_name: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for (row, (name, path, lines)) in &wanted {
        by_name.entry(name).or_default().push((row, path, lines));
    }
    let found = String::from_utf8_lossy(&found);
    let mut mentions: BTreeMap<&str, (Vec<String>, usize)> = BTreeMap::new();
    for hit in found.lines() {
        let mut fields = hit.splitn(3, '\0');
        let (Some(path), Some(line), Some(text)) = (fields.next(), fields.next(), fields.next()) else { continue };
        let Ok(number) = line.parse::<u32>() else { continue };
        let words = text.split(|ch: char| !ch.is_alphanumeric() && ch != '_').collect::<BTreeSet<_>>();
        for (row, declared_in, lines) in words.iter().filter_map(|word| by_name.get(word)).flatten() {
            if **declared_in == path && lines.contains(&number) {
                continue;
            }
            let (places, more) = mentions.entry(row.as_str()).or_default();
            if places.len() < LISTED { places.push(format!("{path}:{line}")) } else { *more += 1 }
        }
    }
    let list = mentions.into_iter().map(|(row, (places, more))| {
        let mut entry = json!({"declaration": row, "places": places});
        if more > 0 {
            entry["omitted"] = more.into();
        }
        entry
    });
    answer["mentioned_in_text"] = Value::Array(list.collect());
}
