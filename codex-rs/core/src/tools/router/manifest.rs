use crate::client_common::ToolSchemaArtifact;
use codex_config::schema::canonicalize as canonicalize_json;
use codex_protocol::protocol::ToolManifestItem;
use codex_tools::ToolName;
use sha2::Sha256;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use sha2::Digest;

use super::ToolRouter;

#[derive(Default)]
pub(super) struct ToolManifestCache {
    base: Option<ToolManifestItem>,
    activated: Option<(HashSet<ToolName>, ToolManifestItem)>,
}

impl ToolManifestCache {
    fn get(&self, activated: &HashSet<ToolName>) -> Option<&ToolManifestItem> {
        if activated.is_empty() {
            self.base.as_ref()
        } else {
            self.activated
                .as_ref()
                .filter(|(cached_activated, _)| cached_activated == activated)
                .map(|(_, manifest)| manifest)
        }
    }

    fn insert(&mut self, activated: HashSet<ToolName>, manifest: ToolManifestItem) {
        if activated.is_empty() {
            self.base = Some(manifest);
        } else {
            self.activated = Some((activated, manifest));
        }
    }
}

impl ToolRouter {
    pub(crate) fn model_visible_schemas(&self) -> Arc<ToolSchemaArtifact> {
        self.registry.model_visible_schemas()
    }

    pub(crate) fn model_visible_schemas_for_turn(
        &self,
        turn: &crate::session::turn_context::TurnContext,
    ) -> Arc<ToolSchemaArtifact> {
        // Deferred activations widen only Code Mode's nested catalog; they
        // never add top-level tools. Activated schemas travel in appended history, never ahead of it.
        // A rebuilt router can have new eager capabilities within this same
        // turn (for example, an environment becoming ready). Reuse only an
        // identical authoritative base schema, not an arbitrary older router.
        let base_schemas = self.registry.model_visible_schemas();
        let mut state = turn
            .deferred_tool_activations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(schemas) = state.model_visible_schemas.as_ref()
            && schemas.digest() == base_schemas.digest()
        {
            return Arc::clone(schemas);
        }
        state.model_visible_schemas = Some(Arc::clone(&base_schemas));
        base_schemas
    }

    pub(crate) fn deferred_tool_capability_revisions(&self) -> Arc<HashMap<ToolName, String>> {
        Arc::clone(self.deferred_tool_capability_revisions.get_or_init(|| {
            Arc::new(
                self.registry
                    .manifest_entries()
                    .into_iter()
                    .filter(|tool| {
                        tool.exposure() == crate::tools::registry::ToolExposure::Deferred
                    })
                    .map(|tool| {
                        (
                            tool.tool_name().clone(),
                            tool.effective_contract_revision().to_owned(),
                        )
                    })
                    .collect(),
            )
        }))
    }


    /// Return the manifest record for this request without cloning the full schema tree when the
    /// same hash was already queued for this rollout. The recorder still owns canonical
    /// definition/delta encoding; this only avoids repeatedly moving an unchanged definition
    /// through the request-preparation path.
    pub(crate) fn tool_manifest_for_rollout(
        &self,
        turn: &crate::session::turn_context::TurnContext,
        previous_hash: Option<&str>,
    ) -> ToolManifestItem {
        let (_, activated) = turn.deferred_tool_activation_snapshot();
        {
            let cache = self
                .manifest_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(manifest) = cache.get(&activated)
                && previous_hash == Some(manifest.hash.as_str())
            {
                return ToolManifestItem::reference(manifest.hash.clone());
            }
        }

        let manifest = self.tool_manifest_snapshot(&activated, turn);
        if previous_hash == Some(manifest.hash.as_str()) {
            ToolManifestItem::reference(manifest.hash)
        } else {
            manifest
        }
    }

    fn tool_manifest_snapshot(
        &self,
        activated: &HashSet<ToolName>,
        turn: &crate::session::turn_context::TurnContext,
    ) -> ToolManifestItem {
        let mut cache = self
            .manifest_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(manifest) = cache.get(activated) {
            return manifest.clone();
        }

        let model_visible = self.model_visible_schemas_for_turn(turn);
        let entries = self.registry.manifest_entries();
        let activated_additional_schemas = entries
            .iter()
            .filter(|tool| {
                tool.exposure() == crate::tools::registry::ToolExposure::Deferred
                    && activated.contains(tool.tool_name())
            })
            .map(|tool| tool.spec())
            .collect::<Vec<_>>();
        let registered = entries.iter()
            .map(|tool| {
                let name = tool.tool_name();
                let exposure = tool.exposure();
                let exposure_name = match exposure {
                    crate::tools::registry::ToolExposure::Direct => "direct",
                    crate::tools::registry::ToolExposure::Deferred => "deferred",
                    crate::tools::registry::ToolExposure::DirectModelOnly => "direct_model_only",
                    crate::tools::registry::ToolExposure::Hidden => "hidden",
                };
                serde_json::json!({
                    "name": name.to_string(),
                    "exposure": exposure_name,
                    "activated": exposure != crate::tools::registry::ToolExposure::Deferred
                        || activated.contains(name),
                    // Full schemas already live in `model_visible` or the deferred
                    // discovery index. Persist only their canonical identity here so
                    // the rollout manifest does not scale with every registered schema.
                    "spec_sha256": tool.canonical_spec_sha256(),
                    "identity": name,
                    "authorization_class": tool.authorization_class(),
                    "effective_contract_revision": tool.effective_contract_revision(),
                })
            })
            .collect::<Vec<_>>();
        let model_visible = serde_json::to_value(model_visible.specs()).unwrap_or_default();
        let manifest = canonicalize_json(&serde_json::json!({
            "model_visible": model_visible,
            "activated_additional_schemas": activated_additional_schemas,
            "registered": registered,
        }));
        let fingerprint_input = serde_json::json!({
            "manifest": &manifest,
            "tool_exposure_identity": &self.exposure_identity,
        });
        let encoded = serde_json::to_vec(&fingerprint_input).unwrap_or_default();
        let manifest = ToolManifestItem::full(hex::encode(Sha256::digest(encoded)), manifest);
        cache.insert(activated.clone(), manifest.clone());
        manifest
    }
}
