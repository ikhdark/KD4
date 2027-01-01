//! Merge live and recovered observations only for the candidate revision being assessed.

use super::Contents;
use super::UnfinishedWork;
use codex_verification::runs::Miss;
use codex_verification::runs::Ran;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Saved again at the end of each turn of the work, so neither its edits nor its runs may add up.
const MAX_OUTCOMES: usize = 256;
/// An earlier revision of a file matters only if an edit returns to it.
const MAX_EARLIER_REVISIONS: usize = 2;

#[derive(Default)]
pub(in crate::session::candidate) struct History {
    /// The newest result of each case, oldest first.
    pub(in crate::session::candidate) outcomes: Vec<Ran>,
    pub(in crate::session::candidate) covered: BTreeSet<PathBuf>,
    pub(in crate::session::candidate) failed: BTreeMap<PathBuf, (String, Miss)>,
    pub(in crate::session::candidate) advisories: Vec<(String, Miss)>,
    /// For an open file: another file that had the same content when a command ran it.
    pub(in crate::session::candidate) elsewhere: BTreeMap<PathBuf, (PathBuf, String)>,
}

/// An old layout chain must still be provable, including after a classifier upgrade.
fn applicable(
    actual: &Option<String>, origin: Option<&String>, prior: &Option<String>, prior_origin: Option<&String>,
) -> bool {
    match origin {
        Some(sha) => prior.is_some() && (prior.as_ref() == Some(sha) || prior_origin == Some(sha)),
        None => prior_origin.is_none() && actual == prior,
    }
}

/// Keeps the newest rows, and what says something about a file as it is now before the rest:
/// first its failures, which a lost row would hide.
fn bound(outcomes: &mut Vec<Ran>, is_current: impl Fn(&Ran) -> bool) {
    outcomes.sort_by(|a, b| b.order().cmp(&a.order()));
    let mut earlier = BTreeMap::<PathBuf, Vec<Option<String>>>::new();
    outcomes.retain(|run| {
        if is_current(run) {
            return true;
        }
        let revisions = earlier.entry(run.path.clone()).or_default();
        if revisions.contains(&run.source_sha256) {
            return true;
        }
        revisions.push(run.source_sha256.clone());
        revisions.len() <= MAX_EARLIER_REVISIONS
    });
    outcomes.sort_by_key(|run| (!is_current(run), run.covers()));
    outcomes.truncate(MAX_OUTCOMES);
}

impl UnfinishedWork {
    pub(in crate::session::candidate) fn record_runs(
        &self,
        contents: &Contents,
        origins: &BTreeMap<PathBuf, String>,
        live: Vec<Ran>,
        carry: impl Fn(&Ran) -> bool,
    ) -> History {
        let mut seen = self.seen();
        let mut history = History::default();
        // Version-one hashes can have no launch identity. Never invent one from a timestamp.
        for (path, sha) in contents {
            if let Some(prior) = seen.ran.get(path)
                && applicable(sha, origins.get(path), prior, seen.layout_origins.get(path))
            {
                history.covered.insert(path.clone());
            }
        }
        let mut current = BTreeMap::new();
        for mut run in live {
            let Some(sha) = contents.get(&run.path) else { continue };
            run.source_sha256 = sha.clone();
            run.layout_origin = origins.get(&run.path).cloned();
            current.entry((run.occurrence.clone(), run.path.clone())).or_insert(run);
        }
        // Repeated assessment sees the same launches. A final result for a previously
        // live process updates that occurrence rather than adding a second one.
        seen.outcomes.retain(|run| {
            let Some(sha) = contents.get(&run.path) else { return true };
            if !applicable(sha, origins.get(&run.path), &run.source_sha256, run.layout_origin.as_ref()) {
                // A temporarily different revision may be reverted to the same recorded hash.
                return true;
            }
            // A provisional success and the same launch's final failure are not two runs.
            // Recompute coverage from the linked outcomes instead of its legacy shadow hash.
            if run.covers() {
                history.covered.remove(&run.path);
            }
            current.entry((run.occurrence.clone(), run.path.clone())).or_insert_with(|| run.clone());
            false
        });
        for path in contents.keys() {
            if !history.covered.contains(path) && let Some(prior) = seen.ran.get(path)
                && applicable(&contents[path], origins.get(path), prior, seen.layout_origins.get(path))
            {
                seen.ran.remove(path);
                seen.layout_origins.remove(path);
            }
        }
        let mut outcomes = current.into_values().collect::<Vec<_>>();
        outcomes.sort_by(|a, b| a.order().cmp(&b.order()));
        for run in outcomes.iter().filter(|run| run.covers()) {
            history.covered.insert(run.path.clone());
            if carry(run) {
                seen.ran.insert(run.path.clone(), run.source_sha256.clone());
                if let Some(origin) = &run.layout_origin {
                    seen.layout_origins.insert(run.path.clone(), origin.clone());
                } else {
                    seen.layout_origins.remove(&run.path);
                }
            }
        }
        let mut settled = BTreeSet::new();
        let mut failing = BTreeSet::new();
        let mut warned = BTreeSet::new();
        for run in outcomes.into_iter().rev() {
            // A different invocation on the same source, or the same short command
            // with different arguments, is not a recheck of this failure.
            let case = (run.path.clone(), run.case_sha256.clone());
            if settled.contains(&case) || run.failure.is_some() && !failing.insert(case.clone()) {
                continue;
            }
            if let Some(reason) = run.failure {
                let note = (run.command.clone(), reason);
                history.failed.entry(run.path.clone()).or_insert_with(|| note.clone());
                // One run can have used several of the files.
                if history.covered.contains(&run.path) && warned.insert(run.occurrence.clone()) {
                    history.advisories.push(note);
                }
            } else if carry(&run) {
                settled.insert(case);
            }
            if carry(&run) {
                seen.outcomes.push(run.clone());
            }
            history.outcomes.push(run);
        }
        for (path, sha) in contents.iter().filter(|(path, sha)| sha.is_some() && !history.covered.contains(*path)) {
            // Newest first. This names a run for the reader and never covers the file.
            let twin = history.outcomes.iter().chain(&seen.outcomes)
                .find(|run| run.covers() && run.path != *path && run.source_sha256 == *sha);
            if let Some(run) = twin {
                history.elsewhere.insert(path.clone(), (run.path.clone(), run.command.clone()));
            }
        }
        history.outcomes.reverse();
        let is_current = |run: &Ran| contents.get(&run.path).is_some_and(|sha| {
            applicable(sha, origins.get(&run.path), &run.source_sha256, run.layout_origin.as_ref())
        });
        bound(&mut seen.outcomes, is_current);
        history
    }
}
