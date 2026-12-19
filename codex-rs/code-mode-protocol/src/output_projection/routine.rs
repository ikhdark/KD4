use codex_protocol::ToolName;
use serde_json::Value;

use super::commands::command_recovery_selectors;
use super::commands::compact_command_artifact_aliases;
use super::commands::routine_launch_receipt;
use super::is_listing_tool;
use super::patches::compact_unreported_patch_review;

/// A settled result whose print can drop what only matters when something went wrong: every
/// call repeats these fields, and later requests carry each print. A plain nonzero exit with
/// complete capture counts: its output and status are the news. Scripts keep the whole native
/// value, and any partial or uncertain outcome prints in full.
pub(super) enum RoutineSuccess {
    Command,
    FinishedPoll,
    RunningCommand,
    Patch,
    Listing,
}

impl RoutineSuccess {
    pub(super) fn of(tool: &ToolName, raw: &Value) -> Option<Self> {
        let is_true = |key: &str| raw.get(key) == Some(&Value::Bool(true));
        let is_empty = |key: &str| raw[key].as_array().is_some_and(Vec::is_empty);
        if is_listing_tool(tool) && raw["effective_walk_options"].is_object() {
            return (is_true("complete")
                && raw["truncated"] == false
                && raw["limits_clamped"] == false
                && is_empty("errors")
                && is_empty("unexplored"))
                .then_some(Self::Listing);
        }
        if tool.namespace.is_some() {
            return None;
        }
        match tool.name.as_str() {
            "exec_command" | "cargo_workspace" | "write_stdin" => {
                let healthy = raw.get("error").is_none_or(Value::is_null)
                    && raw["stream_chunks_complete"] != false
                    && raw["output_reduced"] != true;
                let finished = raw["exit_code"].is_number()
                    && raw["execution_state"] == "exited"
                    && raw.get("session_id").is_none_or(Value::is_null);
                if !healthy {
                    None
                } else if raw["execution_state"] == "running" && raw["session_id"].is_number() {
                    Some(Self::RunningCommand)
                } else if !finished {
                    None
                } else if is_true("streams_complete") {
                    Some(Self::Command)
                } else {
                    // The last poll shows only its own delta; the retained log holds the rest.
                    (tool.name == "write_stdin"
                        && is_true("retained_artifact_complete")
                        && raw.get("recovery").and_then(command_recovery_selectors).is_some())
                    .then_some(Self::FinishedPoll)
                }
            }
            "apply_patch" => (is_true("success")
                && is_true("changes_exact")
                && raw["outcome"] == "committed"
                && raw.get("tool_failure").is_none()
                && raw.get("retry").is_none())
                .then_some(Self::Patch),
            _ => None,
        }
    }

