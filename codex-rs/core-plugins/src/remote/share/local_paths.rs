use codex_connectors::bounded_json;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::sync::oneshot;
use super::local_paths;
use super::super::*;
use tracing::warn;

const PLUGIN_SHARE_LOCAL_PATHS_FILE: &str = ".tmp/plugin-share-local-paths-v1.json";

// A queue entry owns its path's worker, including while the last item is in
// progress. The registry lock is never held across filesystem operations.
static PENDING_UPDATES: Mutex<BTreeMap<PathBuf, VecDeque<LocalPathUpdate>>> =
    Mutex::new(BTreeMap::new());

struct LocalPathUpdate {
    mutation: Option<LocalPathMutation>,
    completion: oneshot::Sender<io::Result<()>>,
}

struct LocalPathMutation {
    remote_plugin_id: String,
    local_plugin_path: Option<AbsolutePathBuf>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginShareLocalPaths {
    #[serde(default)]
    local_plugin_paths_by_remote_plugin_id: BTreeMap<String, AbsolutePathBuf>,
}

pub(crate) fn load_plugin_share_local_paths(
    codex_home: &Path,
) -> io::Result<BTreeMap<String, AbsolutePathBuf>> {
    // Writers publish a complete replacement or unlink the file; readers
    // can observe either committed version without a transaction lock.
    read_plugin_share_local_paths(&plugin_share_local_paths_path(codex_home))
}

pub(super) fn enqueue_plugin_share_local_path_update(
    codex_home: &Path,
    remote_plugin_id: String,
    local_plugin_path: Option<AbsolutePathBuf>,
) -> oneshot::Receiver<io::Result<()>> {
    let path = plugin_share_local_paths_path(codex_home);
    let (completion, wait) = oneshot::channel();
    let mut all_pending = PENDING_UPDATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let start_worker = !all_pending.contains_key(&path);
    all_pending
        .entry(path.clone())
        .or_default()
        .push_back(LocalPathUpdate {
            mutation: Some(LocalPathMutation {
                remote_plugin_id,
                local_plugin_path,
            }),
            completion,
        });
    drop(all_pending);
    if start_worker {
        // Persistence outlives an interrupted or timed-out foreground wait.
        let worker = LocalPathUpdateWorker {
            path,
            registered: true,
        };
        tokio::task::spawn_blocking(move || worker.drain());
    }
    wait
}

// Checkout uses the mapping to select an on-disk destination, rather than
// just displaying it. Fence any updates that already own this mapping path.
pub(super) fn fence_pending_plugin_share_local_path_updates(
    codex_home: &Path,
) -> Option<oneshot::Receiver<io::Result<()>>> {
    let path = plugin_share_local_paths_path(codex_home);
    let mut all_pending = PENDING_UPDATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let queue = all_pending.get_mut(&path)?;
    let (completion, wait) = oneshot::channel();
    queue.push_back(LocalPathUpdate {
        mutation: None,
        completion,
    });
    Some(wait)
}

struct LocalPathUpdateWorker {
    path: PathBuf,
    registered: bool,
}

impl LocalPathUpdateWorker {
    fn drain(mut self) {
        const MAX_UPDATES_PER_COMMIT: usize = 64;

        loop {
            let batch = {
                let mut all_pending = PENDING_UPDATES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(queue) = all_pending.get_mut(&self.path) else {
                    unreachable!("registered update worker");
                };
                let Some(first) = queue.pop_front() else {
                    all_pending.remove(&self.path);
                    self.registered = false;
                    return;
                };
                if first.mutation.is_none() {
                    let _ = first.completion.send(Ok(()));
                    continue;
                }
                let mut batch = vec![first];
                while batch.len() < MAX_UPDATES_PER_COMMIT
                    && queue.front().is_some_and(|update| update.mutation.is_some())
                {
                    if let Some(update) = queue.pop_front() {
                        batch.push(update);
                    }
                }
                batch
            };
            let (mutations, completions): (Vec<_>, Vec<_>) = batch.into_iter()
                .map(|update| (update.mutation.unwrap_or_else(|| unreachable!("mutation batch")), update.completion))
                .unzip();
            match apply_local_path_mutations(&self.path, mutations) {
                Ok(results) => {
                    for (completion, result) in completions.into_iter().zip(results) {
                        let _ = completion.send(result);
                    }
                }
                Err(error) => {
                    tracing::warn!(path = %self.path.display(), "failed to persist share local paths: {error}");
                    for completion in completions {
                        let _ = completion.send(Err(io::Error::new(error.kind(), error.to_string())));
                    }
                }
            }
        }
    }
}

impl Drop for LocalPathUpdateWorker {
    fn drop(&mut self) {
        if self.registered {
            // Let future requests start a fresh worker if this task never
            // starts or unwinds, and complete abandoned waits with RecvError.
            let abandoned = PENDING_UPDATES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.path);
            drop(abandoned);
            tracing::warn!(
                path = %self.path.display(),
                "plugin share local path worker stopped before completion"
            );
        }
    }
}

