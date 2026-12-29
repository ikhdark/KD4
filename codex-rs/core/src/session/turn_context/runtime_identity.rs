//! Owns the digest that identifies a turn's runtime inputs.

use super::TurnContext;
use super::super::*;

pub(super) type RuntimeIdentity = (
    BTreeMap<String, String>,
    Option<codex_protocol::protocol::SessionBuildInfo>,
);

impl TurnContext {
    /// Identity only: never persist config bodies, which can contain secrets.
    /// Work runs off the async executor once per turn context, not once per
    /// logical request or physical retry. Existing manifests identify tool schemas.
    pub(crate) async fn runtime_identity(self: &Arc<Self>) -> RuntimeIdentity {
        self.runtime_identity_cache
            .get_or_init(|| self.compute_runtime_identity())
            .await
            .clone()
    }

    async fn compute_runtime_identity(self: &Arc<Self>) -> RuntimeIdentity {
        let turn = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || -> Result<_, serde_json::Error> {
            let mut settings = turn.to_turn_context_item();
            settings.current_date = None;
            // turn_settings_v1 already hashes the tier separately.
            settings.service_tier = None;
            // Desktop's per-thread visualization root is not a runtime
            // setting; keeping it made every thread's settings identity unique.
            if let Some(roots) = settings.workspace_roots.as_mut() {
                roots.retain(|root| {
                    !crate::context::is_session_visualization_directory(
                        &turn.config.codex_home,
                        root.as_path(),
                    )
                });
            }
            let mut settings = serde_json::to_value(settings)?;
            if let Some(fields) = settings.as_object_mut() {
                fields.shift_remove("turn_id");
            }
            let parts = [
                (
                    "config_layers_v1",
                    serde_json::to_value(turn.config.config_layer_stack.effective_config())?,
                ),
                (
                    "turn_settings_v1",
                    serde_json::to_value((
                        settings,
                        &turn.reasoning_summary,
                        &turn.config.service_tier,
                    ))?,
                ),
                ("selected_model_v1", serde_json::to_value(&turn.model_info)?),
            ];
            let mut identity = BTreeMap::new();
            for (name, value) in parts {
                let mut hasher = Sha256::new();
                Digest::update(&mut hasher, name.as_bytes());
                serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), &value)?;
                identity.insert(name.to_string(), hex::encode(hasher.finalize()));
            }
            Ok((identity, Some(codex_rollout::current_harness_build_info())))
        })
        .await;
        match result {
            Ok(Ok(identity)) => identity,
            _ => {
                warn!(target: super::LOG_TARGET, "runtime input identity capture unavailable");
                (BTreeMap::new(), None)
            }
        }
    }
}
