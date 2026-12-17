//! Completion obligations for exact native patch mutations.
//!
//! The patch owner journals admission before it can publish any filesystem
//! change. An exact empty native delta is no effect; a successful command,
//! model-facing note, or incomplete delta is not reconciliation proof. A
//! settled proof covers only recorded endpoint bytes and the operation-local
//! static scope recognized by the inventory, never external/dynamic consumers.
//! A missing required preparation blocks publication. Once a mutation is
//! receipted in native custody, readback can be retried against that same
//! receipt; matching bytes alone cannot prove an unreceipted mutation.
//! Interrupted or uncertain mutations retain their obligations. Final
//! reconciliation follows authenticated endpoint chains over successive moves
//! or removals, and checks supported relative locators of moved consumers from
//! their new directory. Current readback, plus any applicable runtime proof,
//! is required before completion can publish the candidate response. Drift
//! from another writer, replacement-less symbol spellings, and Rust consumers
//! without a current native receipt are already reported or cannot be
//! discharged through the model's tools; they do not hold completion open.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
use super::rust_cargo_proof;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;

#[path = "recovery.rs"]
mod recovery;
#[path = "rust_restoration.rs"]
mod rust_restoration;

/// Checkout-root diagnostic contract supplied by the consuming project before
/// the layout operation. It declares observations, not an opt-in, command
/// authorization, or permission to migrate data. See `Manifest` for the shape.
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

impl Contract {
    fn branches(&self) -> [(&[String], &str); 2] {
        [(&self.default, &self.to), (&self.explicit, &self.override_path)]
    }
}

/// Register a version-1 operation with exact checkout-relative transition
/// endpoints. Use the actual executable reaching the project's resolver,
/// not a command that echoes expected output. For example:
///
/// ```json
/// {
///   "version": 1,
///   "operations": [{
///     "from": "state/legacy",
///     "to": "state/current",
///     "default": ["C:/example/tool.exe", "resolve-state"],
///     "explicit": ["C:/example/tool.exe", "resolve-state", "--location", "private-state"],
///     "override_path": "private-state",
///     "preserve": ["state/legacy/records.json", "private-state/records.json"]
///   }]
/// }
/// ```
///
/// Use a read-only resolver with no mutable external dependencies. The default
/// argv must not supply the override; the explicit argv must pass it as a
/// separate argument. The bounded, ordinary checkout-relative `preserve` files
/// must remain byte-identical. This does not infer computed defaults, prove
/// unowned changes, or certify data or consumers outside the checkout.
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
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    rust_consumers: BTreeSet<String>,
    /// Package ownership is bound before publication. Legacy records used the
    /// checkout root and keep their original encoding and interpretation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    rust_consumer_workspaces: BTreeMap<PathBuf, BTreeSet<String>>,
}

impl Operation {
    fn rust_consumer_groups(&self) -> BTreeMap<PathBuf, BTreeSet<String>> {
        let mut groups = self.rust_consumer_workspaces.clone();
        if !self.rust_consumers.is_empty() {
            groups.entry(self.root.clone()).or_default().extend(self.rust_consumers.iter().cloned());
        }
        groups
    }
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
    #[serde(default)]
    durable_custody: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Proof {
    revision: Hash,
    mutation_revision: Hash,
    // Older records include an at-write readback. A new proof identifies
    // only the exact native mutation; current readback is required to close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inventory_revision: Option<Hash>,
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

struct State {
    loaded: tokio::sync::OnceCell<()>,
    publication: tokio::sync::Semaphore,
    journal: Mutex<Vec<QueuedReceipt>>,
    pending: Mutex<Pending>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            loaded: Default::default(),
            publication: tokio::sync::Semaphore::new(1),
            journal: Default::default(),
            pending: Default::default(),
        }
    }
}

// Return unflushed receipts on error or cancellation before the next
// publication takes custody. No data lock spans a storage operation.
struct Publication<'a> {
    state: &'a State,
    queued: Vec<QueuedReceipt>,
    _turn: tokio::sync::SemaphorePermit<'a>,
}

impl State {
    async fn publication(&self) -> Publication<'_> {
        let Ok(turn) = self.publication.acquire().await else {
            unreachable!("journal publication never closes");
        };
        let mut journal = self.journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Publication { state: self, queued: std::mem::take(&mut *journal), _turn: turn }
    }
}

