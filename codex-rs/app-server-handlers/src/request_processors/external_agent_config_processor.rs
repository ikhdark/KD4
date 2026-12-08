//! Endpoint-local compatibility adapter. No retired migration engine is loaded.
use super::ConfigRequestProcessor;
use crate::error_code::{internal_error, invalid_params};
use crate::outgoing_message::{ConnectionRequestId, OutgoingMessageSender, RESOURCE_DELIVERY_TIMEOUT};
use codex_app_server_protocol_types::*;
use codex_rollout::StateDbHandle;
use codex_state::{
    ExternalAgentConfigImportFailureRecord, ExternalAgentConfigImportHistoryCursor,
    ExternalAgentConfigImportHistoryRecord, ExternalAgentConfigImportSuccessRecord,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::result::Result;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

mod files;
mod formats;
mod plugins;
mod sessions;

#[derive(Clone)]
pub(crate) struct ExternalAgentConfigRequestProcessor {
    outgoing: Arc<OutgoingMessageSender>,
    config_processor: ConfigRequestProcessor,
    state_db: Option<StateDbHandle>,
    codex_home: PathBuf,
    background_tasks: TaskTracker,
    shutdown: CancellationToken,
    config_manager: crate::config_manager::ConfigManager,
    thread_manager: Arc<codex_core::ThreadManager>,
    thread_store: Arc<dyn codex_thread_store::ThreadStore>,
    session_imports: Arc<tokio::sync::Mutex<()>>,
}

impl ExternalAgentConfigRequestProcessor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        outgoing: Arc<OutgoingMessageSender>,
        config_processor: ConfigRequestProcessor,
        state_db: Option<StateDbHandle>,
        codex_home: PathBuf,
        background_tasks: TaskTracker,
        shutdown: CancellationToken,
        config_manager: crate::config_manager::ConfigManager,
        thread_manager: Arc<codex_core::ThreadManager>,
        thread_store: Arc<dyn codex_thread_store::ThreadStore>,
    ) -> Self {
        Self { outgoing, config_processor, state_db, codex_home, background_tasks, shutdown, config_manager, thread_manager, thread_store, session_imports: Arc::new(tokio::sync::Mutex::new(())) }
    }

    pub(crate) async fn detect(
        &self,
        params: ExternalAgentConfigDetectParams,
    ) -> Result<ExternalAgentConfigDetectResponse, JSONRPCErrorError> {
        let home = self.codex_home.clone();
        let detect_sessions = self.durable_session_import_store().is_some();
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let mut items = tokio::task::spawn_blocking(move || {
            files::detect(&home, params, detect_sessions, &cancellation)
        })
            .await
            .map_err(|err| internal_error(format!("external-agent detection task failed: {err}")))?
            .map_err(|err| internal_error(err.to_string()))?;
        self.filter_detected_plugins(&mut items).await.map_err(|err| internal_error(err.to_string()))?;
        Ok(ExternalAgentConfigDetectResponse { items })
    }

    pub(crate) async fn import(
        &self,
        request_id: ConnectionRequestId,
        params: ExternalAgentConfigImportParams,
    ) -> Result<(), JSONRPCErrorError> {
        validate_import_selection(&params)?;
        // Disconnect must not detach file mutations from response, cache
        // invalidation, history persistence, and completion notification.
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            processor.import_owned(request_id, params).await
        }).await.map_err(|err| internal_error(format!("import task failed: {err}")))?
    }

    async fn import_owned(
        &self,
        request_id: ConnectionRequestId,
        params: ExternalAgentConfigImportParams,
    ) -> Result<(), JSONRPCErrorError> {
        let import_id = uuid::Uuid::new_v4().to_string();
        // Keep the source field as attribution only; it never selects a
        // migration engine or authorizes a path.
        tracing::info!(
            %import_id,
            source = params.source.as_deref().unwrap_or_default(),
            "external-agent compatibility import started"
        );
        let has_items = !params.migration_items.is_empty();
        let home = self.codex_home.clone();
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let worker_cancellation = cancellation.clone();
        let (async_items, items): (Vec<_>, Vec<_>) = params.migration_items.into_iter().partition(|item| matches!(item.item_type, ExternalAgentConfigMigrationItemType::Plugins | ExternalAgentConfigMigrationItemType::Sessions));
        let item_type_results = tokio::task::spawn_blocking(move || {
            files::import(&home, items, &worker_cancellation)
        }).await.map_err(|err| internal_error(format!("import worker failed: {err}")))?;
        // The file importer reports a success only after publishing the item.
        // A type can contain both committed successes and later failures.
        if item_type_results.iter().any(|result| {
            !result.successes.is_empty()
                && matches!(
                    result.item_type,
                    ExternalAgentConfigMigrationItemType::Config
                        | ExternalAgentConfigMigrationItemType::Skills
                        | ExternalAgentConfigMigrationItemType::McpServerConfig
                        | ExternalAgentConfigMigrationItemType::Hooks
                        | ExternalAgentConfigMigrationItemType::Commands
                        | ExternalAgentConfigMigrationItemType::Subagents
                )
        }) {
            self.config_processor.handle_config_mutation();
        }
        self.outgoing.send_response(request_id, ExternalAgentConfigImportResponse {
            import_id: import_id.clone(),
        }).await;
        // Historical empty requests return an ID, but do not create history or
        // issue completion notifications.
        if !has_items {
            return Ok(());
        }
        if !async_items.is_empty() {
            let processor = self.clone();
            self.background_tasks.spawn(async move {
                processor.complete_import(import_id, item_type_results, async_items).await;
            });
            return Ok(());
        }
        self.complete_import(import_id, item_type_results, Vec::new()).await;
        Ok(())
    }

    async fn complete_import(
        &self,
        import_id: String,
        mut item_type_results: Vec<ExternalAgentConfigImportTypeResult>,
        async_items: Vec<ExternalAgentConfigMigrationItem>,
    ) {
        for result in &item_type_results {
            // Progress is advisory; the bounded outgoing owner may coalesce it
            // under backpressure. Work and durable completion must not wait.
            let _ = self.outgoing.try_send_server_notification(
                    ServerNotification::ExternalAgentConfigImportProgress(
                        ExternalAgentConfigImportProgressNotification {
                            import_id: import_id.clone(),
                            item_type_results: vec![result.clone()],
                        },
                    ),
                );
        }
        let mut selected_plugins = HashSet::new();
        let mut selected_sessions = sessions::SessionImportSelection::default();
        for item in async_items {
            let result = match item.item_type {
                ExternalAgentConfigMigrationItemType::Plugins => {
                    self.import_plugin_item(item, &mut selected_plugins).await
                }
                ExternalAgentConfigMigrationItemType::Sessions => {
                    self.import_session_item(item, &mut selected_sessions).await
                }
                _ => unreachable!("foreground item reached background import"),
            };
            let _ = self.outgoing.try_send_server_notification(ServerNotification::ExternalAgentConfigImportProgress(
                    ExternalAgentConfigImportProgressNotification { import_id: import_id.clone(), item_type_results: vec![result.clone()] },
                ));
            item_type_results.push(result);
        }
        let mut grouped: Vec<ExternalAgentConfigImportTypeResult> = Vec::new();
        for result in item_type_results {
            if let Some(existing) = grouped.iter_mut().find(|existing| existing.item_type == result.item_type) {
                existing.successes.extend(result.successes);
                existing.failures.extend(result.failures);
            } else {
                grouped.push(result);
            }
        }
        grouped.sort_by_key(|result| match result.item_type {
            ExternalAgentConfigMigrationItemType::Config => 0,
            ExternalAgentConfigMigrationItemType::Skills => 1,
            ExternalAgentConfigMigrationItemType::AgentsMd => 2,
            ExternalAgentConfigMigrationItemType::Plugins => 3,
            ExternalAgentConfigMigrationItemType::McpServerConfig => 4,
            ExternalAgentConfigMigrationItemType::Subagents => 5,
            ExternalAgentConfigMigrationItemType::Hooks => 6,
            ExternalAgentConfigMigrationItemType::Commands => 7,
            ExternalAgentConfigMigrationItemType::Sessions => 8,
        });
        let item_type_results = grouped;
        let history_persisted = if let Some(state_db) = self.state_db.as_ref() {
            let successes = item_type_results.iter().flat_map(|result| &result.successes)
                .map(|success| ExternalAgentConfigImportSuccessRecord {
                    item_type: item_type_name(success.item_type),
                    cwd: success.cwd.clone(),
                    source: success.source.clone(),
                    target: success.target.clone(),
                }).collect::<Vec<_>>();
            let failures = item_type_results.iter().flat_map(|result| &result.failures)
                .map(|failure| ExternalAgentConfigImportFailureRecord {
                    item_type: item_type_name(failure.item_type),
                    error_type: failure.error_type.clone(),
                    failure_stage: failure.failure_stage.clone(),
                    message: failure.message.clone(),
                    cwd: failure.cwd.clone(),
                    source: failure.source.clone(),
                }).collect::<Vec<_>>();
            match state_db
                .record_external_agent_config_import_completed_with_status(
                    &import_id,
                    &successes,
                    &failures,
                )
                .await
            {
                Ok(true) => None,
                Ok(false) => Some(false),
                Err(err) => {
                    tracing::warn!(%import_id, error = %err, "failed to record external-agent import completion");
                    Some(false)
                }
            }
        } else {
            Some(false)
        };
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let outcome = self.outgoing
            .send_terminal_broadcast_until(
                ServerNotification::ExternalAgentConfigImportCompleted(
                    ExternalAgentConfigImportCompletedNotification {
                        import_id: import_id.clone(),
                        item_type_results,
                        history_persisted,
                    },
                ),
                delivery_deadline,
            )
            .await;
        if outcome == crate::outgoing_message::TerminalBroadcastOutcome::FailedBeforeRouteSnapshot {
            // The import is already settled. Preserve its history and do not
            // broadcast again to a newer route generation.
            tracing::warn!(%import_id, history_persisted = history_persisted.unwrap_or(true),
                "external-agent import completed without broadcast admission or route retirement");
        }
    }

    pub(crate) async fn read_import_histories(
        &self,
    ) -> Result<ExternalAgentConfigImportHistoriesReadResponse, JSONRPCErrorError> {
        let state_db = self.state_db.as_ref()
            .ok_or_else(|| internal_error("state database is unavailable"))?;
        let records = state_db.external_agent_config_import_history_records().await
            .map_err(|err| internal_error(format!("failed to read import histories: {err}")))?;
        let data = records.into_iter().map(decode_import_history)
            .collect::<Result<Vec<_>, JSONRPCErrorError>>()?;
        Ok(ExternalAgentConfigImportHistoriesReadResponse { data })
    }

    pub(crate) async fn list_import_histories(
        &self,
        params: ExternalAgentConfigImportHistoriesListParams,
    ) -> Result<ExternalAgentConfigImportHistoriesListResponse, JSONRPCErrorError> {
        let limit = params.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return Err(invalid_params("limit must be between 1 and 100"));
        }
        let state_db = self.state_db.as_ref()
            .ok_or_else(|| internal_error("state database is unavailable"))?;
        let cursor = params.cursor.map(|cursor| ExternalAgentConfigImportHistoryCursor {
            import_id: cursor.import_id,
            completed_at_ms: cursor.completed_at_ms,
        });
        let mut rows = state_db.external_agent_config_import_history_page(cursor.as_ref(), limit + 1).await
            .map_err(|err| internal_error(format!("failed to list import histories: {err}")))?;
        let has_next_page = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let data = rows.into_iter().map(|row| ExternalAgentConfigImportHistorySummary {
            import_id: row.import_id,
            completed_at_ms: row.completed_at_ms,
        }).collect::<Vec<_>>();
        let next_cursor = if has_next_page { data.last().cloned() } else { None };
        Ok(ExternalAgentConfigImportHistoriesListResponse { data, next_cursor })
    }

    pub(crate) async fn read_import_history(
        &self,
        params: ExternalAgentConfigImportHistoryReadParams,
    ) -> Result<ExternalAgentConfigImportHistoryReadResponse, JSONRPCErrorError> {
        let state_db = self.state_db.as_ref()
            .ok_or_else(|| internal_error("state database is unavailable"))?;
        let record = state_db.external_agent_config_import_history_record(&params.import_id).await
            .map_err(|err| internal_error(format!("failed to read import history: {err}")))?;
        let data = record.map(decode_import_history).transpose()?;
        Ok(ExternalAgentConfigImportHistoryReadResponse { data })
    }
}

