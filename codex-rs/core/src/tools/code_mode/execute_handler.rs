use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use codex_code_mode::RuntimeResponse;
use codex_code_mode::WaitOutcome;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Weak;

use super::ExecContext;
use super::PUBLIC_TOOL_NAME;
use super::delivery::attach_delivery_decision;
use super::delivery::attach_sealed_receipt_handoff;
use super::is_exec_tool_name;
use super::packet_observation::CellDispatchLease;
use super::runtime_response::emit_failed_code_mode_cell_item;
use super::runtime_response::handle_runtime_response;
use super::service::CANCELLED_BEFORE_CELL_START;
use super::wait_handler::attach_drained_wait_evidence;
use super::wait_handler::hold_until_state_change;
use super::wait_handler::terminate_interrupted_cell;

fn cancelled_before_cell_start() -> FunctionCallError {
    FunctionCallError::RespondToModel(CANCELLED_BEFORE_CELL_START.into())
}

type NestedCatalogRender = Box<dyn FnOnce() -> Arc<[codex_code_mode::ToolDefinition]> + Send>;

pub struct CodeModeExecuteHandler {
    spec: ToolSpec,
    /// Rendering every nested declaration is most of a router build, and only cells read
    /// it. It runs beside dispatch, so a first request never waits for it.
    enabled_tools: Arc<LazyLock<Arc<[codex_code_mode::ToolDefinition]>, NestedCatalogRender>>,
    timeout_catalog: std::sync::Mutex<Option<TimeoutCatalog>>,
}

struct TimeoutCatalog {
    key: TimeoutCatalogKey,
    tools: Arc<[codex_code_mode::ToolDefinition]>,
}

struct TimeoutCatalogKey {
    // Runtime identity binds the exact server configuration as well as the manager
    // that issued the catalog revision. Weak identities do not pin either owner.
    mcp_runtime: Weak<crate::session::McpRuntimeSnapshot>,
    mcp_tool_revision: Option<u64>,
    router: Option<Weak<crate::tools::router::ToolRouter>>,
    terminal_poll_ms: u64,
}

