//! Assess completion evidence and run the admitted stop hook before publication.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::build_hook_prompt_message;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;

use crate::hook_runtime::run_turn_stop_hooks;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;

/// Test files by common convention: a test directory or a test-named file.
/// This only selects paths for the advisory below; it discovers no tests.
fn conventional_test_path(path: &str, include_spec_dirs: bool) -> bool {
    const TEST_DIRECTORIES: [&str; 3] = ["test", "tests", "__tests__"];
    const TEST_SUFFIXES: [&str; 6] = [
        "_test.py",
        "_tests.py",
        "_test.go",
        "_test.rs",
        "_tests.rs",
        "_spec.rb",
    ];
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let mut components = normalized.split('/').collect::<Vec<_>>();
    let Some(name) = components.pop() else {
        return false;
    };
    components
        .iter()
        .any(|component| {
            TEST_DIRECTORIES.contains(component)
                || component.ends_with(".tests")
                || (include_spec_dirs && matches!(*component, "spec" | "specs"))
        })
        || name.starts_with("test_")
        || matches!(name, "tests.rs" | "conftest.py")
        || TEST_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// Display paths of existing files whose existing tests this turn edited or
/// removed: test items in Rust and Python outlines, including inline
/// `#[cfg(test)]` modules, or conventional test files. Adding a test changes
/// no existing assertion and is not reported.
#[derive(Default)]
struct ExistingTestChanges {
    changed: Vec<String>,
    possible: Vec<String>,
    incomplete: Vec<(String, &'static str)>,
}

fn changed_existing_tests(
    files: Vec<(String, String, Option<String>)>,
    cancellation: &CancellationToken,
    deadline: std::time::Instant,
) -> ExistingTestChanges {
    let check = || {
        if cancellation.is_cancelled() {
            Err("analysis_cancelled")
        } else if std::time::Instant::now() >= deadline {
            Err("shared_analysis_budget_exhausted")
        } else {
            Ok(())
        }
    };
    let analyze_file = |path: &str, before: &str, after: Option<&str>| {
        check()?;
        // A spec directory can contain production schemas. For supported
        // languages use actual test scopes; keep the path fallback on errors.
        let conventional = conventional_test_path(path, false);
        check()?;
        // The outline API observes the deadline inside the parser; check turn
        // cancellation again before using its result or starting the fallback.
        let outline =
            codex_tool_artifacts::source::code_sections::existing_tests_changed(path, before, after, conventional, deadline);
        check()?;
        match outline {
            Ok(changed) => Ok((changed, false, None)),
            Err(gap) => {
                // A failed/unsupported outline is not evidence of unchanged
                // tests. Keep the conventional-file fallback and expose its
                // uncertainty separately, without blaming an unproven edit.
                let conventional = conventional || conventional_test_path(path, true);
                let possible = conventional && rewrites_original_lines(before, after, check)?;
                let incomplete =
                    (conventional || path.rsplit_once('.').is_some_and(|(_, ext)|
                        ext.eq_ignore_ascii_case("rs") || ext.eq_ignore_ascii_case("py")))
                        .then(|| gap.label());
                Ok((false, possible, incomplete))
            }
        }
    };

    let mut result = ExistingTestChanges::default();
    let mut files = files.into_iter();
    while let Some((path, before, after)) = files.next() {
        match analyze_file(&path, &before, after.as_deref()) {
            Ok((changed, possible, incomplete)) => {
                if changed {
                    result.changed.push(path.clone());
                } else if possible {
                    result.possible.push(path.clone());
                }
                if let Some(gap) = incomplete {
                    result.incomplete.push((path, gap));
                }
            }
            Err(cutoff) => {
                // These paths were not fully analyzed, not proved unchanged.
                result.incomplete.push((path, cutoff));
                result
                    .incomplete
                    .extend(files.map(|(path, ..)| (path, cutoff)));
                break;
            }
        }
    }
    result
}

fn rewrites_original_lines(
    mut before: &str,
    after: Option<&str>,
    check: impl Fn() -> Result<(), &'static str>,
) -> Result<bool, &'static str> {
    // Match similar's line tokens (LF, CRLF and lone CR, retaining the
    // terminator), but walk lazily so we can stop between comparisons.
    fn next_line<'a>(remaining: &mut &'a str) -> Option<&'a str> {
        if remaining.is_empty() {
            return None;
        }
        let end = remaining.find(['\r', '\n']).map_or(remaining.len(), |index| {
            if remaining.as_bytes()[index..].starts_with(b"\r\n") {
                index + 2
            } else {
                index + 1
            }
        });
        let (line, rest) = remaining.split_at(end);
        *remaining = rest;
        Some(line)
    }

    check()?;
    let Some(mut remaining) = after else {
        return Ok(true);
    };
    // Each original line must survive in order, including repeat occurrences.
    while let Some(line) = next_line(&mut before) {
        check()?;
        loop {
            let candidate = next_line(&mut remaining);
            check()?;
            match candidate {
                Some(candidate) if candidate == line => break,
                Some(_) => check()?,
                None => return Ok(true),
            }
        }
        check()?;
    }
    Ok(false)
}

