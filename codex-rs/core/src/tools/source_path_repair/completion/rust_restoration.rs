//! Reconcile only verified, in-place Rust changes whose declaration effect
//! was undone by a later managed patch. A checked-in file is a candidate
//! byte source, not authority: it must match the original admission hash.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Entry, Hash, ReferenceKind, inventory};

const MAX_ENDPOINTS: usize = 8;
const MAX_FILE_BYTES: usize = 512 * 1024;
const CAPTURE_DEADLINE: Duration = Duration::from_secs(3);

pub(super) struct Plan {
    root: PathBuf,
    id: Uuid,
    covered: Vec<Uuid>,
    files: Vec<File>,
}

struct File {
    path: String,
    original: Hash,
    final_hash: Hash,
    rust_consumer: bool,
}

struct Captured {
    plan: Plan,
    // None only when the original and final full-file hashes are identical.
    originals: Vec<Option<String>>,
}

#[derive(Default)]
pub(super) struct Baselines(BTreeMap<Uuid, Captured>);

pub(super) fn plans(entries: &[Entry]) -> Vec<Plan> {
    let mut result = Vec::new();
    let mut remaining = MAX_ENDPOINTS;
    for (index, entry) in entries.iter().enumerate() {
        if entry.intent.endpoints.len() > remaining {
            continue;
        }
        if let Some(plan) = plan(entry, &entries[index + 1..]) {
            remaining -= plan.files.len();
            result.push(plan);
            if remaining == 0 {
                break;
            }
        }
    }
    result
}

fn plan(entry: &Entry, successors: &[Entry]) -> Option<Plan> {
    let op = entry.intent.operation.as_ref()?;
    if entry.proof.is_none()
        || successors.is_empty()
        || !op.contracts.is_empty()
        || !op.directories.is_empty()
        || !op.preservation.is_empty()
        || op.references.iter().any(|reference| {
            !matches!(reference.kind, ReferenceKind::Symbol) || reference.new.is_some()
        })
    {
        return None;
    }
    let mut consumers = BTreeSet::new();
    for (workspace, paths) in op.rust_consumer_groups() {
        for path in paths {
            let endpoint = workspace.join(path);
            let relative = endpoint.strip_prefix(&op.root).ok()?.to_str()?.replace('\\', "/");
            if !entry.intent.endpoints.contains_key(&relative) {
                return None;
            }
            consumers.insert(relative);
        }
    }
    if consumers.is_empty() {
        return None;
    }

    let case = inventory::CaseKeys::new(&op.root);
    let mut files = Vec::new();
    let mut successor_touched_consumer = false;
    for (path, endpoint) in &entry.intent.endpoints {
        if !inventory::diagnostic_path(path)
            || !Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            return None;
        }
        let (original, mut hash) = (endpoint.before?, endpoint.after?);
        let rust_consumer = consumers.contains(path);
        let key = case.path(path);
        for later in successors {
            if !later.intent.operation.as_ref().is_some_and(|op2| op2.root == op.root) {
                continue;
            }
            let mut matching = later.intent.endpoints.iter().filter(|(other, _)| case.path(other) == key);
            let Some((spelling, next)) = matching.next() else { continue };
            if matching.next().is_some() || spelling != path || later.proof.is_none()
                || next.before != Some(hash)
            {
                return None;
            }
            let after = next.after?;
            successor_touched_consumer |= rust_consumer && after != hash;
            hash = after;
        }
        files.push(File { path: path.clone(), original, final_hash: hash, rust_consumer });
    }
    if !successor_touched_consumer {
        return None;
    }
    // A reversal can itself report an interface change. Only discharge
    // successors wholly covered by this exact chain and its strict comparison.
    let covered = successors.iter().filter(|later| {
        later.proof.is_some() && later.intent.operation.as_ref().is_some_and(|next| {
            next.root == op.root && next.contracts.is_empty() && next.directories.is_empty()
                && next.preservation.is_empty()
                && next.references.iter().all(|item| {
                    matches!(item.kind, ReferenceKind::Symbol) && item.new.is_none()
                })
        }) && later.intent.endpoints.keys().all(|path| consumers.contains(path))
    }).map(|entry| entry.id).collect();
    Some(Plan { root: op.root.clone(), id: entry.id, covered, files })
}

pub(super) async fn capture(plans: Vec<Plan>) -> Baselines {
    if plans.is_empty() {
        return Baselines::default();
    }
    // The existing Git read owner is bounded, cancels on drop, reads raw
    // regular blobs, and does not run filters. Never search or rewrite history.
    let candidates = futures::future::join_all(plans.into_iter().map(capture_one));
    tokio::time::timeout(CAPTURE_DEADLINE, candidates)
        .await
        .map(|results| Baselines(results.into_iter().flatten().map(|row| (row.plan.id, row)).collect()))
        .unwrap_or_default()
}

async fn capture_one(plan: Plan) -> Option<Captured> {
    let originals = futures::future::join_all(plan.files.iter().map(|file| async {
        if file.original == file.final_hash {
            return Some(None);
        }
        let blob = codex_git_utils::read_historical_file(
            plan.root.clone(), file.path.clone(), "HEAD".into(), MAX_FILE_BYTES,
        ).await.ok()?;
        (blob.path == file.path && super::hash(Some(&blob.contents)) == Some(file.original))
            .then_some(Some(blob.contents))
    })).await.into_iter().collect::<Option<Vec<_>>>()?;
    Some(Captured { plan, originals })
}

impl Baselines {
    pub(super) fn verified(&self) -> BTreeMap<Uuid, Hash> {
        let mut restored = BTreeMap::new();
        for captured in self.0.values() {
            if let Some(hash) = Self::verify(captured) {
                restored.insert(captured.plan.id, hash);
                for &id in &captured.plan.covered {
                    restored.insert(id, hash);
                }
            }
        }
        restored
    }

    fn verify(captured: &Captured) -> Option<Hash> {
        let id = captured.plan.id;
        let root = &captured.plan.root;
        let mut witness = Sha256::new();
        witness.update(b"managed-rust-net-restoration-v1");
        witness.update(id.as_bytes());
        let deadline = Instant::now() + Duration::from_millis(500);
        for (file, original) in captured.plan.files.iter().zip(&captured.originals) {
            let bytes = inventory::diagnostic_read(root, &file.path, MAX_FILE_BYTES)?;
            let live = std::str::from_utf8(&bytes).ok()?;
            if super::hash(Some(live)) != Some(file.final_hash) {
                return None;
            }
            if let Some(original) = original
                && !super::super::transitions::no_net_declaration_change(
                    &file.path, original, live, deadline, file.rust_consumer,
                )
            {
                return None;
            }
            witness.update(file.original);
            witness.update(file.final_hash);
        }
        Some(witness.finalize().into())
    }
}
