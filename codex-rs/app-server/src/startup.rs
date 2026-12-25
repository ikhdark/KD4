pub(crate) mod admission_window;
pub(crate) mod config_warnings;
pub(crate) mod effective_config;
pub(crate) mod local_listener;
pub(crate) mod remote_admission;
pub(crate) mod tracing_layers;

use crate::APP_SERVER_LOG_TARGET;
use crate::config_manager::ConfigManager;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_config::LoaderOverrides;
use codex_config::thread_config_loader_for_endpoint;
use codex_core::config::Config;
use codex_login::AuthConfig;
use codex_login::AuthManager;
use codex_rollout::state_integration as rollout_state_integration;
#[cfg(debug_assertions)]
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashSet;
use std::io::Result as IoResult;
use std::path::Path;
use std::sync::Arc;
use tracing::warn;

pub(super) const SQLITE_RECOVERY_CONFIG_WARNING_SUMMARY: &str =
    "Codex rebuilt a corrupt local database; database-only data may be missing.";
const STARTUP_WARNING_TARGET: &str = "codex_app_server::startup_warning";

pub(super) fn emit_startup_warning(warning: &ConfigWarningNotification) {
    match &warning.details {
        Some(details) => warn!(target: STARTUP_WARNING_TARGET, "{} {}", warning.summary, details),
        None => warn!(target: STARTUP_WARNING_TARGET, "{}", warning.summary),
    }
}

#[cfg(debug_assertions)]
const TEST_USER_CONFIG_FILE_ENV_VAR: &str = "CODEX_APP_SERVER_TEST_USER_CONFIG_FILE";

async fn install_config_loaders_from_config(
    config_manager: &ConfigManager,
    config: &Config,
) -> Arc<AuthManager> {
    let discovered_thread_config_loader =
        thread_config_loader_for_endpoint(config.experimental_thread_config_endpoint.as_deref());
    config_manager.replace_thread_config_loader(Arc::clone(&discovered_thread_config_loader));
    let auth_manager = AuthManager::shared_from_config(config).await;
    config_manager.replace_cloud_config_bundle_loader(
        Arc::clone(&auth_manager),
        config.chatgpt_base_url.clone(),
        config.http_client_factory(),
    );
    auth_manager
}

async fn finish_startup_config_loaders(
    config_manager: &ConfigManager,
    config: &Config,
    bootstrap: Option<(Config, Arc<AuthManager>)>,
) -> Arc<AuthManager> {
    if let Some((previous, auth_manager)) = bootstrap
        && AuthConfig::from_config(&previous) == AuthConfig::from_config(config)
        && previous.experimental_thread_config_endpoint
            == config.experimental_thread_config_endpoint
    {
        // The managed-config pass already consumed these loaders. Keep its completed
        // bundle and auth owner rather than reloading credentials and spawning another
        // startup fetch/refresher. This handoff exists only during process startup;
        // account changes still explicitly replace the loaders.
        return auth_manager;
    }
    install_config_loaders_from_config(config_manager, config).await
}

pub(super) struct SqliteRecoveryNotice {
    pub(super) details: String,
}

struct RecoveredSqliteDatabase {
    database_path: String,
    backup_folder: String,
}

pub(super) struct StateDbInitResult {
    pub(super) state_db: Option<rollout_state_integration::StateDbHandle>,
    pub(super) recovery_notice: Option<SqliteRecoveryNotice>,
}

pub(super) async fn init_sqlite_state_db_with_fresh_start_on_corruption(
    config: &Config,
) -> anyhow::Result<StateDbInitResult> {
    let mut attempted_backups = HashSet::new();
    let mut recovered_databases = Vec::new();
    loop {
        let err = match rollout_state_integration::try_init(config).await {
            Ok(state_db) => {
                let recovery_notice = sqlite_recovery_notice(&recovered_databases);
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
                    state_db: Some(state_db),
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
                "failed to initialize sqlite state runtime after moving damaged database file into a backup folder: {err}"
            ));
        }

        let original_error = err.to_string();
        emit_state_db_backup_warning(&format!(
            "Codex local database at {} appears damaged. Moving it into a backup folder so the app server can rebuild it from saved data.",
            database_path.display()
        ));
        let backups = codex_state::StateRuntime::recover_for_fresh_start(database_path.clone())
            .await
            .map_err(|backup_err| {
                anyhow::anyhow!(
                    "failed to move damaged sqlite state database files into a backup folder: {backup_err}; original error: {original_error}"
                )
            })?;
        for backup in &backups {
            emit_state_db_backup_warning(&format!(
                "Moved damaged Codex local database file {} to {}",
                backup.original_path.display(),
                backup.backup_path.display()
            ));
        }
        if let Some(first_backup) = backups.first()
            && let Some(backup_folder) = first_backup.backup_path.parent()
        {
            recovered_databases.push(RecoveredSqliteDatabase {
                database_path: first_backup.original_path.display().to_string(),
                backup_folder: backup_folder.display().to_string(),
            });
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
) -> Option<SqliteRecoveryNotice> {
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
    Some(SqliteRecoveryNotice { details })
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

pub(super) fn test_user_config_file_from_env() -> Option<std::path::PathBuf> {
    #[cfg(debug_assertions)]
    {
        std::env::var_os(TEST_USER_CONFIG_FILE_ENV_VAR)
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    }

    #[cfg(not(debug_assertions))]
    None
}

pub(super) fn loader_overrides_with_test_user_config_file(
    loader_overrides: LoaderOverrides,
    test_user_config_file: Option<std::path::PathBuf>,
) -> IoResult<LoaderOverrides> {
    #[cfg(debug_assertions)]
    let mut loader_overrides = loader_overrides;

    #[cfg(debug_assertions)]
    if let Some(path) = test_user_config_file {
        let path = AbsolutePathBuf::from_absolute_path(path).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid test user config path: {err}"),
            )
        })?;
        warn!(
            target: APP_SERVER_LOG_TARGET,
            path = %path.as_path().display(),
            "using debug-only app-server test user config file"
        );
        loader_overrides.user_config_path = Some(path);
    }

    #[cfg(not(debug_assertions))]
    let _ = test_user_config_file;

    Ok(loader_overrides)
}