/// An edited or removed existing test can change what the suite asserts, and
/// a final answer need not mention it, so completion names those files.
fn changed_tests_advisory(paths: &[String]) -> Option<String> {
    (!paths.is_empty()).then(|| {
        format!(
            "This turn modified or deleted existing test files; review any changed expectations or execution policy: {}.",
            serde_json::to_string(paths).unwrap_or_else(|error| panic!("path inventory is JSON serializable: {error:?}"))
        )
    })
}

fn incomplete_test_evidence_advisory(paths: &[(String, &'static str)]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let mut by_reason = std::collections::BTreeMap::<_, Vec<&str>>::new();
    for (path, reason) in paths {
        by_reason.entry(*reason).or_default().push(path.as_str());
    }
    Some(format!(
        "Existing-test evidence could not be fully assessed; paths by analysis gap: {}. Do not treat this as proof that tests were unchanged or attribute uncertain edits to this turn.",
        serde_json::to_string(&by_reason).unwrap_or_else(|error| panic!("path inventory is JSON serializable: {error:?}"))
    ))
}

/// Attribution uncertainty applies to all content, not just existing tests.
fn uncertain_content_advisory(paths: &[String]) -> Option<String> {
    let paths = paths.iter().fold(std::collections::BTreeMap::new(), |mut unique, path| {
        let key = if cfg!(windows) {
            path.replace('\\', "/").to_ascii_lowercase()
        } else {
            path.clone()
        };
        unique.entry(key).or_insert_with(|| path.clone());
        unique
    }).into_values().collect::<Vec<_>>();
    (!paths.is_empty()).then(|| format!(
        "File-content before/after attribution is uncertain: {}. Do not attribute uncertain edits to this turn or treat this as proof that these files were unchanged.",
        serde_json::to_string(&paths).unwrap_or_else(|error| panic!("path inventory is JSON serializable: {error:?}"))
    ))
}

#[derive(Default)]
pub(super) struct CompletionStopHookReport {
    /// A label for the answer. Only `should_block` and `should_stop` hold it back.
    failure: Option<String>,
    pub(super) mutation_receipt: Option<crate::tools::parallel::WorkspaceHookMutationReceipt>,
    pub(super) should_block: bool,
    pub(super) continuation_prompt: Option<ResponseItem>,
    pub(super) continuation_feedback: Vec<String>,
    pub(super) should_stop: bool,
    pub(super) stop_reason: Option<String>,
}

/// Coalesce only repeated notifications for the same exact input pins.
/// The assessment itself remains complete for replay, resume and handoff.
#[derive(Default)]
struct InputPinWarning(std::sync::Mutex<Option<String>>);

fn completion_verification_warning(
    sess: &Session,
    execution: &TurnExecutionControl,
    assessment: &codex_protocol::protocol::TurnCompletionAssessment,
) -> Option<String> {
    // Final prose is not an evidence owner. Never classify quoted text,
    // table formatting or a short user message as proof of fulfillment.
    let plan = execution.unresolved_plan().filter(|plan| {
        assessment.failed_checks.is_empty()
            && assessment.validation_uncertainty.is_none()
            && assessment.verification_gaps.len() == plan.obligations.unresolved.len()
            && plan.obligations.unresolved.iter().all(|id| {
                id.starts_with("pin-") && plan.original_input_sources.contains_key(id)
            })
    });
    let previous = sess.services.session_extension_data.get_or_init(InputPinWarning::default);
    let mut revision = previous.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(plan) = plan {
        if revision.as_ref() == Some(&plan.revision) {
            return None;
        }
        *revision = Some(plan.revision.clone());
        let ids = &plan.obligations.unresolved;
        let first = ids.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        let more = if ids.len() > 3 { ", …" } else { "" };
        return Some(format!(
            "Unresolved user inputs ({}): {first}{more}. Plan revision {}. This turn is not a verified completion of that scope.",
            ids.len(), plan.revision,
        ));
    }
    *revision = None;
    drop(revision);
    assessment.verification_warning()
}

pub(super) fn completion_stop_hook_event(source: &SessionSource) -> Option<codex_hooks::HookEventName> {
    match source {
        SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            ..
        }) => Some(codex_hooks::HookEventName::SubagentStop),
        SessionSource::SubAgent(_) => None,
        _ => Some(codex_hooks::HookEventName::Stop),
    }
}

