use super::RemoteInstalledPlugin;
use super::RemotePluginCatalogError;
use super::RemotePluginServiceConfig;
use super::ensure_chatgpt_auth;
use super::sort_remote_installed_plugins_by_marketplace;
use crate::store::PLUGINS_CACHE_DIR;
use crate::store::PluginStoreError;
use codex_login::CodexAuth;
use codex_protocol::auth::AuthMode;
use std::collections::HashMap;
use std::future::poll_fn;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Poll;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tracing::info;
use tracing::warn;

mod reconcile;

use reconcile::sync_remote_installed_plugin_bundles_with_registration;

static REMOTE_PLUGIN_CACHE_ROOTS: OnceLock<Mutex<HashMap<PathBuf, std::sync::Weak<RemotePluginCacheRoot>>>> =
    OnceLock::new();

type LocalCacheChanged = Arc<dyn Fn() + Send + Sync + 'static>;
type InstalledSnapshotAccepted = Arc<dyn Fn(Option<Vec<RemoteInstalledPlugin>>) + Send + Sync + 'static>;
type RemoteInstalledPluginBundleSyncResult =
    Result<RemoteInstalledPluginBundleSyncOutcome, RemoteInstalledPluginBundleSyncError>;

#[derive(Default)]
struct RemotePluginCacheRoot {
    state: Mutex<RemotePluginCacheState>,
    // Only blocking transaction finalizers take this lock. Scheduling, invalidation
    // and cancellation use the short state lock, never a filesystem lock.
    publication: Mutex<()>,
}

#[derive(Default)]
struct RemotePluginCacheState {
    independent_in_flight: usize,
    in_flight: HashMap<RemotePluginCacheMutationKey, usize>,
    generation: u64,
    authority_epoch: u64,
    authority: Option<RemoteInstalledPluginBundleSyncAuthority>,
    active: Option<ActiveSync>,
    requested: Option<SyncRequest>,
    refresh_local_cache: bool,
}

#[derive(PartialEq, Eq)]
struct RemoteInstalledPluginBundleSyncAuthority {
    chatgpt_base_url: String,
    auth_mode: AuthMode,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    lifecycle_id: Option<String>,
    is_workspace_account: bool,
}

impl RemoteInstalledPluginBundleSyncAuthority {
    fn identified(&self) -> bool {
        self.lifecycle_id.is_some() || (self.account_id.is_some() && self.chatgpt_user_id.is_some())
    }
}

#[derive(Clone)]
struct SyncInputs {
    codex_home: PathBuf,
    config: RemotePluginServiceConfig,
    auth: CodexAuth,
    runtime: tokio::runtime::Handle,
}

struct SyncRequest {
    inputs: SyncInputs,
    listeners: SyncListeners,
}

#[derive(Default)]
struct SyncListeners {
    background: bool,
    on_local_cache_changed: Option<LocalCacheChanged>,
    on_installed_snapshot: Option<InstalledSnapshotAccepted>,
    completions: Vec<oneshot::Sender<RemoteInstalledPluginBundleSyncResult>>,
}

impl SyncListeners {
    // Keep the latest manager callback (it can carry a newer manager-side
    // fence), but never replace another caller's explicit completion.
    fn append(&mut self, mut newer: Self) {
        self.background |= newer.background;
        if newer.on_local_cache_changed.is_some() {
            self.on_local_cache_changed = newer.on_local_cache_changed;
        }
        if newer.on_installed_snapshot.is_some() {
            self.on_installed_snapshot = newer.on_installed_snapshot;
        }
        self.completions.append(&mut newer.completions);
    }

    fn wanted(&self) -> bool {
        self.background || self.completions.iter().any(|sender| !sender.is_closed())
    }
}

struct ActiveSync {
    generation: u64,
    accepting: bool,
    listeners: SyncListeners,
    wake: Arc<Notify>,
}

struct RemoteInstalledPluginBundleSyncGuard {
    root: Arc<RemotePluginCacheRoot>,
    authority_epoch: u64,
    generation: u64,
    wake: Arc<Notify>,
    admitted_publication: AtomicBool,
    reported_publication: AtomicBool,
}

impl Drop for RemoteInstalledPluginBundleSyncGuard {
    fn drop(&mut self) {
        let (ready, notify) = {
            let mut state = self.root.lock_state();
            // The final registration owner cannot run until all admitted
            // blocking commits or rollbacks have settled.
            let mut notify = None;
            if self.admitted_publication.load(Ordering::Relaxed)
                && !self.reported_publication.load(Ordering::Relaxed)
            {
                state.refresh_local_cache = true;
                if self.authority_epoch == state.authority_epoch {
                    notify = state.active.as_ref().and_then(|active| active.listeners.on_local_cache_changed.clone());
                    if notify.is_some() {
                        state.refresh_local_cache = false;
                    }
                }
            }
            state.active = None;
            (self.root.take_ready_sync(&mut state), notify)
        };
        if let Some(notify) = notify {
            notify();
        }
        if let Some(ready) = ready {
            spawn_remote_installed_plugin_bundle_sync(ready);
        }
    }
}