impl Drop for Publication<'_> {
    fn drop(&mut self) {
        let mut journal = self.state.journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *journal = std::mem::take(&mut self.queued);
    }
}

#[derive(Default)]
struct Pending {
    version: u64,
    entries: Vec<Entry>,
    history_error: Option<String>,
    observed: BTreeMap<(Uuid, usize, bool), Hash>,
    // A completed compile is intentionally ephemeral until native turn
    // completion commits. After restart, recheck the durable outstanding
    // patch with a fresh invocation rather than trusting historical output.
    cargo: BTreeMap<PathBuf, (BTreeSet<String>, Arc<rust_cargo_proof::Snapshot>)>,
}

impl State {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Pending {
    fn check_probe_compatibility(&self, operation: &Operation) -> io::Result<()> {
        let mut incoming = BTreeMap::new();
        for (argv, expected) in operation.contracts.iter().flat_map(Contract::branches) {
            if let Some(prior) = incoming.insert(argv, expected)
                && prior != expected
            {
                return Err(io::Error::other(format!(
                    "layout probe {argv:?} expects both {prior:?} and {expected:?}; register distinct argv for the two observations",
                )));
            }
        }
        if incoming.is_empty() { return Ok(()); }
        for (argv, prior) in self.entries.iter()
            .filter_map(|entry| entry.intent.operation.as_ref())
            .filter(|prior| prior.root == operation.root)
            .flat_map(|prior| prior.contracts.iter().flat_map(Contract::branches))
        {
            if let Some(&expected) = incoming.get(argv)
                && prior != expected
            {
                return Err(io::Error::other(format!(
                    "layout probe {argv:?} expects {prior:?} for a pending operation but {expected:?} for this operation; complete the earlier operation before submitting this patch, or register a distinct diagnostic argv for the new operation",
                )));
            }
        }
        Ok(())
    }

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
                self.cargo.retain(|root, _| {
                    self.entries.iter().filter_map(|entry| entry.intent.operation.as_ref())
                        .any(|op| op.rust_consumer_workspaces.contains_key(root)
                            || (&op.root == root && !op.rust_consumers.is_empty()))
                });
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
    if let Err(error) = restore_result(session, turn).await {
        tracing::warn!(%error, "could not load managed-patch evidence");
    }
}

async fn restore_result(session: &Session, turn: &TurnContext) -> io::Result<()> {
    if !managed(turn) { return Ok(()); }
    let state = session.session_extension_data().get_or_init(State::default);
    turn.extension_data.get_or_init(|| TurnLedger(Arc::clone(&state)));
    state.loaded.get_or_try_init(|| async {
        let thread = session.live_thread();
        // A transient persist/load error does not initialize the cell or
        // publish partial state. Once read, a malformed row remains blocking.
        let _journal = state.publication().await;
        thread.persist().await.map_err(io::Error::other)?;
        let history = thread.load_history(false).await.map_err(io::Error::other)?;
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
        Ok::<(), io::Error>(())
    }).await?;
    let mut journal = state.publication().await;
    flush_receipts(session, &state, &mut journal.queued).await?;
    recover_custody(session, turn, &state, &mut journal.queued).await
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

struct QueuedReceipt {
    record: Record,
    custody: Option<recovery::Custody>,
    custody_synced: bool,
}

async fn publish_custody(custody: recovery::Custody, record: Record) -> io::Result<()> {
    tokio::task::spawn_blocking(move || custody.publish(record))
        .await.map_err(io::Error::other)?
}

// Caller holds the journal lock. A failed flush may already have been
// durable; retry only the same receipt, never the native mutation.
async fn flush_receipts(session: &Session, state: &State, queued: &mut Vec<QueuedReceipt>) -> io::Result<()> {
    while let Some(receipt) = queued.first_mut() {
        if !receipt.custody_synced && let Some(custody) = &receipt.custody {
            publish_custody(custody.clone(), receipt.record.clone()).await?;
            receipt.custody_synced = true;
        }
        persist(session, &receipt.record).await?;
        let receipt = queued.remove(0);
        state.pending().apply(receipt.record.clone());
        if let Some(custody) = receipt.custody {
            let record = receipt.record;
            if let Err(error) = tokio::task::spawn_blocking(move || custody.retire(record))
                .await.map_err(io::Error::other).and_then(|result| result)
            {
                tracing::warn!(%error, "could not retire projected managed-patch custody");
            }
        }
    }
    Ok(())
}

async fn recover_custody(
    session: &Session, turn: &TurnContext, state: &State, queued: &mut Vec<QueuedReceipt>,
) -> io::Result<()> {
    let candidates = {
        let pending = state.pending();
        if pending.history_error.is_some() { return Ok(()); }
        pending.entries.iter().filter(|entry| {
            entry.intent.durable_custody && entry.proof.is_none() && entry.diagnostics.is_empty()
        }).map(|entry| recovery::Custody::new(
            &turn.config.codex_home, session.thread_id.to_string(), entry.id, &entry.intent,
        ).map(|custody| (entry.id, custody))).collect::<io::Result<Vec<_>>>()?
    };
    if candidates.is_empty() { return Ok(()); }
    let (receipts, recovery_error) = tokio::task::spawn_blocking(move || {
        let mut receipts = Vec::new();
        let mut recovery_error = None;
        for (id, custody) in candidates {
            match custody.load() {
                Ok(Some(record)) => receipts.push(QueuedReceipt {
                    record, custody: Some(custody), custody_synced: true,
                }),
                Ok(None) => {},  // A live owner or a crash before receipt publication.
                Err(cause) => {
                    recovery_error.get_or_insert_with(|| io::Error::new(cause.kind(), format!("managed patch {id}: {cause}")));
                }
            }
        }
        (receipts, recovery_error)
    }).await.map_err(io::Error::other)?;
    queued.extend(receipts);
    flush_receipts(session, state, queued).await?;
    recovery_error.map_or(Ok(()), Err)
}

pub(super) struct Preparation(Operation);

/// A supported default change or proved outer directory relocation requires
/// a matching contract. The latter may use a proven moved consumer file under
/// that directory as its operation. A standalone file move without an
/// applicable contract still gets static reconciliation, not invented probes.
/// Missing required or invalid matching declarations are not opt-outs.
pub(super) async fn prepare(
    root: PathBuf,
    transitions: Vec<Transition>,
    directories: Vec<Transition>,
    rust_consumers: BTreeSet<String>,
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
                    "the checkout-local path/layout contract is unreadable or invalid; provide readable version-1 JSON in .codex/path-layout-diagnostics.json",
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
                        return Err("the applicable checkout-local default/layout probe contract is missing, ambiguous, or invalid; register exactly one matching from/to operation in .codex/path-layout-diagnostics.json with distinct default and explicit argv for the same executable");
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
                return Err("the proved directory relocation has no applicable checkout-local diagnostic contract; register the outer relocation or a proved consumer move within it in .codex/path-layout-diagnostics.json");
            }
        }
        let mut rust_consumer_workspaces = BTreeMap::<PathBuf, BTreeSet<String>>::new();
        for path in rust_consumers {
            let workspace = rust_cargo_proof::project_root(&root, &path)
                .ok_or("the Cargo workspace owning an affected Rust interface changed")?;
            let endpoint = root.join(path);
            let path = endpoint.strip_prefix(&workspace)
                .ok().and_then(|path| path.to_str().map(|path| path.replace('\\', "/")))
                .ok_or("the Rust consumer input is outside its Cargo workspace")?;
            rust_consumer_workspaces.entry(workspace).or_default().insert(path);
        }
        Ok(Preparation(Operation {
            root, references: transitions.into_iter().map(Reference::from).collect(),
            directories: directories.into_iter().map(Reference::from).collect(),
            contracts, preservation, rust_consumers: BTreeSet::new(), rust_consumer_workspaces,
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

fn hash(text: Option<&str>) -> Option<Hash> {
    text.map(|text| Sha256::digest(text.as_bytes()).into())
}

fn endpoints(
    root: &Path, action: &ApplyPatchAction,
) -> Option<BTreeMap<String, Endpoint>> {
    let mut endpoints = BTreeMap::new();
    let mut keys = std::collections::BTreeSet::new();
    let case = inventory::CaseKeys::new(root);
    let image_limit = if super::transitions::large_js_in_place(root, action) {
        inventory::LARGE_JS_IMAGE_LIMIT
    } else {
        inventory::PER_FILE_LIMIT
    };
    let mut insert = |path: &PathUri, before: Option<&str>, after: Option<&str>| {
        let relative = super::relative_path(root, path)?;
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

pub(super) async fn register(
    session: &Session, turn: &TurnContext, action: &ApplyPatchAction,
    preparation: Option<Preparation>,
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
    let endpoints = endpoints(&operation.root, action).ok_or_else(|| {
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
        revision: patch_revision(action), operation: Some(operation), endpoints, durable_custody: true,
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
                tracing::warn!(%error, "could not persist no-effect managed-patch settlement");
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
    fn terminal_record(
        &self, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<Record> {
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
            if exact {
                Record::Proof { id, proof: Proof {
                    revision, mutation_revision, inventory_revision: None,
                    reconciliation_at_write: diagnostics.iter().take(16).cloned().collect(),
                }}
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
        Ok(record)
    }

    /// Seal a definitive native result at the producer boundary, before the
    /// orchestrator publishes tool output or starts any follow-up action. An
    /// exact no-effect failure can still be retried, so leave that receipt to
    /// the outer operation after the final attempt has settled.
    pub(crate) async fn checkpoint_native(
        &self, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<()> {
        if !applied && delta.is_empty() && delta.is_exact() {
            return Ok(());
        }
        let record = self.terminal_record(delta, applied, diagnostics)?;
        publish_custody(self.custody.clone(), record).await
    }

    pub(in crate::tools::handlers) async fn finish(
        self, session: &Session, delta: &AppliedPatchDelta, applied: bool, diagnostics: &[String],
    ) -> io::Result<Vec<String>> {
        let record = self.terminal_record(delta, applied, diagnostics)?;
        // Seal the terminal result in native owner custody first, independently
        // of rollout projection and before any deadline-bounded readback.
        // A Begin without either exact record remains unknown.
        let proved = matches!(&record, Record::Proof { .. });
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
            let endpoints = self.intent.endpoints;
            let observation = bounded(move || {
                let mut issues = Vec::new();
                verify_endpoints(&operation.root, &endpoints, &mut issues);
                if issues.is_empty() {
                    observe(&operation, false, &mut issues);
                }
                issues.truncate(24);
                issues
            }).await;
            additions.extend(observation.unwrap_or_else(|| vec![
                "exact managed-patch postimages or inventory readback did not finish; completion will recheck the native receipt".into(),
            ]).into_iter().filter(|note| !diagnostics.contains(note)));
        }
        Ok(additions)
    }
}

fn read_manifest(root: &Path) -> Option<Manifest> {
    let bytes = inventory::diagnostic_read(root, MANIFEST, MAX_CONTRACT_BYTES)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    (manifest.version == 1 && manifest.operations.len() <= MAX_CHANGES).then_some(manifest)
}

fn relocation_contains(directory: &Transition, from: &str, to: &str, case: &inventory::CaseKeys<'_>) -> bool {
    let Some(destination) = directory.new.as_deref() else { return false; };
    let Some(old_suffix) = case.strip_prefix(from, &directory.old) else { return false; };
    let Some(new_suffix) = case.strip_prefix(to, destination) else { return false; };
    from[old_suffix..] == to[new_suffix..]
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

/// Acquire current source and executable fingerprints, without starting the
/// registered program or granting its execution any special authority.
/// A branch must be a synchronous direct native exec (also via Code Mode
/// `program`/`args`) in the selected checkout root, not a shell wrapper,
/// build, search, model assertion, or historical command. `Probe::settle` checks
/// complete exact streams, exit zero, empty stderr, and one stdout line equal
/// to the resolved path. Both default and explicit evidence must remain current.
pub(crate) async fn begin_probe(
    turn: &TurnContext,
    cwd: &Path,
    command: &[String],
) -> Option<Probe> {
    if !can_read(turn) {
        return None;
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, matches, entries) = {
        let pending = state.0.pending();
        let hits = pending.entries.iter().enumerate().filter_map(|(index, entry)| {
            entry.proof.as_ref()?;
            Some((index, entry.id, entry.intent.operation.as_ref()?))
        }).flat_map(|(index, id, op)| {
            op.contracts.iter().enumerate().filter_map(move |(contract, spec)| {
                if op.root != cwd {
                    return None;
                }
                spec.branches().into_iter().enumerate()
                    .find(|(_, (argv, _))| command == *argv)
                    .map(|(branch, (_, expected))| ((id, contract, branch == 1), expected.to_owned(), index))
            })
        });
        let matches: Vec<_> = hits.collect();
        // Ordinary commands cannot contribute a layout receipt. Avoid copying
        // all pending intents and endpoints under the ledger lock for them.
        if matches.is_empty() {
            return None;
        }
        (pending.version, matches, pending.entries.clone())
    };
    let expected = matches.first()?.1.clone();
    // A move and a follow-up default edit may produce separate obligations
    // for one consumer. Credit the same output only to independently
    // reconciled obligations that expect exactly those bytes.
    if matches.iter().any(|(_, output, _)| output != &expected) {
        return None;
    }
    let observations = bounded(move || matches.into_iter().filter_map(|(key, _, index)| {
        let operation = composed_operation(&entries, index)?;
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

/// Bind to the original native launch, before Cargo can consume source inputs.
pub(crate) async fn begin_cargo_probe(
    turn: &TurnContext,
    cwd: &Path,
    command: &[String],
    environment: &HashMap<String, String>,
) -> Option<CargoProbe> {
    if !can_read(turn) || command.get(1).is_none_or(|part| part != "check") {
        return None;
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, affected) = {
        let pending = state.0.pending();
        let affected = pending.entries.iter()
            .filter(|entry| entry.proof.is_some())
            .filter_map(|entry| entry.intent.operation.as_ref())
            .flat_map(|op| op.rust_consumer_groups().remove(cwd).into_iter().flatten())
            .collect::<BTreeSet<_>>();
        (pending.version, affected)
    };
    if affected.is_empty() {
        return None;
    }
    let root = cwd.to_path_buf();
    let workspace = root.clone();
    let command = command.to_vec();
    let cargo = PathBuf::from(command.first()?);
    let environment = environment.clone();
    let (affected, snapshot, source_lease) = bounded(move || {
        let (snapshot, source_lease) =
            rust_cargo_proof::capture(&workspace, &command, &environment, &affected)?;
        Some((affected, snapshot, source_lease))
    }).await??;
    Some(CargoProbe { version, root, cargo, affected, snapshot, source_lease })
}

#[derive(Debug)]
pub(crate) struct CargoProbe {
    version: u64,
    root: PathBuf,
    cargo: PathBuf,
    affected: BTreeSet<String>,
    snapshot: rust_cargo_proof::Snapshot,
    source_lease: rust_cargo_proof::SourceLease,
}

impl CargoProbe {
    pub(crate) async fn settle(
        self,
        turn: &TurnContext,
        launch: Option<codex_utils_pty::process_observation::ProcessStartSnapshot>,
        output: Arc<crate::unified_exec::ProcessOutputSnapshot>,
    ) {
        let Some(launch) = launch else { return; };
        if launch.requested_root_starts_observed != 1 || launch.dropped_details != 0
            || !output.output_closed || !output.streams_are_exact
        {
            return;
        }
        let Some(image) = launch.roots.iter()
            .find(|start| start.role == codex_utils_pty::process_observation::ProcessRole::RequestedRoot)
            .filter(|start| start.os_pid.is_some())
            .and_then(|start| start.resolved_executable.as_ref())
        else { return; };
        let image = PathBuf::from(image);
        let Self { version, root, cargo, affected, snapshot, source_lease } = self;
        let snapshot = bounded(move || {
            let _source_lease = source_lease;
            let actual = std::fs::canonicalize(image).ok()?;
            if std::fs::canonicalize(cargo).ok()? != actual
                || !snapshot.accept(&output.stdout) || !snapshot.is_current()
            {
                return None;
            }
            Some(Arc::new(snapshot))
        }).await.flatten();
        if let (Some(state), Some(snapshot)) = (turn.extension_data.get::<TurnLedger>(), snapshot) {
            let mut pending = state.0.pending();
            if pending.version == version {
                pending.cargo.insert(root, (affected, snapshot));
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
    // A changed or removed declaration with no replacement yields only lexical
    // spellings of its name. The patch result already reports them; they are
    // evidence, not references any edit could reconcile.
    let transitions: Vec<_> = operation.references.iter()
        .filter(|reference| !matches!(reference.kind, ReferenceKind::Symbol) || reference.new.is_some())
        .cloned().map(Transition::from).collect();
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
        Some(expected) => inventory::endpoint_hash(root, path) == Some(expected),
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

fn endpoint_by_key<'a>(
    endpoints: &'a BTreeMap<String, Endpoint>, case: &inventory::CaseKeys<'_>, key: &str,
) -> Option<&'a Endpoint> {
    let mut matches = endpoints.iter().filter(|(path, _)| case.path(path) == key);
    let result = matches.next()?.1;
    matches.next().is_none().then_some(result)
}

/// Follow only an authenticated successor that consumed this file. Keep
/// independent layout/probe contracts and the original spelling being checked.
fn composed_operation(entries: &[Entry], index: usize) -> Option<Operation> {
    let entry = entries.get(index)?;
    let mut operation = entry.intent.operation.clone()?;
    let case = inventory::CaseKeys::new(&operation.root);
    for change in &mut operation.references {
        let ReferenceKind::Path = change.kind else { continue; };
        let Some(initial) = &change.new else { continue; };
        let Some(mut hash) = endpoint_by_key(&entry.intent.endpoints, &case, &case.path(initial))
            .and_then(|endpoint| endpoint.after)
        else { continue; };
        let mut path = initial.clone();
        for later in &entries[index + 1..] {
            let Some(related) = later.intent.operation.as_ref().filter(|op| op.root == operation.root)
            else { continue; };
            let key = case.path(&path);
            let Some(endpoint) = endpoint_by_key(&later.intent.endpoints, &case, &key)
            else { continue; };
            if later.proof.is_none() || endpoint.before != Some(hash) {
                // The final ledger still reports gaps and mismatched preimages.
                break;
            }
            if let Some(after) = endpoint.after {
                hash = after;
                continue;
            }
            let mut successors = related.references.iter().filter(|next| {
                matches!(next.kind, ReferenceKind::Path) && case.path(&next.old) == key
            });
            let Some(successor) = successors.next().filter(|_| successors.next().is_none())
            else { break; };
            let Some(destination) = &successor.new else {
                change.new = None;
                break;
            };
            let Some(after) = endpoint_by_key(&later.intent.endpoints, &case, &case.path(destination))
                .and_then(|target| target.after)
            else { break; };
            path.clone_from(destination);
            change.new = Some(path.clone());
            hash = after;
        }
    }
    operation.references.retain(|change| {
        !matches!(change.kind, ReferenceKind::Path)
            || change.new.as_deref() != Some(change.old.as_str())
    });
    Some(operation)
}

fn current(
    entries: Vec<Entry>, observed: BTreeMap<(Uuid, usize, bool), Hash>,
    cargo: BTreeMap<PathBuf, (BTreeSet<String>, Arc<rust_cargo_proof::Snapshot>)>,
    restoration: rust_restoration::Baselines,
) -> Result<(BTreeMap<Uuid, Hash>, Hash), Vec<String>> {
    let mut proofs = BTreeMap::new();
    let mut latest = BTreeMap::new();
    let mut issues = Vec::new();
    let mut digest = Sha256::new();
    let mut case_by_root = BTreeMap::new();
    let mut cargo_by_root = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let (Some(proof), Some(mut op)) = (&entry.proof, composed_operation(&entries, index)) else {
            issues.push(format!("managed patch {} has no exact reconciliation proof", entry.id));
            if entry.intent.durable_custody && entry.diagnostics.is_empty() {
                issues.push("the original mutation receipt is not available; do not replay the patch".into());
            }
            issues.extend(entry.diagnostics.iter().cloned());
            continue;
        };
        let Some(proof_hash) = proof_identity(proof) else {
            issues.push("managed-patch proof could not be bound to its exact revision".into());
            continue;
        };
        proofs.insert(entry.id, proof_hash);
        digest.update(proof_hash);
        if let Some(proof) = restoration.verify(entry.id) {
            // Only a fully authenticated net restoration reaches this path.
            // The historical rows and normal endpoint verification stay intact.
            digest.update(proof);
            op.references.clear();
            op.rust_consumers.clear();
            op.rust_consumer_workspaces.clear();
        }
        // The patch result already reported these consumers as not validated.
        // A current native receipt still binds them, but the qualifying check
        // cannot be discovered through the model's tools and rejects ordinary
        // hosts (a configured CARGO_HOME, a cached artifact). A missing receipt
        // must not withhold every later answer.
        for (workspace, consumers) in op.rust_consumer_groups() {
            let current = cargo_by_root.entry(workspace.clone()).or_insert_with(|| {
                cargo.get(&workspace).filter(|(_, proof)| proof.is_current())
            });
            if let Some((affected, receipt)) = current
                && consumers.is_subset(affected)
            {
                digest.update(receipt.fingerprint());
            } else {
                tracing::debug!(?workspace, "Rust consumers are not verified against current inputs");
            }
        }
        let before = issues.len();
        let revision = observe(&op, true, &mut issues);
        digest.update(revision);
        let reconciled = issues.len() == before;
        for (index, spec) in op.contracts.iter().enumerate() {
            for (branch, (argv, path)) in spec.branches().into_iter().enumerate() {
                let explicit = branch == 1;
                let accepted = observed.get(&(entry.id, index, explicit)).copied();
                if !reconciled || accepted != Some(revision) {
                    let branch = if explicit { "explicit override" } else { "default" };
                    issues.push(format!(
                        "{branch} diagnostic not verified in {:?}: {argv:?}; run this argv directly and synchronously from that checkout root; require exit 0, complete streams, empty stderr, and stdout containing only {path:?}",
                        op.root,
                    ));
                }
            }
        }
        // A later verified write can replace an earlier postimage only if
        // its mutation-owner preimage agrees, not merely the path spelling.
        let root = &entry.intent.operation.as_ref().unwrap_or_else(|| unreachable!("composed operation carries root")).root;
        let case = case_by_root.entry(root).or_insert_with(|| inventory::CaseKeys::new(root));
        for (path, endpoint) in &entry.intent.endpoints {
            let key = (root, case.path(path));
            if let Some((_, prior)) = latest.insert(key, (path, endpoint.after))
                && prior != endpoint.before
            {
                // Another writer (Cargo, a formatter, another agent or the
                // user) changed the file between managed patches. No allowed
                // action can restore custody, so report it without blocking.
                tracing::debug!(?path, "a later patch did not consume the preceding proved postimage");
            }
        }
    }
    for ((root, _), (path, expected)) in latest {
        if !verify_endpoint(root, path, expected) {
            // As above: obligations are observed against current bytes; drift
            // after the last managed patch is not a reconcilable debt.
            tracing::debug!(?path, "current bytes or absence do not match the latest proved postimage");
        }
    }
    if issues.is_empty() {
        Ok((proofs, digest.finalize().into()))
    } else {
        issues.truncate(24);
        Err(issues)
    }
}

/// Final producer-side checkpoint, after any effectful completion hooks and
/// immediately before the success candidate is eligible for publication.
pub(crate) async fn settle_completion(session: &Session, turn: &TurnContext) -> Option<String> {
    check_completion(session, turn, true).await
}

async fn check_completion(session: &Session, turn: &TurnContext, close: bool) -> Option<String> {
    if let Err(error) = restore_result(session, turn).await {
        tracing::warn!(%error, "could not load managed-patch evidence");
        return Some(format!("durable managed-patch evidence could not be recovered: {error}"));
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, entries, observed, cargo) = {
        let mut journal = state.0.publication().await;
        if let Err(error) = flush_receipts(session, &state.0, &mut journal.queued).await {
            tracing::warn!(%error, "could not retry managed-patch evidence persistence");
            return Some("queued managed-patch receipt could not be persisted; retry after storage is available".into());
        }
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
        (pending.version, pending.entries.clone(), pending.observed.clone(), pending.cargo.clone())
    };
    let (entries, plans) = match bounded(move || {
        let plans = rust_restoration::plans(&entries);
        (entries, plans)
    }).await {
        Some(inputs) => inputs,
        None => return Some("mandatory restoration analysis did not finish within its native bound".into()),
    };
    let restoration = rust_restoration::capture(plans).await;
    let result = bounded(move || current(entries, observed, cargo, restoration)).await;
    let _journal = state.0.publication().await;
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
