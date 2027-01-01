pub(crate) mod admission_window;
pub(crate) mod config_warnings;
pub(crate) mod effective_config;
pub(crate) mod local_listener;
pub(crate) mod remote_admission;
pub(crate) mod tracing_layers;

use crate::APP_SERVER_LOG_TARGET;
use crate::config_manager::ConfigManager;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_core::config::Config;
use codex_login::AuthConfig;
use codex_login::AuthManager;
use codex_rollout::state_integration as rollout_state_integration;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tracing::warn;

pub(super) const SQLITE_RECOVERY_CONFIG_WARNING_SUMMARY: &str =
    "Codex rebuilt a corrupt local database; database-only data may be missing.";
const QUEUE_UNAVAILABLE_SUMMARY: &str = "Queued prompts are switched off until KD4 restarts.";
const QUEUE_OFF: &str = "Conversations work as usual, but no prompt can be queued. KD4 does not repair, move or replace the file.";
const PROMPTS_IN_QUEUE_DB: &str = "Prompts that were queued and not sent are stored only in this file. Keep it.";
const PROMPTS_IN_STATE_DB: &str = "Prompts that were queued and not sent are still in the state database.";
const NEW_QUEUE_DB: &str = "The file for queued prompts was missing or empty, so a new, empty one was created for the new state database. An earlier queue file will not be accepted any more.";
const STARTUP_WARNING_TARGET: &str = "codex_app_server::startup_warning";

pub(super) fn emit_startup_warning(warning: &ConfigWarningNotification) {
    match &warning.details {
        Some(details) => warn!(target: STARTUP_WARNING_TARGET, "{} {}", warning.summary, details),
        None => warn!(target: STARTUP_WARNING_TARGET, "{}", warning.summary),
    }
}

async fn install_config_loaders_from_config(
    config_manager: &ConfigManager,
    config: &Config,
) -> Arc<AuthManager> {
    let auth_manager = AuthManager::shared_from_config(config).await;
    config_manager.replace_cloud_config_bundle_loader(
        Arc::clone(&auth_manager),
        config.chatgpt_base_url.clone(),
    );
    auth_manager
}

async fn finish_startup_config_loaders(
    config_manager: &ConfigManager,
    config: &Config,
    bootstrap: Option<(Config, Arc<AuthManager>)>,
) -> Arc<AuthManager> {
    if let Some((previous, auth_manager)) = bootstrap
        && previous.chatgpt_base_url == config.chatgpt_base_url
        && AuthConfig::from_config(&previous) == AuthConfig::from_config(config)
    {
        // The managed-config pass already consumed these loaders. Keep its completed
        // bundle and auth owner rather than reloading credentials and spawning another
        // startup fetch/refresher. This handoff exists only during process startup;
        // account changes still explicitly replace the loaders.
        return auth_manager;
    }
    install_config_loaders_from_config(config_manager, config).await
}

struct RecoveredSqliteDatabase {
    database_path: String,
    backup_folder: String,
}

pub(super) struct StateDbInitResult {
    pub(super) state_db: rollout_state_integration::StateDbHandle,
    /// What the user has to know when a corrupt database was replaced.
    pub(super) recovery_notice: Option<String>,
}

