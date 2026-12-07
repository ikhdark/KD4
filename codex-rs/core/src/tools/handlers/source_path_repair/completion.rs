//! Completion obligations for exact native patch mutations.
//!
//! The patch owner journals admission before it can publish any filesystem
//! change. An exact empty native delta is no effect; a successful command,
//! model-facing note, or incomplete delta is not reconciliation proof. A
//! settled proof covers only recorded endpoint bytes and the operation-local
//! static scope recognized by the inventory, never external/dynamic consumers.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use codex_apply_patch::{
    AppliedPatchDelta, ApplyPatchAction, ApplyPatchFileChange, PatchByteIdentity, PatchFileOutcome,
};
use codex_protocol::protocol::{RolloutItem, SessionDiagnosticsItem};
use codex_utils_path_uri::PathUri;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::inventory;
use super::inventory::Kind;
use super::inventory::Transition;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;

pub(super) const MANIFEST: &str = ".codex/path-layout-diagnostics.json";
const RECORD_KEY: &str = "managed_patch_reconciliation_v1";
const MAX_CHANGES: usize = 32;
const MAX_PENDING: usize = 128;
const MAX_ENDPOINTS: usize = 4 * super::FILE_LIMIT;
const MAX_CONTRACT_BYTES: usize = 32 * 1024;
const MAX_RECORD_BYTES: usize = 512 * 1024;

