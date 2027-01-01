//! Owns what the model is told about a failed check beyond its output.

use std::sync::Arc;
use std::time::SystemTime;

use codex_command_analysis::failure::Problem;
use codex_command_analysis::failure::progress;
use serde_json::Value;
use serde_json::json;

use super::Run;
use super::Suspects;
use super::explain_helpers;
use super::failures_in_a_row;
use super::suspects::Author;
use super::suspects::Role;
use super::suspects::Suspect;
use crate::session::session::Session;

const MAX_FILES: usize = 8;
const MAX_PROBLEMS: usize = 3;
const MAX_MESSAGE_CHARS: usize = 160;
/// From here on, going back is worth a thought.
const REPEATED: usize = 2;

const CAUSE_IN_CHANGES: &str = "changed_since_pass is what differs from the files with which this check last passed, so the cause is in there or outside of the tracked files.";
const CAUSE_MENTIONED: &str = "The errors are in files that did not change since this check last passed, so they are consequences. Their notes mention mentioned_and_changed: start there.";
const CAUSE_ELSEWHERE: &str = "The errors are in files that did not change since this check last passed, so they are consequences: start with changed_since_pass.";
const CAUSE_OF_OTHERS: &str = "The errors are in files that did not change since this check last passed, so they are consequences of what other sessions changed. Do not finish or revert their change. If your code has to follow it, change your code.";
const NOTHING_CHANGED: &str = "No tracked or new file differs from those with which this check last passed. Look at tools, environment, ignored files or a result that varies, not at the source.";
const NOT_ADDRESSED: &str = "The problems are the same as before your last edits, so those edits did not reach the cause.";

const ISOLATE: &str = "await isolate_failure(call_id)";
const RESTORE: &str = "await restore_last_pass(call_id)";
const ISOLATE_EXPLAINED: &str = "await isolate_failure(call_id) runs the check in a private copy of the checkout, on the files that passed and then with your changes alone. It tells whether your changes or those of others break it, and which files of yours. The first run there builds from scratch.";
const RESTORE_EXPLAINED: &str = "await restore_last_pass(call_id) puts the files that only you changed back to those that passed.";

pub(super) async fn build(session: &Session, run: &Arc<Run>) -> Option<String> {
    let failure = run.failure.as_ref()?;
    let row = failures_in_a_row(session, run);
    let suspects = run.suspects(session).await;
    let is_source = failure.class.source_can_fix();
    // The output alone says all about a first failure of a check that nobody saw pass.
    if suspects.is_none() && is_source && row.len() < REPEATED {
        return None;
    }
    let mut notes = Vec::from_iter(failure.class.remedy());
    let mut report = json!({
        "call_id": run.launch.call_id, "command": run.launch.command, "class": failure.class,
    });
    if let [.., earlier, _] = row.as_slice()
        && let Some(before) = &earlier.failure
    {
        let progress = progress(before, failure);
        let is_standing = progress.cleared == 0 && progress.new.is_empty() && !progress.same.is_empty();
        if is_standing && edited_between(earlier, run).await {
            notes.push(NOT_ADDRESSED);
        }
        report["failures_in_a_row"] = row.len().into();
        report["since_previous_failure"] = json!({
            "cleared": progress.cleared, "new": progress.new.len(), "same": progress.same.len(),
        });
        if !is_standing && !progress.same.is_empty() {
            report["same"] = progress.same.iter().take(MAX_PROBLEMS).map(shown).collect::<Vec<_>>().into();
        }
    }
    if let Some(suspects) = &suspects {
        let cause = describe(&mut report, suspects);
        // What settles a failure of the environment is not in the files.
        notes.extend(Some(cause).filter(|_| is_source || suspects.files.is_empty()));
        let next = next(run, suspects, is_source, row.len());
        if !next.is_empty() {
            let explain = explain_helpers(session);
            report["next"] = next.into_iter().map(|(call, explained)| if explain { explained } else { call })
                .collect::<Vec<_>>().into();
        }
    }
    if !notes.is_empty() {
        report["note"] = notes.join(" ").into();
    }
    session.record_diagnostic("check_history", report.clone()).await;
    Some(report.to_string())
}

