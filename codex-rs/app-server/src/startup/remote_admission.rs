//! Owns whether startup may rely on remote control.

use crate::APP_SERVER_LOG_TARGET;
use crate::config_manager::ConfigManager;
use crate::startup::admission_window::AdmissionWindow;
use crate::transport::AppServerTransport;
use crate::transport::RemoteControlPolicy;
use crate::transport::RemoteControlStartupMode;
use codex_app_server_transport::REMOTE_CONTROL_DISABLED_BY_REQUIREMENTS;
use codex_app_server_transport::REMOTE_CONTROL_WITHOUT_STATE_DB;
use codex_app_server_transport::RemoteControlHandle;
use codex_app_server_transport::startup_cancelled;
use codex_core::config::Config;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use tracing::error;
use tracing::warn;

const NO_TRANSPORT_AND_DISABLED: &str =
    "no transport configured; remote control disabled by managed requirements";
const NO_TRANSPORT_CONFIGURED: &str =
    "no transport configured; use --listen or enable remote control";
const PREFERENCE_TIMED_OUT: &str = "app-server remote control preference admission timed out";

pub(crate) struct RemoteControlAdmission {
    pub(crate) policy: RemoteControlPolicy,
    pub(crate) startup_mode: RemoteControlStartupMode,
    explicitly_requested: bool,
}

impl RemoteControlAdmission {
    /// Refuses an explicit request that policy does not allow. Runs before any listener opens.
    pub(crate) fn admit_request(
        config: &Config,
        config_resolved: bool,
        remote_control_startup_mode: RemoteControlStartupMode,
        transport: &AppServerTransport,
    ) -> IoResult<Self> {
        // Defaults support configuration repair, not permission to bypass unresolved policy.
        let remote_control_policy = if config_resolved {
            ConfigManager::resolved_remote_control_policy(config)
        } else {
            RemoteControlPolicy::Unresolved
        };
        let remote_control_explicitly_requested =
            remote_control_startup_mode == RemoteControlStartupMode::EnabledEphemeral;
        // A local listener can keep the process available for configuration repair
        // without admitting Remote. With no local transport, unresolved policy
        // still cannot satisfy startup admission.
        if remote_control_explicitly_requested
            && (remote_control_policy == RemoteControlPolicy::DisabledByRequirements
                || (remote_control_policy == RemoteControlPolicy::Unresolved
                    && matches!(transport, AppServerTransport::Off)))
        {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                if remote_control_policy == RemoteControlPolicy::Unresolved {
                    "remote-control policy could not be resolved from the startup configuration"
                } else {
                    REMOTE_CONTROL_DISABLED_BY_REQUIREMENTS
                },
            ));
        }
        Ok(Self {
            policy: remote_control_policy,
            startup_mode: remote_control_startup_mode,
            explicitly_requested: remote_control_explicitly_requested,
        })
    }

    /// Refuses to start when no client could ever connect.
    pub(crate) fn require_some_transport(
        &self,
        no_local_transport: bool,
        state_db_available: bool,
    ) -> IoResult<()> {
        let remote_control_enabled = self.policy == RemoteControlPolicy::Allowed
            && self.explicitly_requested
            && state_db_available;
        if self.explicitly_requested && !state_db_available {
            error!(target: APP_SERVER_LOG_TARGET, "{REMOTE_CONTROL_WITHOUT_STATE_DB}");
        }
        if no_local_transport
            && self.startup_mode != RemoteControlStartupMode::ResolvePersisted
            && !remote_control_enabled
        {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                if self.policy == RemoteControlPolicy::DisabledByRequirements {
                    NO_TRANSPORT_AND_DISABLED
                } else if self.explicitly_requested && !state_db_available {
                    "no transport configured; remote control disabled because sqlite state db is unavailable"
                } else {
                    NO_TRANSPORT_CONFIGURED
                },
            ));
        }
        Ok(())
    }

    /// Without a local transport, the saved preference must turn remote control on.
    pub(crate) async fn admit_saved_preference(
        &self,
        remote_control_handle: &RemoteControlHandle,
        startup: &mut AdmissionWindow,
    ) -> IoResult<()> {
        tokio::select! {
            // Prefer a ready cutoff over a ready preference; clean up the spawned task below.
            biased;
            _ = &mut startup.signal => Err(startup_cancelled()),
            _ = tokio::time::sleep_until(startup.deadline) => Err(std::io::Error::new(
                ErrorKind::TimedOut,
                PREFERENCE_TIMED_OUT,
            )),
            result = remote_control_handle.resolve_persisted_preference(/*app_server_client_name*/ None) => {
                if tokio::time::Instant::now() >= startup.deadline {
                    Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        PREFERENCE_TIMED_OUT,
                    ))
                } else {
                    match result {
                        Ok(true) => Ok(()),
                        result => {
                            if let Err(err) = result {
                                warn!(target: APP_SERVER_LOG_TARGET, "failed to resolve persisted remote control preference: {err}");
                            }
                            Err(std::io::Error::new(
                                ErrorKind::InvalidInput,
                                if self.policy == RemoteControlPolicy::DisabledByRequirements {
                                    NO_TRANSPORT_AND_DISABLED
                                } else {
                                    NO_TRANSPORT_CONFIGURED
                                },
                            ))
                        }
                    }
                }
            }
        }
    }
}