fn decode_import_history(record: ExternalAgentConfigImportHistoryRecord) -> Result<ExternalAgentConfigImportHistory, JSONRPCErrorError> {
    Ok(ExternalAgentConfigImportHistory {
        import_id: record.import_id,
        completed_at_ms: record.completed_at_ms,
        successes: record.successes.into_iter().map(|success| {
            Ok(ExternalAgentConfigImportItemTypeSuccess {
                item_type: parse_item_type(success.item_type)?,
                cwd: success.cwd, source: success.source, target: success.target,
            })
        }).collect::<Result<Vec<_>, JSONRPCErrorError>>()?,
        failures: record.failures.into_iter().map(|failure| {
            Ok(ExternalAgentConfigImportItemTypeFailure {
                item_type: parse_item_type(failure.item_type)?,
                error_type: failure.error_type, failure_stage: failure.failure_stage,
                message: failure.message, cwd: failure.cwd, source: failure.source,
            })
        }).collect::<Result<Vec<_>, JSONRPCErrorError>>()?,
    })
}

fn validate_import_selection(params: &ExternalAgentConfigImportParams) -> Result<(), JSONRPCErrorError> {
    use ExternalAgentConfigMigrationItemType::*;
    for (index, item) in params.migration_items.iter().enumerate() {
        let Some(details) = &item.details else { continue; };
        for (kind, field, populated) in [
            (Plugins, "plugins", !details.plugins.is_empty()),
            (Skills, "skills", !details.skills.is_empty()),
            (Sessions, "sessions", !details.sessions.is_empty()),
            (McpServerConfig, "mcpServers", !details.mcp_servers.is_empty()),
            (Hooks, "hooks", !details.hooks.is_empty()),
            (Subagents, "subagents", !details.subagents.is_empty()),
            (Commands, "commands", !details.commands.is_empty()),
        ] {
            if populated && item.item_type != kind {
                return Err(invalid_params(format!(
                    "migrationItems[{index}].details.{field} does not match itemType {}",
                    item_type_name(item.item_type),
                )));
            }
        }
    }
    Ok(())
}

