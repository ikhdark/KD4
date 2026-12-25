use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use codex_apply_patch::{
    AppliedPatchDelta, ApplyPatchAction, ApplyPatchFileChange, PatchByteIdentity, PatchFileOutcome,
};
use codex_utils_path_uri::PathUri;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::{
    Contract, Endpoint, Hash, Intent, MANIFEST, MAX_CHANGES, MAX_ENDPOINTS, MAX_PENDING, Manifest,
    Operation, Proof, QueuedReceipt, Record, Reference, State, TurnLedger, bounded, exact_absence,
    flush_receipts, hash, inventory, managed, observe, persist, publish_custody, read_manifest,
    recovery, restore_result,
};
use super::inventory::{Kind, Transition};
use super::readback::{verify_endpoint, verify_endpoints};

const LAYOUT_CONTRACT_INVALID: &str =
    "the checkout-local path/layout contract is unreadable or invalid; provide readable version-1 JSON in .codex/path-layout-diagnostics.json";
const PROBE_CONTRACT_INVALID: &str =
    "the applicable checkout-local default/layout probe contract is missing, ambiguous, or invalid; register exactly one matching from/to operation in .codex/path-layout-diagnostics.json with distinct default and explicit argv for the same executable";
const RELOCATION_CONTRACT_MISSING: &str =
    "the proved directory relocation has no applicable checkout-local diagnostic contract; register the outer relocation or a proved consumer move within it in .codex/path-layout-diagnostics.json";

pub(in crate::tools::source_path_repair) struct Preparation(Operation);

/// A supported default change or proved outer directory relocation requires
/// a matching contract. The latter may use a proven moved consumer file under
/// that directory as its operation. A standalone file move without an
/// applicable contract still gets static reconciliation, not invented probes.
/// Missing required or invalid matching declarations are not opt-outs.
pub(in crate::tools::source_path_repair) async fn prepare(
    root: PathBuf,
    transitions: Vec<Transition>,
    directories: Vec<Transition>,
    rust_consumers: BTreeSet<String>,
    scope: inventory::SourceScope,
) -> Result<Preparation, &'static str> {
    bounded(move || {
        let mut contracts = Vec::new();
        let mut preservation = BTreeMap::new();
        let relevant = transitions.iter().chain(&directories).filter(|change| {
            change.kind == Kind::Default || (change.kind == Kind::Path && change.new.is_some())
        }).collect::<Vec<_>>();
        if !relevant.is_empty() {
            let manifest = if exact_absence(&root, MANIFEST) {
                None
            } else {
                Some(read_manifest(&root).ok_or(
                    LAYOUT_CONTRACT_INVALID,
                )?)
            };
            for change in relevant {
                let contract = manifest.as_ref().and_then(|manifest| exact_contract(manifest, change));
                let Some(contract) = contract else {
                    let matching = manifest.as_ref().is_some_and(|manifest| {
                        manifest.operations.iter().any(|spec| {
                            spec.from == change.old && Some(spec.to.as_str()) == change.new.as_deref()
                        })
                    });
                    if matching || change.kind == Kind::Default {
                        return Err(PROBE_CONTRACT_INVALID);
                    }
                    continue;
                };
                for path in &contract.preserve {
                    let fingerprint = inventory::diagnostic_hash(&root, path).ok_or(
                        "registered preservation input could not be read before mutation",
                    )?;
                    preservation.insert(path.clone(), fingerprint);
                }
                if !contracts.contains(contract) {
                    contracts.push(contract.clone());
                }
            }
        }
        // The native pre-write census proves directory transitions. Require
        // a diagnostic for each outer relocation, even without a default
        // declaration edit. A consumer contract may name a moved file in
        // that directory rather than the directory itself.
        let case = inventory::CaseKeys::new(&root);
        for directory in &directories {
            let Some(to) = directory.new.as_deref() else {
                unreachable!("proved directory destination");
            };
            let nested = directories.iter().any(|parent| {
                parent.old != directory.old && relocation_contains(parent, &directory.old, to, &case)
            });
            if !nested && !contracts.iter().any(|spec| {
                relocation_contains(directory, &spec.from, &spec.to, &case)
            }) {
                return Err(RELOCATION_CONTRACT_MISSING);
            }
        }
        Ok(Preparation(Operation {
            root, scope, references: transitions.into_iter().map(Reference::from).collect(),
            directories: directories.into_iter().map(Reference::from).collect(),
            contracts, preservation, rust_consumers, rust_consumer_workspaces: BTreeMap::new(),
        }))
    }).await.ok_or("the checkout-local completion scope could not be prepared")?
}

