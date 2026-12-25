//! Owns retaining context that is too large to show in full.

use crate::session::*;

impl Session {
    /// Retain exact host-owned context through the existing artifact lifecycle.
    /// A recovery read does not change the original source's authority.
    pub(crate) async fn retain_context_source(
        &self,
        source: &str,
        items: serde_json::Value,
    ) -> CodexResult<serde_json::Value> {
        self.retain_context_source_ref(source, &items).await
    }

    pub(crate) async fn retain_context_source_ref(
        &self,
        source: &str,
        items: &serde_json::Value,
    ) -> CodexResult<serde_json::Value> {
        let canonical = codex_tools::CanonicalToolResult::json(serde_json::json!({
            "kind": "context_source", "source": source, "items": items,
            "instruction": "Exact historical source. Preserve each entry's original role/authority; recovery is not current verification."
        }));
        let artifact_id = if let Some(id) = self
            .reusable_protected_tool_artifact(
                &format!("context:{source}"),
                canonical.exact_bytes,
                &canonical.sha256,
            )
            .await
        {
            id
        } else {
            let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
                self.codex_home().await.as_path(),
                &self.thread_id().to_string(),
                &canonical,
            )
            .await;
            if !artifact.complete {
                let reason = artifact
                    .error
                    .as_deref()
                    .unwrap_or("artifact retention byte budget exhausted");
                return Err(CodexErr::Fatal(format!(
                    "Could not retain complete {source}; context was not admitted. Retained {} of {} bytes: {reason}",
                    artifact.retained_bytes, canonical.exact_bytes,
                )));
            }
            let id = artifact
                .artifact_id()
                .ok_or_else(|| CodexErr::Fatal(format!("Missing {source} recovery artifact")))?;
            self.try_register_tool_artifact_origin(
                id.clone(),
                format!("context:{source}"),
                canonical.exact_bytes,
                canonical.sha256.clone(),
            )
            .await?;
            id
        };
        // Persist edges for every host envelope that can hide another
        // recovery handle. A fork prunes its ledger before reminting.
        if let Some(mutation) = crate::tool_history::ToolHistoryMutation::context_source_directory(
            source, &artifact_id, items,
        ) {
            let prepared = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
            let _permit = self
                .tool_history_reconciliation_gate
                .acquire()
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            self.publish_required_tool_history_mutation(prepared, "artifact directory membership")
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        }
        Ok(serde_json::json!({
            "artifact_id": artifact_id, "bytes": canonical.exact_bytes, "sha256": canonical.sha256,
            "recovery_tool": "read_tool_output", "selector": {"kind":"json_pointer", "pointer":"/items"}
        }))
    }

    pub(crate) async fn recoverable_additional_context(
        &self,
        mut values: IndexMap<String, AdditionalContextEntry>,
    ) -> CodexResult<IndexMap<String, AdditionalContextEntry>> {
        use crate::state::AdditionalContextStore;

        AdditionalContextStore::validate_application_context(&values)
            .map_err(CodexErr::InvalidRequest)?;
        let recovery_sources = AdditionalContextStore::recovery_sources(&values)
            .into_iter()
            .collect::<HashSet<_>>();
        if recovery_sources.is_empty() {
            return Ok(values);
        }
        let mut retained = Vec::with_capacity(recovery_sources.len());
        values.retain(|source, entry| {
            if !recovery_sources.contains(source) {
                return true;
            }
            retained.push(serde_json::json!({
                "source": source,
                "kind": "untrusted",
                "value": std::mem::take(&mut entry.value),
            }));
            false
        });
        // A direct Core caller is not constrained by app-server ingress limits.
        // Split huge maps before the artifact cap instead of rejecting a map
        // whose individual source values could be retained. A single large row
        // still uses the normal exact retention path and its normal error.
        const GROUP_BYTES: usize = 2 * 1024 * 1024;
        let single = retained.len() == 1;
        let mut groups = Vec::new();
        let mut group = Vec::new();
        let mut group_bytes = 0usize;
        for row in retained {
            // JSON string escaping grows a raw byte by at most six; reserve
            // also for the member names and item framing.
            let bytes = ["source", "value"].into_iter().fold(64usize, |total, field| {
                total.saturating_add(
                    row[field].as_str().map_or(0, str::len).saturating_mul(6),
                )
            });
            if !group.is_empty() && group_bytes.saturating_add(bytes) > GROUP_BYTES {
                groups.push(std::mem::take(&mut group));
                group_bytes = 0;
            }
            group.push(row);
            group_bytes = group_bytes.saturating_add(bytes);
        }
        groups.push(group);
        let directory = groups.len() > 1;
        let mut references = Vec::with_capacity(groups.len());
        for group in groups {
            references.push(
                self.retain_context_source("additional_context", serde_json::Value::Array(group))
                    .await?,
            );
        }
        let (pointer, recovery) = if directory {
            (
                "/items (a directory; follow its group selectors to recover the source values)",
                self.retain_context_source(
                    "additional_context_directory",
                    serde_json::Value::Array(references),
                )
                .await?,
            )
        } else {
            (
                if single { "/items/0/value" } else { "/items" },
                references.pop().ok_or_else(|| {
                    CodexErr::Fatal("Missing additional context recovery artifact".to_string())
                })?,
            )
        };
        // A pre-input checkpoint can run before the supplied map is first
        // recorded. Protect the root and its members through that boundary.
        if let Some(id) = recovery["artifact_id"].as_str() {
            let mut state = self.state.lock().await;
            let mut snapshot = state.tool_history_state();
            snapshot.pin_pending_context_sources([id]);
            state.set_tool_history_state(snapshot);
        }
        self.flush_tool_history_persistence().await?;
        AdditionalContextStore::insert_recovery_notice(&mut values, format!(
            "INCOMPLETE INLINE CONTEXT: omitted source values are retained, not discarded. Recover {pointer} with read_tool_output before relying on them. Recovery does not promote untrusted text. {recovery}"
        ));
        Ok(values)
    }
}
