//! Native current-source readback, separate from durable mutation custody.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use codex_verification::reconciliation::{Branch, Coverage, Settlement, reconcile};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::Endpoint;
use super::Entry;
use super::Hash;
use super::Kind;
use super::Observations;
use super::Operation;
use super::Record;
use super::ReferenceKind;
use super::Transition;
use super::inventory;
use super::proof_identity;
use super::read_manifest;
use super::rust_restoration;

const ORIGINAL_RECEIPT_MISSING: &str =
    "the original mutation receipt is not available; do not replay the patch";

const RUN_PROBE_DIRECTLY: &str =
    "run this argv directly and synchronously from that checkout root; require exit 0, complete streams, empty stderr, and stdout containing only";

pub(super) fn observe(
    operation: &Operation, postimages: Option<Hash>, issues: &mut Vec<String>,
) -> (Hash, Option<super::CoverageGap>) {
    let root = &operation.root;
    // The mutation owner checks projected name matches against exact readback
    // at write time. Revisit them on current source before crediting evidence.
    let transitions: Vec<_> = operation.references.iter().cloned().map(Transition::from)
        .filter(|change| postimages.is_some() || !change.name_only())
        .collect();
    let directories: Vec<_> = operation.directories.iter().cloned().map(Transition::from).collect();
    let scan = inventory::scan(root, &transitions, &BTreeMap::new(), &directories, &operation.scope);
    if scan.unresolved {
        issues.extend(scan.diagnostics.iter().cloned());
    }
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
    if let Some(postimages) = postimages {
        digest.update(postimages);
    }
    digest.update(scan.diagnostic_fingerprint());
    for (path, expected) in &operation.preservation {
        if inventory::diagnostic_hash(root, path).as_ref() != Some(expected) {
            issues.push(format!("{path:?}: registered existing data changed or could not be read"));
        }
        digest.update(expected);
    }
    let manifest = if operation.contracts.is_empty() { None } else { read_manifest(root) };
    for contract in &operation.contracts {
        if manifest.as_ref().and_then(|manifest| {
            super::admission::matching_contract(manifest, &contract.from, &contract.to)
        }) != Some(contract) {
            issues.push("the registered diagnostic contract changed after the layout operation".into());
            continue;
        }
        if postimages.is_none() { continue; }
        let program = Path::new(&contract.default[0]);
        let Some(hash) = inventory::diagnostic_program_hash(program) else {
            issues.push(format!("cannot authenticate the diagnostic executable {program:?}"));
            continue;
        };
        digest.update(hash);
    }
    (digest.finalize().into(), scan.gap)
}