fn item_type_name(item_type: ExternalAgentConfigMigrationItemType) -> String {
    // The enum's serde wire names are also the existing SQLite record contract
    // decoded by `parse_item_type`; keep these strings identical to them.
    match item_type {
        ExternalAgentConfigMigrationItemType::AgentsMd => "AGENTS_MD",
        ExternalAgentConfigMigrationItemType::Config => "CONFIG",
        ExternalAgentConfigMigrationItemType::Skills => "SKILLS",
        ExternalAgentConfigMigrationItemType::Plugins => "PLUGINS",
        ExternalAgentConfigMigrationItemType::McpServerConfig => "MCP_SERVER_CONFIG",
        ExternalAgentConfigMigrationItemType::Subagents => "SUBAGENTS",
        ExternalAgentConfigMigrationItemType::Hooks => "HOOKS",
        ExternalAgentConfigMigrationItemType::Commands => "COMMANDS",
        ExternalAgentConfigMigrationItemType::Sessions => "SESSIONS",
    }
    .to_string()
}

fn parse_item_type(item_type: String) -> Result<ExternalAgentConfigMigrationItemType, JSONRPCErrorError> {
    serde_json::from_value(serde_json::Value::String(item_type.clone()))
        .map_err(|err| internal_error(format!("failed to decode import item type {item_type}: {err}")))
}

fn failure(item: &ExternalAgentConfigMigrationItem, stage: &str, message: String, source: Option<String>) -> ExternalAgentConfigImportItemTypeFailure {
    ExternalAgentConfigImportItemTypeFailure {
        item_type: item.item_type, error_type: None,
        failure_stage: stage.to_string(), message, cwd: item.cwd.clone(), source,
    }
}
