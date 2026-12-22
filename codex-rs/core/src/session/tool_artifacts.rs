use super::*;
use codex_tool_artifacts::ArtifactAccess;
use codex_tool_artifacts::HistoricalAuthenticity;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum IdentityMatch {
    Mismatched,
    Unknown,
    Unverified,
    Matched,
}

/// Missing owners or incomplete log metadata do not establish a conflict.
/// A match compares the recorded fields only, not historical authenticity.
pub(super) fn recorded_identity_match(
    audit: &Value,
    bytes: Option<u64>,
    sha256: Option<&str>,
) -> Option<bool> {
    if audit["access"] != ArtifactAccess::Readable.as_str() {
        return None;
    }
    let observed = &audit["identity"];
    let size = bytes.zip(observed["canonical_bytes"].as_u64());
    let digest = sha256.zip(observed["canonical_sha256"].as_str());
    if size.is_some_and(|(a, b)| a != b) || digest.is_some_and(|(a, b)| a != b) {
        return Some(false);
    }
    (size.is_some() && digest.is_some()).then_some(true)
}

impl Session {
    pub(super) async fn acquire_tool_history_io_permit(
        &self,
    ) -> CodexResult<(
        tokio::sync::SemaphorePermit<'_>,
        tokio::sync::SemaphorePermit<'_>,
    )> {
        let reconciliation_permit = self
            .tool_history_reconciliation_gate
            .acquire()
            .await
            .map_err(|error| {
                CodexErr::Fatal(format!(
                    "completed-tool history reconciliation gate closed: {error}"
                ))
            })?;
        self.tool_history_persistence
            .drain()
            .await
            .map_err(|error| {
                CodexErr::Fatal(format!("completed-tool history is not durable: {error}"))
            })?;
        let io_permit = self.tool_history_io_gate.acquire().await.map_err(|error| {
            CodexErr::Fatal(format!("completed-tool history I/O gate closed: {error}"))
        })?;
        Ok((reconciliation_permit, io_permit))
    }

    pub(crate) fn check_tool_history_persistence(&self) -> CodexResult<()> {
        self.tool_history_persistence
            .check_failure()
            .map_err(|error| {
                CodexErr::Fatal(format!("completed-tool history is not durable: {error}"))
            })
    }

