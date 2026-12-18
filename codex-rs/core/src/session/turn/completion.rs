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
fn conventional_test_path(path: &str) -> bool {
    const TEST_DIRECTORIES: [&str; 5] = ["test", "tests", "__tests__", "spec", "specs"];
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
        .any(|component| TEST_DIRECTORIES.contains(component) || component.ends_with(".tests"))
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
        let conventional = conventional_test_path(path);
        check()?;
        // The outline API observes the deadline inside the parser; check turn
        // cancellation again before using its result or starting the fallback.
        let outline =
            codex_tool_artifacts::source::code_sections::existing_tests_changed(path, before, after, conventional, deadline);
        check()?;
        match outline {
            Ok(changed) => Ok((changed, None)),
            Err(gap) => {
                // A failed/unsupported outline is not evidence of unchanged
                // tests. Keep the conventional-file fallback and expose its
                // uncertainty separately, without blaming an unproven edit.
                let changed = conventional && rewrites_original_lines(before, after, check)?;
                let incomplete =
                    (conventional || path.ends_with(".rs") || path.ends_with(".py"))
                        .then(|| gap.label());
                Ok((changed, incomplete))
            }
        }
    };

    let mut result = ExistingTestChanges::default();
    let mut files = files.into_iter();
    while let Some((path, before, after)) = files.next() {
        match analyze_file(&path, &before, after.as_deref()) {
            Ok((changed, incomplete)) => {
                if changed {
                    result.changed.push(path.clone());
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
    pub(super) failure: Option<String>,
    pub(super) mutation_receipt: Option<crate::tools::parallel::WorkspaceHookMutationReceipt>,
    pub(super) should_block: bool,
    pub(super) continuation_prompt: Option<ResponseItem>,
    pub(super) continuation_feedback: Vec<String>,
    pub(super) should_stop: bool,
    pub(super) stop_reason: Option<String>,
}

fn completion_verification_warning(
    assessment: &codex_protocol::protocol::TurnCompletionAssessment,
) -> Option<String> {
    // Final prose is not an evidence owner: quoted historical failures and
    // wording changes cannot create or discharge a mechanical verification gap.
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
    hook_may_have_changed_state: bool,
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
        changed: Vec::new(),
        incomplete: unavailable,
    });
    changed_tests.incomplete.sort();
    changed_tests.incomplete.dedup();
    let mut assessment = execution.completion_assessment(mutation_revision);
    if let Some(advisory) = changed_tests_advisory(&changed_tests.changed) {
        assessment.advisories.push(advisory);
    }
    if let Some(advisory) = incomplete_test_evidence_advisory(&changed_tests.incomplete) {
        assessment.advisories.push(advisory);
    }
    if let Some(advisory) = uncertain_content_advisory(&uncertain_contents) {
        assessment.advisories.push(advisory);
    }
    if hook_may_have_changed_state {
        // Matching proof inputs cannot establish the absence of other effects.
        assessment.verification_gaps.push("A Stop/SubagentStop hook may have changed workspace state. Earlier validation does not cover effects outside the re-observed inputs. The hook was not replayed to verify its effects.".to_string());
    }
    if let Some(message) = completion_verification_warning(&assessment) {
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
    let hooks = sess.hooks();
    let dispatched_mcp_servers = turn_context.dispatched_mcp_servers();
    let event = completion_stop_hook_event(&turn_context.session_source);
    let (stop, mutation_receipt, failure) = if event.is_some_and(|event| {
        hooks.has_terminal_handler_for(event, &dispatched_mcp_servers)
    }) {
        // Configuration can refresh while an answer is streaming. Do not run
        // newly admitted effects against a candidate that already escaped the
        // publication fence. A fresh completion attempt can hold it normally.
        if last_agent_message.is_some() && !candidate_withheld {
            return Ok(CompletionStopHookReport {
                failure: Some("Completion hooks changed during sampling; no hook was run against the already streamed answer. Submit a new request to complete with the current hooks.".into()),
                ..Default::default()
            });
        }
        let hook_session = Arc::clone(sess);
        let hook_turn = Arc::clone(turn_context);
        let result = crate::tools::parallel::run_workspace_hook_with_receipt(
            Arc::clone(sess),
            Arc::clone(turn_context),
            Arc::clone(tracker),
            cancellation.clone(),
            async move {
                run_turn_stop_hooks(
                    &hook_session,
                    &hook_turn,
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
                let failure = observed.failed.then(|| {
                    if receipt.is_some() {
                        "Completion hook failed after effects became possible; workspace effects may be unresolved. The hook was not replayed."
                    } else {
                        "Completion hook failed. See the hook result for details."
                    }.to_string()
                });
                (observed.stop, receipt, failure)
            }
            Err(error) => (
                codex_hooks::StopOutcome::default(),
                None,
                Some(format!("Completion hook owner failed: {error}. Effects are not assumed absent; the hook was not replayed.")),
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
    if failure.is_none() && stop.should_block && continuation_prompt.is_none() {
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