/// The helpers that can get further than a look at the changed files, as a call and with its explanation.
fn next(run: &Run, suspects: &Suspects, is_source: bool, failures: usize) -> Vec<(&'static str, &'static str)> {
    if !run.launch.has_helpers {
        return Vec::new();
    }
    let (own, all) = (suspects.by(Author::Own).count(), suspects.files.len());
    // With own changes alone the output mostly tells which one it is. A second failure shows that it did not.
    let is_plain = all == own && (all < 2 || failures < REPEATED && suspects.files.iter().any(|file| file.role != Role::Silent));
    let mut next = Vec::new();
    if is_source && all > 0 && !is_plain && run.launch.work.is_some() {
        next.push((ISOLATE, ISOLATE_EXPLAINED));
    }
    if own > 0 && failures >= REPEATED {
        next.push((RESTORE, RESTORE_EXPLAINED));
    }
    next
}

/// Adds the changed files, and returns what they say about the cause.
fn describe(report: &mut Value, suspects: &Suspects) -> &'static str {
    let seconds = SystemTime::now().duration_since(suspects.passed_at).unwrap_or_default().as_secs();
    report["last_passed"] = json!({"seconds_ago": seconds, "in_this_session": suspects.passed_here});
    if suspects.files.is_empty() {
        return NOTHING_CHANGED;
    }
    let mut changed = json!({});
    for (name, author) in [("yours", Author::Own), ("other_sessions", Author::Other), ("not_recorded", Author::Unrecorded)] {
        let files = files(suspects.by(author));
        if !files.is_empty() {
            changed[name] = files.into();
        }
    }
    report["changed_since_pass"] = changed;
    let with = |role| files(suspects.files.iter().filter(move |file| file.role == role));
    let (named, mentioned) = (with(Role::Named), with(Role::Mentioned));
    let in_unchanged_files = named.is_empty() && !suspects.named_unchanged.is_empty();
    if !named.is_empty() {
        report["with_errors_and_changed"] = named.into();
    }
    if !in_unchanged_files {
        return CAUSE_IN_CHANGES;
    }
    // What explains the errors: the files that they mention, or else any change.
    let explains = |file: &&Suspect| mentioned.is_empty() || file.role == Role::Mentioned;
    let is_of_others = suspects.files.iter().filter(explains).all(|file| file.author == Author::Other);
    let cause = match (is_of_others, mentioned.is_empty()) {
        // To send this session to their files would contradict the notice that names their authors.
        (true, _) => CAUSE_OF_OTHERS,
        (false, true) => CAUSE_ELSEWHERE,
        (false, false) => CAUSE_MENTIONED,
    };
    if !mentioned.is_empty() {
        report["mentioned_and_changed"] = mentioned.into();
    }
    cause
}

/// The first of them, and how many there are beyond those.
fn files<'a>(files: impl Iterator<Item = &'a Suspect>) -> Vec<String> {
    let mut paths = files.map(|file| file.path.clone()).collect::<Vec<_>>();
    let more = paths.len().saturating_sub(MAX_FILES);
    if more > 0 {
        paths.truncate(MAX_FILES);
        paths.push(format!("and {more} more"));
    }
    paths
}

fn shown(problem: &Problem) -> String {
    let message = match problem.message.char_indices().nth(MAX_MESSAGE_CHARS) {
        Some((end, _)) => format!("{} …", problem.message[..end].trim_end()),
        None => problem.message.clone(),
    };
    let place = [&problem.code, &problem.path].into_iter().flatten().cloned().collect::<Vec<_>>().join(" ");
    if place.is_empty() { message } else { format!("{place}: {message}") }
}

async fn edited_between(earlier: &Run, later: &Run) -> bool {
    match (earlier.moment().await, later.moment().await) {
        (Some(earlier), Some(later)) => earlier.tree != later.tree,
        _ => false,
    }
}