impl TimeoutCatalogKey {
    fn matches(&self, other: &Self) -> bool {
        self.mcp_runtime.ptr_eq(&other.mcp_runtime)
            && self.mcp_tool_revision == other.mcp_tool_revision
            && self.terminal_poll_ms == other.terminal_poll_ms
            && match (&self.router, &other.router) {
                (Some(left), Some(right)) => left.ptr_eq(right),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Headroom added to the longest wait a nested tool can be asked to perform, so
/// dispatch, hooks, transport, and lock queueing cannot turn a full-length
/// cooperative yield into a guaranteed hard-timeout failure.
/// Allow a tool-owned long poll or transport timeout to finish before its host deadline.
fn extended_nested_tool_timeout_ms(tool_timeout_ms: u64) -> u64 {
    codex_code_mode::tool_owned_timeout_with_grace(tool_timeout_ms)
}

fn nested_tool_timeout_override(
    tool: &codex_code_mode::ToolDefinition,
    terminal_poll_ms: u64,
) -> Option<u64> {
    let name = tool.input_schema.as_ref()?
        .get(codex_code_mode::ToolDefinition::NATIVE_OWNER_KEY)?.as_str()?;
    if tool.tool_name.namespace.is_some() || tool.tool_name.name != name {
        return None;
    }
    let timeout_ms = match name {
        "exec_command" | "cargo_workspace" => crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS,
        "manage_process" => terminal_poll_ms,
        // A status watch adds its requested notification period to this allowance.
        "inspect_git" => codex_git_utils::WATCH_CAPTURE_ALLOWANCE.as_millis() as u64,
        "inspect_files" => crate::tools::handlers::FILE_SEARCH_TIMEOUT.as_millis() as u64,
        _ => return None,
    };
    Some(extended_nested_tool_timeout_ms(timeout_ms))
}

impl CodeModeExecuteHandler {
    pub(crate) fn new_with_input_schemas(
        spec: ToolSpec,
        direct_nested_tool_specs: Vec<ToolSpec>,
        deferred_nested_tool_specs: Vec<ToolSpec>,
        canonical_input_schemas: HashMap<codex_tools::ToolName, serde_json::Value>,
        effective_contract_revisions: HashMap<codex_tools::ToolName, String>,
        registered: &[crate::tools::registry::RegisteredTool],
    ) -> Self {
        // Build fresh annotations from the registry. External schemas (including
        // identically spelled extension keys) never become runtime authority.
        let mut runtime_metadata = registered
            .iter()
            .filter_map(|tool| {
                let operations = tool.runtime().operation_routes();
                let owner = tool.native_name();
                if operations.is_empty() && owner.is_none() {
                    return None;
                }
                let mut metadata = serde_json::json!({});
                if let Some(name) = owner {
                    metadata[codex_code_mode::ToolDefinition::NATIVE_OWNER_KEY] = name.into();
                }
                if !operations.is_empty() {
                    metadata["x-codex-native-routing-v1"] = serde_json::json!({ "operations": operations });
                }
                Some((tool.tool_name().clone(), metadata))
            })
            .collect::<HashMap<_, _>>();
        let render: NestedCatalogRender = Box::new(move || {
            let mut nested_tool_specs = direct_nested_tool_specs;
            // Deferred tools stay out of the model-visible `exec` description, but
            // code running inside the isolate can discover and invoke them through
            // `ALL_TOOLS`. Cache the complete runtime registry once per handler so
            // every cell does not rebuild it from cloned tool specs.
            nested_tool_specs.extend(deferred_nested_tool_specs);
            // Keep multi-member namespace expansion and sorting with the shared
            // collector, but render provider constraints from their canonical owner.
            let mut enabled_tools = codex_tools::collect_code_mode_tool_definitions_with_input_schemas(
                &nested_tool_specs,
                &canonical_input_schemas,
            );
            // The collector assigns unique normalized names. The runtime also
            // validates catalogs at its host boundary; no second pass is needed here.
            // The rendered descriptions already contain the schema-derived TypeScript
            // declarations. The isolate consumes only callable metadata, so do not
            // clone and transport the original JSON schema trees for every cell.
            for definition in &mut enabled_tools {
                // Keep the immutable runtime catalog revision-bound even when a
                // changed constraint has the same TypeScript projection.
                if let Some(revision) = effective_contract_revisions.get(&definition.tool_name) {
                    definition.description = codex_code_mode::append_to_contract_core(
                        &definition.description,
                        &format!("Effective contract revision: {revision}."),
                    )
                    .into();
                }
                definition.output_schema = None;
                // Send only the producer-owned metadata the host consumes, not
                // the schema trees already rendered into the description. The
                // native read capability must survive that projection; hosts use
                // it to avoid preview custody without probing an older producer.
                let mut metadata = runtime_metadata.remove(&definition.tool_name);
                if let Some(metadata) = &mut metadata
                    && metadata[codex_code_mode::ToolDefinition::NATIVE_OWNER_KEY] == "read_file"
                    && definition.input_schema.as_ref().is_some_and(|schema| {
                        schema
                            .pointer("/properties/full_snapshot/type")
                            .and_then(serde_json::Value::as_str)
                            == Some("boolean")
                    })
                {
                    metadata["properties"] =
                        serde_json::json!({ "full_snapshot": { "type": "boolean" } });
                }
                definition.input_schema = metadata;
            }
            enabled_tools.into()
        });
        let enabled_tools = Arc::new(LazyLock::new(render));
        let warm = Arc::clone(&enabled_tools);
        // Best effort: without a thread the first cell renders it.
        let _ = std::thread::Builder::new()
            .name("code-mode-catalog".to_string())
            .spawn(move || {
                LazyLock::force(&warm);
            });
        Self {
            spec,
            enabled_tools,
            timeout_catalog: std::sync::Mutex::new(None),
        }
    }

    async fn catalog_with_timeouts(
        &self,
        step_context: &crate::session::step_context::StepContext,
        terminal_poll_ms: u64,
    ) -> Arc<[codex_code_mode::ToolDefinition]> {
        // Keep the per-step MCP snapshot and its auth freshness check authoritative,
        // including the empty projection while discovery or auth is unavailable.
        let snapshot = step_context.mcp_tool_snapshot().await;
        let router = step_context.tool_router();
        let key = TimeoutCatalogKey {
            mcp_runtime: Arc::downgrade(&step_context.mcp),
            mcp_tool_revision: (!snapshot.temporarily_unavailable).then_some(snapshot.revision),
            router: router.map(Arc::downgrade),
            terminal_poll_ms,
        };
        {
            let cached = self
                .timeout_catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(catalog) = cached.as_ref()
                && catalog.key.matches(&key)
            {
                return Arc::clone(&catalog.tools);
            }
        }

        // The warm catalog needs no worker hop; a cell that outran initialization
        // must not make a runtime worker render or wait on the cold LazyLock.
        if LazyLock::get(&self.enabled_tools).is_none() {
            let catalog = Arc::clone(&self.enabled_tools);
            let _ = tokio::task::spawn_blocking(move || {
                LazyLock::force(&catalog);
            })
            .await;
        }

        let tool_timeouts = snapshot
            .tools
            .iter()
            .map(|tool| {
                let timeout = step_context
                    .mcp
                    .config()
                    .mcp_server_catalog
                    .server(&tool.server_name)
                    .and_then(|server| server.config().tool_timeout_sec)
                    .unwrap_or(codex_mcp::DEFAULT_TOOL_TIMEOUT);
                (
                    tool.canonical_tool_name(),
                    extended_nested_tool_timeout_ms(
                        u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    ),
                )
            })
            .collect::<HashMap<_, _>>();
        let resource_timeout = step_context.mcp.config().mcp_server_catalog.enabled_configs()
            .map(|server| server.tool_timeout_sec.unwrap_or(codex_mcp::DEFAULT_TOOL_TIMEOUT))
            .max().unwrap_or(codex_mcp::DEFAULT_TOOL_TIMEOUT);
        // Build the immutable overlay without holding the cache mutex. Active
        // cells retain their old snapshot; a changed timeout cannot mutate it.
        let tools = self
            .enabled_tools
            .iter()
            .map(|tool| {
                // Native agent waits own their deadlines and cleanup.
                // Match the registered owner, not an external tool with the same leaf.
                // Explicit per-call timeouts still override the host-owned zero.
                let owner_manages_deadline = router.is_some_and(|router| {
                    let name = &tool.tool_name;
                    name.name == "wait_agent"
                        && router.classify_tool_name(&step_context.turn, name)
                            == TypedToolClass::AgentCommunication
                });
                let mut tool = tool.clone();
                tool.default_timeout_ms = if owner_manages_deadline {
                    Some(0)
                } else if let Some(&timeout) = tool_timeouts.get(&tool.tool_name) {
                    Some(timeout)
                } else if tool.tool_name == ToolName::plain("mcp_resources")
                    && tool.input_schema.as_ref().is_some_and(|schema| {
                        schema.get("x-codex-native-routing-v1").is_some()
                    })
                {
                    Some(extended_nested_tool_timeout_ms(u64::try_from(resource_timeout.as_millis()).unwrap_or(u64::MAX)))
                } else if tool.tool_name == ToolName::namespaced("web", "run") {
                    // Web operation plus terminal event settlement.
                    Some(extended_nested_tool_timeout_ms(60_000 + 10_000))
                } else {
                    nested_tool_timeout_override(&tool, terminal_poll_ms)
                };
                tool
            })
            .collect::<Arc<[_]>>();
        let displaced = {
            let mut cached = self
                .timeout_catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(catalog) = cached.as_ref()
                && catalog.key.matches(&key)
            {
                return Arc::clone(&catalog.tools);
            }
            cached.replace(TimeoutCatalog {
                key,
                tools: Arc::clone(&tools),
            })
        };
        drop(displaced);
        tools
    }

    async fn execute(
        &self,
        session: std::sync::Arc<crate::session::session::Session>,
        step_context: std::sync::Arc<crate::session::step_context::StepContext>,
        call_id: String,
        code: String,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> Result<FunctionToolOutput, FunctionCallError> {
        // The active dispatch owns a native ID even when a later sampling
        // generation reuses the model's wire call ID.
        let parent_execution = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
            .map(|timing| timing.execution_id().clone());
        let args =
            codex_code_mode::parse_exec_source(&code).map_err(FunctionCallError::RespondToModel)?;
        // Apply the public ceiling before crossing either session transport.
        // The remote wire uses i32, while the pragma accepts safe integers.
        let context_token_limit = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(cancelled_before_cell_start()),
            limit = step_context.model_output_token_limit(
                &session,
                codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL,
            ) => limit,
        };
        let max_output_tokens = args
            .max_output_tokens
            .map(|limit| limit.min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL));
        let turn = Arc::clone(&step_context.turn);
        let enabled_tools = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(cancelled_before_cell_start()),
            tools = self.catalog_with_timeouts(
                &step_context,
                session.services.unified_exec_manager.max_write_stdin_yield_time_ms(),
            ) => tools,
        };
        let exec = ExecContext { session, turn };
        let started_at = std::time::Instant::now();
        let started_cell = exec
            .session
            .services
            .code_mode_service
            .execute_for_step(
                codex_code_mode::ExecuteRequest {
                    state_path: args.persist.then(|| {
                        exec.turn
                            .config
                            .codex_home
                            .join("code-mode-state")
                            .join(format!("{}.json", exec.session.thread_id))
                            .to_path_buf()
                    }),
                    tool_call_id: call_id.clone(),
                    enabled_tools,
                    source: args.code.to_owned(),
                    // Hand observation to the steerable owner immediately. Output
                    // from an awaited script is buffered until its next decision
                    // boundary, rather than turning a timer into a model call.
                    yield_time_ms: Some(0),
                    max_output_tokens,
                    default_tool_timeout_ms: Some(codex_code_mode::DEFAULT_TOOL_TIMEOUT_MS),
                },
                &step_context,
                &exec.session,
                &cancellation_token,
            )
            .await
            .map_err(FunctionCallError::RespondToModel)?;
        let cell_id = started_cell.cell_id.clone();
        if let Some(execution) = parent_execution {
            exec.turn.turn_timing_state.record_nested_cell_parent(cell_id.as_str(), execution);
        }
        exec.session
            .services
            .code_mode_service
            .bind_cell_environments(&cell_id, &step_context);
        exec.session
            .services
            .code_mode_service
            .record_cell_parent_call_id(&cell_id, &call_id, (!args.deliver).then_some(args.code));
        exec.session
            .services
            .code_mode_service
            .bind_cell_delivery_turn(&cell_id, &exec.turn);
        exec.session
            .services
            .code_mode_service
            .record_output_budget(
                &cell_id,
                Some(
                    max_output_tokens
                        .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
                        .min(
                            exec.turn
                                .config
                                .tool_output_token_limit
                                .unwrap_or(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
                        )
                        .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
                ),
                max_output_tokens.is_some(),
            );
        // Establish cleanup ownership before opening dispatch.
        let dispatch_lease = CellDispatchLease::new(Arc::clone(&exec.session), cell_id.clone());
        // Register one owned publication before opening dispatch. Downstream
        // presentation pressure must not gate the cell's nested tool work.
        // The session tracker drains it even if this caller is cancelled.
        let started_publication = exec.session.terminal_tasks.spawn({
            let exec = ExecContext { session: Arc::clone(&exec.session), turn: Arc::clone(&exec.turn) };
            let call_id = call_id.clone();
            let cell_id = cell_id.clone();
            async move {
                emit_failed_code_mode_cell_item(
                    &exec, &call_id,
                    &codex_code_mode::RuntimeResponse::Yielded { cell_id, content_items: Vec::new() },
                    false,
                    started_at,
                ).await;
            }
        });
        let code_mode_service = &exec.session.services.code_mode_service;
        // A later turn can observe this cell, but it never owns the parent wait.
        code_mode_service
            .dispatch_broker
            .bind_cell_parent_timing(&cell_id, &exec.turn.turn_timing_state);
        if !args.deliver && !cancellation_token.is_cancelled() {
            code_mode_service.mark_cell_ready_for_dispatch(&cell_id);
        }
        // Early returns before observing the cell release both the dispatch
        // gate and outer-call ownership. Live or uncertain observations instead
        // transfer that lease to a later wait.
        let turn_state = exec
            .session
            .input_queue
            .turn_state_for_sub_id(&exec.session.active_turn, &exec.turn.sub_id)
            .await;
        let (activity_rx, pending_activity) = exec
            .session
            .input_queue
            .subscribe_code_mode_activity(turn_state.as_deref(), false)
            .await;
        if args.deliver {
            // A first nested checked_status_v1 must see the delivery intent
            // before it checks plan closure, even if subscription had to wait.
            if pending_activity.is_none() {
                code_mode_service.record_delivery_intent(&cell_id, &exec.turn, activity_rx.clone());
            }
            if !cancellation_token.is_cancelled() {
                code_mode_service.mark_cell_ready_for_dispatch(&cell_id);
            }
        }
        // Consume the immediate initial observation before making the held
        // wait steerable. This clears the runtime's initial observer, so
        // steering cannot leave a stale observer that rejects a later wait.
        let initial = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                terminate_interrupted_cell(&exec, &cell_id).await
            }
            response = started_cell.initial_response() => {
                response.map(codex_code_mode::WaitOutcome::LiveCell)
            }
        };
        // Only exec drains an automatic initial yield. Its buffered output
        // precedes the held observation, including steering and failure.
        let (observation, mut initial_output, drained_observations) = match initial {
            Ok(
                WaitOutcome::LiveCell(RuntimeResponse::Yielded { content_items, .. })
                | WaitOutcome::MissingCell(RuntimeResponse::Yielded { content_items, .. }),
            ) => {
                let observation = hold_until_state_change(
                    &exec,
                    &cell_id,
                    turn_state.as_deref(),
                    activity_rx,
                    &cancellation_token,
                    "exec cancelled",
                )
                .await;
                (observation, content_items, 1)
            }
            other => (other, Vec::new(), 0),
        };
        let (outcome, observation_failed) = dispatch_lease.observe(observation);
        if observation_failed {
            exec.report_observation_failure(&call_id, &outcome);
        }
        let mut response = RuntimeResponse::from(outcome);
        if !initial_output.is_empty() {
            let tail = match &mut response {
                codex_code_mode::RuntimeResponse::Yielded { content_items, .. }
                | codex_code_mode::RuntimeResponse::ExplicitYield { content_items, .. }
                | codex_code_mode::RuntimeResponse::Terminated { content_items, .. }
                | codex_code_mode::RuntimeResponse::Result { content_items, .. } => content_items,
            };
            initial_output.append(tail);
            *tail = initial_output;
        }
        // Approval stays with the nested operation awaiting it. Packaging this
        // captured observation must not depend on other dialogs in the session.
        // Sequence presentation in its owned task, not ahead of retention or
        // packaging. Even a still-blocked started event must not gate those.
        let completed_publication = exec.session.terminal_tasks.spawn({
            let exec = ExecContext { session: Arc::clone(&exec.session), turn: Arc::clone(&exec.turn) };
            let item = super::runtime_response::failed_code_mode_cell_item(
                &call_id, &response, observation_failed, started_at.elapsed(),
            );
            let lease = dispatch_lease.clone();
            async move {
                started_publication.await?;
                if let Some(item) = item {
                    super::runtime_response::publish_code_mode_cell_item(&exec, item).await;
                }
                drop(lease);
                Ok::<(), tokio::task::JoinError>(())
            }
        });
        let retention_started = std::time::Instant::now();
        let retention_settled = exec
            .session
            .services
            .code_mode_service
            .observe_packet_retention(
                &cell_id,
                matches!(
                    &response,
                    codex_code_mode::RuntimeResponse::Terminated { .. }
                ) || observation_failed,
                &cancellation_token,
            )
            .await;
        let retention_elapsed = retention_started.elapsed();
        let packaging_started = std::time::Instant::now();
        let (mut output, delivered_call_ids, delivery) =
            handle_runtime_response(
                &exec, response, observation_failed, max_output_tokens, context_token_limit,
                started_at, ("exec", args.max_output_tokens),
            )
                .await
                .map_err(FunctionCallError::RespondToModel)?;
        if !retention_settled {
            super::runtime_response::attach_pending_retention(&mut output, &cell_id, &call_id);
        }
        attach_delivery_decision(&exec, &call_id, &cell_id, &mut output, delivery);
        attach_sealed_receipt_handoff(&mut output, &exec.turn);
        // Packaging and retention may overlap presentation, but accepted
        // finalization still joins every required lifecycle publication.
        let packaging_elapsed = packaging_started.elapsed();
        let publication_join_started = std::time::Instant::now();
        completed_publication.await.map_err(|error| {
            FunctionCallError::RespondToModel(format!("code-mode completed publication failed: {error}"))
        })?.map_err(|error| {
            FunctionCallError::RespondToModel(format!("code-mode started publication failed: {error}"))
        })?;
        tracing::info!(event.name = "codex.code_mode.result_delivery",
            turn_id = %exec.turn.sub_id, runtime_cell_id = %cell_id,
            parent_tool_call_id = %call_id, retention_settled,
            retention_ms = %retention_elapsed.as_millis(),
            packaging_ms = %packaging_elapsed.as_millis(),
            publication_join_ms = %publication_join_started.elapsed().as_millis(),
            "code mode response packaged and lifecycle publication joined");
        exec.turn
            .turn_timing_state
            .record_code_mode_projection_delivery(&call_id, &delivered_call_ids);
        Ok(attach_drained_wait_evidence(
            &exec,
            output,
            &cell_id,
            drained_observations,
        ))
    }
}

impl ToolExecutor<ToolInvocation> for CodeModeExecuteHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(PUBLIC_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl CodeModeExecuteHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            call_id,
            tool_name,
            payload,
            cancellation_token,
            ..
        } = invocation;
        match payload {
            ToolPayload::Custom { input } if is_exec_tool_name(&tool_name) => self
                .execute(session, step_context, call_id, input, cancellation_token)
                .await
                .map(boxed_tool_output),
            _ => Err(FunctionCallError::RespondToModel(format!(
                "{PUBLIC_TOOL_NAME} expects raw JavaScript source text"
            ))),
        }
    }
}

impl CoreToolRuntime for CodeModeExecuteHandler {
    fn delegates_workspace_admission(&self) -> bool {
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        // Cancellation must keep polling the handler through bounded cell
        // termination so the V8/runtime owner cannot be orphaned.
        true
    }

    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        // Nested tools own their actual execution timing. Treating the entire
        // JavaScript cell as a handler interval double-counts orchestration and
        // waits as tool runtime.
        ToolExecutionTiming::NestedRuntime
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Custom { .. })
    }
}

