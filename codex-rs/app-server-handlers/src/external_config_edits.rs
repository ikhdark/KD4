//! Notices before a turn that configuration files were edited outside KD4's own requests.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use codex_config::ConfigLayerSource;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_core_plugins::loader::DEFAULT_MCP_CONFIG_FILE;
use codex_protocol::ThreadId;
use tokio::sync::Mutex;
use tracing::warn;

use crate::config_manager::ConfigManager;
use crate::request_processors::runtime_refreshable_features;
use crate::thread_state::ThreadState;

const PROJECT_CONFIG_FOLDER: &str = ".codex";
const CONFIG_FILE: &str = "config.toml";

/// Size and time of each file, or `None` where there is no file.
#[derive(Clone, PartialEq, Eq)]
struct FileStamps(Vec<(PathBuf, Option<(u64, SystemTime)>)>);

impl FileStamps {
    fn read(mut files: Vec<PathBuf>) -> Self {
        files.sort();
        files.dedup();
        Self(
            files
                .into_iter()
                .map(|file| {
                    let stamp = std::fs::metadata(&file)
                        .ok()
                        .and_then(|metadata| Some((metadata.len(), metadata.modified().ok()?)));
                    (file, stamp)
                })
                .collect(),
        )
    }
}

/// The files behind a thread's configuration, as they were when its last turn started.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SeenConfigFiles {
    layers: FileStamps,
    plugins: FileStamps,
}

impl SeenConfigFiles {
    async fn of(config: &Config, thread_manager: &ThreadManager) -> Option<Self> {
        let mut layers = vec![project_config_file(&config.cwd)];
        for layer in config.config_layer_stack.layers_high_to_low() {
            match &layer.name {
                ConfigLayerSource::System { file }
                | ConfigLayerSource::User { file, .. }
                | ConfigLayerSource::ManagedConfigToml { file } => layers.push(file.to_path_buf()),
                ConfigLayerSource::Project { dot_codex_folder } => {
                    layers.push(dot_codex_folder.as_path().join(CONFIG_FILE));
                }
                ConfigLayerSource::CloudBaseline { .. }
                | ConfigLayerSource::EnterpriseManaged { .. }
                | ConfigLayerSource::CloudSystemOverlay { .. }
                | ConfigLayerSource::SessionFlags => {}
            }
        }
        let plugins = thread_manager
            .plugins_manager()
            .plugins_for_config(&config.plugins_config_input())
            .await
            .plugins()
            .iter()
            .filter(|plugin| plugin.is_active())
            .map(|plugin| plugin.root.as_path().join(DEFAULT_MCP_CONFIG_FILE))
            .collect();
        tokio::task::spawn_blocking(move || Self {
            layers: FileStamps::read(layers),
            plugins: FileStamps::read(plugins),
        })
        .await
        .ok()
    }
}

fn project_config_file(cwd: &Path) -> PathBuf {
    cwd.join(PROJECT_CONFIG_FOLDER).join(CONFIG_FILE)
}

/// Gives the thread the configuration that is on disk now, if somebody changed it since its last
/// turn or an earlier refresh failed. A turn never fails over this: the thread keeps what it has,
/// and its next turn looks again.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "The runtime-refresh owner spans capture and publication so an older plan cannot overwrite a newer one"
)]
pub(crate) async fn take_over_external_edits(
    thread_manager: &ThreadManager,
    config_manager: &ConfigManager,
    thread_state: &Mutex<ThreadState>,
    thread_id: ThreadId,
    thread: &Arc<CodexThread>,
) {
    let config = thread.config_for_project_discovery().await;
    let Some(found) = SeenConfigFiles::of(config.as_ref(), thread_manager).await else {
        return;
    };
    let seen = {
        let mut state = thread_state.lock().await;
        if state.seen_config_files.as_ref() == Some(&found) {
            return;
        }
        state.seen_config_files.replace(found.clone())
    };
    let plugins_edited = seen.as_ref().is_some_and(|seen| seen.plugins != found.plugins);
    let refreshed = async {
        let _refresh_guard = config_manager.lock_runtime_refresh().await;
        if seen.is_some() {
            config_manager.discard_cached_loads();
        }
        if plugins_edited {
            thread_manager.plugins_manager().clear_cache();
        }
        let latest = config_manager
            .load_latest_config_for_thread(config.as_ref())
            .await?;
        if !plugins_edited && latest.config_layer_stack == config.config_layer_stack {
            return Ok(());
        }
        tracing::info!(%thread_id, plugins_edited, "configuration files changed; refreshing the thread before its turn");
        thread
            .try_refresh_runtime_config_features_after_discovery_invalidation(
                latest.clone(),
                &runtime_refreshable_features(["features"]),
            )
            .await?;
        if plugins_edited {
            thread_manager
                .queue_mcp_server_refreshes_atomically(vec![(
                    thread_id,
                    Arc::clone(thread),
                    (None, latest),
                )])
                .await
                .map_err(std::io::Error::other)?;
        }
        Ok::<_, std::io::Error>(())
    }
    .await;
    if let Err(error) = refreshed {
        warn!(%thread_id, %error, "could not take over edited configuration files; the next turn tries again");
        thread_state.lock().await.seen_config_files = None;
    }
}
