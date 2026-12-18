use serde::Serialize;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use crate::digest_writer::DigestWriter;
use sha2::Digest;

use super::CommandExecutionLedger;

const COMMAND_FINGERPRINT_VERSION: &str = "v3";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct CommandAttemptKey {
    tool_name: String,
    environment_id: String,
    cwd: String,
    command: Vec<String>,
    execution_context: BTreeMap<String, String>,
    search_no_match_eligible: bool,
}

impl CommandAttemptKey {
    pub(crate) fn local_cwd(&self) -> Option<PathBuf> {
        codex_utils_path_uri::PathUri::parse(&self.cwd)
            .ok()?
            .to_abs_path()
            .ok()
            .map(|path| path.to_path_buf())
    }

    pub(crate) fn new(
        tool_name: &str,
        environment_id: &str,
        cwd: impl Into<String>,
        command: &[String],
    ) -> Self {
        Self {
            tool_name: tool_name.to_string(),
            environment_id: environment_id.to_string(),
            cwd: cwd.into(),
            command: command.to_vec(),
            execution_context: BTreeMap::new(),
            search_no_match_eligible: false,
        }
    }



    pub(crate) fn with_environment_fingerprint(self, fingerprint: &str) -> Self {
        self.with_context_fingerprint("environment", fingerprint)
    }

    pub(crate) fn with_timeout_ms(self, timeout_ms: Option<u64>) -> Self {
        self.with_context_fingerprint("timeout_ms", &timeout_ms)
    }

    pub(crate) fn with_sandbox_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("sandbox", context)
    }

    pub(crate) fn with_permission_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("permission", context)
    }

    pub(crate) fn with_input_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("input", context)
    }

    pub(crate) fn with_runtime_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("runtime", context)
    }

    pub(crate) fn with_repository_epoch(self, epoch: u64) -> Self {
        self.with_context_fingerprint("repository_epoch", &epoch)
    }

    pub(crate) fn with_workspace_identity(self, identity: Option<&str>) -> Self {
        match identity {
            Some(identity) => self.with_context_fingerprint("workspace_identity", identity),
            None => self,
        }
    }

    pub(crate) fn with_search_no_match_eligibility(mut self, eligible: bool) -> Self {
        self.search_no_match_eligible = eligible;
        self
    }

    pub(crate) fn with_search_environment(mut self, environment: &HashMap<String, String>) -> Self {
        if environment.iter().any(|(key, value)| {
            !value.is_empty()
                && ["RIPGREP_CONFIG_PATH", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"]
                    .iter().any(|name| key.eq_ignore_ascii_case(name))
        }) {
            self.search_no_match_eligible = false;
        }
        self
    }

    pub(crate) fn is_search_no_match(&self, exit_code: Option<i32>) -> bool {
        exit_code == Some(1) && self.search_no_match_eligible
    }

    pub(crate) fn fingerprint(&self) -> String {
        fingerprint_value(self)
    }

    fn with_context_fingerprint<T: Serialize + ?Sized>(mut self, label: &str, value: &T) -> Self {
        self.execution_context
            .insert(label.to_string(), fingerprint_value(value));
        self
    }
}

fn fingerprint_value<T: Serialize + ?Sized>(value: &T) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"kd4-command-fingerprint\0");
    hasher.update(COMMAND_FINGERPRINT_VERSION.as_bytes());
    hasher.update(b"\0");
    if let Err(error) = serde_json::to_writer(DigestWriter(&mut hasher), value) {
        tracing::warn!(target: "codex_core::tools::command_execution", %error, "command fingerprint unavailable; using a distinct identity");
        // A unique value fails open for execution without equating two
        // authorization contexts that could not be serialized.
        return format!(
            "{COMMAND_FINGERPRINT_VERSION}:unavailable:{}",
            uuid::Uuid::new_v4()
        );
    }
    format!(
        "{}:{}",
        COMMAND_FINGERPRINT_VERSION,
        hex::encode(hasher.finalize())
    )
}

fn workspace_identity_hash(identity: &crate::git_workspace::WorkspaceEvidenceIdentity) -> String {
    let bytes = match serde_json::to_vec(identity) {
        Ok(bytes) => bytes,
        Err(error) => unreachable!("workspace evidence identity must serialize: {error}"),
    };
    hex::encode(Sha256::digest(bytes))
}

#[derive(Default)]
pub(super) struct CommandRepositoryState {
    epoch: u64,
    observed_workspace_identity: Option<(u64, crate::git_workspace::WorkspaceEvidenceIdentity)>,
    observed_workspace_identity_hash: Option<(u64, String)>,
    observed_turn_mutation_revisions: HashMap<String, u64>,
}