impl RemotePluginCacheRoot {
    fn lock_state(&self) -> MutexGuard<'_, RemotePluginCacheState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn take_ready_sync(self: &Arc<Self>, state: &mut RemotePluginCacheState) -> Option<ReadySync> {
        if state.independent_in_flight != 0 || state.active.is_some() {
            return None;
        }
        let request = state.requested.take()?;
        if !request.listeners.wanted() {
            return None;
        }
        let wake = Arc::new(Notify::new());
        state.active = Some(ActiveSync {
            generation: state.generation,
            accepting: true,
            listeners: request.listeners,
            wake: Arc::clone(&wake),
        });
        Some(ReadySync {
            inputs: request.inputs,
            registration: Arc::new(RemoteInstalledPluginBundleSyncGuard {
                root: Arc::clone(self),
                authority_epoch: state.authority_epoch,
                generation: state.generation,
                wake,
                admitted_publication: AtomicBool::new(false),
                reported_publication: AtomicBool::new(false),
            }),
        })
    }
}

struct ReadySync {
    inputs: SyncInputs,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteInstalledPluginBundleSyncOutcome {
    pub installed_plugin_ids: Vec<String>,
    pub removed_cache_plugin_ids: Vec<String>,
    pub failed_remote_plugin_ids: Vec<String>,
}

impl RemoteInstalledPluginBundleSyncOutcome {
    pub fn changed_local_cache(&self) -> bool {
        !self.installed_plugin_ids.is_empty() || !self.removed_cache_plugin_ids.is_empty()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteInstalledPluginBundleSyncError {
    #[error("{source}")]
    Partial {
        outcome: RemoteInstalledPluginBundleSyncOutcome,
        source: Box<RemoteInstalledPluginBundleSyncError>,
    },

    #[error("{0}")]
    Catalog(#[from] RemotePluginCatalogError),

    #[error("{0}")]
    Store(#[from] PluginStoreError),

    #[error("failed to join remote installed plugin cache task: {0}")]
    Join(#[from] tokio::task::JoinError),

    #[error("failed to remove stale remote plugin cache entries: {0}")]
    CacheRemove(String),

    #[error("remote plugin bundle sync was superseded before completion")]
    Superseded,

    #[error("{0}")]
    Shared(#[source] Arc<Self>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RemotePluginCacheMutationKey {
    marketplace_name: String,
    plugin_name: String,
}

pub struct RemotePluginCacheMutationGuard {
    root: Arc<RemotePluginCacheRoot>,
    key: RemotePluginCacheMutationKey,
    sync_registration: Option<Arc<RemoteInstalledPluginBundleSyncGuard>>,
    invalidates_snapshot: bool,
}

pub(crate) fn maybe_start_remote_installed_plugin_bundle_sync(
    codex_home: PathBuf,
    config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    on_local_cache_changed: Option<LocalCacheChanged>,
    on_installed_snapshot: Option<InstalledSnapshotAccepted>,
) {
    let Some(auth) = auth else {
        invalidate_remote_installed_plugin_bundle_sync(&codex_home);
        return;
    };
    // API-key or other unsupported auth is a boundary, not a reusable account.
    if ensure_chatgpt_auth(Some(&auth)).is_err() {
        invalidate_remote_installed_plugin_bundle_sync(&codex_home);
        return;
    }
    enqueue_remote_installed_plugin_bundle_sync(SyncRequest {
        inputs: SyncInputs {
            codex_home,
            config,
            auth,
            runtime: tokio::runtime::Handle::current(),
        },
        listeners: SyncListeners {
            background: true,
            on_local_cache_changed,
            on_installed_snapshot,
            ..Default::default()
        },
    });
}

fn change_authority(
    state: &mut RemotePluginCacheState,
    authority: Option<RemoteInstalledPluginBundleSyncAuthority>,
) {
    state.authority = authority;
    state.authority_epoch = state.authority_epoch.wrapping_add(1);
    state.generation = state.generation.wrapping_add(1);
    let superseded = state.requested.take();
    supersede_listeners(superseded.map_or_else(SyncListeners::default, |request| request.listeners));
    if let Some(active) = state.active.as_mut() {
        active.accepting = false;
        supersede_listeners(std::mem::take(&mut active.listeners));
        active.wake.notify_one();
    }
}

fn supersede_listeners(listeners: SyncListeners) {
    for sender in listeners.completions {
        let _ = sender.send(Err(RemoteInstalledPluginBundleSyncError::Superseded));
    }
}

fn enqueue_remote_installed_plugin_bundle_sync(mut request: SyncRequest) {
    if !request.listeners.wanted() {
        return;
    }
    let root = cache_root_state(&request.inputs.codex_home);
    let authority = RemoteInstalledPluginBundleSyncAuthority {
        chatgpt_base_url: request.inputs.config.chatgpt_base_url.clone(),
        auth_mode: request.inputs.auth.auth_mode(),
        account_id: request.inputs.auth.get_account_id(),
        chatgpt_user_id: request.inputs.auth.get_chatgpt_user_id(),
        lifecycle_id: request.inputs.auth.lifecycle_id(),
        is_workspace_account: request.inputs.auth.is_workspace_account(),
    };
    let ready = {
        let mut state = root.lock_state();
        if !request.listeners.wanted() {
            return;
        }
        if !authority.identified() || state.authority.as_ref() != Some(&authority) {
            change_authority(&mut state, Some(authority));
        }
        let generation = state.generation;
        if let Some(active) = state.active.as_mut()
            && active.accepting
            && active.generation == generation
            && request.listeners.on_installed_snapshot.is_none()
        {
            // A new observation ticket must get a fresh pass, not bytes from a
            // different admission (including a pass whose callback already ran).
            active.listeners.append(request.listeners);
            None
        } else {
            if let Some(previous) = state.requested.take() {
                let mut listeners = previous.listeners;
                listeners.append(request.listeners);
                request.listeners = listeners;
            }
            state.requested = Some(request);
            root.take_ready_sync(&mut state)
        }
    };
    if let Some(ready) = ready {
        spawn_remote_installed_plugin_bundle_sync(ready);
    }
}

fn spawn_remote_installed_plugin_bundle_sync(ready: ReadySync) {
    let ReadySync { inputs, registration } = ready;
    let runtime = inputs.runtime.clone();
    runtime.spawn(async move {
        notify_pending_local_cache_change(&registration);
        let cancelled = async {
            tokio::select! {
                _ = registration.wake.notified() => (),
                _ = poll_fn(|cx| {
                    let mut state = registration.root.lock_state();
                    let Some(active) = state.active.as_mut() else {
                        unreachable!("registered bundle sync");
                    };
                    if active.listeners.background
                        || active.listeners.completions.iter_mut().any(|sender| sender.poll_closed(cx).is_pending())
                    {
                        return Poll::Pending;
                    }
                    // Close admission atomically with the last listener leaving;
                    // an equivalent newcomer must create a pass, not join this one.
                    active.accepting = false;
                    Poll::Ready(())
                }) => (),
            }
        };
        let sync = sync_remote_installed_plugin_bundles_with_registration(
            inputs.codex_home.clone(),
            &inputs.config,
            Some(&inputs.auth),
            Arc::clone(&registration),
        );
        let result = tokio::select! {
            biased;
            _ = cancelled => {
                let stale = {
                    let state = registration.root.lock_state();
                    if state.authority_epoch == registration.authority_epoch
                        && state.generation != registration.generation
                    {
                        state.active.as_ref().is_some_and(|active| active.listeners.wanted())
                    } else { false }
                };
                if stale {
                    // Transfer live listeners before the blocking publication
                    // owner releases the active registration.
                    finish_remote_installed_plugin_bundle_sync(
                        inputs, &registration, Err(RemoteInstalledPluginBundleSyncError::Superseded),
                    );
                }
                return;
            }
            result = sync => result,
        };
        finish_remote_installed_plugin_bundle_sync(inputs, &registration, result);
    });
}

fn notify_pending_local_cache_change(registration: &RemoteInstalledPluginBundleSyncGuard) {
    let notify = {
        let mut state = registration.root.lock_state();
        if state.authority_epoch != registration.authority_epoch || !state.refresh_local_cache {
            return;
        }
        let notify = state.active.as_ref().and_then(|active| {
            active.listeners.on_local_cache_changed.clone()
        });
        if notify.is_some() {
            state.refresh_local_cache = false;
        }
        notify
    };
    if let Some(notify) = notify {
        notify();
    }
}

fn finish_remote_installed_plugin_bundle_sync(
    inputs: SyncInputs,
    registration: &RemoteInstalledPluginBundleSyncGuard,
    result: RemoteInstalledPluginBundleSyncResult,
) {
    let outcome = match &result {
        Ok(outcome) | Err(RemoteInstalledPluginBundleSyncError::Partial { outcome, .. }) => {
            Some(outcome)
        }
        Err(_) => None,
    };
    let mut listeners;
    let notify;
    {
        let mut state = registration.root.lock_state();
        if state.authority_epoch != registration.authority_epoch {
            return;
        }
        let Some(active) = state.active.as_mut() else {
            unreachable!("registered bundle sync");
        };
        active.accepting = false;
        listeners = std::mem::take(&mut active.listeners);
        let changed = outcome.is_some_and(RemoteInstalledPluginBundleSyncOutcome::changed_local_cache);
        if outcome.is_some() {
            registration.reported_publication.store(true, Ordering::Relaxed);
        }
        if changed {
            state.refresh_local_cache = true;
        }
        notify = if state.refresh_local_cache {
            listeners.on_local_cache_changed.clone().or_else(|| {
                state.requested.as_ref()?.listeners.on_local_cache_changed.clone()
            })
        } else {
            None
        };
        if notify.is_some() {
            state.refresh_local_cache = false;
        }
        if state.generation != registration.generation {
            // An independent mutation invalidated this observation while it was
            // active. Keep all waiters for the first post-mutation observation.
            let mut trailing = std::mem::take(&mut listeners);
            if let Some(request) = state.requested.as_mut() {
                trailing.append(std::mem::take(&mut request.listeners));
                request.listeners = trailing;
            } else {
                state.requested = Some(SyncRequest { inputs, listeners: trailing });
            }
        }
    }
    if let Some(notify) = notify {
        notify();
    }
    match &result {
        Ok(outcome) => {
            info!(
                installed_plugin_ids = ?outcome.installed_plugin_ids,
                removed_cache_plugin_ids = ?outcome.removed_cache_plugin_ids,
                failed_remote_plugin_ids = ?outcome.failed_remote_plugin_ids,
                "completed remote installed plugin bundle sync"
            );
        }
        Err(err) => warn!(error = %err, "remote installed plugin bundle sync failed"),
    }
    complete_listeners(listeners.completions, result);
}

fn complete_listeners(
    mut listeners: Vec<oneshot::Sender<RemoteInstalledPluginBundleSyncResult>>,
    result: RemoteInstalledPluginBundleSyncResult,
) {
    listeners.retain(|sender| !sender.is_closed());
    if let Some(last) = listeners.pop() {
        if listeners.is_empty() {
            let _ = last.send(result);
        } else {
            let shared = result.map_err(Arc::new);
            for sender in listeners.into_iter().chain([last]) {
                let _ = sender.send(
                    shared.clone().map_err(RemoteInstalledPluginBundleSyncError::Shared),
                );
            }
        }
    }
}

pub async fn sync_remote_installed_plugin_bundles_once(
    codex_home: PathBuf,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<RemoteInstalledPluginBundleSyncOutcome, RemoteInstalledPluginBundleSyncError> {
    let auth = ensure_chatgpt_auth(auth)?.clone();
    let (completion, result) = oneshot::channel();
    enqueue_remote_installed_plugin_bundle_sync(SyncRequest {
        inputs: SyncInputs {
            codex_home,
            config: config.clone(),
            auth,
            runtime: tokio::runtime::Handle::current(),
        },
        listeners: SyncListeners {
            completions: vec![completion],
            ..Default::default()
        },
    });
    result.await.map_err(|_| {
        PluginStoreError::Invalid("remote plugin bundle sync ended without a result".to_string())
    })?
}

impl RemoteInstalledPluginBundleSyncGuard {
    fn is_current(&self) -> bool {
        self.root.lock_state().snapshot_is_current(self.generation)
    }

    fn accept_installed_snapshot(&self, mut snapshot: Option<Vec<RemoteInstalledPlugin>>) {
        let accept = {
            let mut state = self.root.lock_state();
            if !state.snapshot_is_current(self.generation) {
                return;
            }
            state
                .active
                .as_mut()
                .unwrap_or_else(|| unreachable!("registered bundle sync"))
                .listeners
                .on_installed_snapshot
                .take()
        };
        if let Some(accept) = accept {
            // The observer also checks its own authority/ticket after this
            // handoff; never run a manager callback while holding root state.
            if let Some(plugins) = &mut snapshot {
                sort_remote_installed_plugins_by_marketplace(plugins);
            }
            accept(snapshot);
        }
    }
}

impl RemotePluginCacheState {
    fn snapshot_is_current(&self, generation: u64) -> bool {
        self.generation == generation && self.independent_in_flight == 0
    }
}

pub async fn mark_remote_plugin_cache_mutation_in_flight(
    codex_home: &Path,
    marketplace_name: &str,
    plugin_name: &str,
) -> Result<RemotePluginCacheMutationGuard, tokio::task::JoinError> {
    Ok(acquire_remote_plugin_cache_mutation(
        cache_root_state(codex_home),
        marketplace_name,
        plugin_name,
        None,
    ))
}

fn acquire_remote_plugin_cache_mutation(
    root: Arc<RemotePluginCacheRoot>,
    marketplace_name: &str,
    plugin_name: &str,
    sync_registration: Option<Arc<RemoteInstalledPluginBundleSyncGuard>>,
) -> RemotePluginCacheMutationGuard {
    let key = RemotePluginCacheMutationKey {
        marketplace_name: marketplace_name.to_string(),
        plugin_name: plugin_name.to_string(),
    };
    let invalidates_snapshot = sync_registration.is_none();
    {
        let mut state = root.lock_state();
        // A sync's own install is part of its catalog snapshot. Only independent
        // mutations invalidate it; both still participate in exclusion.
        if invalidates_snapshot {
            state.generation = state.generation.wrapping_add(1);
            state.independent_in_flight += 1;
            if let Some(active) = state.active.as_mut() {
                active.accepting = false;
                active.wake.notify_one();
            }
        }
        *state.in_flight.entry(key.clone()).or_default() += 1;
    }
    RemotePluginCacheMutationGuard {
        root,
        key,
        sync_registration,
        invalidates_snapshot,
    }
}

pub(crate) struct RemotePluginCachePublicationGuard<'a> {
    _publication: MutexGuard<'a, ()>,
}

impl RemotePluginCacheRoot {
    fn lock_for_publication(
        &self,
        registration: Option<&RemoteInstalledPluginBundleSyncGuard>,
        stale_entry: Option<&RemotePluginCacheMutationKey>,
    ) -> Result<Option<RemotePluginCachePublicationGuard<'_>>, PluginStoreError> {
        let publication = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = self.lock_state();
        if let Some(registration) = registration
            && !state.snapshot_is_current(registration.generation)
        {
            return Err(PluginStoreError::Invalid(
                "remote plugin bundle snapshot was superseded before publication".to_string(),
            ));
        }
        if stale_entry.is_some_and(|key| state.in_flight.contains_key(key)) {
            return Ok(None);
        }
        if let Some(registration) = registration {
            registration.admitted_publication.store(true, Ordering::Relaxed);
        }
        // Admission is linearized against generation changes under state. A
        // blocking transaction admitted before invalidation keeps publication
        // custody through commit/rollback; later transactions recheck before
        // becoming visible. Invalidation itself never waits for disk.
        Ok(Some(RemotePluginCachePublicationGuard {
            _publication: publication,
        }))
    }
}

impl RemotePluginCacheMutationGuard {
    pub(crate) fn lock_for_publication(
        &self,
    ) -> Result<RemotePluginCachePublicationGuard<'_>, PluginStoreError> {
        self.root
            .lock_for_publication(self.sync_registration.as_deref(), None)
            .map(|guard| guard.unwrap_or_else(|| unreachable!("unconditional publication after generation check")))
    }
}

impl Drop for RemotePluginCacheMutationGuard {
    fn drop(&mut self) {
        let ready = {
            let mut state = self.root.lock_state();
            if self.invalidates_snapshot {
                state.generation = state.generation.wrapping_add(1);
                state.independent_in_flight -= 1;
            }
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                state.in_flight.entry(self.key.clone())
            {
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
            self.root.take_ready_sync(&mut state)
        };
        if let Some(ready) = ready {
            spawn_remote_installed_plugin_bundle_sync(ready);
        }
    }
}

fn remote_plugin_cache_root(codex_home: &Path) -> PathBuf {
    codex_home.join(PLUGINS_CACHE_DIR)
}

fn cache_root_state(codex_home: &Path) -> Arc<RemotePluginCacheRoot> {
    let mut roots = REMOTE_PLUGIN_CACHE_ROOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    roots.retain(|_, root| root.strong_count() != 0);
    let key = remote_plugin_cache_root(codex_home);
    if let Some(root) = roots.get(&key).and_then(std::sync::Weak::upgrade) {
        return root;
    }
    let root = Arc::new(RemotePluginCacheRoot::default());
    roots.insert(key, Arc::downgrade(&root));
    root
}

pub(crate) fn invalidate_remote_installed_plugin_bundle_sync(codex_home: &Path) {
    let root = cache_root_state(codex_home);
    change_authority(&mut root.lock_state(), None);
}
