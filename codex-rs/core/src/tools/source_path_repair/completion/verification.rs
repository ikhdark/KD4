use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::Endpoint;
use super::Entry;
use super::Hash;
use super::Kind;
use super::Operation;
use super::ReferenceKind;
use super::Transition;
use super::inventory;
use super::proof_identity;
use super::read_manifest;
use super::rust_cargo_proof;
use super::rust_restoration;

pub(super) fn observe(operation: &Operation, runtime: bool, issues: &mut Vec<String>) -> Hash {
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

pub(super) fn exact_absence(root: &Path, path: &str) -> bool {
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

pub(super) fn is_windows_reparse(_metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        _metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    false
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

pub(super) fn current(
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
                tracing::debug!(target: "codex_core::tools::handlers::source_path_repair::completion", ?workspace, "Rust consumers are not verified against current inputs");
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
                tracing::debug!(target: "codex_core::tools::handlers::source_path_repair::completion", ?path, "a later patch did not consume the preceding proved postimage");
            }
        }
    }
    for ((root, _), (path, expected)) in latest {
        if !verify_endpoint(root, path, expected) {
            // As above: obligations are observed against current bytes; drift
            // after the last managed patch is not a reconcilable debt.
            tracing::debug!(target: "codex_core::tools::handlers::source_path_repair::completion", ?path, "current bytes or absence do not match the latest proved postimage");
        }
    }
    if issues.is_empty() {
        Ok((proofs, digest.finalize().into()))
    } else {
        issues.truncate(24);
        Err(issues)
    }
}
