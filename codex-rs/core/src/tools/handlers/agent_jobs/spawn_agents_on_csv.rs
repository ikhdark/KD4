use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::agent_jobs_spec::create_spawn_agents_on_csv_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::Digest;

use super::*;

pub struct SpawnAgentsOnCsvHandler;

impl ToolExecutor<ToolInvocation> for SpawnAgentsOnCsvHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("spawn_agents_on_csv")
    }

    fn spec(&self) -> ToolSpec {
        create_spawn_agents_on_csv_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl SpawnAgentsOnCsvHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            source,
            payload,
            ..
        } = invocation;
        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "agent jobs handler received unsupported payload".to_string(),
                ));
            }
        };

        handle(
            session,
            step_context,
            arguments,
            call_id,
            matches!(source, crate::tools::context::ToolCallSource::Direct),
            cancellation_token,
        )
        .await
        .map(boxed_tool_output)
    }
}

impl CoreToolRuntime for SpawnAgentsOnCsvHandler {
    fn terminal_result_adapter(&self) -> Option<&'static str> {
        Some("agent_job_csv_export")
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }
}

/// Create a new agent job from a CSV and run it to completion.
///
/// Each CSV row becomes a job item. The instruction string is a template where `{column}`
/// placeholders are filled with values from that row. Results are reported by workers via
/// `report_agent_job_result`, then exported to CSV on completion.
pub async fn handle(
    session: Arc<Session>,
    step: Arc<StepContext>,
    arguments: String,
    call_id: String,
    direct: bool,
    cancellation_token: CancellationToken,
) -> Result<FunctionToolOutput, FunctionCallError> {
    if matches!(step.turn.session_source, SessionSource::SubAgent(_)) {
        return Err(FunctionCallError::RespondToModel(
            "nested CSV jobs are unsupported: ask the root agent to run spawn_agents_on_csv; subagents may hold the capacity needed by their batch".to_string(),
        ));
    }
    // The foreground is only an observer. Dropping it cancels the independently
    // tracked owner, never the run/cleanup task itself (including admission).
    let cancellation_token = cancellation_token.child_token();
    let _cancel_on_drop = cancellation_token.clone().drop_guard();
    let owner_session = session.clone();
    session
        .terminal_tasks
        .spawn(
            async move { handle_owned(owner_session, step, arguments, call_id, direct, cancellation_token).await },
        )
        .await
        .map_err(|error| FunctionCallError::Fatal(format!("agent job owner failed: {error}")))?
}

