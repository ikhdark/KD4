//! Owns the note of a patch that changed manifests: what the edit does to the package architecture.
//!
//! The facts come from codex-architecture. Nothing here holds or refuses a patch.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use codex_apply_patch::AppliedPatchDelta;
use codex_architecture::Architecture;
use codex_architecture::FindingKind;
use codex_architecture::Tree;
use codex_architecture::is_manifest;
use serde_json::Value;
use serde_json::json;

pub(crate) use codex_code_mode::ARCHITECTURE_CHANGE;

const MAX_DEPENDENCIES: usize = 3;
const MAX_LOCKED: usize = 8;
/// The patch is already applied, so a slow repository only costs the note.
const TIME: Duration = Duration::from_secs(5);

/// The bytes of each manifest before and after a patch. None is a file that does not exist.
pub(crate) type ManifestEdits = BTreeMap<PathBuf, (Option<Vec<u8>>, Option<Vec<u8>>)>;

pub(super) fn manifest_edits(delta: &AppliedPatchDelta) -> ManifestEdits {
    let mut edits = ManifestEdits::new();
    for endpoint in delta.changes().iter().flat_map(|change| change.endpoints().source_first()) {
        if !is_manifest(&endpoint.path.to_string_lossy().replace('\\', "/")) {
            continue;
        }
        let bytes = |text: Option<&str>| text.map(|text| text.as_bytes().to_vec());
        // Later hunks of one patch continue from the earlier ones.
        edits.entry(endpoint.path.to_path_buf()).or_insert_with(|| (bytes(endpoint.before), None)).1 = bytes(endpoint.after);
    }
    edits
}

pub(super) async fn architecture_note(edits: ManifestEdits) -> Option<Value> {
    if edits.is_empty() {
        return None;
    }
    match tokio::time::timeout(TIME, note(edits)).await {
        Ok(Ok(note)) => note,
        Ok(Err(error)) => {
            tracing::debug!(target: super::APPLY_PATCH_TRACE_TARGET, %error, "no architecture note");
            None
        }
        Err(_) => None,
    }
}

/// Who declares a published package, and what the lock holds only because of it. Uses in the code
/// are not looked for: that would read every source.
fn dependency(architecture: &Architecture, name: &str) -> Vec<Value> {
    architecture.technology(name, Instant::now()).into_iter().map(|technology| {
        let declared_by = technology.declared_by.iter().map(|declaration| &declaration.package).collect::<Vec<_>>();
        let mut row = json!({"name": name, "declared_by": declared_by});
        // An added package is often not locked yet, which says nothing about what comes with it.
        if !technology.locked.is_empty() {
            row["locked_only_for_it"] = json!(technology.leaves_with_it.len() + technology.leaves_with_it_omitted);
            row["such_as"] = technology.leaves_with_it.iter().take(MAX_LOCKED).map(String::as_str).collect();
        }
        row
    }).collect()
}

async fn note(edits: ManifestEdits) -> Result<Option<Value>, String> {
    // A removed manifest can have taken its folder with it.
    let Some(folder) = edits.keys().flat_map(|path| path.ancestors().skip(1)).find(|folder| folder.is_dir()) else {
        return Ok(None);
    };
    let tree = Tree::manifests(folder.to_path_buf()).await?;
    let root = tree.root().to_path_buf();
    let mut inside = edits
        .into_iter()
        .filter_map(|(path, states)| {
            let path = path.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
            Some((path, states))
        })
        .collect::<BTreeMap<_, _>>();
    // Scratch packages that Git ignores are not part of the architecture.
    let ignored = codex_git_utils::ignored_paths(root, inside.keys().cloned().collect()).await?;
    inside.retain(|path, _| !ignored.contains(path));
    if inside.is_empty() {
        return Ok(None);
    }
    let manifests = inside.keys().cloned().collect::<Vec<_>>();
    let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) =
        inside.into_iter().map(|(path, (before, after))| ((path.clone(), before), (path, after))).unzip();
    let (findings, dependencies) = tokio::task::spawn_blocking(move || {
        let (before, after) = (Architecture::read(tree.with(before)), Architecture::read(tree.with(after)));
        let mut findings = after.compare(&before).findings;
        findings.retain(|finding| finding.kind.needs_attention() || finding.kind == FindingKind::TechnologyRemoved);
        let dependencies = findings.iter().filter_map(|finding| {
            let known_by = match finding.kind {
                FindingKind::TechnologyAdded => &after,
                FindingKind::TechnologyRemoved => &before,
                _ => return None,
            };
            Some(dependency(known_by, &finding.subject))
        }).flatten().take(MAX_DEPENDENCIES).collect::<Vec<_>>();
        (findings, dependencies)
    })
    .await
    .map_err(|error| error.to_string())?;
    if findings.is_empty() {
        return Ok(None);
    }
    let mut note = json!({
        "kind": ARCHITECTURE_CHANGE, "advisory": true, "manifests": manifests, "findings": findings,
    });
    if !dependencies.is_empty() {
        note["dependencies"] = json!(dependencies);
    }
    Ok(Some(note))
}
