//! Owns the states a patch passes through until its evidence is settled.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;

use codex_verification::reconciliation::Branch;
use codex_verification::reconciliation::Contract;
use codex_verification::reconciliation::Revision as Hash;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use uuid::Uuid;

use super::super::CoverageGap;
use super::super::inventory::Kind;
use super::super::inventory::Transition;
use super::super::inventory;

pub(super) type Observations = BTreeMap<(Uuid, usize, Branch), Hash>;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Reference {
    pub(super) kind: ReferenceKind,
    pub(super) old: String,
    pub(super) new: Option<String>,
    default_key: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum ReferenceKind {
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
pub(super) struct Operation {
    pub(super) root: PathBuf,
    pub(super) references: Vec<Reference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) directories: Vec<Reference>,
    pub(super) contracts: Vec<Contract>,
    pub(super) preservation: BTreeMap<String, Hash>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) rust_consumers: BTreeSet<String>,
    /// Older records grouped the same paths relative to their manifests.
    /// Retain the exact encoding for custody recovery and net restoration.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) rust_consumer_workspaces: BTreeMap<PathBuf, BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "inventory::SourceScope::legacy")]
    pub(super) scope: inventory::SourceScope,
}

impl Operation {
    pub(super) fn rust_consumer_groups(&self) -> BTreeMap<PathBuf, BTreeSet<String>> {
        let mut groups = self.rust_consumer_workspaces.clone();
        if !self.rust_consumers.is_empty() {
            groups.entry(self.root.clone()).or_default().extend(self.rust_consumers.iter().cloned());
        }
        groups
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Endpoint {
    pub(super) before: Option<Hash>,
    pub(super) after: Option<Hash>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Intent {
    pub(super) revision: Hash,
    pub(super) operation: Option<Operation>,
    pub(super) endpoints: BTreeMap<String, Endpoint>,
    #[serde(default)]
    pub(super) durable_custody: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) gap: Option<CoverageGap>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Proof {
    pub(super) revision: Hash,
    pub(super) mutation_revision: Hash,
    // Older records include an at-write readback. A new proof identifies
    // only the exact native mutation; current readback is required to close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) inventory_revision: Option<Hash>,
    // An exact write and a reconciled dependency inventory are separate.
    // Preserve diagnostics at the write without treating them as current.
    // Omit the empty field to preserve existing clean proof identities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) reconciliation_at_write: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Record {
    Begin { id: Uuid, intent: Box<Intent> },
    NoEffect { id: Uuid, revision: Hash },
    Proof { id: Uuid, proof: Proof },
    Unresolved { id: Uuid, revision: Hash, mutation_revision: Hash, diagnostics: Vec<String> },
    CoverageGap { id: Option<Uuid>, operation_id: String, gap: CoverageGap },
    SettledWithGaps { proofs: BTreeMap<Uuid, Hash>, current_revision: Hash, incomplete: BTreeSet<Uuid> },
    Closed { proofs: BTreeMap<Uuid, Hash>, current_revision: Hash },
}

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) id: Uuid,
    pub(super) intent: Intent,
    pub(super) proof: Option<Proof>,
    pub(super) gap: Option<CoverageGap>,
    pub(super) diagnostics: Vec<String>,
}

#[derive(Default)]
pub(super) struct Pending {
    pub(super) version: u64,
    pub(super) entries: Vec<Entry>,
    pub(super) history_error: Option<String>,
    // Runtime observations are never inferred from historical commands.
    pub(super) observed: Observations,
    pub(super) observation_version: u64,
}

impl Pending {
    pub(super) fn check_probe_compatibility(&self, operation: &Operation) -> io::Result<()> {
        let mut incoming = BTreeMap::new();
        for (_, argv, expected) in operation.contracts.iter().flat_map(Contract::branches) {
            if let Some(prior) = incoming.insert(argv, expected)
                && prior != expected
            {
                return Err(io::Error::other(format!(
                    "layout probe {argv:?} expects both {prior:?} and {expected:?}; register distinct argv for the two observations",
                )));
            }
        }
        if incoming.is_empty() { return Ok(()); }
        for (_, argv, prior) in self.entries.iter()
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

    pub(super) fn apply(&mut self, record: Record) {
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
            }
        }
        self.version = self.version.saturating_add(1);
    }
}

pub(super) fn proof_identity(proof: &Proof) -> Option<Hash> {
    serde_json::to_vec(proof).ok().map(|bytes| Sha256::digest(&bytes).into())
}