async fn handle_owned(
    session: Arc<Session>,
    step: Arc<StepContext>,
    arguments: String,
    call_id: String,
    direct: bool,
    cancellation_token: CancellationToken,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let turn = &step.turn;
    if !native_csv_filesystem_supported(&turn.file_system_sandbox_policy()) {
        return Err(FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
                "spawn_agents_on_csv requires unrestricted filesystem read/write permissions for its native CSV import/export owner; no CSV was read, job created or worker started",
            ),
        ));
    }
    let args: SpawnAgentsOnCsvArgs = parse_arguments(arguments.as_str())?;
    if args.instruction.trim().is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "instruction must be non-empty".to_string(),
        ));
    }
    if let Some(schema) = args.output_schema.as_ref() {
        validate_agent_job_output_schema(schema)?;
    }

    let cwd = single_local_environment_cwd(&step.environments)?;
    let db = required_state_db(&session)?;
    let input_path = cwd.join(args.csv_path);
    let input_path_display = input_path.display().to_string();
    let parse_path = input_path.clone();
    let parse_cancellation = cancellation_token.clone();
    let id_column = args.id_column.clone();
    // The tracked owner awaits this bounded cooperative parser even after its
    // observer cancels. No unbounded string/rows copy or detached parse survives.
    let (headers, items) = tokio::task::spawn_blocking(move || {
        if parse_cancellation.is_cancelled() {
            return Err(FunctionCallError::RespondToModel(
                "agent job cancelled during CSV setup".to_string(),
            ));
        }
        let read_error = |error| FunctionCallError::RespondToModel(format!(
            "failed to read csv input {input_path_display}: {error}"
        ));
        let validate_file = |metadata: &std::fs::Metadata| {
            if !metadata.is_file() {
                return Err(FunctionCallError::RespondToModel(
                    "csv input must be a regular file".to_string(),
                ));
            }
            if metadata.len() > MAX_AGENT_JOB_CSV_BYTES {
                return Err(FunctionCallError::RespondToModel(format!(
                    "csv input exceeds {MAX_AGENT_JOB_CSV_BYTES} bytes; split the input into smaller jobs"
                )));
            }
            Ok(())
        };
        validate_file(&std::fs::metadata(&parse_path).map_err(read_error)?)?;
        let file = std::fs::File::open(&parse_path).map_err(read_error)?;
        validate_file(&file.metadata().map_err(read_error)?)?;
        let observed = tracing::enabled!(target: "codex_csv_admission", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(target: "codex_csv_admission", phase = "parse_begin");
        let result = parse_csv(file, id_column.as_deref(), &parse_cancellation);
        if let Some(started) = observed {
            tracing::debug!(target: "codex_csv_admission", phase = "parse_end",
                elapsed_us = started.elapsed().as_micros() as u64,
                completed = result.is_ok(), cancelled = parse_cancellation.is_cancelled());
        }
        result
    })
    .await
    .map_err(|error| FunctionCallError::Fatal(format!("CSV setup owner failed: {error}")))??;

    let job_id = Uuid::new_v4().to_string();
    let mut cleanup = AgentJobCleanupOwner {
        session: session.clone(),
        db: db.clone(),
        job_id: job_id.clone(),
        active_items: HashMap::new(),
        armed: true,
    };
    let output_csv_path = args.output_csv_path.map_or_else(
        || default_output_csv_path(&input_path, job_id.as_str()),
        |path| cwd.join(path),
    );
    let job_suffix = &job_id[..8];
    let job_name = format!("agent-job-{job_suffix}");
    let max_runtime_seconds = normalize_max_runtime_seconds(
        args.max_runtime_seconds
            .or(turn.config.agent_job_max_runtime_seconds),
    )?;
    let standalone_batch = direct && args.deliver;
    let coverage_id = session
        .retain_delegation_coverage(turn, &call_id, standalone_batch, /*completed_batch*/ None)
        .await
        .map_err(|error| FunctionCallError::RespondToModel(format!(
            "spawn_agents_on_csv: parent coverage could not be retained; no job was started: {error}"
        )))?;
    let _job = db
        .create_agent_job_with_cancellation(
            &codex_state::AgentJobCreateParams {
                id: job_id.clone(),
                name: job_name,
                instruction: args.instruction,
                auto_export: true,
                max_runtime_seconds,
                output_schema_json: args.output_schema,
                input_headers: headers,
                input_csv_path: input_path.display().to_string(),
                output_csv_path: output_csv_path.display().to_string(),
            },
            items.as_slice(),
            || cancellation_token.is_cancelled(),
        )
        .await
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("failed to create agent job: {err}"))
        })?;
    // The parser's file/record/ID tracker already ended; release the last import
    // materialization before any worker setup, execution or final export awaits.
    drop(items);

    let requested_concurrency = args.max_concurrency.or(args.max_workers);
    let options_result = tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(FunctionCallError::RespondToModel("agent job cancelled during setup".to_string())),
        options = build_runner_options(&session, &step, requested_concurrency) => options,
    };
    let options = match options_result {
        Ok(options) => Some(options),
        Err(_) if cancellation_token.is_cancelled() => {
            db.mark_agent_job_cancelled(job_id.as_str(), PARENT_TOOL_CANCELLATION_REASON)
                .await
                .map_err(|error| {
                    FunctionCallError::RespondToModel(format!(
                        "failed to cancel agent job {job_id}: {error}"
                    ))
                })?;
            export_job_csv_snapshot(db.clone(), &_job)
                .await
                .map_err(|error| {
                    FunctionCallError::RespondToModel(format!(
                        "failed to export cancelled agent job {job_id}: {error}"
                    ))
                })?;
            None
        }
        Err(err) => {
            let error_message = err.to_string();
            if let Err(persistence_error) = db
                .mark_agent_job_failed(job_id.as_str(), error_message.as_str())
                .await
            {
                return Err(FunctionCallError::RespondToModel(format!(
                    "agent job {job_id} failed: {err}; failed to persist job failure: {persistence_error}"
                )));
            }
            return Err(err);
        }
    };
    if let Some(options) = options {
        if !cancellation_token.is_cancelled() {
            db.mark_agent_job_running(job_id.as_str())
                .await
                .map_err(|err| {
                    FunctionCallError::RespondToModel(format!(
                        "failed to transition agent job {job_id} to running: {err}"
                    ))
                })?;
        }
        let active_items = &mut cleanup.active_items;
        if let Err(err) = run_agent_job_loop(
            session.clone(),
            turn.clone(),
            db.clone(),
            job_id.clone(),
            options,
            cancellation_token.clone(),
            active_items,
        )
        .await
        {
            let error_message = format!("job runner failed: {err}");
            let mut failure_details = String::new();
            let cancelled = match db.is_agent_job_cancelled(job_id.as_str()).await {
                Ok(cancelled) => cancelled,
                Err(error) => {
                    failure_details
                        .push_str(&format!("; failed to load job cancellation: {error}"));
                    false
                }
            };
            if !cancelled
                && let Err(error) = db
                    .mark_agent_job_failed(job_id.as_str(), error_message.as_str())
                    .await
            {
                failure_details.push_str(&format!("; failed to persist job failure: {error}"));
            }
            let cleanup_reason = if cancelled {
                "job cancelled before worker completion"
            } else {
                error_message.as_str()
            };
            let cleanup_error = terminate_agent_job_workers(
                session.clone(),
                db.clone(),
                job_id.as_str(),
                active_items,
                cleanup_reason,
            )
            .await
            .err();
            let export_error = export_job_csv_snapshot(db.clone(), &_job).await.err();
            let cleanup_details = match (cleanup_error, export_error) {
                (Some(cleanup_error), Some(export_error)) => format!(
                    "; worker cleanup failed: {cleanup_error}; final export failed: {export_error}"
                ),
                (Some(cleanup_error), None) => {
                    format!("; worker cleanup failed: {cleanup_error}")
                }
                (None, Some(export_error)) => format!("; final export failed: {export_error}"),
                (None, None) => String::new(),
            };
            return Err(FunctionCallError::RespondToModel(format!(
                "agent job {job_id} failed: {err}{failure_details}{cleanup_details}"
            )));
        }
    }

    let job = db
        .get_agent_job(job_id.as_str())
        .await
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("failed to load agent job {job_id}: {err}"))
        })?
        .ok_or_else(|| {
            FunctionCallError::RespondToModel(format!("agent job {job_id} not found"))
        })?;
    let output_path = PathBuf::from(job.output_csv_path.clone());
    if !tokio::fs::try_exists(&output_path).await.unwrap_or(false) {
        export_job_csv_snapshot(db.clone(), &job)
            .await
            .map_err(|err| {
                FunctionCallError::RespondToModel(format!(
                    "failed to export output csv {job_id}: {err}"
                ))
            })?;
    }
    let progress = db
        .get_agent_job_progress(job_id.as_str())
        .await
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "failed to load agent job progress {job_id}: {err}"
            ))
        })?;
    let mut job_error = job.last_error.clone().filter(|err| !err.trim().is_empty());
    let failed_item_errors = if progress.failed_items > 0 {
        let items = db
            .list_agent_job_items(
                job_id.as_str(),
                Some(codex_state::AgentJobItemStatus::Failed),
                Some(5),
            )
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "failed to load failed-item details for agent job {job_id}: {error}"
                ))
            })?;
        let summaries: Vec<_> = items
            .into_iter()
            .filter_map(|item| {
                let last_error = item.last_error.unwrap_or_default();
                if last_error.trim().is_empty() {
                    return None;
                }
                Some(AgentJobFailureSummary {
                    item_id: item.item_id,
                    source_id: item.source_id,
                    last_error,
                })
            })
            .collect();
        if summaries.is_empty() {
            if job_error.is_none() {
                job_error = Some(
                    "agent job has failed items but no error details were recorded".to_string(),
                );
            }
            None
        } else {
            Some(summaries)
        }
    } else {
        None
    };
    let requested_delivery = args.deliver
        && job.status.as_str() == "completed"
        && progress.failed_items == 0
        && progress.completed_items == progress.total_items
        && job_error.is_none();
    if requested_delivery {
        // Bind delivery to the final durable job state, not the mere presence
        // of a CSV that may have been exported during an earlier progress step.
        export_job_csv_snapshot(db.clone(), &job)
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "failed to export final agent job {job_id}: {error}"
                ))
            })?;
    }
    let delivery_owner = format!("agent-job:{job_id}");
    let output_sha256 = db.agent_job_artifact_digest(&job_id).await.map_err(|error| {
        FunctionCallError::RespondToModel(format!("failed to load publication provenance: {error}"))
    })?;
    // A completed job is not a terminal delivery until the current export has
    // durable provenance. Only a standalone call may also settle its own row.
    let delivery_digest = output_sha256
        .as_deref()
        .filter(|_| requested_delivery && !cancellation_token.is_cancelled());
    let deliver = delivery_digest.is_some();
    let coverage_id = if standalone_batch
        && coverage_id.is_some()
        && let Some(digest) = delivery_digest
    {
        session
            .retain_delegation_coverage(
                turn,
                &call_id,
                /*standalone_batch*/ true,
                Some(format!("Native CSV job {job_id}: all rows completed; final export SHA-256 {digest}")),
            )
            .await
            .map_err(|error| FunctionCallError::RespondToModel(format!(
                "CSV job {job_id} exported, but parent coverage settlement failed: {error}"
            )))?;
        // Preserve the final JSON export contract for existing callers.
        None
    } else {
        coverage_id
    };
    let content = serde_json::to_string(&SpawnAgentsOnCsvResult {
        job_id,
        coverage_id,
        status: job.status.as_str().to_string(),
        output_csv_path: job.output_csv_path,
        output_sha256,
        total_items: progress.total_items,
        completed_items: progress.completed_items,
        failed_items: progress.failed_items,
        job_error,
        failed_item_errors,
    })
    .map_err(|err| {
        FunctionCallError::Fatal(format!(
            "failed to serialize spawn_agents_on_csv result: {err}"
        ))
    })?;
    let mut output = FunctionToolOutput::from_text(content.clone(), Some(true));
    if deliver && !cancellation_token.is_cancelled() {
        let revision = hex::encode(sha2::Sha256::digest(content.as_bytes()));
        output.sampling_request_signal = Some(serde_json::json!({
            "authoritative_wait_owner_v1": {
                "adapter": "agent_job_csv_export",
                "disposition": "terminal",
                "owner": delivery_owner,
                "state_revision": revision,
                "receipt_identity": revision,
                "surfaceable_message": content,
            },
        }));
    }
    cleanup.armed = false;
    Ok(output)
}

pub(super) fn single_local_environment_cwd(
    environments: &TurnEnvironmentSnapshot,
) -> Result<AbsolutePathBuf, FunctionCallError> {
    let Some(turn_environment) = environments.single_local_environment() else {
        return Err(FunctionCallError::RespondToModel(
            "spawn_agents_on_csv requires exactly one local environment".to_string(),
        ));
    };

    if !turn_environment.environment.get_filesystem().uses_host_native_paths()
        || turn_environment.cwd().infer_path_convention()
            != Some(codex_utils_path_uri::PathConvention::native())
    {
        return Err(FunctionCallError::RespondToModel(
            "spawn_agents_on_csv requires a host-native local filesystem and cwd".to_string(),
        ));
    }
    // Scoped and remote CSV IO require an executor-owned streaming API.
    turn_environment.cwd().to_abs_path().map_err(|err| {
        FunctionCallError::RespondToModel(format!(
            "spawn_agents_on_csv cwd `{}` is not native to the Codex host: {err}",
            turn_environment.cwd()
        ))
    })
}
