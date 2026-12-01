use codex_file_system::write_atomically;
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

const PLUGIN_SHARE_LOCAL_PATHS_FILE: &str = ".tmp/plugin-share-local-paths-v1.json";

// A queue entry owns its path's worker, including while the last item is in
// progress. The registry lock is never held across filesystem operations.
static PENDING_UPDATES: Mutex<BTreeMap<PathBuf, VecDeque<LocalPathUpdate>>> =
    Mutex::new(BTreeMap::new());

struct LocalPathUpdate {
    mutation: Option<LocalPathMutation>,
    completion: oneshot::Sender<()>,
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
) -> oneshot::Receiver<()> {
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
) -> Option<oneshot::Receiver<()>> {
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
        loop {
            let update = {
                let mut all_pending = PENDING_UPDATES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match all_pending
                    .get_mut(&self.path)
                    .and_then(VecDeque::pop_front)
                {
                    Some(update) => update,
                    None => {
                        all_pending.remove(&self.path);
                        self.registered = false;
                        return;
                    }
                }
            };
            if let Some(mutation) = update.mutation {
                apply_local_path_mutation(&self.path, mutation);
            }
            let _ = update.completion.send(());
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

fn apply_local_path_mutation(path: &Path, mutation: LocalPathMutation) {
    let LocalPathMutation {
        remote_plugin_id,
        local_plugin_path,
    } = mutation;
    if let Some(local_plugin_path) = local_plugin_path {
        if let Err(err) = record_plugin_share_local_path(path, &remote_plugin_id, local_plugin_path) {
            tracing::warn!(%remote_plugin_id, "failed to record plugin share local path mapping: {err}");
        }
    } else if let Err(err) = remove_plugin_share_local_path(path, &remote_plugin_id) {
        tracing::warn!(%remote_plugin_id, "failed to remove plugin share local path mapping: {err}");
    }
}

fn record_plugin_share_local_path(
    path: &Path,
    remote_plugin_id: &str,
    plugin_path: AbsolutePathBuf,
) -> io::Result<()> {
    let _file_guard = codex_file_system::acquire_atomic_write_lock(path)?;
    let mut mapping = read_plugin_share_local_paths_for_update(path)?;
    if mapping.get(remote_plugin_id) == Some(&plugin_path) {
        return Ok(());
    }
    mapping.insert(remote_plugin_id.to_string(), plugin_path);
    write_plugin_share_local_paths(path, mapping)
}

fn remove_plugin_share_local_path(path: &Path, remote_plugin_id: &str) -> io::Result<()> {
    let _file_guard = codex_file_system::acquire_atomic_write_lock(path)?;
    let mapping = match read_plugin_share_local_paths(path) {
        Ok(mut mapping) => {
            if mapping.remove(remote_plugin_id).is_none() {
                return Ok(());
            }
            mapping
        }
        Err(err) if err.kind() == io::ErrorKind::InvalidData => BTreeMap::new(),
        Err(err) => return Err(err),
    };
    write_plugin_share_local_paths(path, mapping)
}

fn read_plugin_share_local_paths(path: &Path) -> io::Result<BTreeMap<String, AbsolutePathBuf>> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err),
    };

    let mapping = serde_json::from_str::<PluginShareLocalPaths>(&contents).map_err(|err| {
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

    let contents = serde_json::to_string_pretty(&PluginShareLocalPaths {
        local_plugin_paths_by_remote_plugin_id: mapping,
    })
    .map_err(io::Error::other)?;
    write_atomically(path, &format!("{contents}\n"))
}

fn plugin_share_local_paths_path(codex_home: &Path) -> PathBuf {
    codex_home.join(PLUGIN_SHARE_LOCAL_PATHS_FILE)
}
