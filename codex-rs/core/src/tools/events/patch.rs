//! Owns the completion event of a patch with its recorded effects.

use std::collections::HashMap;
use std::path::PathBuf;

use codex_apply_patch::AppliedPatchDelta;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::FileChangeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyStatus;
use codex_protocol::protocol::TurnDiffEvent;

use super::ToolEventCtx;

pub(super) enum TurnDiffTrackerUpdate<'a> {
    Track {
        environment_id: Option<String>,
        delta: &'a AppliedPatchDelta,
    },
    Invalidate,
    None,
}

pub(super) fn tracker_update_for_known_delta<'a>(
    environment_id: Option<&str>,
    delta: &'a AppliedPatchDelta,
) -> TurnDiffTrackerUpdate<'a> {
    if delta.has_no_effects() {
        TurnDiffTrackerUpdate::None
    } else {
        TurnDiffTrackerUpdate::Track {
            environment_id: environment_id.map(str::to_string),
            delta,
        }
    }
}

fn patch_effects(update: &TurnDiffTrackerUpdate<'_>) -> codex_protocol::items::FileChangeEffects {
    use codex_protocol::items::FileChangeEffect;
    let mut changes = Vec::new();
    if let TurnDiffTrackerUpdate::Track { delta, .. } = update {
        for change in delta.changes() {
            // Report writes in publication order, not lineage order.
            for endpoint in change.endpoints().source_first().rev() {
                let Some(uri) = endpoint.uri else { continue };
                changes.push(FileChangeEffect {
                    path: uri.clone(),
                    before: endpoint.before.map(str::to_owned),
                    after: endpoint.after.map(str::to_owned),
                });
            }
        }
    }
    let exact = match update {
        // FileChangeEffects contains only target paths, not retained cleanup files.
        TurnDiffTrackerUpdate::Track { delta, .. } => delta.is_exact() && !delta.has_cleanup(),
        TurnDiffTrackerUpdate::None => true,
        TurnDiffTrackerUpdate::Invalidate => false,
    };
    codex_protocol::items::FileChangeEffects { changes, exact }
}

pub(super) async fn emit_patch_end(
    ctx: ToolEventCtx<'_>,
    changes: HashMap<PathBuf, FileChange>,
    stdout: String,
    stderr: String,
    status: PatchApplyStatus,
    tracker_update: TurnDiffTrackerUpdate<'_>,
) -> CodexResult<()> {
    let effects = patch_effects(&tracker_update);
    let changed_paths = effects.changes.iter().filter(|change| change.before != change.after)
        .map(|change| change.path.to_path_buf()).collect::<std::collections::BTreeSet<_>>();
    if !effects.exact || !changed_paths.is_empty() {
        crate::tools::source_changes::published(ctx.turn, &changed_paths);
        ctx.session.invalidate_tool_history_sources(
            effects.exact.then_some(changed_paths.clone()), Some(ctx.call_id),
        ).await;
    }
    if effects.exact {
        let changed_paths = changed_paths.into_iter().collect::<Vec<_>>();
        let environment = match &tracker_update {
            TurnDiffTrackerUpdate::Track { environment_id, .. } => environment_id.as_deref(),
            _ => None,
        }.or_else(|| ctx.patch_environment.map(|environment| environment.environment_id.as_str()))
            .unwrap_or(codex_exec_server::LOCAL_ENVIRONMENT_ID);
        ctx.turn.full_suite_budget.record_compilation_input_changes(environment, &changed_paths);
    }
    let local_delta = match &tracker_update {
        TurnDiffTrackerUpdate::Track { delta, .. } if ctx.patch_environment.is_some() => Some(*delta),
        _ => None,
    };
    // Prepare only immutable payload identities on the blocking pool. Publish
    // the journal entry at the existing completion boundary, without another
    // suspension between the completed item and the history update.
    let prepared_provenance = if let Some(delta) = local_delta.filter(|delta| !delta.is_empty()) {
        let delta = AppliedPatchDelta::clone(delta);
        Some(tokio::task::spawn_blocking(move || delta.prepare_change_provenance()).await)
    } else {
        None
    };
    ctx.session
        .emit_turn_item_completed(
            ctx.turn,
            TurnItem::FileChange(FileChangeItem {
                effects: Some(effects),
                environment: ctx
                    .patch_environment
                    .map(super::super::super::session::turn_context::TurnEnvironment::provenance),
                id: ctx.call_id.to_string(),
                changes,
                status: Some(status),
                auto_approved: None,
                stdout: Some(stdout),
                stderr: Some(stderr),
            }),
        )
        .await;

    match prepared_provenance {
        Some(Ok(record)) => record(Some(&ctx.session.thread_id().to_string()), Some(ctx.call_id)),
        Some(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Some(Err(_)) => codex_apply_patch::invalidate_change_ownership_hints(),
        None
            if matches!(&tracker_update, TurnDiffTrackerUpdate::Invalidate)
                || local_delta.is_some_and(|delta| !delta.is_exact()) =>
        {
            codex_apply_patch::invalidate_change_ownership_hints();
        }
        None => {}
    }
    if let Some(tracker) = ctx.turn_diff_tracker {
        let (unified_diff, invalidation_warning) = {
            let mut guard = tracker.lock().await;
            let unified_diff = match tracker_update {
                TurnDiffTrackerUpdate::Track {
                    environment_id,
                    delta,
                } => {
                    guard.track_delta_for_call(
                        environment_id.as_deref().unwrap_or_default(),
                        delta,
                        Some(ctx.call_id),
                        Some(&ctx.session.thread_id().to_string()),
                        ctx.workspace_bridges,
                    );
                    guard.take_unified_diff_if_changed()
                }
                TurnDiffTrackerUpdate::Invalidate => {
                    guard.record_invalidation_cause(serde_json::json!({
                        "call_id": ctx.call_id, "tool": "apply_patch",
                        "mutation_class": "unknown_patch_mutation",
                    }));
                    guard.record_unknown_mutation();
                    guard.take_unified_diff_if_changed()
                }
                TurnDiffTrackerUpdate::None => None,
            };
            (
                unified_diff,
                guard.take_invalidation_warning(),
            )
        };
        if let Some(message) = invalidation_warning {
            ctx.session
                .send_event(
                    ctx.turn,
                    EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                        message: message.to_string(),
                    }),
                )
                .await;
            ctx.session.note_steering(ctx.turn, "warning", "turn_diff_notice").await;
        }
        if let Some(unified_diff) = unified_diff {
            ctx.session
                .send_event(ctx.turn, EventMsg::TurnDiff(TurnDiffEvent { unified_diff }))
                .await;
        }
    }
    Ok(())
}
