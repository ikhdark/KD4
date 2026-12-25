//! Reads one path through the selected environment's filesystem.

use codex_file_system::WalkStopReason;
use codex_tool_artifacts::SelectionStatus;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tool_artifacts::source::ReadMode;
use codex_tools::JsonToolOutput;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::wait_for_tool_environment;
use codex_tool_artifacts::source::encoding;

use super::acquisition::EnvironmentFileRead;
use super::MAX_FILE_BYTES;
use super::MAX_FILE_MIB;
use super::ReadFileArgs;
use super::ranges;
use super::unsupported::WithheldSearch;
use super::unsupported::unsupported_text_output;
use crate::tools::handlers::read_file::failed_read::uses_project_doc_discovery_receipt;

/// Reads an ordinary path through the selected environment's filesystem.
pub(super) async fn read_environment_file(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    source_inspection: &mut Option<crate::tool_history::SourceInspectionOrigin>,
    inspection_proof_error: &mut Option<String>,
    decoded_source: &mut Option<encoding::DecodedSource>,
    module_resolution: &mut Option<codex_command_analysis::command_search::RustModuleResolution>,
) -> Result<EnvironmentFileRead, FunctionCallError> {
    let environment = wait_for_tool_environment(
        &invocation.step_context.environments,
        &invocation.cancellation_token,
    )
    .await?
    .ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "read_file requires a selected execution environment for filesystem paths.".to_string(),
        )
    })?;
    let path = environment
        .cwd()
        .join(&args.path)
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))?;
    let turn = &invocation.step_context.turn;
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let fs = environment.environment.get_filesystem();
    crate::tools::parallel::wait_for_workspace_baseline().await;
    if args.if_file_revision.is_some() || args.encoding.is_some() {
        return ranges::read_ranges(invocation, args, fs.as_ref(), &path, &sandbox,
            &environment.environment_id).await.map(EnvironmentFileRead::Ranges);
    }
    let decode = async |bytes| {
        if args.selectors.is_some() {
            encoding::decode_for_selection(bytes, MAX_FILE_BYTES).await
        } else {
            encoding::decode(bytes, MAX_FILE_BYTES).await
        }
    };
    let coordinator = invocation.session.services.agent_control.task_coordinator();
    // Assignment inspection resolves aliases by design. A confined read
    // must never follow those aliases, even for proof metadata.
    if !args.confined()
        && let Some(binding) = coordinator.binding_for_turn(turn)
        && binding.thread_id.as_deref() == Some(invocation.session.thread_id.to_string().as_str())
        && let Some(store) = coordinator.store()
        && let Some(start) = store.prepare_source_inspection(
            binding.attempt_id, path.inferred_native_path_string(),
        ).await.map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
    {
        *source_inspection = Some(crate::tool_history::SourceInspectionOrigin {
            start,
            environment_id: environment.environment_id.clone(),
            canonical_uri: path.to_string(),
        });
    }
    // Only a confirmed miss at admission reserves a workspace-wide dependency.
    // Never extend a single-path lease or transfer inspection credit to an alias.
    if args.browses_rust_module()
        && coordinator.binding_for_turn(turn).is_none()
        && source_inspection.is_none()
        && turn.file_system_sandbox_policy().has_full_disk_read_access()
        && fs.uses_host_native_paths()
        && let Ok(request) = path.to_abs_path()
        && crate::tools::registry::precomputed_projection_source_dependencies().is_some_and(|scope|
            scope.contains(&crate::tool_history::SourceDependencyV1::new(environment.native_cwd().as_path(), true)))
    {
        let resolve = || {
            let cwd = environment.native_cwd().to_path_buf();
            let missing = request.to_path_buf();
            crate::tools::run_blocking_command_analysis(move || {
                codex_command_analysis::command_search::resolve_rust_module(&missing, &cwd)
            })
        };
        if let Ok(Some(route)) = resolve().await
            && !invocation.cancellation_token.is_cancelled()
            && let Ok(target) = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(&route.resolved_path)
        {
            let uri = codex_utils_path_uri::PathUri::from_abs_path(&target);
            if let Ok(Some((bytes, Some(opened)))) =
                fs.read_file_bounded_with_source(&uri, MAX_FILE_BYTES, Some(&sandbox)).await
                && opened == route.canonical_path
                && !invocation.cancellation_token.is_cancelled()
                && resolve().await.ok().flatten().as_ref() == Some(&route)
            {
                if let Ok(encoding::DecodedFile::Text(contents, encoding)) = decode(bytes).await {
                    *decoded_source = encoding;
                    *module_resolution = Some(route);
                    return Ok(EnvironmentFileRead::Snapshot((
                        contents, uri.inferred_native_path_string(),
                        environment.environment_id.clone(), uri.to_string(),
                    )));
                }
            }
        }
        if invocation.cancellation_token.is_cancelled() {
            return Err(super::read_cancelled());
        }
    }
    // Execution backends validate the opened regular file and enforce the
    // byte limit during the stable read. Avoid a separate RPC/helper launch
    // on success; retain metadata only to explain failures as before.
    let result = if args.confined() || source_inspection.is_some() {
        let read = if args.confined() {
            fs.read_file_bounded_no_follow(&path, MAX_FILE_BYTES, Some(&sandbox)).await
        } else {
            fs.read_file_bounded_with_source(&path, MAX_FILE_BYTES, Some(&sandbox)).await
        };
        read.map(|result| result.map(|(bytes, opened)| {
            if source_inspection.as_ref().is_some_and(|source|
                !source.start.canonical_path().is_some_and(|expected| opened.as_deref() == Some(expected)))
            {
                *source_inspection = None;
                *inspection_proof_error = Some("Native read did not bind the opened source to the assignment's canonical inspection target; no source_inspection receipt was recorded.".into());
            }
            bytes
        }))
    } else {
        fs.read_file_bounded(&path, MAX_FILE_BYTES, Some(&sandbox)).await
    };
    // The read_file boundary settles ordinary I/O errors as completed reads
    // with no effects; preserve the specific missing-path receipt below.
    let contents = match result {
        Ok(Some(contents)) => contents,
        // Do not diagnose through metadata, suggestions or a range fallback
        // that could follow a link after a guarded open failed.
        Err(error) if args.confined() => {
            return Err(FunctionCallError::RespondToModel(format!("confined read failed: {error}")));
        }
        Ok(None) if args.confined() => {
            return Err(FunctionCallError::RespondToModel(
                format!("confined file exceeds {MAX_FILE_MIB} MiB or changed during the read"),
            ));
        }
        failure => {
            // Metadata and listings are later observations, not the failed read.
            // Preserve its original cause even if diagnostic I/O fails or the
            // path changes type or size before we can inspect it.
            let primary_error = failure.as_ref().err().map(|err| {
                format!(
                    "unable to read {}: {err}",
                    path.inferred_native_path_string()
                )
            });
            let diagnostic_error = |message: String| {
                FunctionCallError::RespondToModel(match &primary_error {
                    Some(primary) => {
                        format!("{primary}\nAdditional filesystem diagnostic: {message}")
                    }
                    None => message,
                })
            };
            // Nearest-existing-path hints for a path that is simply not there.
            // Host-side hints must not bypass read restrictions.
            // Failures other than NotFound need no guesses.
            //
            // This is shared by the failed read below and the metadata failure:
            // a read that fails with NotFound previously returned no hint at
            // all, because only the metadata branch offered suggestions. That
            // is the common case for a path the model guessed, so the whole
            // rejection carried no way forward and the next turn guessed again.
            let existing_suggestions = async |kind: std::io::ErrorKind| -> Vec<std::path::PathBuf> {
                if kind != std::io::ErrorKind::NotFound
                    || !turn
                        .file_system_sandbox_policy()
                        .has_full_disk_read_access()
                {
                    return Vec::new();
                }
                let (Ok(missing), Ok(cwd)) = (path.to_abs_path(), environment.cwd().to_abs_path())
                else {
                    return Vec::new();
                };
                crate::tools::run_blocking_command_analysis(move || {
                    codex_command_analysis::command_search::nearest_existing_paths(missing.as_path(), cwd.as_path())
                })
                .await
                .unwrap_or_default()
            };
            const SUGGESTION_LABEL: &str = "Possible existing paths (not verified replacements):";
            let suggestion_note = async |kind: std::io::ErrorKind| -> Option<String> {
                let suggestions = existing_suggestions(kind).await;
                (!suggestions.is_empty()).then(|| {
                    format!(
                        "\n{SUGGESTION_LABEL} {}",
                        suggestions
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })
            };
            // A read that failed because the path does not exist is answered
            // here: metadata would only repeat the same NotFound.
            if let Some(err) = failure.as_ref().err()
                && err.kind() == std::io::ErrorKind::NotFound
            {
                let native_path = path.inferred_native_path_string();
                crate::session::turn_execution::record_missing_prerequisite_read(
                    invocation, &args.path, path.to_string(), native_path.clone(),
                    &environment.environment_id,
                ).await;
                // Keep this settled observation available to direct discovery
                // without throwing and interrupting sibling work. Successful
                // delivery does not mean that the requested source was acquired.
                let discovery = uses_project_doc_discovery_receipt(&args.path);
                let mut observed = discovery;
                if !observed && matches!(&invocation.source, ToolCallSource::CodeMode { .. })
                    && fs.uses_host_native_paths()
                    && turn.file_system_sandbox_policy().has_full_disk_read_access()
                    && let Ok(local) = path.to_abs_path()
                    && local.as_path().starts_with(environment.native_cwd().as_path())
                    && super::super::list_files::confirmed_missing(local.as_path().to_owned()).await
                    && !invocation.cancellation_token.is_cancelled()
                {
                    observed = true;
                }
                if observed {
                    let name = args.path.rsplit(['/', '\\']).next().unwrap_or(&args.path);
                    let cwd = environment.cwd().to_abs_path().ok();
                    let existing = existing_suggestions(err.kind())
                        .await
                        .into_iter()
                        .filter(|candidate| {
                            !discovery || candidate
                                .file_name()
                                .and_then(|candidate| candidate.to_str())
                                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name))
                        })
                        .map(|candidate| {
                            cwd.as_ref()
                                .and_then(|cwd| candidate.strip_prefix(cwd.as_path()).ok())
                                .unwrap_or(candidate.as_path())
                                .display()
                                .to_string()
                        })
                        .collect::<Vec<_>>();
                    let mut note = format!(
                        "Not found: {native_path} does not exist, so nothing was read. This is a settled observation; do not retry this path."
                    );
                    if !existing.is_empty() {
                        note.push_str(&format!(
                            " {SUGGESTION_LABEL} {}.",
                            existing.join(", ")
                        ));
                    }
                    *source_inspection = None;
                    let output = JsonToolOutput::with_success(json!({
                        "path": native_path, "canonical_uri": path.to_string(),
                        "environment_id": environment.environment_id, "read_mode": ReadMode::NotFound,
                        "source_bytes_acquired": 0,
                        "complete": false, "delivered_selection_complete": false,
                        "selection_status": SelectionStatus::Failed, "file_complete": false,
                        "retained_bytes": 0, "retained_artifact_complete": false,
                        // A script that prints only each row's text must still see
                        // the observation: with no row it printed nothing, and the
                        // live check spent two more requests establishing absence.
                        "results": [{"status": ToolOutputSelectorStatus::NotFound, "complete": false, "text": note}],
                        "existing_paths": existing, "delivery_note": note,
                    }), Some(true));
                    crate::tools::context::ensure_exact_model_delivery(&output, invocation)?;
                    return Ok(EnvironmentFileRead::Ranges(output));
                }
                let note = suggestion_note(err.kind()).await.unwrap_or_default();
                let mut error = codex_protocol::tool_failure::ToolFailure::no_effects(
                    codex_protocol::tool_failure::ToolFailureCode::Failed,
                    format!("{}{note}", primary_error.unwrap_or_else(|| format!("unable to read {native_path}"))),
                ).with_completed_execution();
                error.safe_next_actions = vec![
                    "If the file is required, verify the intended path and retry only that read; otherwise continue without it.".into(),
                ];
                error.details = Some(json!({
                    "kind": "native_read_not_found",
                    "receipt_call_id": invocation.call_id,
                    "path": args.path,
                    "environment_id": environment.environment_id,
                }));
                return Err(FunctionCallError::structured(error));
            }
            let metadata = match fs.get_metadata(&path, Some(&sandbox)).await {
                Ok(metadata) => metadata,
                Err(err) => {
                    let mut message = format!(
                        "unable to locate {}: {err}",
                        path.inferred_native_path_string()
                    );
                    if let Some(note) = suggestion_note(err.kind()).await {
                        message.push_str(&note);
                    }
                    return Err(diagnostic_error(message));
                }
            };
            if metadata.is_directory {
                let listing = fs
                    .walk(
                        &path,
                        codex_exec_server::WalkOptions {
                            max_depth: 0,
                            max_directories: 1,
                            max_entries: 32,
                            follow_directory_symlinks: false,
                            summary_only: false,
                            include_metadata: false,
                            prune_hidden_directories: true,
                            apply_gitignore: false,
                            filters: Default::default(),
                        },
                        Some(&sandbox),
                    )
                    .await
                    .map_err(|err| diagnostic_error(format!("unable to list directory: {err}")))?;
                // This diagnostic promises only immediate entries. Deliberately
                // not descending into child directories does not truncate them.
                let truncated = listing.truncated
                    && (listing.unexplored.is_empty()
                        || listing
                            .unexplored
                            .iter()
                            .any(|stop| stop.known_reason() != Some(WalkStopReason::DepthLimit)));
                return Err(diagnostic_error(format!(
                    "read_file requires a regular file; this path is a directory. Immediate entries (not file contents): {}. Use a file path, or inspect_files with operation 'list' if available for a larger listing.",
                    json!({"path":path.inferred_native_path_string(), "entries":listing.entries,
                        "complete": !truncated && listing.errors.is_empty(),
                        "truncated":truncated, "errors":listing.errors})
                )));
            }
            if !metadata.is_file {
                return Err(diagnostic_error(
                    "read_file requires a regular file".to_string(),
                ));
            }
            if metadata.size > MAX_FILE_BYTES as u64 {
                // Never turn permission/I/O failures into another read route.
                if failure.is_ok() {
                    if args.selectors.is_none() {
                        let prefix = fs.read_file_range(&path, 0, 256, None, Some(&sandbox))
                            .await.map_err(|err| diagnostic_error(format!("unable to inspect file prefix: {err}")))?;
                        if invocation.cancellation_token.is_cancelled() {
                            return Err(super::read_cancelled());
                        }
                        // The diagnostic already owns a revision-checked prefix. A
                        // displayable page is useful, but never a hash/freshness reply.
                        if args.if_source_hash.is_none() && prefix.file_bytes > MAX_FILE_BYTES as u64
                            && let Some(page) = codex_tool_artifacts::source::ranges::text_preview(
                                &path, &environment.environment_id, &prefix,
                            )
                        {
                            return ranges::deliver(invocation, args, &environment.environment_id, page)
                                .await.map(EnvironmentFileRead::Ranges);
                        }
                        let classification = encoding::classify_page(&prefix.bytes, true)
                            .unwrap_or_else(|| encoding::Classification::unsupported(
                                "file exceeds the 8 MiB text snapshot limit; readable prefix does not establish whole-file encoding or format".into(), None,
                            ));
                        return unsupported_text_output(invocation, args, &path, &environment.environment_id,
                            (prefix.file_bytes, prefix.bytes.len(), Some(&prefix.revision)), classification, (None, None)).await;
                    }
                    return ranges::read_ranges(invocation, args, fs.as_ref(), &path, &sandbox,
                        &environment.environment_id).await.map(EnvironmentFileRead::Ranges);
                }
                return Err(diagnostic_error(format!("file exceeds the {MAX_FILE_MIB} MiB snapshot limit; use bounded byte selectors")));
            }
            return Err(FunctionCallError::RespondToModel(primary_error.unwrap_or_else(|| {
                format!("file exceeds the {MAX_FILE_MIB} MiB read limit or changed while being read")
            })));
        }
    };
    let file_bytes = contents.len();
    let (contents, decoded) = match decode(contents).await? {
        encoding::DecodedFile::Text(contents, decoded) => (contents, decoded),
        encoding::DecodedFile::Unsupported(classification, snapshot) => {
            let withheld = if args.selectors.is_some() {
                (None, snapshot.and_then(|bytes| WithheldSearch::prepare(args, bytes)))
            } else {
                (snapshot.filter(|_| source_inspection.is_none()), None)
            };
            return unsupported_text_output(invocation, args, &path, &environment.environment_id,
                (file_bytes as u64, file_bytes, None), classification, withheld).await;
        }
    };
    if decoded.is_some() && source_inspection.take().is_some() {
        *inspection_proof_error = Some("Decoded UTF-16 acquisition is not original-byte source_inspection evidence; no receipt was recorded.".into());
    }
    *decoded_source = decoded;
    Ok(EnvironmentFileRead::Snapshot((
        contents,
        path.inferred_native_path_string(),
        environment.environment_id.clone(),
        path.to_string(),
    )))
}