type Hash = [u8; 32];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contract {
    from: String,
    to: String,
    default: Vec<String>,
    explicit: Vec<String>,
    override_path: String,
    #[serde(default)]
    preserve: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    operations: Vec<Contract>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Reference {
    kind: ReferenceKind,
    old: String,
    new: Option<String>,
    default_key: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum ReferenceKind {
    Path,
    Symbol,
    Default,
}

impl From<Transition> for Reference {
    fn from(transition: Transition) -> Self {
        let Transition { kind, old, new, default_key } = transition;
        let kind = match kind {
            Kind::Path => ReferenceKind::Path,
            Kind::Symbol => ReferenceKind::Symbol,
            Kind::Default => ReferenceKind::Default,
        };
        Self { kind, old, new, default_key }
    }
}

impl From<Reference> for Transition {
    fn from(reference: Reference) -> Self {
        let Reference { kind, old, new, default_key } = reference;
        let kind = match kind {
            ReferenceKind::Path => Kind::Path,
            ReferenceKind::Symbol => Kind::Symbol,
            ReferenceKind::Default => Kind::Default,
        };
        Self { kind, old, new, default_key }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Operation {
    root: PathBuf,
    references: Vec<Reference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    directories: Vec<Reference>,
    contracts: Vec<Contract>,
    preservation: BTreeMap<String, Hash>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Endpoint {
    before: Option<Hash>,
    after: Option<Hash>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Intent {
    revision: Hash,
    operation: Option<Operation>,
    endpoints: BTreeMap<String, Endpoint>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Proof {
    revision: Hash,
    mutation_revision: Hash,
    inventory_revision: Hash,
    // An exact write and a reconciled dependency inventory are separate.
    // Preserve diagnostics at the write without treating them as current.
    // Omit the empty field to preserve existing clean proof identities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reconciliation_at_write: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
enum Record {
    Begin { id: Uuid, intent: Box<Intent> },
    NoEffect { id: Uuid, revision: Hash },
    Proof { id: Uuid, proof: Proof },
    Unresolved { id: Uuid, revision: Hash, mutation_revision: Hash, diagnostics: Vec<String> },
    Closed { proofs: BTreeMap<Uuid, Hash>, current_revision: Hash },
}

#[derive(Clone)]
struct Entry {
    id: Uuid,
    intent: Intent,
    proof: Option<Proof>,
    diagnostics: Vec<String>,
}

#[derive(Default)]
struct State {
    loaded: tokio::sync::OnceCell<()>,
    journal: tokio::sync::Mutex<()>,
    pending: Mutex<Pending>,
}

#[derive(Default)]
struct Pending {
    version: u64,
    entries: Vec<Entry>,
    history_error: Option<String>,
    observed: BTreeMap<(Uuid, usize, bool), Hash>,
}

impl State {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Pending {
    fn apply(&mut self, record: Record) {
        match record {
            Record::Begin { id, intent } => {
                if !self.entries.iter().any(|entry| entry.id == id) {
                    self.entries.push(Entry {
                        id, intent: *intent, proof: None, diagnostics: Vec::new(),
                    });
                }
            }
            Record::NoEffect { id, revision } => {
                self.entries.retain(|entry| entry.id != id
                    || entry.intent.revision != revision || entry.proof.is_some());
            }
            Record::Proof { id, proof } => {
                if let Some(entry) = self.entries.iter_mut().find(|entry| {
                    entry.id == id && entry.intent.revision == proof.revision
                }) {
                    entry.proof = Some(proof);
                    entry.diagnostics.clear();
                }
            }
            Record::Unresolved { id, revision, diagnostics, .. } => {
                if let Some(entry) = self.entries.iter_mut().find(|entry| {
                    entry.id == id && entry.intent.revision == revision
                }) {
                    entry.proof = None;
                    entry.diagnostics = diagnostics;
                }
            }
            Record::Closed { proofs, current_revision: _ } => {
                self.entries.retain(|entry| {
                    !entry.proof.as_ref().is_some_and(|proof| {
                        proof_identity(proof).is_some_and(|digest| proofs.get(&entry.id) == Some(&digest))
                    })
                });
                self.observed.retain(|(id, _, _), _| !proofs.contains_key(id));
            }
        }
        self.version = self.version.saturating_add(1);
    }
}

fn proof_identity(proof: &Proof) -> Option<Hash> {
    serde_json::to_vec(proof).ok().map(|bytes| Sha256::digest(&bytes).into())
}

struct TurnLedger(Arc<State>);

pub(super) const fn managed(_turn: &TurnContext) -> bool {
    // Match the Windows publication boundary; changing an unrelated feature
    // profile must never suppress the associated completion obligations.
    cfg!(windows)
}

/// Read existing, model-invisible rollout evidence once per live session.
/// The live state is shared across turns; durable Begin rows survive process
/// interruption, and only exact, matching settlement records can retire them.
pub(crate) async fn restore(session: &Session, turn: &TurnContext) {
    if !managed(turn) { return; }
    let state = session.session_extension_data().get_or_init(State::default);
    turn.extension_data.get_or_init(|| TurnLedger(Arc::clone(&state)));
    state.loaded.get_or_init(|| async {
        let Some(thread) = session.live_thread() else { return; };
        // Restore at the candidate-hold boundary, which can precede the
        // first sampling flush and the creation of a new rollout file.
        let history = async {
            thread.persist().await?;
            thread.load_history(false).await
        }.await;
        match history {
            Ok(history) => {
                let mut pending = state.pending();
                for item in history.items {
                    let RolloutItem::SessionDiagnostics(item) = item else { continue; };
                    if item.thread_id != session.thread_id { continue; }
                    for mut observation in item.observations {
                        let Some(record) = observation.as_object_mut()
                            .and_then(|object| object.remove(RECORD_KEY))
                        else { continue; };
                        match serde_json::from_value(record) {
                            Ok(record) => pending.apply(record),
                            Err(_) => pending.history_error = Some(
                                "a durable managed-patch evidence row could not be decoded".into()
                            ),
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not load managed-patch evidence");
                state.pending().history_error = Some(
                    "durable managed-patch evidence could not be loaded".into()
                );
            }
        }
    }).await;
}

async fn persist(session: &Session, record: &Record) -> io::Result<()> {
    let record = serde_json::to_value(record).map_err(io::Error::other)?;
    let mut observation = serde_json::Map::new();
    observation.insert(RECORD_KEY.into(), record);
    let observation = serde_json::Value::Object(observation);
    if serde_json::to_vec(&observation).map_err(io::Error::other)?.len() > MAX_RECORD_BYTES {
        return Err(io::Error::other("managed-patch evidence exceeds its bound"));
    }
    session.persist_rollout_items_then_sync(&[RolloutItem::SessionDiagnostics(
        SessionDiagnosticsItem {
            schema_version: 1,
            thread_id: session.thread_id,
            startup_id: Uuid::new_v4(),
            first_observation_index: 0,
            observations: vec![observation],
            runtime_journal: None,
        },
    )]).await
}

pub(super) struct Preparation(Operation);

/// Default changes and matching layout registrations keep their runtime
/// contract. An unrelated or absent manifest does not require probes for an
/// ordinary move; an invalid matching declaration is not an opt-out.
pub(super) async fn prepare(
    root: PathBuf,
    transitions: Vec<Transition>,
    directories: Vec<Transition>,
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
                    "the checkout-local path/layout contract is unreadable or invalid",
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
                        return Err("the applicable checkout-local default/layout probe contract is missing, ambiguous, or invalid");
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
        for directory in &directories {
            let to = directory.new.as_deref().expect("proved directory destination");
            let nested = directories.iter().any(|parent| {
                parent.old != directory.old && relocation_contains(parent, &directory.old, to)
            });
            if !nested && !contracts.iter().any(|spec| {
                relocation_contains(directory, &spec.from, &spec.to)
            }) {
                return Err("the proved directory relocation has no applicable checkout-local diagnostic contract");
            }
        }
        Ok(Preparation(Operation {
            root, references: transitions.into_iter().map(Reference::from).collect(),
            directories: directories.into_iter().map(Reference::from).collect(),
            contracts, preservation,
        }))
    }).await.ok_or("the checkout-local completion scope could not be prepared")?
}

pub(in crate::tools::handlers) struct Admission {
    id: Uuid,
    intent: Intent,
    state: Arc<State>,
}

fn patch_revision(action: &ApplyPatchAction) -> Hash {
    let mut digest = Sha256::new();
    digest.update(action.patch.len().to_le_bytes());
    digest.update(action.patch.as_bytes());
    digest.update(action.cwd.to_string().as_bytes());
    digest.finalize().into()
}

fn hash(text: Option<&str>) -> Option<Hash> {
    text.map(|text| Sha256::digest(text.as_bytes()).into())
}

fn endpoints(
    root: &Path, action: &ApplyPatchAction,
) -> Option<BTreeMap<String, Endpoint>> {
    let mut endpoints = BTreeMap::new();
    let mut keys = std::collections::BTreeSet::new();
    let mut insert = |path: &PathUri, before: Option<&str>, after: Option<&str>| {
        let relative = super::relative_path(root, path)?;
        if relative.len() > 2048 || !inventory::diagnostic_path(&relative)
            || !keys.insert(super::path_key(&relative)) || endpoints.len() == MAX_ENDPOINTS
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

pub(super) async fn register(
    session: &Session, turn: &TurnContext, action: &ApplyPatchAction,
    preparation: Option<Preparation>,
) -> io::Result<Option<Admission>> {
    if !managed(turn) || action.is_empty() {
        return Ok(None);
    }
    if turn.config.ephemeral || session.live_thread().is_none() {
        return Err(io::Error::other(
            "managed source publication requires a durable reconciliation journal; this session does not persist rollout evidence",
        ));
    }
    restore(session, turn).await;
    let state = turn.extension_data.get::<TurnLedger>()
        .ok_or_else(|| io::Error::other("managed-patch ledger unavailable"))?.0.clone();
    let (operation, endpoints) = preparation.and_then(|Preparation(operation)| {
        let endpoints = endpoints(&operation.root, action)?;
        Some((operation, endpoints))
    }).map_or((None, BTreeMap::new()), |(op, endpoints)| (Some(op), endpoints));
    let intent = Intent { revision: patch_revision(action), operation, endpoints };
    let id = Uuid::new_v4();
    {
        let _journal = state.journal.lock().await;
        {
            let pending = state.pending();
            if pending.history_error.is_some() || pending.entries.len() >= MAX_PENDING {
                return Err(io::Error::other("managed-patch evidence is unavailable or at its bound"));
            }
        }
        let record = Record::Begin { id, intent: Box::new(intent.clone()) };
        state.pending().apply(record.clone());
        if let Err(error) = persist(session, &record).await {
            // No mutation has been invoked, including when the write outcome
            // of the Begin row itself was uncertain.
            let no_effect = Record::NoEffect { id, revision: intent.revision };
            if persist(session, &no_effect).await.is_ok() {
                state.pending().apply(no_effect);
            }
            return Err(error);
        }
    }
    Ok(Some(Admission { id, intent, state }))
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
    pub(in crate::tools::handlers) async fn finish(
        self, session: &Session, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<Vec<String>> {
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
                            .and_then(|path| super::relative_path(&op.root, &path))
                            .zip(identity(entry.before).zip(identity(entry.after)))
                            .is_some_and(|(path, (before, after))| {
                                actual.insert(path, Endpoint { before, after }).is_none()
                            })
                }) && actual == self.intent.endpoints
            });
            if let Some(operation) = op.filter(|_| exact) {
                let operation = operation.clone();
                let endpoints = self.intent.endpoints.clone();
                let mut reconciliation_at_write = diagnostics.iter().take(16).cloned().collect::<Vec<_>>();
                match bounded(move || {
                    let mut endpoint_issues = Vec::new();
                    verify_endpoints(&operation.root, &endpoints, &mut endpoint_issues);
                    if !endpoint_issues.is_empty() {
                        return Err(endpoint_issues);
                    }
                    let digest = observe(&operation, false, &mut reconciliation_at_write);
                    reconciliation_at_write.truncate(24);
                    Ok((digest, reconciliation_at_write))
                }).await {
                    Some(Ok((inventory_revision, reconciliation_at_write))) => Record::Proof { id, proof: Proof {
                        revision, mutation_revision, inventory_revision, reconciliation_at_write,
                    }},
                    observation => Record::Unresolved {
                        id, revision, mutation_revision,
                        diagnostics: observation.and_then(Result::err).unwrap_or_else(|| vec![
                            "exact managed-patch postimages or inventory readback did not finish".into(),
                        ]),
                    },
                }
            } else {
                let mut diagnostics = diagnostics.iter().take(16).cloned().collect::<Vec<_>>();
                if !exact {
                    diagnostics.push(
                        "mutation did not have a complete native reconciliation receipt for the prepared endpoints".into(),
                    );
                }
                Record::Unresolved { id, revision, mutation_revision, diagnostics }
            }
        };
        let extra_diagnostics = match &record {
            Record::Unresolved { diagnostics, .. } => diagnostics.as_slice(),
            Record::Proof { proof, .. } => proof.reconciliation_at_write.as_slice(),
            _ => &[],
        };
        let additions = extra_diagnostics.iter()
            .filter(|note| !diagnostics.contains(note)).cloned().collect();
        let _journal = self.state.journal.lock().await;
        persist(session, &record).await?;
        self.state.pending().apply(record);
        Ok(additions)
    }
}

fn read_manifest(root: &Path) -> Option<Manifest> {
    let bytes = inventory::diagnostic_read(root, MANIFEST, MAX_CONTRACT_BYTES)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    (manifest.version == 1 && manifest.operations.len() <= MAX_CHANGES).then_some(manifest)
}

fn relocation_contains(directory: &Transition, from: &str, to: &str) -> bool {
    let Some(destination) = directory.new.as_deref() else { return false; };
    let Some(old_suffix) = inventory::strip_prefix(from, &directory.old) else { return false; };
    let Some(new_suffix) = inventory::strip_prefix(to, destination) else { return false; };
    super::path_key(&from[old_suffix..]) == super::path_key(&to[new_suffix..])
}

fn exact_contract<'a>(manifest: &'a Manifest, change: &Transition) -> Option<&'a Contract> {
    let to = change.new.as_deref()?;
    let mut matches = manifest.operations.iter().filter(|contract| {
        contract.from == change.old && contract.to == to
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
    argv.first().is_some_and(|program| {
        let program = Path::new(program);
        program.is_absolute() && program.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    }) && argv.len() <= 32 && argv.iter().map(String::len).sum::<usize>() <= 2048 && argv.iter().all(|arg| !arg.is_empty() && arg.len() <= 2048 && !arg.chars().any(char::is_control))
}

async fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::time::timeout(super::NATIVE_DEADLINE, async move {
        let permit = super::RECONCILIATION_SLOTS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        }).await.ok()
    }).await.ok().flatten()
}

pub(crate) fn is_pending(turn: &TurnContext) -> bool {
    turn.extension_data.get::<TurnLedger>().is_some_and(|state| {
        let pending = state.0.pending();
        pending.history_error.is_some() || !pending.entries.is_empty()
    })
}

/// Acquire current source and executable fingerprints, without starting the
/// registered program or granting its execution any special authority.
pub(crate) async fn begin_probe(
    turn: &TurnContext,
    cwd: &Path,
    command: &[String],
) -> Option<Probe> {
    if !can_read(turn) {
        return None;
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, matches) = {
        let pending = state.0.pending();
        let hits = pending.entries.iter().filter_map(|entry| {
            entry.proof.as_ref()?;
            Some((entry.id, entry.intent.operation.as_ref()?))
        }).flat_map(|(id, op)| {
            op.contracts.iter().enumerate().filter_map(move |(contract, spec)| {
                if op.root != cwd {
                    return None;
                }
                if command == spec.default.as_slice() {
                    Some((id, contract, false, op))
                } else if command == spec.explicit.as_slice() {
                    Some((id, contract, true, op))
                } else {
                    None
                }
            })
        });
        let matches: Vec<_> = hits.map(|(id, contract, explicit, operation)| {
            let spec = &operation.contracts[contract];
            let expected = if explicit { spec.override_path.clone() } else { spec.to.clone() };
            ((id, contract, explicit), expected, operation.clone())
        }).collect();
        (pending.version, matches)
    };
    let expected = matches.first()?.1.clone();
    // A move and a follow-up default edit may produce separate obligations
    // for one consumer. Credit the same output only to independently
    // reconciled obligations that expect exactly those bytes.
    if matches.iter().any(|(_, output, _)| output != &expected) {
        return None;
    }
    let observations = bounded(move || matches.into_iter().filter_map(|(key, _, operation)| {
        let mut issues = Vec::new();
        let revision = observe(&operation, true, &mut issues);
        issues.is_empty().then_some((key, revision))
    }).collect::<Vec<_>>()).await?;
    (!observations.is_empty()).then_some(Probe { version, expected, observations })
}

pub(crate) struct Probe {
    version: u64,
    expected: String,
    observations: Vec<((Uuid, usize, bool), Hash)>,
}

impl Probe {
    pub(crate) fn settle(self, turn: &TurnContext, response: &ExecCommandToolOutput) {
        if !response.process_exited || response.process_id.is_some()
            || response.exit_code != Some(0) || response.sandbox_denied || response.error.is_some()
        {
            return;
        }
        let Some(output) = response.process_output.as_ref()
            .filter(|output| output.output_closed && output.streams_are_exact)
        else { return; };
        let expected = self.expected.as_bytes();
        if !output.stderr.is_empty()
            || ![Some(output.stdout.as_slice()), output.stdout.strip_suffix(b"\r\n"), output.stdout.strip_suffix(b"\n")]
                .into_iter().any(|line| line == Some(expected))
        {
            return;
        }
        if let Some(state) = turn.extension_data.get::<TurnLedger>() {
            let mut pending = state.0.pending();
            if pending.version == self.version {
                pending.observed.extend(self.observations);
            }
        }
    }
}

fn can_read(turn: &TurnContext) -> bool {
    turn.file_system_sandbox_policy().has_full_disk_read_access()
        && !matches!(turn.permission_profile(), codex_protocol::models::PermissionProfile::External { .. })
}

fn observe(operation: &Operation, runtime: bool, issues: &mut Vec<String>) -> Hash {
    let root = &operation.root;
    let transitions: Vec<_> = operation.references.iter().cloned().map(Transition::from).collect();
    let directories: Vec<_> = operation.directories.iter().cloned().map(Transition::from).collect();
    let scan = inventory::scan(root, &transitions, &BTreeMap::new(), &directories);
    issues.extend(scan.diagnostics.iter().cloned());
    issues.extend(scan.edits.iter().take(12).map(|edit| {
        format!("{:?}: a live reference still needs reconciliation", edit.path)
    }));
    for change in transitions.iter().chain(&directories) {
        if change.kind == Kind::Path && change.new.is_some()
            && !inventory::path_transition_current(root, change)
        {
            issues.push(format!("path endpoints are not reconciled for {:?} -> {:?}", change.old, change.new));
        }
    }
    let mut digest = Sha256::new();
    digest.update(scan.diagnostic_fingerprint());
    for (path, expected) in &operation.preservation {
        if inventory::diagnostic_hash(root, path).as_ref() != Some(expected) {
            issues.push(format!("{path:?}: registered existing data changed or could not be read"));
        }
        digest.update(expected);
    }
    let manifest = if operation.contracts.is_empty() { None } else { read_manifest(root) };
    for contract in &operation.contracts {
        if !manifest.as_ref().is_some_and(|manifest| {
            manifest.operations.iter().filter(|spec| spec.from == contract.from
                && spec.to == contract.to).eq(std::iter::once(contract))
        }) {
            issues.push("the registered diagnostic contract changed after the layout operation".into());
        }
        if !runtime { continue; }
        let program = Path::new(&contract.default[0]);
        let Some(hash) = inventory::diagnostic_program_hash(program) else {
            issues.push(format!("cannot authenticate the diagnostic executable {program:?}"));
            continue;
        };
        digest.update(hash);
    }
    digest.finalize().into()
}

fn exact_absence(root: &Path, path: &str) -> bool {
    // A missing descendant is evidence only if all inspected ancestors were
    // ordinary local directories. Never treat a reparse/error as absence.
    if !inventory::diagnostic_path(path) {
        return false;
    }
    let mut current = root.to_path_buf();
    let parts = path.split('/').collect::<Vec<_>>();
    for (index, part) in std::iter::once("").chain(parts.iter().copied()).enumerate() {
        if !part.is_empty() {
            current.push(part);
        }
        match std::fs::symlink_metadata(&current) {
            Err(error) if index != 0 && error.kind() == io::ErrorKind::NotFound => return true,
            Ok(metadata) if index != parts.len() && metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && !is_windows_reparse(&metadata) => {}
            _ => return false,
        }
    }
    false
}

fn is_windows_reparse(_metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        _metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    false
}

fn verify_endpoint(root: &Path, path: &str, expected: Option<Hash>) -> bool {
    match expected {
        Some(expected) => inventory::diagnostic_hash(root, path) == Some(expected),
        None => exact_absence(root, path),
    }
}

fn verify_endpoints(root: &Path, endpoints: &BTreeMap<String, Endpoint>, issues: &mut Vec<String>) {
    for (path, endpoint) in endpoints {
        if !verify_endpoint(root, path, endpoint.after) {
            issues.push(format!("{path:?}: current bytes or absence do not match the native patch postimage"));
        }
    }
}

fn current(
    entries: Vec<Entry>, observed: BTreeMap<(Uuid, usize, bool), Hash>,
) -> Result<(BTreeMap<Uuid, Hash>, Hash), Vec<String>> {
    let mut proofs = BTreeMap::new();
    let mut latest = BTreeMap::new();
    let mut issues = Vec::new();
    let mut digest = Sha256::new();
    for entry in entries {
        let (Some(proof), Some(op)) = (&entry.proof, entry.intent.operation) else {
            issues.push(format!("managed patch {} has no exact reconciliation proof", entry.id));
            issues.extend(entry.diagnostics);
            continue;
        };
        let Some(proof_hash) = proof_identity(proof) else {
            issues.push("managed-patch proof could not be bound to its exact revision".into());
            continue;
        };
        proofs.insert(entry.id, proof_hash);
        digest.update(proof_hash);
        let before = issues.len();
        let revision = observe(&op, true, &mut issues);
        digest.update(revision);
        let reconciled = issues.len() == before;
        for (index, spec) in op.contracts.iter().enumerate() {
            for (explicit, argv) in [(false, &spec.default), (true, &spec.explicit)] {
                let accepted = observed.get(&(entry.id, index, explicit)).copied();
                if !reconciled || accepted != Some(revision) {
                    let branch = if explicit { "explicit override" } else { "default" };
                    issues.push(format!("{branch} diagnostic not verified in {:?}: {argv:?}", op.root));
                }
            }
        }
        // A later verified write can replace an earlier postimage only if
        // its mutation-owner preimage agrees, not merely the path spelling.
        for (path, endpoint) in entry.intent.endpoints {
            let key = (op.root.clone(), super::path_key(&path));
            if let Some((_, prior)) = latest.insert(key, (path.clone(), endpoint.after))
                && prior != endpoint.before
            {
                issues.push(format!("{path:?}: a later patch did not consume the preceding proved postimage"));
            }
        }
    }
    for ((root, _), (path, expected)) in latest {
        if !verify_endpoint(&root, &path, expected) {
            issues.push(format!("{path:?}: current bytes or absence do not match the latest proved postimage"));
        }
    }
    if issues.is_empty() {
        Ok((proofs, digest.finalize().into()))
    } else {
        issues.truncate(24);
        Err(issues)
    }
}

/// Early check for bounded recovery. Do not retire obligations here: steering,
/// answer repair and effectful hooks may still intervene before publication.
pub(crate) async fn completion_diagnostic(session: &Session, turn: &TurnContext) -> Option<String> {
    check_completion(session, turn, false).await
}

/// Final producer-side checkpoint, after any effectful completion hooks and
/// immediately before the success candidate is eligible for publication.
pub(crate) async fn settle_completion(session: &Session, turn: &TurnContext) -> Option<String> {
    check_completion(session, turn, true).await
}

async fn check_completion(session: &Session, turn: &TurnContext, close: bool) -> Option<String> {
    restore(session, turn).await;
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, entries, observed) = {
        let pending = state.0.pending();
        if let Some(error) = &pending.history_error {
            return Some(error.clone());
        }
        if pending.entries.is_empty() {
            return None;
        }
        if !can_read(turn) {
            return Some("the selected policy does not admit current managed-patch reconciliation".into());
        }
        (pending.version, pending.entries.clone(), pending.observed.clone())
    };
    let result = bounded(move || current(entries, observed)).await;
    let _journal = state.0.journal.lock().await;
    if state.0.pending().version != version {
        return Some("a managed patch changed during completion verification".into());
    }
    match result {
        Some(Ok((proofs, current_revision))) if close => {
            let record = Record::Closed { proofs, current_revision };
            if let Err(error) = persist(session, &record).await {
                tracing::warn!(%error, "managed-patch closure could not be persisted");
                return Some("managed-patch closure could not be persisted".into());
            }
            state.0.pending().apply(record);
            None
        }
        Some(Ok(_)) => None,
        Some(Err(issues)) => Some(issues.join("\n- ")),
        None => Some("mandatory managed-patch reconciliation did not finish within its native bound".into()),
    }
}
