//! Runtime obligations come from published changes, not a checklist or a launch timestamp.

use super::Paths;
use super::RuntimeGap;
use super::TurnContext;
use super::WorkerPaths;
use codex_verification::changes::eligible_code;
use codex_verification::ledger::Ledger;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct Required {
    sources: BTreeSet<PathBuf>,
    removed: BTreeSet<PathBuf>,
    unknown: bool,
}

impl Required {
    pub(super) fn observe(
        tracker: &crate::turn_diff_tracker::TurnDiffTracker,
        turn: &TurnContext,
    ) -> Self {
        let harness = super::harness(turn);
        if !harness.active() {
            return Self::default();
        }
        let (Some(mut sources), Some(mut removed)) =
            (tracker.behavior_endpoints(), tracker.behavior_deletions())
        else {
            return Self {
                unknown: true,
                ..Self::default()
            };
        };
        sources.retain(|p| harness.owns(p));
        removed.retain(|p| harness.owns(p));
        Self {
            sources,
            removed,
            unknown: false,
        }
    }

    pub(super) async fn include_worker(&mut self, worker: &WorkerPaths, turn: &TurnContext) {
        if worker.scopes.is_empty() || !super::harness(turn).owns(&worker.root) {
            return;
        }
        if !turn
            .file_system_sandbox_policy()
            .has_full_disk_read_access()
        {
            self.unknown = true;
            return;
        }
        let root = worker.root.clone();
        let repository_id = worker.repository_id.clone();
        let workspace_id = worker.workspace_id.clone();
        let scopes = worker.scopes.clone();
        let baseline = worker.baseline.clone();
        // Recheck the original scope for a correction or failed writer.
        // A sealed first handoff supplies the complete observed scoped delta.
        let Ok(Ok((sources, removed))) = tokio::task::spawn_blocking(move || {
            let now = super::capture_source_manifest(&root, &scopes)?;
            if !now.matches_source_scope(&repository_id, &workspace_id, &scopes) {
                return Err(codex_agent_task_store::StoreError::InvalidScope(
                    "worker runtime evidence no longer matches its repository, workspace or scopes".into(),
                ));
            }
            let paths = match baseline {
                Some(before) => before
                    .changes_to(&now)
                    .into_iter()
                    .map(|(path, _)| path.to_owned())
                    .collect::<Vec<_>>(),
                None => scopes.into_iter().map(|s| s.path).collect(),
            };
            let live = now
                .entries
                .iter()
                .filter(|e| e.existed)
                .map(|e| &e.path)
                .collect::<BTreeSet<_>>();
            let (present, absent): (Vec<_>, Vec<_>) = paths
                .into_iter()
                .filter(|p| eligible_code(Path::new(p)))
                .partition(|p| live.contains(p));
            Ok::<_, codex_agent_task_store::StoreError>((
                present
                    .into_iter()
                    .map(|p| root.join(p))
                    .collect::<Vec<_>>(),
                absent.into_iter().map(|p| root.join(p)).collect::<Vec<_>>(),
            ))
        })
        .await
        else {
            self.unknown = true;
            return;
        };
        self.sources.extend(sources);
        self.removed.extend(removed);
    }

    pub(super) fn include_workers(&mut self, workers: &mut Paths) {
        self.unknown |= workers.unavailable || workers.runtime.unknown;
        self.sources.append(&mut workers.runtime.sources);
        self.removed.append(&mut workers.runtime.removed);
    }

    pub(super) async fn gap(self, turn: &TurnContext) -> Option<RuntimeGap> {
        if self.unknown {
            return Some(RuntimeGap::UnknownEndpoints);
        }
        if self.sources.is_empty() && self.removed.is_empty() {
            return None;
        }
        let Some(environment) = turn.environments.primary() else {
            return Some(RuntimeGap::MissingPrimaryEnvironment);
        };
        if environment.environment_id != codex_exec_server::LOCAL_ENVIRONMENT_ID {
            return Some(RuntimeGap::NonLocalEnvironment);
        }
        let fs = environment.environment.get_filesystem();
        let fs = &fs;
        let ledger = turn.extension_data.get_or_init(Ledger::default);
        super::harness(turn)
            .gap(&ledger, self.sources, self.removed, |name| async move {
                let path = environment.cwd().join(&name).ok()?;
                Some(fs.checksum_file(&path, false).await.ok()??.sha256)
            })
            .await
    }
}