fn apply_local_path_mutations(
    path: &Path,
    mutations: Vec<LocalPathMutation>,
) -> io::Result<Vec<io::Result<()>>> {
    let _file_guard = codex_file_system::acquire_atomic_write_lock(path)?;
    let mut mapping = read_plugin_share_local_paths_for_update(path)?;
    let mut changed = false;
    let mut results = Vec::with_capacity(mutations.len());
    for LocalPathMutation { remote_plugin_id, local_plugin_path } in mutations {
        if let Some(local_plugin_path) = local_plugin_path {
            if let Err(error) = check_share_path_owner(&mapping, &local_plugin_path, Some(&remote_plugin_id)) {
                results.push(Err(error));
                continue;
            }
            if mapping.get(&remote_plugin_id) != Some(&local_plugin_path) {
                mapping.insert(remote_plugin_id, local_plugin_path);
                changed = true;
            }
        } else {
            changed |= mapping.remove(&remote_plugin_id).is_some();
        }
        results.push(Ok(()));
    }
    if changed {
        write_plugin_share_local_paths(path, mapping)?;
    }
    Ok(results)
}

pub(super) fn check_share_path_owner(
    mapping: &BTreeMap<String, AbsolutePathBuf>,
    path: &AbsolutePathBuf,
    remote_plugin_id: Option<&str>,
) -> io::Result<()> {
    if mapping.iter().any(|(id, mapped)| mapped == path && Some(id.as_str()) != remote_plugin_id) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("another remote plugin is already associated with {}", path.display()),
        ));
    }
    Ok(())
}

fn read_plugin_share_local_paths(path: &Path) -> io::Result<BTreeMap<String, AbsolutePathBuf>> {
    let contents = match bounded_json::read(path, REMOTE_PLUGIN_CACHE_LABEL) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err),
    };

    let mapping = serde_json::from_slice::<PluginShareLocalPaths>(&contents).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "failed to parse plugin share local path mapping {}: {err}",
                path.display()
            ),
        )
    })?;
    Ok(mapping.local_plugin_paths_by_remote_plugin_id)
}

fn read_plugin_share_local_paths_for_update(
    path: &Path,
) -> io::Result<BTreeMap<String, AbsolutePathBuf>> {
    match read_plugin_share_local_paths(path) {
        Ok(mapping) => Ok(mapping),
        // This is a best-effort cache under .tmp, so malformed state should not
        // permanently block future share saves or deletes.
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Ok(BTreeMap::new()),
        Err(err) => Err(err),
    }
}

fn write_plugin_share_local_paths(
    path: &Path,
    mapping: BTreeMap<String, AbsolutePathBuf>,
) -> io::Result<()> {
    if mapping.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }

    bounded_json::write(
        path,
        REMOTE_PLUGIN_CACHE_LABEL,
        &PluginShareLocalPaths {
            local_plugin_paths_by_remote_plugin_id: mapping,
        },
        /*pretty*/ true,
    )
}

fn plugin_share_local_paths_path(codex_home: &Path) -> PathBuf {
    codex_home.join(PLUGIN_SHARE_LOCAL_PATHS_FILE)
}

pub fn load_plugin_share_remote_ids_by_local_path(
    codex_home: &Path,
) -> io::Result<BTreeMap<AbsolutePathBuf, String>> {
    let local_paths = local_paths::load_plugin_share_local_paths(codex_home)?;
    let mut remote_ids = BTreeMap::new();
    let mut ambiguous = std::collections::BTreeSet::new();
    for (remote_plugin_id, local_plugin_path) in local_paths {
        if !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid remote plugin id in share local path mapping: {remote_plugin_id}"),
            ));
        }
        if ambiguous.contains(&local_plugin_path) {
            continue;
        }
        if remote_ids.insert(local_plugin_path.clone(), remote_plugin_id).is_some() {
            remote_ids.remove(&local_plugin_path);
            warn!(target: super::LOG_TARGET, path = %local_plugin_path.display(), "ignoring ambiguous local plugin share association");
            ambiguous.insert(local_plugin_path);
        }
    }
    Ok(remote_ids)
}
