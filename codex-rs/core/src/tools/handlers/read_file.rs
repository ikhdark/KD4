use std::collections::BTreeMap;
use std::sync::Arc;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::command_output_artifact::CanonicalOutputArtifact;
use crate::tools::command_output_artifact::RECOVERY_AGGREGATE_TOKEN_CEILING;
use crate::tools::command_output_artifact::ToolOutputSelector;
use codex_tool_artifacts::select_current_file_snapshot;
use crate::tools::command_output_artifact::select_file_snapshot_with_ceiling;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const MAX_FILE_MIB: usize = 8;
const MAX_FILE_BYTES: usize = MAX_FILE_MIB * 1024 * 1024;
// Path-only reads are previews, not an implicit request to fill the context.
// Sized so typical source and docs files arrive whole: six 2026-10-28
// sessions cut 40 previews at 2,000 tokens (29 were files under 16 KiB) and
// each recovery read cost a model round trip. Still bounded by the cell.
const DEFAULT_FILE_READ_TOKEN_CEILING: usize = 8_000;
// The former fixed preview: small cell budgets never shrink a script preview.
const MIN_FILE_READ_PREVIEW_TOKENS: usize = 2_000;


use codex_tool_artifacts::source::encoding;
use codex_tool_artifacts::source::structure;
use codex_tool_artifacts::source::snapshot::{file_snapshot, file_recovery_recipe, file_selection_complete};
use structure::FileSelector;
mod arguments;
mod environment;
/// Text of an HTML document: block structure as lines, markup removed.
mod html_text;
mod locators;
mod projection;
mod ranges;
mod spec;
mod unsupported;

use arguments::ReadFileArgs;
use arguments::parse_read_file_arguments;
pub(crate) use arguments::canonical_read_file_arguments;
pub(crate) use arguments::validate_read_file_arguments;
use environment::html_outside_workspace;
use environment::read_environment_file;
pub(crate) use environment::current_file_fingerprint;
pub(crate) use environment::obligation_source_fingerprint;
use projection::compact_file_diagnostics;
use projection::source_inspection_delivery_eligible;
pub(super) use projection::attach_source_inspection_evidence;
pub(super) use projection::completed_source_inspection_evidence;
pub(super) use projection::native_read_measurement;
pub(super) use projection::source_inspection_selectors;
pub(crate) use spec::eager_read_file_description;

pub(crate) struct ReadFileHandler;
pub(crate) struct ReadStatusHandler;

enum EnvironmentFileRead {
    Snapshot((String, String, String, String)),
    Ranges(JsonToolOutput),
}

// Reuse the recovery engine's lexical boundaries only when explicitly requested.
// Ordinary source reads do not parse JSON or build a new index. Exact source bytes
// (including whitespace and key order) remain the snapshot identity.
fn file_projection_fits(value: &serde_json::Value, invocation: &ToolInvocation) -> bool {
    let output = JsonToolOutput::with_success(value.clone(), None);
    crate::tools::context::ensure_exact_model_delivery(&output, invocation).is_ok()
}

