//! The AnalyticsEventsClient facade that turns calls into facts.

#[cfg(debug_assertions)]
pub(crate) mod capture;
mod delivery;
mod queue;
mod rpc;

use crate::facts::AnalyticsFact;
use crate::facts::CustomAnalyticsFact;
use crate::facts::HookRunFact;
use crate::facts::HookRunInput;
use crate::facts::PluginInstallFailedInput;
use crate::facts::PluginInstallRequested;
use crate::facts::PluginInstallRequestedInput;
use crate::facts::PluginInstallSource;
use crate::facts::PluginState;
use crate::facts::PluginStateChangedInput;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::TrackEventsContext;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnDeliveryFact;
use crate::facts::TurnProfileFact;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnTokenUsageFact;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use std::sync::Arc;
pub(crate) use queue::AnalyticsEventsQueue;
use delivery::AnalyticsEventsDestination;
use queue::AnalyticsPermit;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[cfg(debug_assertions)]
const CLIENT_TARGET: &str = module_path!();

#[derive(Clone)]
pub struct AnalyticsEventsClient {
    queue: Option<AnalyticsEventsQueue>,
}

impl AnalyticsEventsClient {
    pub fn new(
        auth_manager: Arc<AuthManager>,
        base_url: String,
        analytics_enabled: Option<bool>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self {
            queue: (analytics_enabled != Some(false)).then(|| {
                let destination = AnalyticsEventsDestination::from_base_url(base_url);
                AnalyticsEventsQueue::new(
                    Arc::clone(&auth_manager),
                    destination,
                    http_client_factory,
                )
            }),
        }
    }

    pub fn disabled() -> Self {
        Self { queue: None }
    }

    pub fn track_subagent_thread_started(&self, input: SubAgentThreadStartedInput) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::SubAgentThreadStarted(input),
        ));
    }

    pub fn track_hook_run(&self, tracking: TrackEventsContext, hook: HookRunFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::HookRun(
            HookRunInput { tracking, hook },
        )));
    }

    pub fn track_plugin_used(&self, tracking: TrackEventsContext, plugin: PluginTelemetryMetadata) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        let key = plugin.plugin_id.as_ref().map(PluginId::as_key)
            .or_else(|| plugin.remote_plugin_id.clone())
            .map(|id| (tracking.thread_id.clone(), tracking.turn_id.clone(), id));
        let Some(permit) = queue.try_reserve_plugin_usage(key) else { return; };
        permit.send(AnalyticsFact::Custom(CustomAnalyticsFact::PluginUsed(
            crate::facts::PluginUsedInput { tracking, plugin },
        )));
    }

    pub fn track_plugin_install_requested(
        &self,
        tracking: TrackEventsContext,
        request: PluginInstallRequested,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginInstallRequested(PluginInstallRequestedInput {
                tracking,
                request,
            }),
        ));
    }

    pub fn track_compaction(&self, event: crate::facts::CodexCompactionEvent) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::Compaction(
            Box::new(event),
        )));
    }



    pub fn track_turn_resolved_config(&self, fact: TurnResolvedConfigFact) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::TurnResolvedConfig(Box::new(fact)),
        ));
    }

    pub fn track_turn_token_usage(&self, fact: TurnTokenUsageFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnTokenUsage(
            Box::new(fact),
        )));
    }

    pub fn track_turn_profile(&self, fact: TurnProfileFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnProfile(
            Box::new(fact),
        )));
    }

    /// Record counts only from the owning turn's complete final diff.
    /// Interactive diff notifications are previews, not accounting evidence.
    pub fn track_final_turn_diff<'a>(
        &self,
        thread_id: &str,
        turn_id: &str,
        fragments: impl Iterator<Item = &'a str>,
    ) {
        let Some(queue) = &self.queue else { return; };
        let Some(permit) = queue.try_reserve() else { return; };
        let mut counts = crate::accepted_lines::AcceptedLineCounts {
            accepted_added_lines: 0,
            accepted_deleted_lines: 0,
        };
        for fragment in fragments {
            let next = crate::accepted_lines::accepted_line_counts_from_unified_diff(fragment);
            counts.accepted_added_lines = counts.accepted_added_lines.saturating_add(next.accepted_added_lines);
            counts.accepted_deleted_lines = counts.accepted_deleted_lines.saturating_add(next.accepted_deleted_lines);
        }
        permit.send(AnalyticsFact::Custom(CustomAnalyticsFact::FinalTurnDiff {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            counts,
        }));
    }

    pub fn track_turn_delivery(&self, fact: TurnDeliveryFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnDelivery(
            Box::new(fact),
        )));
    }

    pub fn track_turn_codex_error(&self, fact: TurnCodexErrorFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnCodexError(
            Box::new(fact),
        )));
    }

    pub fn track_plugin_installed(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Installed,
            }),
        ));
    }

    pub fn track_plugin_install_failed(
        &self,
        plugin: PluginTelemetryMetadata,
        source: PluginInstallSource,
        error_type: String,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginInstallFailed(PluginInstallFailedInput {
                plugin,
                source,
                error_type,
            }),
        ));
    }



    pub fn track_plugin_uninstalled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Uninstalled,
            }),
        ));
    }

    pub fn track_plugin_enabled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Enabled,
            }),
        ));
    }

    pub fn track_plugin_disabled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Disabled,
            }),
        ));
    }

    pub(crate) fn record_fact(&self, input: AnalyticsFact) {
        if let Some(queue) = self.queue.as_ref() {
            queue.try_send(input);
        }
    }
}