pub(super) async fn assess_completion_state(
    sess: &Session,
    turn_context: &TurnContext,
    execution: &TurnExecutionControl,
    tracker: &SharedTurnDiffTracker,
    mutation_revision: u64,
    hook: &CompletionStopHookReport,
    work_moved: bool,
    delivery: Option<&crate::session::candidate_review::DeliveryScope>,
    native_delivery_environment: Option<&crate::session::turn_context::TurnEnvironment>,
    cancellation: &CancellationToken,
) -> codex_protocol::protocol::TurnCompletionAssessment {
    let (changed_existing, uncertain_contents) = {
        let tracker = tracker.lock().await;
        (
            tracker.changed_existing_contents(),
            tracker.uncertain_content_paths(),
        )
    };
    // One scan budget includes queueing and the conventional fallback.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let analysis_cancellation = cancellation.clone();
    let unavailable = changed_existing
        .iter()
        .map(|(path, ..)| (path.clone(), "analysis_worker_unavailable"))
        .collect();
    let mut changed_tests = tokio::task::spawn_blocking(move || {
        changed_existing_tests(changed_existing, &analysis_cancellation, deadline)
    })
    .await
    .unwrap_or_else(|_| ExistingTestChanges {
        incomplete: unavailable,
        ..Default::default()
    });
    changed_tests.incomplete.sort();
    changed_tests.incomplete.dedup();
    let hook_may_have_changed_state = hook.mutation_receipt.is_some();
    let hook_gap = hook_may_have_changed_state.then(|| {
        // Matching proof inputs cannot establish the absence of other effects.
        "A Stop/SubagentStop hook may have changed workspace state. Earlier validation does not cover effects outside the re-observed inputs. The hook was not replayed to verify its effects.".to_string()
    });
    let mut assessment = execution.completion_assessment(mutation_revision, hook_gap);
    assessment.advisories.extend(hook.failure.clone());
    if let Some(ledger) = turn_context.extension_data.get::<codex_verification::ledger::Ledger>() {
        if let Some(gap) = ledger.completion_gap() {
            crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
                &mut assessment.task_disposition, "unsettled behavioral evidence",
            );
            assessment.verification_gaps.push(gap);
        }
        if let Some(features) = ledger.unverified() {
            assessment.advisories.push(format!("The latest result was not verified: {features}."));
        }
    }
    if execution.has_pending_validation_for_stop() {
        assessment.verification_gaps.push(
            "A check started in this turn had no result when the answer was sent.".into(),
        );
    }
    assessment.advisories.extend(crate::tools::reruns::completion_notes(sess, turn_context, tracker).await);
    let mut stale_delivery = false;
    if !turn_context.session_source.is_non_root_agent()
        && (execution.plan_snapshot().is_some() || delivery.is_some())
    {
        let (current, coverage) = crate::session::candidate_review::current(sess, turn_context, tracker).await;
        if let Some(scope) = delivery {
            stale_delivery = if hook_may_have_changed_state {
                !scope.unchanged_after_hook(sess, turn_context).await
            } else {
                !current.is_ok_and(|now| scope.matches(&now))
            };
        }
        if let Some(coverage) = coverage {
            if let Some(gap) = coverage.gap {
                crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
                    &mut assessment.task_disposition, "candidate review coverage",
                );
                assessment.verification_gaps.push(gap);
            }
            assessment.advisories.extend(coverage.notices);
            if let Some(disposition) = assessment.task_disposition.as_mut() {
                disposition.evidence_refs.extend(coverage.references);
            }
        }
    }
    // The answer is still delivered. A hook's own effects are already named above.
    let moved = if stale_delivery {
        Some("The reviewed work changed before this answer was sent. The review does not cover its current state.")
    } else if work_moved && !hook_may_have_changed_state {
        Some("The work changed after this answer was written. The answer and earlier checks may not cover its current state.")
    } else {
        None
    };
    if let Some(gap) = moved {
        crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
            &mut assessment.task_disposition, "work changed before publication",
        );
        assessment.verification_gaps.push(gap.into());
    }
    // A native final can bypass the next sampling pass and its input notice.
    if let Some(environment) = native_delivery_environment {
        let drift = crate::tools::handlers::workspace::compilation::reconcile(
            sess, turn_context, Some(environment),
        ).await;
        if !drift.changes.is_empty() {
            assessment.advisories.push(
                "Named compilation inputs changed since admission. The result does not verify the current revision.".into(),
            );
        }
        if drift.incomplete {
            assessment.advisories.push("Compilation input recheck was incomplete.".into());
        }
    }
    if let Some(advisory) = changed_tests_advisory(&changed_tests.changed) {
        assessment.advisories.push(advisory);
    }
    if !changed_tests.possible.is_empty() {
        assessment.advisories.push(format!(
            "Files matching test naming conventions were modified or deleted; review possible changes to expectations or execution policy. Test changes were not confirmed: {}.",
            serde_json::to_string(&changed_tests.possible)
                .unwrap_or_else(|error| panic!("path inventory is JSON serializable: {error:?}"))
        ));
    }
    if let Some(advisory) = incomplete_test_evidence_advisory(&changed_tests.incomplete) {
        assessment.advisories.push(advisory);
    }
    if let Some(advisory) = uncertain_content_advisory(&uncertain_contents) {
        assessment.advisories.push(advisory);
    }
    if let Some(message) = completion_verification_warning(sess, execution, &assessment) {
        // A truthful limitation is allowed, but must not silently look like
        // verified task completion. Do not auto-loop on a genuine blocker.
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
            .await;
        sess.note_steering(turn_context, "warning", "unverified_completion_warning").await;
    }
    if !assessment.advisories.is_empty() {
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!("Completion advisory: {}", assessment.advisories.join(" ")),
            }),
        )
        .await;
        sess.note_steering(turn_context, "warning", "completion_advisory").await;
    }
    assessment
}

