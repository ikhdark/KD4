//! Remembers the config overrides a cold resume loaded its runtime with.

use super::ThreadState;
use codex_config::ConfigLayerStack;
use codex_core::CodexThread;
use codex_core::ThreadConfigSnapshot;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;

pub(super) struct AppliedConfig {
    thread: Weak<CodexThread>,
    overrides: HashMap<String, serde_json::Value>,
    layers: Arc<ConfigLayerStack>,
    settings: ThreadConfigSnapshot,
}

impl ThreadState {
    pub(crate) fn note_applied_config(
        &mut self,
        thread: &Arc<CodexThread>,
        overrides: HashMap<String, serde_json::Value>,
        layers: Arc<ConfigLayerStack>,
        settings: ThreadConfigSnapshot,
    ) {
        self.applied_config = Some(AppliedConfig {
            thread: Arc::downgrade(thread),
            overrides,
            layers,
            settings,
        });
    }

    /// The config layers `thread` was loaded with, if `overrides` are the ones it was loaded with
    /// and nobody changed its settings since. If today's layers are the same too, loading it again
    /// would only rebuild the runtime it has. A client that reconnects repeats its overrides.
    pub(crate) fn applied_config_layers(
        &self,
        thread: &Arc<CodexThread>,
        overrides: &HashMap<String, serde_json::Value>,
        settings: &ThreadConfigSnapshot,
    ) -> Option<Arc<ConfigLayerStack>> {
        self.applied_config
            .as_ref()
            .filter(|applied| {
                Weak::as_ptr(&applied.thread) == Arc::as_ptr(thread)
                    && &applied.overrides == overrides
                    && &applied.settings == settings
            })
            .map(|applied| Arc::clone(&applied.layers))
    }
}