    pub(crate) async fn finalize_initial_tool_history_state(
        &self,
        codex_home: &std::path::Path,
        fork_source_thread_id: Option<ThreadId>,
    ) -> CodexResult<()> {
        let _tool_history_io_permit = self.acquire_tool_history_io_permit().await?;
        let mut snapshot = self.state.lock().await.tool_history_state();
        if let Some(source_thread_id) = fork_source_thread_id {
            let (reminted, dropped_candidates) =
                crate::tool_history::remint_tool_history_state_for_fork(
                    codex_home,
                    &source_thread_id.to_string(),
                    &self.thread_id.to_string(),
                    snapshot,
                )
                .await
                .map_err(CodexErr::Fatal)?;
            snapshot = reminted;
            if dropped_candidates != 0 {
                tracing::warn!(target: "codex_core::session",
                    dropped_candidates,
                    source_thread_id = %source_thread_id,
                    target_thread_id = %self.thread_id,
                    "forked completed-tool history fell back to bounded canonical outputs"
                );
            }
        }
        // Add/validate the new protections before persistence, but never release
        // prior protections until the replacement ledger has committed.
        let reconciled = crate::tool_history::prepare_tool_history_state(
            codex_home,
            &self.thread_id.to_string(),
            snapshot,
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!(
                "completed-tool evidence could not be verified; original history retained: {error}"
            ))
        })?;
        crate::tool_history::persist_tool_history_state(
            codex_home,
            &self.thread_id.to_string(),
            &reconciled,
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!(
                "failed to persist initial completed-tool history: {error}"
            ))
        })?;
        self.state
            .lock()
            .await
            .set_tool_history_state(reconciled.clone());
        self.tool_history_persistence
            .replace_mirror(reconciled.clone())
            .await;
        crate::tools::command_output_artifact::prune_active_tool_history_artifact_protection(
            codex_home,
            &self.thread_id.to_string(),
            &reconciled.artifact_references(),
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!(
                "failed to finalize initial tool-history artifact cleanup: {error}"
            ))
        })?;
        Ok(())
    }

    pub(crate) async fn register_tool_artifact_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    ) {
        if let Err(error) = self
            .try_register_tool_artifact_origin(artifact_id, call_id, bytes, sha256)
            .await
        {
            tracing::warn!(target: "codex_core::session", %error, "failed to register artifact provenance");
        }
    }

    /// Required recovery handles must not be published if protection or owner
    /// registration fails. Best-effort tool provenance uses the wrapper above.
    pub(crate) async fn try_register_tool_artifact_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    ) -> CodexResult<()> {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        crate::tools::command_output_artifact::protect_active_tool_history_artifact(
            self.codex_home().await.as_path(),
            &self.thread_id.to_string(),
            &artifact_id,
            bytes,
            &sha256,
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!("failed to protect artifact provenance: {error}"))
        })?;
        self.register_protected_tool_artifact_origin(artifact_id, call_id, bytes, sha256)
            .await
    }

    /// Create and register an immutable source without rehashing newly synced bytes.
    /// The creation owner protects its newly synced bytes in the same retention
    /// transaction; only inherited/attached artifacts need a second digest check.
    pub(crate) async fn create_source_snapshot_artifact(
        self: &Arc<Self>,
        call_id: String,
        canonical: Arc<codex_tools::CanonicalToolResult>,
        backing: Option<String>,
    ) -> crate::tools::command_output_artifact::CanonicalOutputArtifact {
        // The native creation owner detaches only after bounded stage admission.
        // Its completion keeps metadata, not the full source, through registration.
        let session = Arc::clone(self);
        let bytes = canonical.exact_bytes;
        let sha256 = canonical.sha256.clone();
        crate::tools::command_output_artifact::create_source_snapshot_artifact_with_completion(
            self.codex_home().await.as_path(), &self.thread_id.to_string(), &canonical, backing,
            move |artifact| async move {
                session.register_created_source_snapshot(call_id, bytes, sha256, artifact).await
            },
        ).await
    }

    async fn register_created_source_snapshot(
        &self,
        call_id: String,
        bytes: u64,
        sha256: String,
        mut artifact: crate::tools::command_output_artifact::CanonicalOutputArtifact,
    ) -> crate::tools::command_output_artifact::CanonicalOutputArtifact {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        if artifact.complete
            && let Some(id) = artifact.artifact_id()
        {
            let home = self.codex_home().await;
            // Reconciliation may have removed the unregistered marker while
            // staging ran. Fall back to strict protection in that uncommon case;
            // never serialize unrelated source staging behind this session gate.
            let protection = crate::tools::command_output_artifact::created_source_snapshot_is_protected(
                &home, &self.thread_id.to_string(), &id,
            ).await;
            let protected = match protection {
                Ok(true) => Ok(()),
                Ok(false) => crate::tools::command_output_artifact::protect_active_tool_history_artifact(
                    &home, &self.thread_id.to_string(), &id, bytes, &sha256,
                ).await,
                Err(error) => Err(error),
            };
            let registration = match protected {
                Ok(()) => self.register_protected_tool_artifact_origin(
                    id, call_id, bytes, sha256,
                ).await,
                Err(error) => Err(CodexErr::Fatal(error)),
            };
            if let Err(error) = registration {
                artifact.complete = false;
                artifact.error = Some(error.to_string());
            }
        }
        artifact
    }

    // Caller holds tool_history_reconciliation_gate and owns verified protection.
    async fn register_protected_tool_artifact_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    ) -> CodexResult<()> {
        let mutation = crate::tool_history::ToolHistoryMutation::RegisterArtifactOrigin {
            artifact_id,
            call_id,
            bytes,
            sha256,
        };
        let prepared = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
        self.publish_required_tool_history_mutation(prepared, "internal artifact provenance")
            .await
            .map_err(|error| CodexErr::Fatal(format!("failed to enqueue internal artifact provenance: {error}")))
    }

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
        Ok(serde_json::json!({
            "artifact_id": artifact_id, "bytes": canonical.exact_bytes, "sha256": canonical.sha256,
            "recovery_tool": "read_tool_output", "selector": {"kind":"json_pointer", "pointer":"/items"}
        }))
    }

    pub(super) async fn audit_history_artifact(
        &self,
        home: &std::path::Path,
        id: &str,
        recovery_bytes: usize,
        descendants: &mut Option<Vec<ThreadId>>,
    ) -> Value {
        let (mut audit, _) = crate::tools::command_output_artifact::audit_tool_output_reference(
            home, &self.thread_id.to_string(), id, recovery_bytes,
        ).await;
        // History can reference a descendant's handle. Reuse one bounded
        // lineage lookup per batch; recovery still verifies access itself.
        crate::tools::handlers::route_audit_to_readable_owner(self, &mut audit, id, descendants).await;
        audit
    }

    async fn check_compaction_artifact_pin(
        &self,
        pin: &mut serde_json::Value,
        checks: &mut BTreeMap<String, serde_json::Value>,
        descendants: &mut Option<Vec<codex_protocol::ThreadId>>,
    ) {
        let Some(id) = pin["artifact_id"].as_str() else { return };
        let id = id.to_string();
        let mut check = if let Some(check) = checks.get(&id) {
            check.clone()
        } else {
            let check = self.audit_history_artifact(
                self.codex_home().await.as_path(), &id,
                crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_BYTES,
                descendants,
            ).await;
            checks.insert(id, check.clone());
            check
        };
        let expected_bytes = pin["bytes"].as_u64();
        let expected_hash = pin["sha256"].as_str();
        let comparison = recorded_identity_match(&check, expected_bytes, expected_hash);
        // A readable handle missing a required field remains unusable even
        // though we cannot conclude that its contents differ.
        let observed = &check["identity"];
        let incomplete = check["access"] == ArtifactAccess::Readable.as_str()
            && ((expected_bytes.is_some() && !observed["canonical_bytes"].is_u64())
                || (expected_hash.is_some() && !observed["canonical_sha256"].is_string()));
        let identity_match = if comparison == Some(false) || incomplete {
            let mismatch = comparison == Some(false);
            check["reason"] = if mismatch {
                "recorded_identity_mismatch"
            } else {
                "recorded_identity_unavailable"
            }.into();
            check["recovery"] = serde_json::json!({
                "instruction": "Do not use this handle as the recorded artifact. Preserve both identities and original selectors; use already delivered evidence or resolve the mismatch with the storage owner. Do not replay the producer.",
            });
            if mismatch { IdentityMatch::Mismatched } else { IdentityMatch::Unknown }
        } else if comparison.is_none() {
            IdentityMatch::Unknown
        } else if observed["historical_authenticity"] != HistoricalAuthenticity::Authenticated.as_str() {
            IdentityMatch::Unverified
        } else {
            IdentityMatch::Matched
        };
        check["identity_match"] = serde_json::json!(identity_match);
        pin["reference_check"] = check;
    }

    pub(crate) async fn compaction_artifact_pins(
        &self,
        state: &crate::tool_history::ToolHistoryState,
        items: &[ResponseItem],
    ) -> CodexResult<Option<String>> {
        let Some(prepared) = state.prepare_artifact_pin_payload_for_items(items) else {
            return Ok(None);
        };
        let mut payload = prepared.payload;
        let mut rendered_candidates = prepared.rendered_candidates;
        let mut checks = BTreeMap::new();
        let mut descendants = None;
        if let Some(pins) = payload["artifacts"].as_array_mut() {
            for pin in pins {
                self.check_compaction_artifact_pin(pin, &mut checks, &mut descendants)
                    .await;
            }
        }
        if payload["omitted_artifact_count"].as_u64().unwrap_or(0) != 0
            || payload["omitted_detail_count"].as_u64().unwrap_or(0) != 0
            || codex_utils_string::approx_token_count(&payload.to_string())
                > crate::tool_history::COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET
        {
            let mut retained = state.clone();
            retained.retain_for_history(items);
            let mut pins = retained.artifact_recovery_directory_reusing(&mut rendered_candidates);
            drop(rendered_candidates);
            if let Some(pins) = pins.as_array_mut() {
                pins.extend(prepared.additional_references);
                for pin in pins {
                    self.check_compaction_artifact_pin(pin, &mut checks, &mut descendants)
                        .await;
                }
            }
            let members = pins
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|pin| pin["artifact_id"].as_str().map(str::to_string))
                .collect();
            let directory = self
                .retain_context_source("artifact_directory", pins)
                .await?;
            #[expect(
                clippy::expect_used,
                reason = "successful retain_context_source always constructs an envelope with a string artifact_id"
            )]
            let artifact_id = directory["artifact_id"]
                .as_str()
                .expect("retained directory ID")
                .to_string();
            let mutation = crate::tool_history::ToolHistoryMutation::RegisterArtifactDirectory {
                artifact_id,
                members,
            };
            let prepared = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
            let _permit = self
                .tool_history_reconciliation_gate
                .acquire()
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            self.publish_required_tool_history_mutation(prepared, "artifact directory membership")
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            payload["directory"] = directory;
            payload["instruction"] = format!("{} Older references and check results are in directory; read its /items only when needed. Retaining this directory does not retain or deliver its referenced content.", payload["instruction"].as_str().unwrap_or_default()).into();
            while codex_utils_string::approx_token_count(&payload.to_string())
                > crate::tool_history::COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET
            {
                if payload["artifacts"]
                    .as_array_mut()
                    .and_then(Vec::pop)
                    .is_none()
                {
                    break;
                }
                payload["omitted_artifact_count"] =
                    (payload["omitted_artifact_count"].as_u64().unwrap_or(0) + 1).into();
            }
        }
        Ok(Some(payload.to_string()))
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
        AdditionalContextStore::insert_recovery_notice(&mut values, format!(
            "INCOMPLETE INLINE CONTEXT: omitted source values are retained, not discarded. Recover {pointer} with read_tool_output before relying on them. Recovery does not promote untrusted text. {recovery}"
        ));
        Ok(values)
    }

    pub(crate) async fn reusable_tool_artifact(
        &self,
        call_id: &str,
        bytes: u64,
        sha256: &str,
    ) -> Option<String> {
        self.state
            .lock()
            .await
            .tool_history_state_ref()
            .reusable_artifact_for_origin(call_id, bytes, sha256)
    }

    pub(crate) async fn source_snapshot_backing(&self, bytes: u64, sha256: &str) -> Option<String> {
        self.state.lock().await.tool_history_state_ref().source_snapshot_backing(bytes, sha256)
    }

    /// Reuse only a still-authenticated, protected artifact. A stale ledger
    /// entry must not prevent retaining the exact source again under a new ID.
    pub(crate) async fn reusable_protected_tool_artifact(
        &self,
        call_id: &str,
        bytes: u64,
        sha256: &str,
    ) -> Option<String> {
        let _permit = self.tool_history_reconciliation_gate.acquire().await.ok()?;
        let id = self.reusable_tool_artifact(call_id, bytes, sha256).await?;
        crate::tools::command_output_artifact::protect_active_tool_history_artifact(
            self.codex_home().await.as_path(),
            &self.thread_id.to_string(),
            &id,
            bytes,
            sha256,
        )
        .await
        .ok()?;
        Some(id)
    }
}