impl ToolExecutor<ToolInvocation> for ReadStatusHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("read_status")
    }

    fn spec(&self) -> ToolSpec {
        let mut paths = JsonSchema::array(
            JsonSchema::string(None),
            Some("1–32 file paths; no source files are read.".into()),
        );
        paths.min_items = Some(1);
        paths.max_items = Some(32);
        ToolSpec::Function(ResponsesApiTool {
            name: "read_status".into(),
            description: "Report obtained snapshot byte coverage from read/recovery history, newest observations first (legacy recency may be unknown). Select query.source_sha256 for an exact historical hash; use returned offsets for more snapshots, ranges, or artifacts. No source reread, freshness check, or semantic-read claim. Missing history is unknown; different hashes are never merged.".into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("paths".into(), paths),
                ("query".into(), JsonSchema::object(BTreeMap::from([
                    ("source_sha256".into(), JsonSchema::string(Some("Select the requested source snapshot hash.".into()))),
                    ("snapshot_id".into(), JsonSchema::string(Some("Select an exact returned snapshot identity, including source attribution.".into()))),
                    ("snapshot_offset".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(Some("Continue at next_snapshot_offset; default 0.".into())) }),
                    ("range_offset".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(Some("Continue at next_range_offset for an exact snapshot; default 0.".into())) }),
                    ("artifact_offset".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(Some("Continue at next_artifact_offset for an exact snapshot; default 0.".into())) }),
                ]), None, Some(false.into()))),
            ]), Some(vec!["paths".into()]), Some(false.into())),
            output_schema: Some(json!({"type":"object", "properties":{
                "paths":{"type":"array", "items":{"type":"object"}}, "scope":{"type":"string"}},
                "required":["paths","scope"], "additionalProperties":false}).into()),
        })
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let observed = async move {
            if codex_sandboxing::retrieval_fixture().is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "read_status is unavailable for fixture reads".into(),
                ));
            }
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                paths: Vec<String>,
                #[serde(default)]
                query: crate::tool_history::ReadStatusQuery,
            }
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "read_status requires function arguments".into(),
                ));
            };
            let args: Args = parse_arguments(arguments)?;
            if args.paths.is_empty()
                || args.paths.len() > 32
                || args.paths.iter().any(|path| path.trim().is_empty())
            {
                return Err(FunctionCallError::RespondToModel(
                    "read_status requires 1–32 nonempty paths".into(),
                ));
            }
            let environment = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(
                    "read_status requires a selected execution environment.".into(),
                )
            })?;
            let paths = args
                .paths
                .iter()
                .map(|path| {
                    environment
                        .cwd()
                        .join(path)
                        .map(|path| std::path::PathBuf::from(path.inferred_native_path_string()))
                        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let history = invocation.session.clone_history().await;
            let result =
                history.read_status_page(&paths, Some(&environment.environment_id), &args.query);
            Ok(boxed_tool_output(JsonToolOutput::new(result)))
        };
        // Status pages only read recorded history; nothing is left to recover.
        Box::pin(async move {
            observed
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ReadStatusHandler {}

impl ToolExecutor<ToolInvocation> for ReadFileHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("read_file")
    }

    fn spec(&self) -> ToolSpec {
        spec::create_read_file_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let read = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "read_file requires function arguments".to_string(),
                ));
            };
            let mut args = parse_read_file_arguments(arguments)?;
            let script_consumer = matches!(&invocation.source, ToolCallSource::CodeMode { .. });
            let full_snapshot = args.full_snapshot;
            if full_snapshot && !script_consumer {
                return Err(FunctionCallError::RespondToModel(
                    "full_snapshot is only supported inside Code Mode".into(),
                ));
            }
            if args.selectors.as_ref().is_some_and(|selectors| {
                selectors.is_empty() || selectors.len() > READ_TOOL_OUTPUT_MAX_SELECTORS
            }) {
                return Err(FunctionCallError::RespondToModel(format!(
                    "read_file requires 1-{READ_TOOL_OUTPUT_MAX_SELECTORS} selectors"
                )));
            }
            if args.selectors.iter().flatten().any(|selector| {
                !matches!(
                    selector,
                    FileSelector::Structure(_)
                        | FileSelector::Exact(
                            ToolOutputSelector::Bytes { .. }
                                | ToolOutputSelector::Lines { .. }
                                | ToolOutputSelector::Tail { .. }
                                | ToolOutputSelector::Search { .. }
                                | ToolOutputSelector::Section { .. }
                                | ToolOutputSelector::JsonPointer { .. }
                                | ToolOutputSelector::Structured { .. }
                        )
                )
            }) {
                return Err(FunctionCallError::RespondToModel(
                    "read_file supports bytes, lines, tail, search, section, json_pointer, structured, symbol, and enclosing selectors".to_string(),
                ));
            }
            if invocation.cancellation_token.is_cancelled() {
                return Err(FunctionCallError::RespondToModel(
                    "read_file cancelled".to_string(),
                ));
            }
            let turn = &invocation.step_context.turn;
            let fixture = codex_sandboxing::retrieval_fixture();
            let mut source_inspection = None;
            let mut inspection_proof_error = None;
            let mut git_source = None;
            let mut decoded_source = None;
            let mut module_resolution = None;
            if args.path == crate::turn_diff_tracker::TURN_DIFF_LOCATOR
                && (args.revision.is_some() || args.encoding.is_some() || args.if_file_revision.is_some()
                    || !turn.file_system_sandbox_policy().has_full_disk_read_access())
            {
                return Err(FunctionCallError::RespondToModel(
                    "Tracked patch history requires full read access and no file revision or encoding options.".into(),
                ));
            }
            if args.path == crate::session::resume_inventory::LOCATOR
                && (args.revision.is_some()
                    || args.encoding.is_some() || args.if_file_revision.is_some())
            {
                return Err(FunctionCallError::RespondToModel(
                    "omit revision, encoding and if_file_revision for host-owned resume inventory".into(),
                ));
            }
            let (contents, resolved_path, environment_id, canonical_uri) = if let Some(fixture) = fixture {
                if args.revision.is_some() || args.if_file_revision.is_some()
                    || args.encoding.is_some() || args.resume_filter.is_some()
                    || args.path.starts_with("context:") || args.path.starts_with("skill:")
                {
                    return Err(FunctionCallError::RespondToModel(
                        "fixture reads support only UTF-8 file snapshots".into(),
                    ));
                }
                let (relative, text) = fixture.scope(&args.path)
                    .and_then(|key| fixture.files().get_key_value(&key))
                    .ok_or_else(|| FunctionCallError::RespondToModel(
                        "read_file requires a file in the retrieval fixture".into(),
                    ))?;
                if text.len() > MAX_FILE_BYTES {
                    return Err(FunctionCallError::RespondToModel(
                        "fixture file exceeds the read_file snapshot limit".into(),
                    ));
                }
                let path = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(
                    fixture.root().join(relative),
                ).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                let uri = codex_utils_path_uri::PathUri::from_abs_path(&path);
                (text.clone(), uri.inferred_native_path_string(), "retrieval-fixture".to_string(), uri.to_string())
            } else if let Some(revision) = &args.revision {
                let environment = wait_for_tool_environment(
                    &invocation.step_context.environments,
                    &invocation.cancellation_token,
                ).await?.ok_or_else(|| FunctionCallError::RespondToModel(
                    "historical reads require a selected local environment".into(),
                ))?;
                if !turn.file_system_sandbox_policy().has_full_disk_read_access() {
                    return Err(FunctionCallError::RespondToModel(
                        "historical reads require a local environment with full disk read access".into(),
                    ));
                }
                crate::tools::parallel::wait_for_workspace_baseline().await;
                let cwd = environment.native_cwd();
                let source = tokio::select! {
                    _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("read_file cancelled".into())),
                    source = codex_git_utils::read_historical_file(cwd.to_path_buf(), args.path.clone(), revision.clone(), MAX_FILE_BYTES) => source.map_err(FunctionCallError::RespondToModel)?,
                };
                let root = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&source.repository_root)
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                let uri = format!("{}?git_commit={}&git_blob={}", codex_utils_path_uri::PathUri::from_abs_path(&root), source.commit_oid, source.blob_oid);
                let locator = format!("git:{}:{}:{}", source.repository_root.display(), source.commit_oid, source.path);
                git_source = Some(json!({"repository_root":source.repository_root, "path":source.path,
                    "commit_oid":source.commit_oid, "blob_oid":source.blob_oid}));
                (source.contents, locator, environment.environment_id.clone(), uri)
            } else if args.path
                == crate::turn_diff_tracker::TURN_DIFF_LOCATOR
            {
                let environment = wait_for_tool_environment(
                    &invocation.step_context.environments,
                    &invocation.cancellation_token,
                ).await?.ok_or_else(|| FunctionCallError::RespondToModel(
                    "Tracked patch history requires a selected environment.".into(),
                ))?;
                let contents = {
                    let tracker = invocation.tracker.lock().await;
                    tracker.review_snapshot(&environment.environment_id, MAX_FILE_BYTES)
                        .map_err(FunctionCallError::RespondToModel)?
                };
                (contents, args.path.clone(), "host-context".to_string(), args.path.clone())
            } else if let Some(snapshot) = locators::read_host_locator(&invocation, &mut args).await? {
                snapshot
            } else {
                match read_environment_file(&invocation, &args, &mut source_inspection, &mut inspection_proof_error, &mut decoded_source, &mut module_resolution).await? {
                    EnvironmentFileRead::Snapshot(snapshot) => snapshot,
                    EnvironmentFileRead::Ranges(output) => return Ok(boxed_tool_output(output)),
                }
            };
            if invocation.cancellation_token.is_cancelled() {
                return Err(FunctionCallError::RespondToModel(
                    "read_file cancelled".to_string(),
                ));
            }
            let thread_id = invocation.session.thread_id.to_string();
            let explicit_selection = args.selectors.is_some();
            // Attached reports are read for their text. Their markup, scripts
            // and styles otherwise fill each page and are replayed by every
            // later request, and single-line documents leave no lines to page
            // by. Workspace files and explicit selections keep exact bytes.
            let render_html = fixture.is_none() && !explicit_selection
                && decoded_source.is_none()
                && git_source.is_none()
                && source_inspection.is_none()
                && html_outside_workspace(&invocation, &environment_id, &resolved_path);
            // Display-sized continuations remain useful for direct model reads.
            // Script selection itself uses a fixed byte cap, not this budget.
            let output_budget = match &invocation.source {
                ToolCallSource::CodeMode { cell_id, .. } => invocation
                    .session
                    .services
                    .code_mode_service
                    .output_budget(cell_id),
                _ => {
                    let policy: codex_protocol::protocol::TruncationPolicy =
                        turn.model_info.truncation_policy.into();
                    Some(invocation.step_context.model_output_token_limit(
                        &invocation.session,
                        policy.token_budget(),
                    ).await)
                }
            }
            .unwrap_or(RECOVERY_AGGREGATE_TOKEN_CEILING);
            // Tiny/zero projections must not disable data processing inside JS.
            // Reserve space for file metadata, page handles, and the exec wrapper.
            let token_ceiling = if script_consumer {
                output_budget.max(2_000).saturating_sub(1_000)
            } else {
                output_budget.saturating_sub(256)
            }
            .min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000));
            let default_preview = !explicit_selection
                && !matches!(environment_id.as_str(), "host-context" | "host-skills");
            let selection_ceiling = if default_preview {
                if script_consumer {
                    token_ceiling
                        .clamp(MIN_FILE_READ_PREVIEW_TOKENS, DEFAULT_FILE_READ_TOKEN_CEILING)
                } else {
                    token_ceiling.min(DEFAULT_FILE_READ_TOKEN_CEILING)
                }
            } else {
                token_ceiling
            };
            let structure_path = if module_resolution.is_some() { resolved_path.clone() } else { args.path.clone() };
            let if_source_hash = args.if_source_hash;
            let expected_hash = if_source_hash.clone();
            let decoded_hash = decoded_source.as_ref().map(|source| source.sha256.clone());
            let (canonical, total_lines, selected) = tokio::task::spawn_blocking(move || {
                let mut contents = contents;
                let mut rendered_from = None;
                // A self-declared evidence header binds the exact document bytes.
                if render_html && !contents.contains("\"evidence_lineage\"") {
                    let text = html_text::render(&contents);
                    // Mostly-text pages read as well exact.
                    if !text.trim().is_empty()
                        && text.len().saturating_mul(10) <= contents.len().saturating_mul(9)
                    {
                        rendered_from = Some((contents.len(), crate::tool_history::sha256(contents.as_bytes())));
                        contents = text;
                    }
                }
                let total_lines = contents.lines().count();
                let exact = args
                    .selectors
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
                    return Ok((canonical, total_lines, None));
                }
                let (selectors, selector_errors, selector_bindings) =
                    structure::resolve_batch(&structure_path, &mut canonical, args.selectors);
                let selection = select_current_file_snapshot(
                    &canonical,
                    selectors,
                    script_consumer && (full_snapshot || !default_preview),
                    selection_ceiling,
                );
                selection.map(|(result, continuation)| {
                    let pages = match &continuation {
                        Some(ToolOutputSelector::Bytes { start, end }) => {
                            crate::tools::command_output_artifact::bounded_page_selectors(
                                &result.artifact_id,
                                &canonical.bytes,
                                *start,
                                *end,
                                token_ceiling.min(8_000),
                            )
                        }
                        _ => Vec::new(),
                    };
                    (canonical, total_lines, Some((
                        result, continuation, pages, selector_errors, selector_bindings, rendered_from,
                    )))
                })
            })
            .await
            .map_err(|err| {
                FunctionCallError::RespondToModel(format!("file selection worker failed: {err}"))
            })?
            .map_err(|err| FunctionCallError::RespondToModel(err.for_model()))?;
            let canonical = Arc::new(canonical);
            let workspace_activity = if environment_id == "local" && args.revision.is_none()
                && turn.file_system_sandbox_policy().has_full_disk_read_access() {
                super::workspace::read_activity(turn.config.codex_home.as_path(),
                    std::path::Path::new(&resolved_path), &invocation.session.thread_id.to_string()).await
            } else { None };
            // Validate/resolve the original selectors before suppressing content:
            // matching bytes must not hide an invalid symbol, missing pointer,
            // mixed failure or budget-limited selection. No retained snapshot or
            // delivered-evidence signal is created by this freshness-only reply.
            let source_hash = decoded_source.as_ref().map_or(canonical.sha256.as_str(), |source| source.sha256.as_str());
            if selected.as_ref().is_none_or(|(result, _, _, errors, bindings, _)| {
                errors.is_empty() && result.selection_status() == "complete"
                    && bindings.iter().all(|binding| binding["parse_complete"] != false)
                    && if_source_hash.as_deref().is_some_and(|hash| source_hash.starts_with(hash))
            }) {
                let mut output = json!({
                    "path": resolved_path,
                    "environment_id": environment_id,
                    "canonical_uri": canonical_uri,
                    "source_sha256": canonical.sha256,
                    "canonical_sha256": canonical.sha256,
                    "canonical_bytes": canonical.exact_bytes,
                    "total_lines": total_lines,
                    "unchanged": true,
                    "selection_status": "unchanged",
                    "complete": false,
                    "delivered_selection_complete": false,
                    "file_complete": false,
                    "retained_bytes": 0,
                    "retained_artifact_complete": false,
                    "results": [],
                });
                if let Some(activity) = workspace_activity {
                    output["workspace_activity"] = activity;
                }
                encoding::annotate(&mut output, decoded_source.as_ref());
                if let Some(source) = &git_source { output["git_source"] = source.clone(); }
                let projected = codex_code_mode::model_visible_tool_result(
                    &ToolName::plain("read_file"), &output,
                ).unwrap_or_else(|| output.clone());
                let output = JsonToolOutput::with_success(output, Some(true))
                    .with_model_value(projected);
                crate::tools::context::ensure_exact_model_delivery(&output, &invocation)?;
                return Ok(boxed_tool_output(output));
            }
            let Some((mut result, mut continuation, page_selectors, selector_errors, selector_bindings, rendered_from)) = selected else {
                unreachable!("a matched default preview returns its unchanged receipt above")
            };
            result.complete &= selector_errors.is_empty();
            if let Some((source_bytes, _)) = &rendered_from
                && let Some(first) = result.results.first_mut()
            {
                let note = format!(
                    "Rendered as text from {source_bytes} bytes of HTML outside the workspace: markup, scripts and styles removed. Lines, ranges, source_sha256 and recovery describe this text; read_file selectors return exact markup."
                );
                first.message = Some(match first.message.take() {
                    Some(message) => format!("{note} {message}"),
                    None => note,
                });
            }
            let mut successful = result.selection_status() == "complete";
            let file_complete = selector_errors.is_empty() && file_selection_complete(&result);
            // Explicit selections retain the existing immutable-snapshot contract.
            // Complete default reads stay inline; omitted bytes need one durable
            // snapshot, but selecting them never rereads the file just written.
            let mut artifact_created = false;
            // Fixture results are inline only: never consult or populate session storage.
            let artifact = if fixture.is_none()
                && (explicit_selection || continuation.is_some() || source_inspection.is_some())
            {
                let reused = if let Some(id) = invocation
                    .session
                    .reusable_tool_artifact(
                        &invocation.call_id,
                        canonical.exact_bytes,
                        &canonical.sha256,
                    )
                    .await
                {
                    let artifact =
                        crate::tools::command_output_artifact::attach_canonical_output_artifact(
                            &turn.config.codex_home,
                            &thread_id,
                            &id,
                            &canonical,
                        )
                        .await;
                    artifact.complete.then_some(artifact)
                } else {
                    None
                };
                Some(match reused {
                    Some(artifact) => artifact,
                    None => {
                        artifact_created = true;
                        let backing = invocation.session.source_snapshot_backing(canonical.exact_bytes, &canonical.sha256).await;
                        invocation.session.create_source_snapshot_artifact(
                            invocation.call_id.clone(),
                            Arc::clone(&canonical),
                            backing,
                        )
                        .await
                    }
                })
            } else {
                None
            };
            let mut artifact_id = artifact
                .as_ref()
                .filter(|artifact| artifact.complete)
                .and_then(CanonicalOutputArtifact::artifact_id);
            let registration_error = if !artifact_created && let Some(id) = &artifact_id {
                invocation
                    .session
                    .try_register_tool_artifact_origin(
                        id.clone(),
                        invocation.call_id.clone(),
                        canonical.exact_bytes,
                        canonical.sha256.clone(),
                    )
                    .await.err().map(|error| error.to_string())
            } else {
                None
            };
            if registration_error.is_some() {
                artifact_id = None;
            }
            let snapshot_error = registration_error.or_else(||
                artifact
                    .as_ref()
                    .filter(|_| artifact_id.is_none())
                    .map(|artifact| {
                        artifact.error.clone().unwrap_or_else(|| {
                            "unable to retain the complete file snapshot".to_string()
                        })
                    }));
            if artifact_id.is_none() {
                result.retained_bytes = 0;
                continuation = None;
                for selected in &mut result.results {
                    selected.child_selectors.clear();
                    selected.continuation = None;
                    selected.subdivision_plan = None;
                    if !selected.complete {
                        selected.message = Some("Selection is incomplete and snapshot recovery is unavailable; use read_file to read current file contents.".to_string());
                    }
                }
            }
            let refit_selectors = (!result.results.is_empty()).then(|| {
                result.results.iter().map(|result| result.selector.clone()).collect::<Vec<_>>()
            });
            let mut evidence = result.delivered_evidence().map(|identity| {
                let lineage =
                    crate::tools::context::declared_file_lineage_evidence(&canonical.bytes);
                json!({
                "source": "read_file",
                "producer": lineage,
                "scope": {
                    "path": resolved_path,
                    "environment": environment_id,
                    "canonical_uri": canonical_uri,
                },
                "identity": identity,
                })
            });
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
            if let Some(ref route) = module_resolution {
                output["requested_path"] = json!(args.path);
                output["resolved_path"] = json!(resolved_path);
                output["module_resolution"] = json!(route);
            }
            output["total_lines"] = json!(total_lines);
            output["source_sha256"] = json!(canonical.sha256);
            encoding::annotate(&mut output, decoded_source.as_ref());
            output["file_complete"] = json!(file_complete);
            let original_utf8 = module_resolution.is_none() && git_source.is_none()
                && decoded_source.is_none() && rendered_from.is_none()
                && !environment_id.starts_with("host-");
            if full_snapshot && original_utf8 {
                output["snapshot_original_utf8"] = json!(true);
            }
            // A complete original UTF-8 byte selection already computed this
            // digest. Expose the same readback contract as the encoded route
            // without forcing a second read or hashing the source again.
            if file_complete && original_utf8
                && matches!(output["results"].as_array().map(Vec::as_slice), Some([row])
                    if row["selector"]["kind"] == "bytes" && row["text"].is_string()
                    && row["complete"] == true && row["canonical_range"]["start"] == 0
                    && row["canonical_range"]["end"].as_u64() == Some(canonical.exact_bytes))
            {
                output["readback_sha256"] = json!(canonical.sha256);
            }
            if let Some(source) = &git_source { output["git_source"] = source.clone(); }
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
            if let Some(artifact_id) = &artifact_id
                && let Some(mut recovery) = file_recovery_recipe(&output, artifact_id, READ_TOOL_OUTPUT_MAX_SELECTORS)
            {
                // Preserve the consumer's existing byte budget across this
                // mechanical continuation. Otherwise a script-sized read
                // silently falls back to 16 KiB recovery pages. The recovery
                // owner still enforces its serialized cap and exact scope.
                if script_consumer && let Some(arguments) = recovery["arguments"].as_object_mut() {
                    arguments.insert("max_bytes".into(), json!(READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES));
                }
                output["recovery"] = recovery;
            }
            let mut projected = codex_code_mode::model_visible_tool_result(&ToolName::plain("read_file"), &output)
                .unwrap_or_else(|| output.clone());
            if !script_consumer && !file_projection_fits(&projected, &invocation) {
                compact_file_diagnostics(&mut projected, &invocation);
                if projected["selector_errors_omitted"].as_u64().unwrap_or(0) > 0
                    || projected["selector_bindings_omitted"].as_u64().unwrap_or(0) > 0
                {
                    successful = false;
                    projected["complete"] = json!(false);
                }
                if !file_projection_fits(&projected, &invocation) {
                    // Refit against the actual escaped envelope. Keep the one
                    // source snapshot; do not reread, reparse, or write it twice.
                    if fixture.is_none() && artifact_id.is_none() && artifact.is_none() {
                        let backing = invocation.session.source_snapshot_backing(canonical.exact_bytes, &canonical.sha256).await;
                        let retained = invocation.session.create_source_snapshot_artifact(
                            invocation.call_id.clone(), Arc::clone(&canonical),
                            backing,
                        ).await;
                        artifact_id = retained.complete.then(|| retained.artifact_id()).flatten();
                        if artifact_id.is_none() {
                            projected["snapshot_error"] = json!(retained.error.unwrap_or_else(|| "snapshot retention unavailable".into()));
                        }
                    }
                    successful = false;
                    projected["complete"] = json!(false);
                    projected["delivered_selection_complete"] = json!(false);
                    projected["selection_status"] = json!("partial");
                    projected["file_complete"] = json!(false);
                    if let Some(fields) = projected.as_object_mut() {
                        fields.remove("readback_sha256");
                    }
                    projected["artifact_id"] = json!(artifact_id);
                    projected["retained_artifact_complete"] = json!(artifact_id.is_some());
                    projected["retained_bytes"] = json!(if artifact_id.is_some() { canonical.exact_bytes } else { 0 });
                    projected["delivery_note"] = json!("The requested envelope exceeded delivery capacity. Exact selections were refitted; when no selector resolved, a source prefix is provided. This is not complete original-selector coverage. Recover the immutable continuation; retry a smaller original-selector batch for omitted diagnostics.");
                    let mut ceiling = token_ceiling / 2;
                    loop {
                        let snapshot = Arc::clone(&canonical);
                        let selectors = refit_selectors.clone();
                        let (mut prefix, next) = tokio::task::spawn_blocking(move || {
                            select_file_snapshot_with_ceiling(&snapshot, selectors, ceiling)
                        }).await.map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
                            .map_err(|error| FunctionCallError::RespondToModel(error.for_model()))?;
                        if artifact_id.is_none() {
                            prefix.retained_bytes = 0;
                            for selected in &mut prefix.results {
                                selected.child_selectors.clear();
                                selected.continuation = None;
                                selected.subdivision_plan = None;
                            }
                        }
                        projected["results"] = serde_json::to_value(&prefix).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?["results"].take();
                        if let Some(fields) = projected.as_object_mut() {
                            fields.remove("continuation");
                            fields.remove("recovery");
                            fields.remove("page_selectors");
                        }
                        if let (Some(id), Some(next)) = (&artifact_id, next) {
                            projected["continuation"] = json!(next);
                            projected["recovery"] = json!({"tool":"read_tool_output", "arguments":{"artifact_id":id, "selectors":[next]}});
                        }
                        if let Some(id) = &artifact_id && let Some(recipe) = file_recovery_recipe(&projected, id, READ_TOOL_OUTPUT_MAX_SELECTORS) {
                            projected["recovery"] = recipe;
                        }
                        evidence = prefix.delivered_evidence().map(|identity| json!({
                            "source":"read_file", "scope":{"path":resolved_path, "environment":environment_id, "canonical_uri":canonical_uri}, "identity":identity,
                        }));
                        if file_projection_fits(&projected, &invocation) || ceiling == 0 {
                            break;
                        }
                        ceiling /= 2;
                    }
                }
            }
            if artifact_id.is_none() {
                for packet in [&mut output, &mut projected] {
                    if fixture.is_some() && packet["complete"] != true {
                        packet["delivery_note"] = json!(
                            "The fixture is immutable. Use read_file with smaller line or byte selections for omitted ranges."
                        );
                    }
                    if let Some(fields) = packet.as_object_mut() {
                        for field in ["continuation", "recovery", "page_selectors"] { fields.remove(field); }
                    }
                    for selected in packet["results"].as_array_mut().into_iter().flatten() {
                        if let Some(fields) = selected.as_object_mut() {
                            for field in ["continuation", "child_selectors", "subdivision_plan"] { fields.remove(field); }
                        }
                    }
                }
            }
            for packet in [&mut output, &mut projected] {
                let complete = packet["complete"] == true;
                let file_complete = packet["file_complete"] == true;
                if let Some(recovery) = packet.get_mut("recovery") {
                    recovery["selection_complete"] = json!(complete);
                    recovery["file_complete"] = json!(file_complete);
                }
            }
            // No inspection credit or history mutation for a packet the final
            // guard would reject. Extremely small budgets can fit no envelope.
            if !script_consumer {
                crate::tools::context::ensure_exact_model_delivery(
                    &JsonToolOutput::with_success(projected.clone(), Some(successful)),
                    &invocation,
                )?;
            }
            // Raw script data keeps its full selection/diagnostics, but any
            // newly retained fallback snapshot has the same public identity.
            for field in ["artifact_id", "retained_artifact_complete", "retained_bytes", "snapshot_error"] {
                if let Some(value) = projected.get(field) {
                    output[field] = value.clone();
                }
            }
            let ordinary_snapshot = module_resolution.is_none() && fixture.is_none() && source_inspection.is_none()
                && projected.get("inspection_proof_error").is_none()
                && git_source.is_none()
                && decoded_source.is_none()
                && !environment_id.starts_with("host-");
            if let (Some(source), Some(id)) = (source_inspection, artifact_id.as_ref())
                && !invocation.cancellation_token.is_cancelled()
                && source_inspection_delivery_eligible(if script_consumer { &output } else { &projected })
            {
                let acquired = source_inspection_selectors(if script_consumer { &output } else { &projected });
                let proof = async {
                    invocation.session.bind_source_inspection_origin(
                        id.clone(), invocation.call_id.clone(), canonical.exact_bytes,
                        canonical.sha256.clone(), source,
                    ).await.map_err(|error| error.to_string())?;
                    if acquired.is_empty() {
                        return Ok(None);
                    }
                    invocation.session.record_tool_history_recovery(
                        id.clone(), invocation.call_id.clone(), acquired,
                    ).await;
                    completed_source_inspection_evidence(&invocation, id, canonical.exact_bytes, &canonical.sha256).await
                }.await;
                attach_source_inspection_evidence(&mut output, &mut projected, proof, &invocation);
            }
            let mut output = JsonToolOutput::with_success(output, Some(successful))
                .with_code_mode_failure_as_data();
            let mut complete_obligation_read = false;
            let terminal_read_eligible = ordinary_snapshot && !successful && artifact_id.is_some()
                && matches!(&invocation.source, ToolCallSource::Direct)
                && crate::session::turn::terminal_read_delivery::is_clipped_selection(&projected);
            if evidence.is_some() || terminal_read_eligible {
                let mut signal = evidence.map(crate::tools::context::semantic_evidence_sampling_signal)
                    .unwrap_or_else(|| json!({}));
                if terminal_read_eligible {
                    signal["provider_terminal_read_eligible"] = json!(true);
                }
                if ordinary_snapshot && successful && artifact_id.is_some()
                    && matches!(&invocation.source, ToolCallSource::Direct)
                {
                    signal["provider_exact_read_offer_eligible"] = json!(true);
                }
                let delivered = if script_consumer { output.value() } else { &projected };
                if let Some(receipt) = native_read_measurement(delivered, &json!({
                    "path":delivered["path"], "environment":delivered["environment_id"],
                    "canonical_uri":delivered["canonical_uri"],
                })) {
                    complete_obligation_read = ordinary_snapshot && successful
                        && invocation.step_context.environments.primary().is_some_and(|primary| primary.environment_id == environment_id)
                        // Search hydration is measurable, not an exact whole-file read obligation.
                        && delivered["results"].as_array().is_some_and(|rows| {
                            rows.iter().all(|row| row["selector"]["kind"] != "search")
                        })
                        && delivered["file_complete"] == true
                        && receipt["ranges"] == json!([[0, receipt["contentBytes"]]]);
                    signal["native_read"] = receipt;
                }
                // Recovery handles bind coverage but are not semantic evidence:
                // retaining the same bytes again can allocate a different handle.
                if let Some(artifact_id) = artifact_id {
                    signal["source_artifact_id"] = json!(artifact_id);
                }
                output = output.with_sampling_request_signal(signal);
            }
            output = output.with_model_value(projected);
            // Inspection receipts and read history may already be recorded for
            // this undelivered packet; keep that failure's effects unknown.
            crate::tools::context::ensure_exact_model_delivery(&output, &invocation)
                .map_err(|error| FunctionCallError::structured(error.failure()))?;
            if ordinary_snapshot && successful
                && let Some(uri) = output.value()["canonical_uri"].as_str()
            {
                crate::session::turn_execution::record_complete_obligation_read(
                    &invocation,
                    &args.path,
                    uri,
                    &environment_id,
                    complete_obligation_read.then(|| rendered_from.as_ref()
                        .map_or(canonical.sha256.as_str(), |(_, digest)| digest.as_str())),
                ).await;
            }
            Ok(boxed_tool_output(output))
        };
        // Earlier failures precede any receipt or history mutation; this owner
        // only read sources and retained its own snapshot, as `read_error` says.
        Box::pin(async move {
            read.await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ReadFileHandler {
    fn prepares_during_workspace_baseline(&self) -> bool {
        true
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }

    fn permits_shared_workspace_observation(&self, _payload: &ToolPayload) -> bool {
        true
    }
}
