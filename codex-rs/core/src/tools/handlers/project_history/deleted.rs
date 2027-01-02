//! Owns which files that commits deleted a question of the project history is about. No turn may
//! know of them: the user or another program can have made the commit.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_git_utils::DeletedFiles;
use codex_state::TurnHistoryQuery;
use serde_json::Value;
use serde_json::json;
use tokio::sync::OnceCell;

use super::excerpt::stem;

/// The 9,000 commits of KD4 take half a second, and three without Git's commit graph.
const READ_LIMIT: Duration = Duration::from_secs(5);
const SHOWN_COMMITS: usize = 4;
const SHOWN_NAMES: usize = 8;
/// A commit that deletes more files of one folder deletes more than one feature. Its files then have
/// to match on their own.
const ONE_FEATURE: usize = 12;
const MIN_WORD_CHARS: usize = 3;
const NOTE: &str = "No tracked file has these names now. git show <commit>^:<folder>/<file> prints a file as it was.";

type Deleted = Arc<Vec<DeletedFiles>>;
/// By checkout: its commit, and what was read for that.
type Known = BTreeMap<PathBuf, (String, Arc<OnceCell<Deleted>>)>;

/// What the history up to this commit deleted. Questions that come together read it once. None when
/// Git could not say it in time.
pub(super) async fn read(checkout: PathBuf, head: String) -> Option<Deleted> {
    static KNOWN: Mutex<Known> = Mutex::new(BTreeMap::new());
    let deleted = {
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        let (commit, deleted) = known.entry(checkout.clone()).or_default();
        if *commit != head {
            (*commit, *deleted) = (head, Arc::default());
        }
        Arc::clone(deleted)
    };
    let read = deleted.get_or_try_init(|| async {
        let read = tokio::time::timeout(READ_LIMIT, codex_git_utils::deleted_files(checkout)).await;
        read.ok().and_then(Result::ok).map(Arc::new).ok_or(())
    });
    read.await.ok().cloned()
}

/// With the parts of a compound name apart.
fn words(text: &str) -> BTreeSet<String> {
    let mut spaced = String::new();
    let mut after_small = false;
    for character in text.chars() {
        if !character.is_alphanumeric() || (after_small && character.is_uppercase()) {
            spaced.push(' ');
        }
        if character.is_alphanumeric() {
            spaced.extend(character.to_lowercase());
        }
        after_small = character.is_lowercase() || character.is_numeric();
    }
    spaced.split_whitespace().map(|word| stem(word).to_owned()).collect()
}

/// `terms` are the words of the query that the search looked for, so without common ones.
pub(super) fn named_by(deleted: &[DeletedFiles], query: &TurnHistoryQuery, terms: &[String]) -> Option<Value> {
    // Anything else asks about turns, not about the project.
    if query.thread_id.is_some() || query.since_ms.is_some() {
        return None;
    }
    let searched = terms.iter().map(|term| stem(term)).collect::<BTreeSet<_>>();
    let asked = words(&query.text).into_iter()
        .filter(|word| word.chars().count() >= MIN_WORD_CHARS && word.contains(char::is_alphabetic))
        .filter(|word| searched.contains(word.as_str()))
        .collect::<BTreeSet<_>>();
    let found = deleted.iter().filter_map(|files| Some((files, matching(files, query, &asked)?))).collect::<Vec<_>>();
    if found.is_empty() {
        return None;
    }
    let rows = found.iter().take(SHOWN_COMMITS).map(|(files, names)| json!({
        "commit": files.commit_oid, "date": files.date, "subject": files.subject, "folder": files.folder,
        "files": names.iter().take(SHOWN_NAMES).collect::<Vec<_>>(),
        "other_files": files.names.len() - names.len().min(SHOWN_NAMES),
    })).collect::<Vec<_>>();
    Some(json!({"note": NOTE, "commits": rows, "more_commits": found.len() - rows.len()}))
}

/// The names that fit, best first.
fn matching<'a>(files: &'a DeletedFiles, query: &TurnHistoryQuery, asked: &BTreeSet<String>) -> Option<Vec<&'a str>> {
    let by_path = files.names.iter().map(String::as_str)
        .filter(|name| !query.files.is_empty() && query.names(&format!("{}/{name}", files.folder)))
        .collect::<Vec<_>>();
    if !by_path.is_empty() {
        return Some(by_path);
    }
    if asked.is_empty() {
        return None;
    }
    let folder = words(files.folder.rsplit('/').next().unwrap_or_default());
    let mut names = files.names.iter().map(|name| (name.as_str(), words(name))).collect::<Vec<_>>();
    if names.len() > ONE_FEATURE {
        names.retain(|(_, words)| asked.iter().all(|word| words.contains(word) || folder.contains(word)));
    }
    let together = names.iter().flat_map(|(_, words)| words).chain(&folder).collect::<BTreeSet<_>>();
    if names.is_empty() || !asked.iter().all(|word| together.contains(word)) {
        return None;
    }
    names.sort_by_key(|(_, words)| std::cmp::Reverse(asked.intersection(words).count()));
    Some(names.into_iter().map(|(name, _)| name).collect())
}