pub(super) async fn init_sqlite_state_db_with_fresh_start_on_corruption(
    config: &Config,
) -> anyhow::Result<StateDbInitResult> {
    let mut attempted_backups = HashSet::new();
    let mut recovered_databases = Vec::new();
    loop {
        let err = match rollout_state_integration::try_init(config).await {
            Ok(state_db) => {
                record_backups(&mut recovered_databases, state_db.resumed_backups());
                let mut recovery_notice = sqlite_recovery_notice(&recovered_databases);
                let state_db_path = codex_state::state_db_path(config.sqlite_home.as_path());
                if let Some(notice) = &mut recovery_notice
                    && state_db.queue_db_created()
                    && recovered_databases.iter().any(|db| Path::new(&db.database_path) == state_db_path)
                {
                    notice.push_str("\n\n");
                    notice.push_str(NEW_QUEUE_DB);
                }
                if recovery_notice.is_some() {
                    emit_state_db_backup_warning(SQLITE_RECOVERY_CONFIG_WARNING_SUMMARY);
                    for recovered_database in &recovered_databases {
                        emit_state_db_backup_warning(&format!(
                            "Database path: {}",
                            recovered_database.database_path
                        ));
                        emit_state_db_backup_warning(&format!(
                            "Backup folder: {}",
                            recovered_database.backup_folder
                        ));
                    }
                }
                return Ok(StateDbInitResult {
                    state_db,
                    recovery_notice,
                });
            }
            Err(err) => err,
        };
        let database_path = codex_state::runtime_db_path_for_corruption_error(&err)
            .unwrap_or_else(|| codex_state::state_db_path(config.sqlite_home.as_path()));
        if !codex_state::is_sqlite_corruption_error(&err)
            && !sqlite_home_is_blocking_file(database_path.as_path())
        {
            return Err(err);
        }

        if !attempted_backups.insert(database_path.clone()) {
            return Err(anyhow::anyhow!(
                "failed to initialize sqlite state runtime after moving damaged database file into a backup folder: {err:#}"
            ));
        }

        let original_error = format!("{err:#}");
        emit_state_db_backup_warning(&format!(
            "Codex local database at {} appears damaged. Moving it into a backup folder so the app server can rebuild it from saved data.",
            database_path.display()
        ));
        let backups = rollout_state_integration::recover_for_fresh_start(config, database_path.clone())
            .await
            .map_err(|backup_err| {
                anyhow::anyhow!(
                    "failed to move damaged sqlite state database files into a backup folder: {backup_err}; original error: {original_error}"
                )
            })?;
        record_backups(&mut recovered_databases, &backups);
    }
}

/// What the user has to know when this process runs without queued prompts.
pub(super) fn queue_unavailable_notice(
    state_db: &codex_state::StateRuntime,
) -> Option<ConfigWarningNotification> {
    use codex_state::PromptStore;
    use codex_state::QueueDbUnavailable;

    let unavailable = state_db.queue_db_unavailable()?;
    let details = match unavailable {
        QueueDbUnavailable::HeldByOlderVersion => unavailable.to_string(),
        QueueDbUnavailable::Unusable { path, reason, prompts, .. } => {
            let prompts = match prompts {
                PromptStore::QueueDb => PROMPTS_IN_QUEUE_DB,
                PromptStore::StateDb => PROMPTS_IN_STATE_DB,
            };
            format!(
                "Database path: {}\nReason: {reason}\n{QUEUE_OFF}\n{prompts}\n{}",
                path.display(),
                unavailable.advice()
            )
        }
    };
    Some(ConfigWarningNotification {
        summary: QUEUE_UNAVAILABLE_SUMMARY.to_string(),
        details: Some(details),
        path: None,
        range: None,
    })
}

fn record_backups(
    recovered_databases: &mut Vec<RecoveredSqliteDatabase>,
    backups: &[codex_state::RuntimeDbBackup],
) {
    for backup in backups {
        emit_state_db_backup_warning(&format!(
            "Moved damaged Codex local database file {} to {}",
            backup.original_path.display(),
            backup.backup_path.display()
        ));
        // A restart can finish both databases; the first move in each
        // backup directory is always the main file, never a sidecar.
        if let Some(folder) = backup.backup_path.parent() {
            let backup_folder = folder.display().to_string();
            if !recovered_databases.iter().any(|db| db.backup_folder == backup_folder) {
                recovered_databases.push(RecoveredSqliteDatabase {
                    database_path: backup.original_path.display().to_string(),
                    backup_folder,
                });
            }
        }
    }
}

fn sqlite_home_is_blocking_file(database_path: &Path) -> bool {
    database_path
        .parent()
        .and_then(|path| std::fs::metadata(path).ok())
        .is_some_and(|metadata| metadata.is_file())
}

fn sqlite_recovery_notice(
    recovered_databases: &[RecoveredSqliteDatabase],
) -> Option<String> {
    if recovered_databases.is_empty() {
        return None;
    }

    let details = recovered_databases
        .iter()
        .map(|recovered_database| {
            format!(
                "Database path: {}\nBackup folder: {}\n\
                 The corrupt database was backed up and replaced. Session rollout files were \
                 not deleted. Thread metadata recoverable from those files is rebuilt; \
                 data stored only in this database may be missing.",
                recovered_database.database_path, recovered_database.backup_folder
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(details)
}

fn emit_state_db_backup_warning(message: &str) {
    warn!(target: APP_SERVER_LOG_TARGET, "{message}");
    if !tracing::dispatcher::has_been_set() {
        #[allow(clippy::print_stderr)]
        {
            eprintln!("{message}");
        }
    }
}