    pub(super) fn compact(self, raw: &Value, printed: &mut serde_json::Map<String, Value>) {
        let remove = |printed: &mut serde_json::Map<String, Value>, keys: &[&str]| {
            for key in keys {
                printed.shift_remove(*key);
            }
        };
        match self {
            Self::Command | Self::FinishedPoll | Self::RunningCommand => {
                remove(
                    printed,
                    &[
                        "stream_ranges",
                        "stream_chunks_complete",
                        "current_chunk_display_complete",
                        "delivered_view_bytes",
                        "rendered_view_bytes",
                        "represented_producer_bytes",
                        "produced_stdout_bytes",
                        "cumulative_streams_complete",
                        "retained_artifact_complete",
                        "process_exited",
                    ],
                );
                // A merged preview cannot establish pipe separation. When both
                // pipes carry data, keep the fact that the native receipt has
                // them separately, without printing their bodies twice.
                if matches!(self, Self::Command)
                    && raw["streams_complete"] == true
                    && ["stdout", "stderr"].iter().all(|key| {
                        raw.get(*key).and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                    })
                {
                    printed.insert("streams_complete".into(), Value::Bool(true));
                }
                // Unusual launches keep their receipt, and so does a command that really failed:
                // what ran can be the cause. A search miss or a confirmed cancellation did not.
                let shutdown = raw.pointer("/session_capabilities/shutdown");
                let failed = !matches!(self, Self::RunningCommand)
                    && raw["exit_code"] != 0
                    && raw["search_no_match"] != true
                    && shutdown.is_none_or(|status| status != "shutdown_confirmed");
                if !failed
                    && raw
                        .get("environment_receipt")
                        .and_then(routine_launch_receipt)
                        .is_some()
                {
                    printed.shift_remove("environment_receipt");
                }
                if matches!(self, Self::RunningCommand) {
                    // The next poll or await needs the handle and its capabilities. The log
                    // stays reachable by artifact id, and the terminal result names its route.
                    remove(printed, &["exit_code", "output_reference", "raw_output_artifact_bytes"]);
                } else {
                    // A cancellation's nonzero exit code does not say the process is gone, and
                    // cells spent a generation asking. Every other finish needs no such word.
                    if shutdown.is_none() {
                        printed.shift_remove("execution_state");
                    }
                    // A finished process has no capabilities left; its shutdown state is the
                    // one fact here that the exit code does not already give.
                    let no_capabilities = printed
                        .get_mut("session_capabilities")
                        .and_then(Value::as_object_mut)
                        .is_some_and(|capabilities| {
                            capabilities.retain(|key, _| key == "shutdown");
                            capabilities.is_empty()
                        });
                    if no_capabilities {
                        printed.shift_remove("session_capabilities");
                    }
                }
                if matches!(self, Self::FinishedPoll) {
                    // The exact gap selector and the reference's bounded tail can
                    // recover different ranges. Keep both; remove only proven aliases.
                    compact_command_artifact_aliases(printed);
                    // A drained poll can have a complete script-only transcript
                    // and an empty displayed chunk. Keep the native route unless
                    // the displayed output already contains the exact transcript.
                    if raw["retained_output_complete"] == true
                        && raw["retained_output"].as_str().is_some_and(|retained| {
                            printed.get("output").and_then(Value::as_str) == Some(retained)
                        })
                    {
                        printed.shift_remove("recovery");
                        if printed.get("recovery_scope").is_some_and(|scope| scope == "retained_command_log") {
                            printed.shift_remove("recovery_scope");
                        }
                    }
                } else if printed.get("output").and_then(Value::as_str).is_some_and(str::is_empty)
                    && printed.get("output_reference").is_some_and(|reference| {
                        reference["retrieval_availability"] == "unavailable"
                            && reference["artifact_id"].is_null()
                            && reference["retained_bytes"] == 0
                    })
                {
                    // An empty display does not by itself prove an empty artifact.
                    printed.shift_remove("output_reference");
                }
            }
            Self::Patch => {
                remove(printed, &["operation_id", "multi_file_atomic", "manifest"]);
                let mut no_diagnostics = false;
                if let Some(diagnostics) = printed
                    .get_mut("diagnostics")
                    .and_then(Value::as_array_mut)
                {
                    diagnostics.retain_mut(|note| {
                        if note["kind"] == "historical_reversal_check_skipped" {
                            return false;
                        }
                        compact_unreported_patch_review(note);
                        true
                    });
                    no_diagnostics = diagnostics.is_empty();
                }
                if no_diagnostics {
                    printed.shift_remove("diagnostics");
                }
                if let Some(changes) = printed.get_mut("changes").and_then(Value::as_array_mut) {
                    for change in changes.iter_mut().filter_map(Value::as_object_mut) {
                        if change.get("move_path").is_some_and(Value::is_null) {
                            change.shift_remove("move_path");
                        }
                        if change.get("outcome").is_some_and(|outcome| outcome == "committed") {
                            change.shift_remove("outcome");
                        }
                        // The paired change-only coordinates are for review_patch;
                        // keep the existing contextual headers in ordinary displays.
                        change.shift_remove("changed_headers");
                        if change.get("diff_complete") == Some(&Value::Bool(true)) {
                            remove(change, &["diff_complete", "diff_bytes"]);
                            // Completeness of a header list does not mean it includes diff bodies.
                            if change.get("diff_format").is_none_or(Value::is_null) {
                                change.shift_remove("diff_format");
                            }
                        }
                        // The committed hash is what a later guard or freshness check names.
                        if let Some(receipt) =
                            change.get_mut("write_receipt").and_then(Value::as_object_mut)
                        {
                            receipt.shift_remove("bytes");
                        }
                    }
                }
            }
            Self::Listing => {
                remove(
                    printed,
                    &[
                        "effective_walk_options",
                        "limits_clamped",
                        "errors",
                        "truncated",
                        "unexplored",
                        "continuation_policy",
                    ],
                );
                // A filtered scope stays visible.
                if raw.pointer("/effective_walk_options/apply_gitignore") == Some(&Value::Bool(true)) {
                    printed.insert("gitignore_applied".into(), Value::Bool(true));
                }
            }
        }
        if printed.get("environment_id").is_some_and(|id| id == "local") {
            printed.shift_remove("environment_id");
        }
    }
}
