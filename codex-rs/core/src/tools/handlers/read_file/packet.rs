//! Owns the packet one selected read answers with.

use codex_tool_artifacts::ToolOutputSelector;
use codex_tool_artifacts::SelectionStatus;
use codex_tool_artifacts::source::encoding;
use codex_tool_artifacts::source::snapshot::file_selection_complete;
use codex_tools::ToolName;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;

use super::acquisition::ReadOrigin;
use super::arguments::ReadFileArgs;
use super::budget::ReadBudget;
use super::external_html::note_rendered_text;
use super::recovery::attach_recovery_recipe;
use super::selection::Selected;
use super::selection::SourceRead;
use super::snapshot::RetainedSnapshot;
use super::snapshot::without_snapshot;

pub(super) struct ReadPacket {
    /// The full reply a script receives.
    pub(super) output: serde_json::Value,
    /// The same reply as the model sees it.
    pub(super) projected: serde_json::Value,
    pub(super) successful: bool,
    pub(super) delivered_identity: Option<serde_json::Value>,
    /// What a smaller delivery selects again; none restarts the default preview.
    pub(super) refit_selectors: Option<Vec<ToolOutputSelector>>,
    pub(super) retained: RetainedSnapshot,
}

pub(super) fn build_packet(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    source: &SourceRead,
    selected: Selected,
    retained: RetainedSnapshot,
    workspace_activity: Option<serde_json::Value>,
    inspection_proof_error: Option<String>,
) -> Result<ReadPacket, FunctionCallError> {
    let SourceRead { origin, budget, canonical, total_lines, rendered_from } = source;
    let ReadOrigin { from_fixture, resolved_path, environment_id, canonical_uri, git_source, decoded_source, module_resolution } = origin;
    let ReadBudget { script_consumer, explicit_selection, default_preview, .. } = *budget;
    let Selected { mut result, mut continuation, page_selectors, selector_errors, selector_bindings } = selected;
    let RetainedSnapshot { artifact_id, error: snapshot_error, .. } = &retained;
    result.complete &= selector_errors.is_empty();
    note_rendered_text(&mut result, rendered_from.as_ref());
    let successful = result.selection_outcome() == SelectionStatus::Complete;
    let file_complete = file_selection_complete(&result);
    if artifact_id.is_none() {
        continuation = None;
        without_snapshot(&mut result);
    }
    // A default preview's byte row is only its first page. Refitting
    // it as an explicit selector would lose the suffix through EOF.
    let refit_selectors = (explicit_selection && !result.results.is_empty()).then(|| {
        result.results.iter().map(|result| result.selector.clone()).collect::<Vec<_>>()
    });
    let delivered_identity = result.delivered_evidence();
    let mut output = serde_json::to_value(result)
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))?;
    output["artifact_id"] = json!(artifact_id);
    output["retained_artifact_complete"] = json!(artifact_id.is_some());
    output["path"] = json!(resolved_path);
    if let Some(activity) = workspace_activity {
        output["workspace_activity"] = activity;
    }
    output["environment_id"] = json!(environment_id);
    output["canonical_uri"] = json!(canonical_uri);
    if let Some(route) = module_resolution {
        output["requested_path"] = json!(args.path);
        output["resolved_path"] = json!(resolved_path);
        output["module_resolution"] = json!(route);
    }
    output["total_lines"] = json!(total_lines);
    output["source_sha256"] = json!(canonical.sha256);
    encoding::annotate(&mut output, decoded_source.as_ref());
    output["file_complete"] = json!(file_complete);
    let original_utf8 = source.original_utf8();
    if script_consumer && (args.full_snapshot || default_preview) && original_utf8 {
        output["snapshot_original_utf8"] = json!(true);
        // Review reads use the native published path, not the caller's
        // relative spelling. Bind the navigation alias to this same
        // snapshot under the selected working directory.
        if !from_fixture
            && std::path::Path::new(&args.path).is_absolute()
            && let Some(primary) = invocation.step_context.environments.primary()
            && primary.environment_id == *environment_id
            && let Ok(relative) = std::path::Path::new(resolved_path)
                .strip_prefix(primary.native_cwd().as_path())
            && relative.components().all(|part| matches!(part, std::path::Component::Normal(_)))
            && let Some(name) = relative.to_str().filter(|name| !name.is_empty())
        {
            output["cwd_relative_path"] = json!(name.replace('\\', "/"));
        }
    }
    // A complete original UTF-8 byte selection already computed this
    // digest. Expose the same readback contract as the encoded route
    // without forcing a second read or hashing the source again.
    if successful && file_complete && original_utf8
        && matches!(output["results"].as_array().map(Vec::as_slice), Some([row])
            if row["selector"]["kind"] == "bytes" && row["text"].is_string()
            && row["complete"] == true && row["canonical_range"]["start"] == 0
            && row["canonical_range"]["end"].as_u64() == Some(canonical.exact_bytes))
    {
        output["readback_sha256"] = json!(canonical.sha256);
    }
    if let Some(source) = git_source { output["git_source"] = source.clone(); }
    if let Some(error) = inspection_proof_error {
        output["inspection_proof_error"] = json!(error);
    }
    if !selector_errors.is_empty() {
        output["selector_errors"] = json!(selector_errors);
    }
    if !selector_bindings.is_empty() {
        output["selector_bindings"] = json!(selector_bindings);
    }
    if let Some(continuation) = continuation {
        output["continuation"] = json!(continuation);
        if !page_selectors.is_empty() {
            output["page_selectors"] = json!(page_selectors);
        }
    }
    if let Some(error) = snapshot_error {
        output["snapshot_error"] = json!(error);
    }
    if let Some(artifact_id) = artifact_id {
        attach_recovery_recipe(&mut output, artifact_id, script_consumer);
    }
    let projected = codex_code_mode::model_visible_tool_result(&ToolName::plain("read_file"), &output)
        .unwrap_or_else(|| output.clone());
    Ok(ReadPacket { output, projected, successful, delivered_identity, refit_selectors, retained })
}

impl ReadPacket {
    /// Raw script data keeps its full selection/diagnostics, but any
    /// newly retained fallback snapshot has the same public identity.
    pub(super) fn publish_retained_identity(&mut self) {
        for field in ["artifact_id", "retained_artifact_complete", "retained_bytes", "snapshot_error"] {
            if let Some(value) = self.projected.get(field) {
                self.output[field] = value.clone();
            }
        }
    }
}
