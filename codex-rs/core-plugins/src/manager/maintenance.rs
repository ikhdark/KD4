//! Owns when marketplaces and installed plugins are brought up to date in the background.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use codex_login::AuthManager;
use codex_plugin::PluginId;
use tokio::sync::watch;
use tracing::warn;

use super::ConfigLayerStackIdentity;
use super::PluginMarketplaceScope;
use super::PluginsConfigInput;
use super::PluginsManager;
use super::marketplace_refresh::EffectivePluginsChangedNotifier;
use super::own_thread::on_own_thread;
use crate::installed_marketplaces::marketplace_install_root;
use crate::installed_marketplaces::resolve_configured_marketplace_root;
use crate::is_openai_curated_marketplace_name;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::marketplace_policy::project_effective_user_config;
use crate::marketplace_upgrade::ConfigLayerReload;

/// After a failed pass. Once they are used up, only a new problem starts another one.
const RETRY_PAUSES: [Duration; 3] =
    [Duration::from_secs(60), Duration::from_secs(5 * 60), Duration::from_secs(30 * 60)];
/// A problem that a pass could not solve is not reported again for this long.
const REPORTED_PROBLEM_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_REPORTED_PROBLEMS: usize = 8;
const MIN_PASS_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct MaintenanceInputs {
    pub(super) auth_manager: Arc<AuthManager>,
    pub(super) reload_config: ConfigLayerReload,
    pub(super) notifier: Option<EffectivePluginsChangedNotifier>,
}

pub(super) struct PluginMaintenance {
    wanted: watch::Sender<u64>,
    started: std::sync::atomic::AtomicBool,
    reported: Mutex<Vec<ReportedProblem>>,
}

struct ReportedProblem {
    config: ConfigLayerStackIdentity,
    names: BTreeSet<String>,
    at: Instant,
}

impl Default for PluginMaintenance {
    fn default() -> Self {
        Self {
            wanted: watch::Sender::new(0),
            started: std::sync::atomic::AtomicBool::new(false),
            reported: Mutex::default(),
        }
    }
}

impl PluginMaintenance {
    pub(super) fn request_pass(&self) {
        self.wanted.send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Requests a pass for plugins or marketplaces that a load or a listing found
    /// missing, unless the same ones were reported for the same config recently.
    pub(super) fn report_missing(&self, config: &PluginsConfigInput, names: BTreeSet<String>) {
        if names.is_empty() {
            return;
        }
        let config = ConfigLayerStackIdentity(Arc::clone(&config.config_layer_stack));
        {
            let mut reported = self.reported.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            reported.retain(|problem| problem.at.elapsed() < REPORTED_PROBLEM_TTL);
            if reported.iter().any(|problem| problem.names == names && problem.config == config) {
                return;
            }
            if reported.len() == MAX_REPORTED_PROBLEMS {
                reported.remove(0);
            }
            reported.push(ReportedProblem { config, names, at: Instant::now() });
        }
        self.request_pass();
    }
}

impl PluginsManager {
    /// Runs one pass now, and another one after a failure, after a sign-in or sign-out,
    /// and when a load or a listing misses something that the config names.
    pub(super) fn start_plugin_maintenance(self: &Arc<Self>, inputs: MaintenanceInputs) {
        if self.maintenance.started.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let mut wanted = self.maintenance.wanted.subscribe();
        let manager = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut pauses = RETRY_PAUSES.iter();
            loop {
                let started = Instant::now();
                wanted.borrow_and_update();
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                let inputs = inputs.clone();
                let pass = move || manager.run_maintenance_pass(&inputs);
                let succeeded = on_own_thread("plugins-maintenance", pass)
                    .await
                    .unwrap_or_else(|err| {
                        warn!(target: "codex_core_plugins::manager", error = %err, "plugin maintenance worker failed");
                        false
                    });
                let pause = if succeeded { None } else { pauses.next() };
                let requested = match pause {
                    Some(pause) => tokio::time::timeout(*pause, wanted.changed()).await.ok(),
                    None => Some(wanted.changed().await),
                };
                match requested {
                    None => {}
                    Some(Ok(())) => {
                        pauses = RETRY_PAUSES.iter();
                        tokio::time::sleep(MIN_PASS_INTERVAL.saturating_sub(started.elapsed())).await;
                    }
                    Some(Err(_)) => return, // The manager is gone.
                }
            }
        });
    }

    fn run_maintenance_pass(&self, inputs: &MaintenanceInputs) -> bool {
        let MaintenanceInputs { auth_manager, reload_config, notifier } = inputs;
        let failed = |action: &str, error: &str| {
            warn!(target: "codex_core_plugins::manager", "{action}: {error}");
        };
        let config = match reload_config() {
            Ok(stack) => PluginsConfigInput::new(stack, String::new()),
            Err(err) => {
                failed("failed to reload config for plugin maintenance", &err.to_string());
                return false;
            }
        };
        let mut succeeded = true;
        // First what needs no download: a slow server must not hold up the rest.
        let scope = PluginMarketplaceScope { config: config.clone(), roots: Vec::new() };
        match self.refresh_non_curated_plugins(std::slice::from_ref(&scope)) {
            Ok(outcome) => {
                if outcome.cache_refreshed {
                    self.publish_installed_plugin_cache_refresh(notifier.as_ref());
                }
                for error in outcome.errors {
                    let name = error.marketplace_name;
                    failed(&format!("failed to refresh installed plugins of `{name}`"), &error.message);
                    succeeded = false;
                }
            }
            Err(err) => {
                failed("failed to refresh installed plugins", &err);
                succeeded = false;
            }
        }
        match self.upgrade_configured_marketplaces(
            &config, /*marketplace_name*/ None, reload_config, notifier.as_ref(),
        ) {
            Ok(outcome) => {
                for error in outcome.errors {
                    let name = error.marketplace_name;
                    failed(&format!("failed to auto-upgrade marketplace `{name}`"), &error.message);
                    succeeded = false;
                }
            }
            Err(err) => {
                failed("failed to auto-upgrade configured marketplaces", &err);
                succeeded = false;
            }
        }
        // The account catalog replaces the curated checkout, except for curated
        // plugins that the user still has enabled.
        if (!auth_manager.has_auth() || self.enables_curated_plugin(&config))
            && let Err(err) = self.sync_curated_plugins(reload_config, notifier.as_ref())
        {
            failed("failed to refresh curated plugins", &err);
            succeeded = false;
        }
        succeeded
    }

    fn enables_curated_plugin(&self, config: &PluginsConfigInput) -> bool {
        configured_plugins_from_stack(&config.config_layer_stack, self.codex_home.as_path())
            .iter()
            .any(|(key, plugin)| {
                plugin.enabled
                    && PluginId::parse(key)
                        .is_ok_and(|id| is_openai_curated_marketplace_name(id.marketplace_name()))
            })
    }

    /// Git marketplaces that the config names but that are not installed as configured.
    pub(super) fn report_missing_marketplaces(&self, config: &PluginsConfigInput) {
        let install_root = marketplace_install_root(self.codex_home.as_path());
        let user_config =
            project_effective_user_config(&config.config_layer_stack, self.codex_home.as_path());
        let missing = user_config
            .get("marketplaces")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
            .filter(|(name, marketplace)| {
                marketplace.get("source_type").and_then(toml::Value::as_str) == Some("git")
                    && resolve_configured_marketplace_root(name, marketplace, &install_root).is_none()
            })
            .map(|(name, _)| name.clone())
            .collect();
        self.maintenance.report_missing(config, missing);
    }
}