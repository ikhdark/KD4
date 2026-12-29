//! Owns resolving a request's selectors against the source bytes it read.

use std::sync::Arc;

use codex_tool_artifacts::ReadToolOutputResult;
use codex_tool_artifacts::ToolOutputSelector;
use codex_tool_artifacts::bounded_page_selectors;
use codex_tool_artifacts::select_current_file_snapshot;
use codex_tool_artifacts::source::snapshot::file_snapshot;
use codex_tool_artifacts::source::structure;
use codex_tool_artifacts::source::structure::FileSelector;
use codex_tools::CanonicalToolResult;

use crate::FunctionCallError;

use super::acquisition::ReadOrigin;
use super::acquisition::SourceOwner;
use super::arguments::ReadFileArgs;
use super::budget::ReadBudget;
use super::external_html::RenderedFrom;
use super::external_html::render_as_text;

/// The one immutable snapshot a call selects from.
pub(super) struct SourceRead {
    pub(super) origin: ReadOrigin,
    pub(super) budget: ReadBudget,
    pub(super) canonical: Arc<CanonicalToolResult>,
    pub(super) total_lines: usize,
    pub(super) rendered_from: Option<RenderedFrom>,
}

impl SourceRead {
    /// Whether the snapshot is byte for byte the UTF-8 file that was named.
    pub(super) fn original_utf8(&self) -> bool {
        let origin = &self.origin;
        origin.module_resolution.is_none() && origin.git_source.is_none()
            && origin.decoded_source.is_none() && self.rendered_from.is_none()
            && origin.owner == SourceOwner::Workspace
    }
}

pub(super) struct Selected {
    pub(super) result: ReadToolOutputResult,
    pub(super) continuation: Option<ToolOutputSelector>,
    pub(super) page_selectors: Vec<ToolOutputSelector>,
    pub(super) selector_errors: Vec<serde_json::Value>,
    pub(super) selector_bindings: Vec<serde_json::Value>,
}

/// No selection means a default preview already matched the caller's hash.
pub(super) async fn select_source(
    contents: String,
    origin: ReadOrigin,
    budget: ReadBudget,
    args: &mut ReadFileArgs,
    render_html: bool,
) -> Result<(SourceRead, Option<Selected>), FunctionCallError> {
    let ReadBudget { script_consumer, token_ceiling, default_preview, selection_ceiling, .. } = budget;
    let full_snapshot = args.full_snapshot;
    let requested = args.selectors.take();
    let structure_path = if origin.module_resolution.is_some() { origin.resolved_path.clone() } else { args.path.clone() };
    let expected_hash = args.if_source_hash.clone();
    let decoded_hash = origin.decoded_source.as_ref().map(|source| source.sha256.clone());
    let observer = codex_turn_timing::structural_observer_for_source(
        &origin.resolved_path, origin.owner.id(), &origin.canonical_uri,
    );
    let (canonical, total_lines, rendered_from, selected) = tokio::task::spawn_blocking(move || observer.enter(|| {
        let mut contents = contents;
        let rendered_from = if render_html { render_as_text(&mut contents) } else { None };
        let total_lines = contents.lines().count();
        let exact = requested
            .iter()
            .flatten()
            .filter_map(|selector| match selector {
                FileSelector::Exact(selector) => Some(selector.clone()),
                FileSelector::Structure(_) => None,
            })
            .collect::<Vec<_>>();
        let mut canonical = file_snapshot(contents, Some(&exact))?;
        // A default filesystem preview has no user selectors to resolve.
        // Still read and hash the current representation; don't construct
        // token-sized pages that a matching freshness reply discards.
        if default_preview && expected_hash.as_deref().is_some_and(|expected|
            decoded_hash.as_deref().unwrap_or(&canonical.sha256).starts_with(expected))
        {
            return Ok((canonical, total_lines, rendered_from, None));
        }
        let (selectors, selector_errors, selector_bindings) =
            structure::resolve_batch(&structure_path, &mut canonical, requested);
        let selection = select_current_file_snapshot(
            &canonical,
            selectors,
            script_consumer && (full_snapshot || !default_preview),
            selection_ceiling,
        );
        selection.map(|(result, continuation)| {
            let page_selectors = match &continuation {
                Some(ToolOutputSelector::Bytes { start, end }) => {
                    bounded_page_selectors(
                        &result.artifact_id,
                        &canonical.bytes,
                        *start,
                        *end,
                        token_ceiling.min(8_000),
                    )
                }
                _ => Vec::new(),
            };
            (canonical, total_lines, rendered_from, Some(Selected {
                result, continuation, page_selectors, selector_errors, selector_bindings,
            }))
        })
    }))
    .await
    .map_err(|err| {
        FunctionCallError::RespondToModel(format!("file selection worker failed: {err}"))
    })?
    .map_err(|err| FunctionCallError::RespondToModel(err.for_model()))?;
    let canonical = Arc::new(canonical);
    Ok((SourceRead { origin, budget, canonical, total_lines, rendered_from }, selected))
}
