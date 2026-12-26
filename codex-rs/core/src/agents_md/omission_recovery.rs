//! Owns the notice that lets an omitted AGENTS.md file be recovered.

use std::sync::Arc;

use codex_utils_path_uri::PathUri;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::config::Config;
use super::budget::project_doc_omission_notice;
use super::budget::project_doc_read_failure_notice;

pub(super) const RECOVERY_PREFIX: &str = "\nRecover omitted paths with read_tool_output:";
const READ_FAILURE_RECOVERY_PREFIX: &str = "\nRecover unread paths with read_tool_output:";
pub(super) const RECOVERY_UNAVAILABLE: &str =
    "\nPath manifest recovery unavailable; check only affected scopes for unlisted instruction files.";

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ProjectDocOmission {
    pub(super) environment_id: String,
    cwd: String,
    pub(super) path: String,
    pub(super) source_bytes: u64,
}

impl ProjectDocOmission {
    pub(super) fn new(environment_id: &str, cwd: &PathUri, path: &PathUri, source_bytes: u64) -> Self {
        Self {
            environment_id: environment_id.to_owned(),
            cwd: cwd.inferred_native_path_string(),
            path: path.inferred_native_path_string(),
            source_bytes,
        }
    }
}

/// Reuse the existing artifact owner only when the exact path list overflows.
/// The refresh gate serializes callers; the cache avoids rewriting an unchanged
/// manifest (and changing prompt identity) at every sampling boundary.
pub(crate) struct ProjectDocOmissionRecovery {
    thread_id: String,
    cached: Arc<tokio::sync::Mutex<Option<ProjectDocManifestReceipt>>>,
    unread: Arc<tokio::sync::Mutex<Option<ProjectDocManifestReceipt>>>,
}

struct ProjectDocManifestReceipt {
    home: std::path::PathBuf,
    hash: String,
    bytes: u64,
    artifact_id: String,
    notice: String,
}

impl ProjectDocOmissionRecovery {
    async fn receipt_available(thread_id: &str, receipt: &ProjectDocManifestReceipt) -> bool {
        let Ok(bytes) = crate::tools::command_output_artifact::read_complete_canonical_snapshot(
            &receipt.home,
            thread_id,
            &receipt.artifact_id,
            usize::try_from(receipt.bytes).unwrap_or(usize::MAX),
        )
        .await
        else {
            return false;
        };
        bytes.len() as u64 == receipt.bytes && hex::encode(Sha256::digest(&bytes)) == receipt.hash
    }

    /// A publication may finish after the refresh that requested it was cancelled.
    /// Return the exact verified notice, not a verdict about some other cached body.
    pub(crate) async fn verified_manifest_notice(owner: Option<&Self>) -> Option<String> {
        let owner = owner?;
        let cached = Arc::clone(&owner.cached).try_lock_owned().ok()?;
        cached.as_ref()?;
        let thread_id = owner.thread_id.clone();
        // Keep the existing cache lock with the I/O owner through an observer
        // timeout. Stalled storage must not block cached consumers forever or
        // allow subsequent consumers to start duplicate validation reads.
        let validation = tokio::spawn(async move {
            let receipt = cached.as_ref()?;
            Self::receipt_available(&thread_id, receipt)
                .await
                .then(|| receipt.notice.clone())
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), validation)
            .await
            .ok()?
            .ok()?
    }

    pub(crate) fn new(thread_id: String) -> Self {
        Self {
            thread_id,
            cached: Arc::new(tokio::sync::Mutex::new(None)),
            unread: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    pub(super) async fn notice(&self, config: &Config, documents: &[ProjectDocOmission]) -> String {
        self.manifest_notice(
            config,
            documents,
            &self.cached,
            project_doc_omission_notice,
            RECOVERY_PREFIX,
        )
        .await
    }

    pub(super) async fn read_failure_notice(
        &self,
        config: &Config,
        documents: &[ProjectDocOmission],
    ) -> String {
        self.manifest_notice(
            config,
            documents,
            &self.unread,
            project_doc_read_failure_notice,
            READ_FAILURE_RECOVERY_PREFIX,
        )
        .await
    }

    async fn manifest_notice(
        &self,
        config: &Config,
        documents: &[ProjectDocOmission],
        cache: &Arc<tokio::sync::Mutex<Option<ProjectDocManifestReceipt>>>,
        render: fn(&[ProjectDocOmission], &str) -> (String, bool),
        recovery_prefix: &'static str,
    ) -> String {
        let (notice, overflow) = render(documents, "");
        if !overflow {
            return notice;
        }
        let canonical =
            codex_tools::CanonicalToolResult::json(serde_json::json!({"documents":documents}));
        // Serialize omission artifact publication so concurrent notices reuse
        // one recoverable manifest identity. The owned guard moves into the
        // publication task: a cancelled caller must not leave a protected
        // durable receipt that no cache entry names, so the task still records it.
        let mut cached = Arc::clone(cache).lock_owned().await;
        if let Some(receipt) = cached.as_ref()
            && receipt.home == config.codex_home.as_path()
            && receipt.hash == canonical.sha256
            && Self::receipt_available(&self.thread_id, receipt).await
        {
            return receipt.notice.clone();
        }
        let home = config.codex_home.to_path_buf();
        let thread_id = self.thread_id.clone();
        let owned_documents = documents.to_vec();
        let publication = tokio::spawn(async move {
            let artifact = crate::tools::command_output_artifact::create_durable_recovery_artifact(
                home.as_path(),
                &thread_id,
                &canonical,
            )
            .await;
            let recovery = if artifact.complete {
                artifact.artifact_id().map(|id| format!(
                    "{recovery_prefix} {}",
                    serde_json::json!({"artifact_id":id,"selectors":[{"kind":"json_pointer","pointer":"/documents"}]}),
                ))
            } else {
                None
            };
            let notice = render(
                &owned_documents,
                recovery.as_deref().unwrap_or(RECOVERY_UNAVAILABLE),
            )
            .0;
            if recovery.is_some()
                && let Some(artifact_id) = artifact.artifact_id()
            {
                *cached = Some(ProjectDocManifestReceipt {
                    home,
                    hash: canonical.sha256,
                    bytes: canonical.exact_bytes,
                    artifact_id,
                    notice: notice.clone(),
                });
            }
            notice
        });
        publication
            .await
            .unwrap_or_else(|_| render(documents, RECOVERY_UNAVAILABLE).0)
    }
}

pub(crate) async fn unread_sources_notice(
    config: &Config,
    owner: Option<&ProjectDocOmissionRecovery>,
    sources: &[ProjectDocOmission],
) -> Option<Arc<str>> {
    if sources.is_empty() {
        return None;
    }
    let notice = match owner {
        Some(owner) => owner.read_failure_notice(config, sources).await,
        None => {
            let (notice, overflow) = project_doc_read_failure_notice(sources, "");
            if overflow {
                project_doc_read_failure_notice(sources, RECOVERY_UNAVAILABLE).0
            } else {
                notice
            }
        }
    };
    Some(notice.into())
}