impl CommandExecutionLedger {
    /// Invalidate cached command observations without acquiring a workspace
    /// snapshot. The next command admission owns any required fresh capture.
    pub(crate) async fn invalidate_repository_revision(&self, turn_id: &str, mutation_revision: u64) {
        let mut state = self.state.lock().await;
        let previous = state.repository.observed_turn_mutation_revisions
            .entry(turn_id.to_owned()).or_default();
        let delta = mutation_revision.saturating_sub(*previous);
        *previous = (*previous).max(mutation_revision);
        if delta == 0 { return; }
        state.repository.epoch = state.repository.epoch.saturating_add(delta);
        state.repository.observed_workspace_identity = None;
        state.repository.observed_workspace_identity_hash = None;
    }

    pub(crate) async fn observe_repository_revision(
        &self,
        turn_id: &str,
        mutation_revision: u64,
    ) -> u64 {
        self.invalidate_repository_revision(turn_id, mutation_revision).await;
        let epoch = self.state.lock().await.repository.epoch;
        // The semaphore is never closed; if it were, skip this refresh.
        let Ok(_refresh) = self.workspace_identity_refresh.acquire().await else {
            return epoch;
        };
        {
            let state = self.state.lock().await;
            if state.repository.epoch != epoch
                || state.repository.observed_turn_mutation_revisions.get(turn_id)
                    != Some(&mutation_revision)
            {
                return state.repository.epoch;
            }
            if state
                .repository
                .observed_workspace_identity_hash
                .as_ref()
                .is_some_and(|(observed_epoch, _)| *observed_epoch == epoch)
            {
                return epoch;
            }
        }
        let Some(identity) = self
            .workspace_cache
            .command_receipt_workspace_identity(&self.workspace_cwd)
            .await
        else {
            return epoch;
        };
        let identity_hash = workspace_identity_hash(&identity);
        // Filesystem work never holds state, and a retired turn cannot
        // publish a late capture.
        let mut state = self.state.lock().await;
        if state.repository.epoch != epoch
            || state.repository.observed_turn_mutation_revisions.get(turn_id)
                != Some(&mutation_revision)
        {
            return state.repository.epoch;
        }
        state.repository.observed_workspace_identity = Some((epoch, identity));
        state.repository.observed_workspace_identity_hash = Some((epoch, identity_hash));
        epoch
    }

    pub(crate) async fn current_workspace_identity_hash(&self, cwd: &Path) -> Option<String> {
        let command_root = if self.workspace_cwd != cwd {
            {
                let state = self.state.lock().await;
                let (epoch, _) = state.repository.observed_workspace_identity_hash.as_ref()?;
                if *epoch != state.repository.epoch
                    || state.repository.observed_workspace_identity.is_none()
                {
                    return None;
                }
            }
            let cwd = cwd.to_path_buf();
            Some(
                tokio::task::spawn_blocking(move || {
                    codex_git_utils::get_git_repo_root(&cwd)
                        .and_then(|root| dunce::canonicalize(root).ok())
                })
                .await
                .ok()??,
            )
        } else {
            None
        };
        let state = self.state.lock().await;
        if let Some(root) = command_root {
            let (_, identity) = state.repository.observed_workspace_identity.as_ref()?;
            if identity.repository_root.as_deref() != root.to_str() {
                return None;
            }
        }
        let (epoch, identity_hash) = state.repository.observed_workspace_identity_hash.as_ref()?;
        if *epoch != state.repository.epoch {
            return None;
        }
        Some(identity_hash.clone())
    }

    /// Candidate handles only, never evidence that results or consumed inputs
    /// are interchangeable. The process owner must still confirm live identity.
    pub(crate) async fn matching_running_commands(
        &self,
        key: &CommandAttemptKey,
    ) -> Vec<(u32, uuid::Uuid)> {
        let Some(environment) = key.execution_context.get("environment") else {
            return Vec::new();
        };
        let state = self.state.lock().await;
        state.process.running.iter().filter_map(|(id, running)| {
            let other = &running.key;
            (key.environment_id == other.environment_id
                && key.cwd == other.cwd
                && key.command == other.command
                && other.execution_context.get("environment") == Some(environment))
                .then_some((*id, running.incarnation))
        }).collect()
    }

    pub(crate) async fn finish_turn_before_terminal(&self, turn_id: &str) {
        let mut state = self.state.lock().await;
        state
            .repository
            .observed_turn_mutation_revisions
            .remove(turn_id);
    }
}