pub(crate) struct Admission {
    id: Uuid,
    intent: Intent,
    state: Arc<State>,
    custody: recovery::Custody,
}

fn patch_revision(action: &ApplyPatchAction) -> Hash {
    let mut digest = Sha256::new();
    digest.update(action.patch.len().to_le_bytes());
    digest.update(action.patch.as_bytes());
    digest.update(action.cwd.to_string().as_bytes());
    digest.finalize().into()
}

fn endpoints(
    root: &Path, action: &ApplyPatchAction, scope: &inventory::SourceScope,
) -> Option<BTreeMap<String, Endpoint>> {
    let mut endpoints = BTreeMap::new();
    let mut keys = std::collections::BTreeSet::new();
    let case = inventory::CaseKeys::new(root);
    let mut insert = |path: &PathUri, before: Option<&str>, after: Option<&str>| {
        let relative = super::super::relative_path(root, path)?;
        let image_limit = scope.image_limit(&relative);
        if relative.len() > 2048 || !inventory::diagnostic_path(&relative)
            || before.into_iter().chain(after).any(|text| text.len() > image_limit)
            || !keys.insert(case.path(&relative)) || endpoints.len() == MAX_ENDPOINTS
        {
            return None;
        }
        endpoints.insert(relative, Endpoint { before: hash(before), after: hash(after) });
        Some(())
    };
    for (path, change) in action.changes() {
        match change {
            ApplyPatchFileChange::Add { content } => {
                insert(path, action.destination_preimage(path), Some(content.as_str()))?;
            }
            ApplyPatchFileChange::Delete { content } => {
                insert(path, Some(content.as_str()), None)?;
            }
            ApplyPatchFileChange::Update { move_path, new_content, .. } => {
                let preimage = Some(action.update_preimage(path)?);
                match move_path {
                    Some(dest) => {
                        insert(path, preimage, None)?;
                        insert(dest, action.destination_preimage(dest), Some(new_content.as_ref()))?;
                    }
                    None => insert(path, preimage, Some(new_content.as_ref()))?,
                }
            }
        }
    }
    Some(endpoints)
}

pub(in crate::tools::source_path_repair) async fn register(
    session: &Session, turn: &TurnContext, action: &ApplyPatchAction,
    preparation: Option<Preparation>, gap: Option<super::CoverageGap>,
) -> io::Result<Option<Admission>> {
    if !managed(turn) || action.is_empty() {
        return Ok(None);
    }
    restore_result(session, turn).await?;
    let state = turn.extension_data.get::<TurnLedger>()
        .ok_or_else(|| io::Error::other("managed-patch ledger unavailable"))?.0.clone();
    let Preparation(operation) = preparation.ok_or_else(|| {
        io::Error::other("required checkout reconciliation could not be prepared")
    })?;
    let endpoints = endpoints(&operation.root, action, &operation.scope).ok_or_else(|| {
        io::Error::other("mutation endpoints lack bounded, independent reconciliation fingerprints")
    })?;
    let proof_root = operation.root.clone();
    let preimages = endpoints.clone();
    if bounded(move || preimages.iter().all(|(path, endpoint)| {
        verify_endpoint(&proof_root, path, endpoint.before)
    })).await != Some(true) {
        return Err(io::Error::other("managed patch preimages or absence cannot be authenticated within the readback bound"));
    }
    let mut journal = state.publication().await;
    flush_receipts(session, &state, &mut journal.queued).await?;
    {
        let pending = state.pending();
        if pending.history_error.is_some() || pending.entries.len() >= MAX_PENDING {
            return Err(io::Error::other("managed-patch evidence is unavailable or at its bound"));
        }
        // A native invocation can credit multiple branches only if every
        // matching branch expects the same exact stdout line.
        pending.check_probe_compatibility(&operation)?;
    }
    let intent = Intent {
        revision: patch_revision(action), operation: Some(operation), endpoints, durable_custody: true, gap,
    };
    let id = Uuid::new_v4();
    let custody = recovery::Custody::new(&turn.config.codex_home, session.thread_id.to_string(), id, &intent)?;
    {
        let record = Record::Begin { id, intent: Box::new(intent.clone()) };
        state.pending().apply(record.clone());
        if let Err(error) = persist(session, &record).await {
            // No mutation has been invoked, including when the write outcome
            // of the Begin row itself was uncertain.
            let no_effect = Record::NoEffect { id, revision: intent.revision };
            journal.queued.push(QueuedReceipt { record: no_effect, custody: None, custody_synced: true });
            if let Err(error) = flush_receipts(session, &state, &mut journal.queued).await {
                tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not persist no-effect managed-patch settlement");
            }
            return Err(error);
        }
    }
    drop(journal);
    Ok(Some(Admission { id, intent, state, custody }))
}