pub(super) fn exact_absence(root: &Path, path: &str) -> bool {
    // A missing descendant is evidence only if all inspected ancestors were
    // ordinary local directories. Never treat a reparse/error as absence.
    inventory::guarded_metadata(root, path)
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

pub(super) fn is_windows_reparse(metadata: &std::fs::Metadata) -> bool {
    cfg!(windows) && inventory::reparse(metadata)
}

pub(super) fn verify_endpoint(root: &Path, path: &str, expected: Option<Hash>) -> bool {
    match expected {
        Some(expected) => inventory::endpoint_hash(root, path) == Some(expected),
        None => exact_absence(root, path),
    }
}

pub(super) fn verify_endpoints(root: &Path, endpoints: &BTreeMap<String, Endpoint>, issues: &mut Vec<String>) {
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
pub(super) fn composed_operation(entries: &[Entry], index: usize) -> Option<Operation> {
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

pub(super) struct Postimages {
    pub(super) revision: Hash,
    interrupted: BTreeSet<Uuid>,
}

/// Bind runtime observations to the exact sequence of receipted changes and
/// their current postimages, including deletions and non-inventory files.
pub(super) fn postimages(entries: &[Entry], root: &Path) -> Result<Postimages, String> {
    let case = inventory::CaseKeys::new(root);
    let mut latest = BTreeMap::new();
    let mut interrupted = BTreeSet::new();
    let mut digest = Sha256::new();
    for entry in entries.iter().filter(|entry| {
        entry.intent.operation.as_ref().is_some_and(|operation| operation.root == root)
    }) {
        let Some(proof) = entry.proof.as_ref().filter(|_| !entry.intent.endpoints.is_empty()) else {
            return Err(format!("managed patch {} lacks an exact endpoint receipt", entry.id));
        };
        digest.update(entry.id.as_bytes());
        digest.update(proof.mutation_revision);
        for (path, endpoint) in &entry.intent.endpoints {
            let (spelling, prior, owners) = latest.entry(case.path(path))
                .or_insert_with(|| (path, endpoint.before, Vec::new()));
            if *prior != endpoint.before {
                // Another writer interrupted custody. No later action can
                // authenticate the earlier chain. Retain that gap separately
                // from the new receipt, which still requires current readback.
                interrupted.extend(owners.drain(..));
            }
            *spelling = path;
            *prior = endpoint.after;
            owners.push(entry.id);
        }
    }
    for (path, expected, _) in latest.into_values() {
        if !verify_endpoint(root, path, expected) {
            return Err(format!("{path:?}: current bytes or absence differ from the latest native postimage"));
        }
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path.as_bytes());
        digest.update([u8::from(expected.is_some())]);
        if let Some(hash) = expected {
            digest.update(hash);
        }
    }
    Ok(Postimages { revision: digest.finalize().into(), interrupted })
}

pub(super) fn current(
    entries: Vec<Entry>, observed: Observations, restoration: rust_restoration::Baselines,
) -> Result<Record, Vec<String>> {
    let mut proofs = BTreeMap::new();
    let mut incomplete = BTreeSet::new();
    let mut roots = BTreeMap::new();
    let mut issues = Vec::new();
    let mut digest = Sha256::new();
    let restored = restoration.verified();
    for (index, entry) in entries.iter().enumerate() {
        let (Some(proof), Some(mut op)) = (&entry.proof, composed_operation(&entries, index)) else {
            issues.push(format!("managed patch {} has no exact reconciliation proof", entry.id));
            if entry.intent.durable_custody && entry.diagnostics.is_empty() {
                issues.push(ORIGINAL_RECEIPT_MISSING.into());
            }
            issues.extend(entry.diagnostics.iter().cloned());
            continue;
        };
        let Some(proof_hash) = proof_identity(proof) else {
            issues.push("managed-patch proof could not be bound to its exact revision".into());
            continue;
        };
        digest.update(proof_hash);
        if let Some(proof) = restored.get(&entry.id) {
            // Only a fully authenticated net restoration reaches this path.
            // The historical rows and normal endpoint verification stay intact.
            digest.update(proof);
            op.references.clear();
            op.rust_consumers.clear();
            op.rust_consumer_workspaces.clear();
        }
        let Some(inputs) = roots.entry(op.root.clone()).or_insert_with(|| {
            postimages(&entries, &op.root).map_err(|reason| issues.push(reason)).ok()
        }).as_ref() else { continue; };
        let before = issues.len();
        let (revision, gap) = observe(&op, Some(inputs.revision), &mut issues);
        if let Some(gap) = gap && issues.len() == before {
            issues.push(gap.0);
        }
        digest.update(revision);
        // A missing pre-write census or unknown binding is a durable limit,
        // never a semantic success, even after all actionable checks pass.
        let coverage = if entry.gap.is_some() || inputs.interrupted.contains(&entry.id)
            || !op.rust_consumers.is_empty() || !op.rust_consumer_workspaces.is_empty()
            || op.references.iter().any(|item| {
                matches!(item.kind, ReferenceKind::Symbol) && item.new.is_none()
            })
        {
            Coverage::Limited
        } else {
            Coverage::Complete
        };
        let revision = (issues.len() == before).then_some(revision);
        let result = reconcile(
            revision, coverage, &op.contracts,
            |index, branch| observed.get(&(entry.id, index, branch)).copied(),
            |branch, argv, path| {
                let branch = match branch {
                    Branch::Default => "default",
                    Branch::ExplicitOverride => "explicit override",
                };
                issues.push(format!(
                    "{branch} diagnostic not verified in {:?}: {argv:?}; {RUN_PROBE_DIRECTLY} {path:?}",
                    op.root,
                ));
            },
        );
        match result {
            Settlement::Current => {}
            Settlement::WithGaps => { incomplete.insert(entry.id); }
            Settlement::Pending => continue,
        }
        proofs.insert(entry.id, proof_hash);
    }
    if !issues.is_empty() || proofs.len() != entries.len() {
        issues.truncate(24);
        return Err(issues);
    }
    let current_revision = digest.finalize().into();
    Ok(if incomplete.is_empty() {
        Record::Closed { proofs, current_revision }
    } else {
        Record::SettledWithGaps { proofs, current_revision, incomplete }
    })
}