pub(super) async fn run_completion_stop_hook(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    stop_hook_active: bool,
    last_agent_message: Option<String>,
    candidate_withheld: bool,
    tracker: &SharedTurnDiffTracker,
    cancellation: &CancellationToken,
) -> CodexResult<CompletionStopHookReport> {
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    // Use the same hook registry and dispatch evidence for the workspace lease
    // decision, the preview and execution.
    let parent = crate::hook_runtime::lifecycle_owner(turn_context);
    let (owner, owner_turn, owner_tracker, owner_cancel) = match &parent {
        Some(p) => (&p.session, &p.turn, &p.tracker, &p.cancel),
        None => (sess, turn_context, tracker, cancellation),
    };
    let hooks = owner.hooks();
    let dispatched_mcp_servers = owner_turn.dispatched_mcp_servers();
    let event = completion_stop_hook_event(&turn_context.session_source);
    let (stop, mutation_receipt, failure) = if event.is_some_and(|event| {
        hooks.has_terminal_handler_for(event, &dispatched_mcp_servers)
    }) {
        // Configuration can refresh while an answer is streaming. Do not run
        // newly admitted effects against a candidate that already escaped the
        // publication fence. A fresh completion attempt can hold it normally.
        if last_agent_message.is_some() && !candidate_withheld {
            return Ok(CompletionStopHookReport {
                failure: Some("Completion hooks changed while this answer was being written, so none ran for it.".into()),
                ..Default::default()
            });
        }
        let hook_session = Arc::clone(sess);
        let hook_turn = Arc::clone(turn_context);
        let hook_owner = Arc::clone(owner_turn);
        let result = crate::tools::parallel::run_workspace_hook_with_receipt(
            Arc::clone(owner),
            Arc::clone(owner_turn),
            Arc::clone(owner_tracker),
            owner_cancel.clone(),
            async move {
                run_turn_stop_hooks(
                    &hook_session,
                    &hook_turn,
                    &hook_owner,
                    &hooks,
                    &dispatched_mcp_servers,
                    stop_hook_active,
                    last_agent_message,
                )
                .await
            },
        )
        .await;
        match result {
            Ok((observed, receipt)) => {
                let receipt = if parent.is_some() && receipt.is_some() {
                    // Parent and worker trackers have independent revision spaces.
                    Some(crate::tools::parallel::WorkspaceHookMutationReceipt::record(sess, tracker).await)
                } else { receipt };
                (observed.stop, receipt, observed.failure)
            }
            Err(error) => (
                codex_hooks::StopOutcome::default(),
                None,
                Some(format!("Completion hooks failed and were ignored: {error}. Their effects are not assumed absent.")),
            ),
        }
    } else {
        (codex_hooks::StopOutcome::default(), None, None)
    };
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let continuation_prompt = stop
        .should_block
        .then(|| build_hook_prompt_message(&stop.continuation_fragments))
        .flatten();
    if stop.should_block && continuation_prompt.is_none() {
        let reason = stop
            .block_reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default();
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!(
                    "Stop hook blocked completion without actionable feedback{reason}."
                ),
            }),
        )
        .await;
    }
    Ok(CompletionStopHookReport {
        failure,
        mutation_receipt,
        should_block: stop.should_block,
        continuation_prompt,
        continuation_feedback: stop
            .continuation_fragments
            .iter()
            .map(|fragment| fragment.text.clone())
            .collect(),
        should_stop: stop.should_stop,
        stop_reason: stop.stop_reason,
    })
}
