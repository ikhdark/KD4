//! Derive optional file locators from exact admitted inputs, never from task prose.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;

use codex_agent_task_store::TaskCapsuleHandle;
use codex_agent_task_store::TaskCapsuleV1;
use codex_agent_task_store::inspection_path;
use codex_agent_task_store::normalize_repo_path;
use codex_agent_task_store::repo_path_identity_keys;

/// Reuse the admission snapshot for writes. Other inputs need only a file
/// type observation; never expand a recursive scope or hash new read inputs.
pub(super) async fn file_handles(
    root: &Path,
    capsule: &TaskCapsuleV1,
) -> Vec<TaskCapsuleHandle> {
    let mut paths = capsule.relevant_handles.iter().map(|handle| match handle {
        TaskCapsuleHandle::File { path, .. } | TaskCapsuleHandle::Symbol { path, .. } => path.clone(),
    }).collect::<Vec<_>>();
    let explicit = paths.len();
    let mut seen = paths.iter().cloned().collect::<HashSet<_>>();
    let scopes = capsule.write_scope.iter().chain(&capsule.read_scope);
    let inspections = capsule.required_evidence.iter().filter_map(|item| inspection_path(item));
    let candidates = inspections
        .chain(scopes.clone().filter(|scope| !scope.recursive).map(|scope| scope.path.as_str()))
        .filter(|path| *path != "." && seen.insert((*path).to_owned()))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut observed = HashMap::new();
    if let Some(manifest) = &capsule.source_manifest {
        for entry in &manifest.entries {
            if seen.contains(&entry.path) {
                observed.insert(entry.path.clone(), entry.existed);
            }
        }
    }
    let scopes = scopes.cloned().collect::<Vec<_>>();
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut existence = Vec::new();
        for candidate in candidates {
            let (path, existed) = if let Some(&existed) = observed.get(&candidate) {
                (candidate, existed)
            } else {
                let Ok(path) = normalize_repo_path(&root, &candidate) else { continue };
                if !scopes.iter().any(|scope| scope.covers_path(&path)) {
                    continue;
                }
                let existed = match std::fs::symlink_metadata(root.join(&path)) {
                    Ok(metadata) if metadata.is_file() => true,
                    Err(error) if error.kind() == ErrorKind::NotFound => false,
                    _ => continue,
                };
                (path, existed)
            };
            paths.push(path);
            existence.push(existed);
        }
        // Compare explicit locators and candidates in one observation; case
        // aliases of absent endpoints depend on the parent directory.
        let Ok(keys) = repo_path_identity_keys(&root, &paths) else {
            return Vec::new();
        };
        let mut taken = keys[..explicit].iter().collect::<HashSet<_>>();
        paths.into_iter().skip(explicit)
            .zip(&keys[explicit..])
            .zip(existence)
            .filter_map(|((path, key), existed)| taken.insert(key).then_some(TaskCapsuleHandle::File {
                path,
                existed,
                content_hash: None,
            }))
            .collect()
    }).await.unwrap_or_default()
}