fn identity(value: PatchByteIdentity) -> Option<Option<Hash>> {
    match value {
        PatchByteIdentity::Unknown => None,
        PatchByteIdentity::Absent => Some(None),
        PatchByteIdentity::Present { sha256, .. } => {
            let mut hash = [0; 32];
            hex::decode_to_slice(sha256, &mut hash).ok()?;
            Some(Some(hash))
        }
    }
}

impl Admission {
    pub(in crate::tools::source_path_repair) fn id(&self) -> Uuid {
        self.id
    }

    fn terminal_record(
        &self, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<Record> {
        let bounded_notes = || {
            let mut notes = diagnostics.iter().take(16).cloned().collect::<Vec<_>>();
            if diagnostics.len() > 16 {
                notes.truncate(15);
                notes.push(format!("{} more reconciliation diagnostics omitted", diagnostics.len() - 15));
            }
            notes
        };
        let revision = self.intent.revision;
        let id = self.id;
        let manifest = delta.manifest();
        let mutation_revision = Sha256::digest(
            serde_json::to_vec(&(delta.is_exact(), &manifest)).map_err(io::Error::other)?
        ).into();
        let uncertain = manifest.iter().any(|entry| {
            entry.outcome == PatchFileOutcome::Uncertain || !entry.cleanup_required.is_empty()
        });
        let record = if delta.is_exact() && delta.is_empty() && !uncertain
            && !manifest.iter().any(|entry| entry.outcome == PatchFileOutcome::Committed)
        {
            Record::NoEffect { id, revision }
        } else {
            let op = self.intent.operation.as_ref();
            let exact = applied && delta.is_exact() && !uncertain && op.is_some_and(|op| {
                let mut actual = BTreeMap::new();
                manifest.into_iter().all(|entry| {
                    matches!(entry.outcome, PatchFileOutcome::Committed | PatchFileOutcome::Unchanged)
                        && PathUri::parse(&entry.path).ok()
                            .and_then(|path| super::super::relative_path(&op.root, &path))
                            .zip(identity(entry.before).zip(identity(entry.after)))
                            .is_some_and(|(path, (before, after))| {
                                actual.insert(path, Endpoint { before, after }).is_none()
                            })
                }) && actual == self.intent.endpoints
            });
            if exact {
                Record::Proof { id, proof: Proof {
                    revision, mutation_revision, inventory_revision: None,
                    reconciliation_at_write: bounded_notes(),
                }}
            } else {
                let mut diagnostics = bounded_notes();
                if !exact {
                    diagnostics.push(
                        "mutation did not have a complete native reconciliation receipt for the prepared endpoints".into(),
                    );
                }
                Record::Unresolved { id, revision, mutation_revision, diagnostics }
            }
        };
        Ok(record)
    }

    /// Seal a definitive native result at the producer boundary, before the
    /// orchestrator publishes tool output or starts any follow-up action. An
    /// exact no-effect failure can still be retried, so leave that receipt to
    /// the outer operation after the final attempt has settled.
    pub(crate) async fn checkpoint_native(
        &self, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<()> {
        if !applied && delta.has_no_effects() {
            return Ok(());
        }
        let record = self.terminal_record(delta, applied, diagnostics)?;
        publish_custody(self.custody.clone(), record).await
    }

    pub(in crate::tools) async fn finish(
        self, session: &Session, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<(Vec<String>, Option<super::CoverageGap>)> {
        let record = self.terminal_record(delta, applied, diagnostics)?;
        // Seal the terminal result in native owner custody first, independently
        // of rollout projection and before any deadline-bounded readback.
        // A Begin without either exact record remains unknown.
        let proved = matches!(&record, Record::Proof { .. });
        let mut gap = matches!(&record, Record::Unresolved { .. }).then(||
            super::CoverageGap::new("the native mutation receipt did not prove the prepared endpoints")
        );
        let mut additions: Vec<_> = match &record {
            Record::Unresolved { diagnostics: unresolved, .. } => unresolved.iter()
                .filter(|note| !diagnostics.contains(note)).cloned().collect(),
            _ => Vec::new(),
        };
        {
            // Checkpoint outside the ledger lock: a temporary failure or a
            // queued receipt for another operation must not strand this result.
            let synced = publish_custody(self.custody.clone(), record.clone()).await;
            let mut journal = self.state.publication().await;
            journal.queued.push(QueuedReceipt {
                record, custody: Some(self.custody), custody_synced: synced.is_ok(),
            });
            synced?;
            flush_receipts(session, &self.state, &mut journal.queued).await?;
        }
        if proved && let Some(operation) = self.intent.operation {
            if !operation.contracts.is_empty() {
                additions.push(format!(
                    "Layout behavior remains open: both default and explicit override observations from {MANIFEST} require the registered consumer, directly and synchronously in the checkout root, under ordinary execution permissions.",
                ));
            }
            let endpoints = self.intent.endpoints;
            let observation = bounded(move || {
                let mut issues = Vec::new();
                verify_endpoints(&operation.root, &endpoints, &mut issues);
                let gap = if issues.is_empty() {
                    observe(&operation, None, &mut issues).1
                } else {
                    Some(super::CoverageGap::new("the managed patch postimages could not be verified"))
                };
                if issues.len() > 24 {
                    let omitted = issues.len() - 23;
                    issues.truncate(23);
                    issues.push(format!("{omitted} more verification issues omitted"));
                }
                (issues, gap)
            }).await;
            let (issues, readback_gap) = observation.unwrap_or_else(|| {
                let reason = "exact managed-patch postimages or inventory readback did not finish; completion will recheck the native receipt";
                (vec![reason.into()], Some(super::CoverageGap::new(reason)))
            });
            gap = readback_gap;
            additions.extend(issues.into_iter().filter(|note| !diagnostics.contains(note)));
        }
        Ok((additions, gap))
    }
}

fn relocation_contains(directory: &Transition, from: &str, to: &str, case: &inventory::CaseKeys<'_>) -> bool {
    let Some(destination) = directory.new.as_deref() else { return false; };
    let Some(old_suffix) = case.strip_prefix(from, &directory.old) else { return false; };
    let Some(new_suffix) = case.strip_prefix(to, destination) else { return false; };
    from[old_suffix..] == to[new_suffix..]
}

fn exact_contract<'a>(manifest: &'a Manifest, change: &Transition) -> Option<&'a Contract> {
    matching_contract(manifest, &change.old, change.new.as_deref()?)
}

pub(super) fn matching_contract<'a>(
    manifest: &'a Manifest, from: &str, to: &str,
) -> Option<&'a Contract> {
    let mut matches = manifest.operations.iter().filter(|contract| {
        contract.from == from && contract.to == to
    });
    let contract = matches.next()?;
    if matches.next().is_some()
        || contract.override_path == to
        || !inventory::diagnostic_path(&contract.override_path)
        || !contract.explicit.get(1..).is_some_and(|args| args.iter().any(|arg| arg == &contract.override_path))
        || contract.default.get(1..).is_some_and(|args| args.iter().any(|arg| arg == &contract.override_path))
        || contract.default == contract.explicit
        || !valid_argv(&contract.default)
        || !valid_argv(&contract.explicit)
        || contract.default.first() != contract.explicit.first()
        || contract.preserve.len() > MAX_CHANGES
        || !contract.preserve.iter().all(|path| inventory::diagnostic_path(path))
    {
        return None;
    }
    Some(contract)
}

fn valid_argv(argv: &[String]) -> bool {
    let Some((program, _)) = argv.split_first() else { return false; };
    let program = Path::new(program);
    program.is_absolute()
        && program.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && program.file_stem().and_then(|name| name.to_str()).is_some_and(|name| {
            !matches!(name.to_ascii_lowercase().as_str(),
                "cmd" | "powershell" | "pwsh" | "bash" | "sh" | "echo" | "rg" | "rustc")
        })
        && codex_command_analysis::command_preflight::cargo_operation(argv).is_none()
        && argv.len() <= 32
        && argv.iter().map(String::len).sum::<usize>() <= 2048
        && argv.iter().all(|arg| !arg.is_empty() && arg.len() <= 2048 && !arg.chars().any(char::is_control))
}
