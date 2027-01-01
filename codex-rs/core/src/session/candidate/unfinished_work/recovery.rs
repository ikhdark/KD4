//! Restore the last unfinished inventory and the committed changes of turns cut short.

use super::CommandEdit;
use super::RECORD_KIND;
use super::Session;
use super::TurnContext;
use super::UnfinishedWork;
use crate::turn_diff_tracker::MovedFile;
use codex_protocol::items::TurnItem;
use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeSet;
use std::time::Duration;
use std::time::SystemTime;

use super::super::COMMAND_EDITS;

/// A command's rollout item records what ran, not which files actually changed.
/// Keep just the changed endpoint identities, never their bodies or the whole inventory.
pub(crate) async fn save_command_edits(
    session: &Session, turn: &TurnContext, edits: &[CommandEdit], moved: Vec<MovedFile>,
) {
    if turn.session_source.is_non_root_agent() || edits.is_empty() {
        return;
    }
    session.record_diagnostic(COMMAND_EDITS, json!({"turn_id": turn.sub_id, "edits": edits})).await;
    if moved.is_empty() {
        return;
    }
    // A run between an edit and a pure rename used the old path. Check that exact
    // version before carrying its coverage over to the surviving name.
    let Ok(moves) = tokio::task::spawn_blocking(move || {
        moved.into_iter().filter_map(MovedFile::observed).collect::<Vec<_>>()
    }).await else { return };
    if moves.is_empty() {
        return;
    }
    let judgement = crate::tools::runs::judge(session, moves.iter().map(|(edit, ..)| edit.clone()).collect()).await;
    let work = super::super::work(turn);
    let moves = moves.into_iter().map(|(old, path, hash)| (old.path, (path, hash))).collect::<std::collections::BTreeMap<_, _>>();
    let contents = moves.values().map(|(path, hash)| (path.clone(), Some(hash.clone()))).collect();
    let prior = moves.iter().map(|(path, (_, hash))| (path.clone(), Some(hash.clone()))).collect();
    let prior = work.record_runs(&prior, &Default::default(), judgement.outcomes, |_| true);
    let outcomes = prior.outcomes.into_iter().filter_map(|mut run| {
        let (destination, _) = moves.get(&run.path)?;
        run.linked_path.get_or_insert(run.path);
        run.path = destination.clone();
        Some(run)
    }).collect();
    work.record_runs(&contents, &Default::default(), outcomes, |_| true);
}

/// Find the last saved inventory and only the unrecorded suffix to replay. The
/// normal resume path may already have appended a ProcessLost abort. An answered
/// turn without an inventory, or a rollback, ends inheritance.
fn tail<'a>(session: &Session, items: &'a [RolloutItem]) -> (Option<&'a Value>, &'a [RolloutItem]) {
    let mut first = items.len();
    let mut completed = false;
    for (index, item) in items.iter().enumerate().rev() {
        match item {
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(_)) => break,
            RolloutItem::EventMsg(EventMsg::TurnComplete(_)) => completed = true,
            RolloutItem::EventMsg(EventMsg::TurnStarted(_)) => {
                if completed {
                    break;
                }
                first = index;
            }
            RolloutItem::SessionDiagnostics(row) if row.thread_id == session.thread_id => {
                if let Some(saved) = row.observations.iter().rev().find(|saved| saved["kind"] == RECORD_KIND) {
                    return (Some(&saved["data"]), &items[first..]);
                }
            }
            _ => {}
        }
    }
    (None, &items[first..])
}

pub(in crate::session) async fn restore_unfinished_work(session: &Session, items: &[RolloutItem]) {
    let known = &session.services.session_extension_data;
    known.remove::<UnfinishedWork>();
    let (record, interrupted) = tail(session, items);
    let mut work = record.and_then(UnfinishedWork::restored);
    if !interrupted.is_empty() {
        let plan = session.services.plan_store.execution_snapshot().await;
        let current = work.get_or_insert_with(|| {
            // Reconstruct the dispatch boundary from the restored plan. Do not
            // bring back completed workers from earlier, answered turns.
            let mut previous = BTreeSet::new();
            if let Some(plan) = &plan {
                previous.extend(plan.completed_requirement_ids.iter().cloned());
                let turns = interrupted.iter().filter_map(|item| match item {
                    RolloutItem::EventMsg(EventMsg::TurnStarted(start)) => Some(start.turn_id.as_str()),
                    _ => None,
                }).collect::<BTreeSet<_>>();
                let sender = session.thread_id.to_string();
                for (id, spawn) in plan.repair_lineage().candidate_delegations(&BTreeSet::new()) {
                    if spawn.is_some_and(|s| s.sender_thread_id == sender && turns.contains(s.turn_id.as_str())) {
                        previous.remove(&format!("{INVENTORY_ID_PREFIX}{id}"));
                    }
                }
            }
            UnfinishedWork::new(previous)
        });
        current.go_on();
        // A torn final record must not erase the earlier committed effects or turn
        // the surviving prefix into a claim of complete coverage.
        current.missing_baseline |= codex_rollout::ensure_rollout_source_integrity(items).is_err();
        replay(session, current, interrupted);
    }
    let Some(work) = work else { return };
    // The saved endpoint and the file on disk can differ after an interruption.
    if let Ok(work) = tokio::task::spawn_blocking(move || {
        work.endpoints.refresh();
        work
    }).await {
        known.insert(work);
    }
}

fn replay(session: &Session, work: &mut UnfinishedWork, items: &[RolloutItem]) {
    let mut active = None;
    for item in items {
        match item {
            RolloutItem::EventMsg(EventMsg::TurnStarted(start)) => active = Some(start.turn_id.as_str()),
            RolloutItem::EventMsg(EventMsg::TurnAborted(_)) => active = None,
            RolloutItem::EventMsg(EventMsg::ItemCompleted(end))
                if end.thread_id == session.thread_id && active == Some(end.turn_id.as_str()) =>
            {
                let TurnItem::FileChange(file) = &end.item else { continue };
                if let Some(effects) = &file.effects {
                    let at = SystemTime::UNIX_EPOCH + Duration::from_millis(end.completed_at_ms.max(0) as u64);
                    work.missing_baseline |= !work.endpoints.replay_patch(effects, at);
                } else if file.status == Some(codex_protocol::protocol::PatchApplyStatus::Completed) {
                    work.missing_baseline = true;
                }
            }
            RolloutItem::SessionDiagnostics(row) if row.thread_id == session.thread_id && active.is_some() => {
                for observation in &row.observations {
                    let data = &observation["data"];
                    if observation["kind"] == COMMAND_EDITS && data["turn_id"].as_str() == active {
                        match serde_json::from_value::<Vec<CommandEdit>>(data["edits"].clone()) {
                            Ok(edits) => { let _ = work.endpoints.record_command_edits(&edits); }
                            Err(_) => work.missing_baseline = true,
                        }
                    }
                }
            }
            _ => {}
        }
    }
}
