//! Turns plugin facts into plugin events.

use crate::dispatch::DispatchEvents;
use crate::events::CodexPluginEventRequest;
use crate::events::CodexPluginInstallFailedEventRequest;
use crate::events::CodexPluginInstallFailedMetadata;
use crate::events::CodexPluginInstallRequestedEventRequest;
use crate::events::CodexPluginUsedEventRequest;
use crate::events::TrackEventRequest;
use crate::events::codex_plugin_install_requested_metadata;
use crate::events::codex_plugin_metadata;
use crate::events::codex_plugin_used_metadata;
use crate::events::plugin_state_event_type;
use crate::facts::PluginInstallFailedInput;
use crate::facts::PluginInstallRequestedInput;
use crate::facts::PluginStateChangedInput;
use crate::facts::PluginUsedInput;
use super::AnalyticsReducer;

impl AnalyticsReducer {
    pub(super) fn ingest_plugin_used(&mut self, input: PluginUsedInput, out: &mut DispatchEvents) {
        let PluginUsedInput { tracking, plugin } = input;
        out.push(TrackEventRequest::PluginUsed(CodexPluginUsedEventRequest {
            event_type: "codex_plugin_used",
            event_params: codex_plugin_used_metadata(&tracking, plugin),
        }));
    }

    pub(super) fn ingest_plugin_install_requested(
        &mut self,
        input: PluginInstallRequestedInput,
        out: &mut DispatchEvents,
    ) {
        let PluginInstallRequestedInput { tracking, request } = input;
        out.push(TrackEventRequest::PluginInstallRequested(
            CodexPluginInstallRequestedEventRequest {
                event_type: "codex_plugin_install_requested",
                event_params: codex_plugin_install_requested_metadata(&tracking, request),
            },
        ));
    }

    pub(super) fn ingest_plugin_state_changed(
        &mut self,
        input: PluginStateChangedInput,
        out: &mut DispatchEvents,
    ) {
        let PluginStateChangedInput { plugin, state } = input;
        let event = CodexPluginEventRequest {
            event_type: plugin_state_event_type(state),
            event_params: codex_plugin_metadata(plugin),
        };
        out.push(TrackEventRequest::PluginStateChanged(event));
    }

    pub(super) fn ingest_plugin_install_failed(
        &mut self,
        input: PluginInstallFailedInput,
        out: &mut DispatchEvents,
    ) {
        let PluginInstallFailedInput {
            plugin,
            source,
            error_type,
        } = input;
        out.push(TrackEventRequest::PluginInstallFailed(
            CodexPluginInstallFailedEventRequest {
                event_type: "codex_plugin_install_failed",
                event_params: CodexPluginInstallFailedMetadata {
                    plugin: codex_plugin_metadata(plugin),
                    source,
                    error_type,
                },
            },
        ));
    }
}
