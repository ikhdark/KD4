//! Completion obligations for exact native patch mutations.
//!
//! Tracked patches journal admission before mutation. A coverage-only
//! record does not prove mutation. An exact empty native delta is no effect; a successful command,
//! model-facing note, or incomplete delta is not reconciliation proof. A
//! settled proof covers only recorded endpoint bytes and the operation-local
//! static scope recognized by the inventory, never external/dynamic consumers.
//! Once a mutation is receipted in native custody, readback can be retried
//! against that same receipt; matching bytes alone cannot prove an
//! unreceipted mutation.
//! Interrupted or uncertain mutations retain their obligations. Final
//! reconciliation follows authenticated endpoint chains over successive moves
//! or removals, and checks supported relative locators of moved consumers from
//! their new directory. Current readback and any applicable runtime proof
//! are required to settle evidence. Unresolved evidence is diagnostic; it
//! does not prevent publication of the candidate response.

mod admission;
mod probes;
mod verification;

pub(crate) use admission::Admission;
pub(super) use admission::Preparation;
pub(super) use admission::prepare;
pub(super) use admission::register;

use verification::composed_operation;
use verification::current;
use verification::exact_absence;
use verification::is_windows_reparse;
use verification::observe;

pub(crate) use probes::CargoProbe;
pub(crate) use probes::begin_cargo_probe;
pub(crate) use probes::begin_probe;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use codex_protocol::protocol::{RolloutItem, SessionDiagnosticsItem};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::CoverageGap;
use super::inventory;
use super::inventory::Kind;
use super::inventory::Transition;
use super::rust_cargo_proof;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

mod recovery;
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
    #[serde(default, skip_serializing_if = "inventory::SourceScope::legacy")]
    scope: inventory::SourceScope,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gap: Option<CoverageGap>,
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
    CoverageGap { id: Option<Uuid>, operation_id: String, gap: CoverageGap },
    SettledWithGaps { proofs: BTreeMap<Uuid, Hash>, current_revision: Hash, incomplete: BTreeSet<Uuid> },
    Closed { proofs: BTreeMap<Uuid, Hash>, current_revision: Hash },
}

#[derive(Clone)]
struct Entry {
    id: Uuid,
    intent: Intent,
    proof: Option<Proof>,
    gap: Option<CoverageGap>,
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
                        id, gap: intent.gap.clone(), intent: *intent, proof: None, diagnostics: Vec::new(),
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
            Record::CoverageGap { id, gap, .. } => {
                if let Some(entry) = self.entries.iter_mut().find(|entry| Some(entry.id) == id) {
                    entry.gap.get_or_insert(gap);
                }
            }
            Record::Closed { proofs, .. } | Record::SettledWithGaps { proofs, .. } => {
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
        tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not load managed-patch evidence");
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

/// An independent bounded record for failed admission or a gap found
/// after native custody was sealed. Never mutate the sealed intent.
pub(super) async fn record_gap(
    ctx: &super::ToolCtx, id: Option<Uuid>, gap: CoverageGap,
) -> io::Result<()> {
    let state = ctx.session.session_extension_data().get_or_init(State::default);
    let mut journal = state.publication().await;
    let operation_id = ctx.call_id[..ctx.call_id.floor_char_boundary(512)].to_owned();
    let record = Record::CoverageGap { id, operation_id, gap };
    journal.queued.push(QueuedReceipt { record, custody: None, custody_synced: true });
    flush_receipts(ctx.session.as_ref(), &state, &mut journal.queued).await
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
                tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not retire projected managed-patch custody");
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

fn hash(text: Option<&str>) -> Option<Hash> {
    text.map(|text| Sha256::digest(text.as_bytes()).into())
}

fn read_manifest(root: &Path) -> Option<Manifest> {
    let bytes = inventory::diagnostic_read(root, MANIFEST, MAX_CONTRACT_BYTES)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    (manifest.version == 1 && manifest.operations.len() <= MAX_CHANGES).then_some(manifest)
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

pub(crate) struct Probe {
    version: u64,
    expected: String,
    observations: Vec<((Uuid, usize, bool), Hash)>,
}

fn can_read(turn: &TurnContext) -> bool {
    turn.file_system_sandbox_policy().has_full_disk_read_access()
        && !matches!(turn.permission_profile(), codex_protocol::models::PermissionProfile::External { .. })
}

/// Final producer-side checkpoint, after any effectful completion hooks and
/// immediately before the success candidate is eligible for publication.
pub(crate) async fn settle_completion(session: &Session, turn: &TurnContext) -> Option<String> {
    check_completion(session, turn, true).await
}

async fn check_completion(session: &Session, turn: &TurnContext, close: bool) -> Option<String> {
    if let Err(error) = restore_result(session, turn).await {
        tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not load managed-patch evidence");
        return Some(format!("durable managed-patch evidence could not be recovered: {error}"));
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, entries, observed, cargo) = {
        let mut journal = state.0.publication().await;
        if let Err(error) = flush_receipts(session, &state.0, &mut journal.queued).await {
            tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not retry managed-patch evidence persistence");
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
    // Successful native settlement cannot reconstruct an incomplete
    // pre-write census: observe() intentionally drops name-only transitions.
    let incomplete: BTreeSet<_> = entries.iter()
        .filter_map(|entry| entry.gap.as_ref().map(|_| entry.id)).collect();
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
            let record = if incomplete.is_empty() {
                Record::Closed { proofs, current_revision }
            } else {
                Record::SettledWithGaps { proofs, current_revision, incomplete }
            };
            if let Err(error) = persist(session, &record).await {
                tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "managed-patch closure could not be persisted");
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
