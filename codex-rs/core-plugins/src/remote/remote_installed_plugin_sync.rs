use super::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
use super::REMOTE_GLOBAL_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use super::RemoteInstalledPlugin;
use super::RemotePluginCatalogError;
use super::RemotePluginDirectoryItem;
use super::RemotePluginScope;
use super::RemotePluginServiceConfig;
use super::ensure_chatgpt_auth;
use super::fetch_installed_plugins_for_scope_with_download_url;
use super::remote_installed_plugin_to_cache_entry;
use super::sort_remote_installed_plugins_by_marketplace;
use crate::store::PLUGINS_CACHE_DIR;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::is_reserved_plugin_cache_entry;
use crate::store::plugin_cache_entry_from_transaction_record;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use codex_protocol::auth::AuthMode;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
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
use tokio::task::JoinSet;
use tracing::info;
use tracing::warn;

const MAX_CONCURRENT_BUNDLE_INSTALLS: usize = 4;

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
    proxy_policy: codex_http_client::OutboundProxyPolicy,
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
        proxy_policy: request.inputs.config.outbound_proxy_policy(),
        auth_mode: request.inputs.auth.api_auth_mode(),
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
                    let active = state.active.as_mut().expect("registered bundle sync");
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
        let active = state.active.as_mut().expect("registered bundle sync");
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

async fn sync_remote_installed_plugin_bundles_with_registration(
    codex_home: PathBuf,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
) -> RemoteInstalledPluginBundleSyncResult {
    let mut outcome = RemoteInstalledPluginBundleSyncOutcome::default();
    let result =
        sync_remote_installed_plugin_bundles_inner(codex_home, config, auth, &mut outcome, registration)
            .await;
    outcome.installed_plugin_ids.sort();
    outcome.installed_plugin_ids.dedup();
    outcome.removed_cache_plugin_ids.sort();
    outcome.failed_remote_plugin_ids.sort();
    outcome.failed_remote_plugin_ids.dedup();
    match result {
        Ok(()) => Ok(outcome),
        Err(source) if outcome.changed_local_cache() => {
            Err(RemoteInstalledPluginBundleSyncError::Partial {
                outcome,
                source: Box::new(source),
            })
        }
        Err(err) => Err(err),
    }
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
                .expect("registered bundle sync")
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

struct BundleCandidate {
    plugin: RemotePluginDirectoryItem,
    local_id: PluginId,
}

impl BundleCandidate {
    fn release_version(&self) -> Option<&str> {
        self.plugin
            .release
            .version
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
    }
}

type CacheInspection = Option<Result<(), PluginStoreError>>;

fn inspect_cached_bundle(
    store: &PluginStore,
    candidate: &BundleCandidate,
    registration: &RemoteInstalledPluginBundleSyncGuard,
) -> CacheInspection {
    let lease = store.read_plugin(&candidate.local_id).ok()?;
    if !registration.is_current() {
        return Some(Ok(()));
    }
    if !candidate.release_version().is_some_and(|expected| {
        lease.root.as_ref().and_then(|root| root.as_path().file_name())
            .and_then(std::ffi::OsStr::to_str) == Some(expected)
    }) {
        return None;
    }
    // Equal version strings are not provenance. Reacquire a verified
    // bundle instead of attributing unidentified cached bytes to the inventory.
    match store.remote_plugin_id(&candidate.local_id) {
        Ok(Some(existing)) if existing == candidate.plugin.id => Some(Ok(())),
        Ok(_) => None,
        Err(err) => Some(Err(err)),
    }
}

async fn sync_remote_installed_plugin_bundles_inner(
    codex_home: PathBuf,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    outcome: &mut RemoteInstalledPluginBundleSyncOutcome,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
) -> Result<(), RemoteInstalledPluginBundleSyncError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let fetch = |scope| async move {
        let items = fetch_installed_plugins_for_scope_with_download_url(
            config, auth, scope, /*include_download_urls*/ true,
        )
        .await?;
        let projected = items
            .iter()
            .map(remote_installed_plugin_to_cache_entry)
            .collect::<Result<Vec<_>, _>>()?;
        Ok::<_, RemotePluginCatalogError>((items, projected))
    };
    let (global, workspace, user) = tokio::join!(
        fetch(RemotePluginScope::Global),
        fetch(RemotePluginScope::Workspace),
        fetch(RemotePluginScope::User),
    );

    let mut scope_failure = None;
    let mut installed_snapshot = Vec::new();
    let mut installed_names = BTreeMap::<String, BTreeSet<String>>::new();
    let mut candidates = BTreeMap::<String, Vec<BundleCandidate>>::new();
    for (scope, result) in [
        (RemotePluginScope::Global, global),
        (RemotePluginScope::Workspace, workspace),
        (RemotePluginScope::User, user),
    ] {
        let (items, projected) = match result {
            Ok(scope) => scope,
            Err(error) => {
                warn!(?scope, %error, "remote installed plugin inventory scope failed");
                scope_failure.get_or_insert(error);
                continue;
            }
        };
        for (item, projected) in items.into_iter().zip(projected) {
            let plugin = item.plugin;
            let marketplace = &projected.marketplace_name;
            installed_names
                .entry(marketplace.clone())
                .or_default()
                .insert(installed_cache_entry_name(&plugin.name).into_owned());
            match PluginId::new(plugin.name.clone(), marketplace.clone()) {
                Ok(local_id) => {
                    // A group keeps catalog order for colliding destinations,
                    // including case-only aliases on case-insensitive filesystems.
                    candidates
                        .entry(local_id.as_key().to_ascii_lowercase())
                        .or_default()
                        .push(BundleCandidate { plugin, local_id });
                }
                Err(error) => {
                    warn!(
                        remote_plugin_id = %plugin.id, plugin = %plugin.name, %marketplace, %error,
                        "skipping remote installed plugin with invalid local cache id"
                    );
                    outcome.failed_remote_plugin_ids.push(plugin.id);
                }
            }
            installed_snapshot.push(projected);
        }
    }
    registration.accept_installed_snapshot(scope_failure.is_none().then_some(installed_snapshot));
    if !registration.is_current() {
        return Ok(());
    }
    if candidates.is_empty()
        && let Some(error) = scope_failure.take()
    {
        return Err(error.into());
    }

    let runtime = tokio::runtime::Handle::current();
    let cache_registration = Arc::clone(&registration);
    let store_home = codex_home.clone();
    let (store, inspected) = tokio::task::spawn_blocking(move || {
        let store = PluginStore::try_new(store_home)?;
        // One blocking dispatch for every first-entry cache inspection; fully
        // cached inventories never create the per-group async download tasks.
        let mut misses = Vec::new();
        let mut failed = Vec::new();
        for group in candidates.into_values() {
            let mut group = group.into_iter();
            let Some(candidate) = group.next() else { continue; };
            let conflicts = group.filter(|other| {
                candidate.plugin.id != other.plugin.id
                    || candidate.release_version() != other.release_version()
            }).collect::<Vec<_>>();
            if !conflicts.is_empty() {
                // Multiple desired identities for one local slot are an
                // inventory conflict, not a chain of successive replacements.
                warn!(local_plugin_id = %candidate.local_id.as_key(), "conflicting remote plugin declarations; keeping the existing committed bundle");
                failed.push(candidate.plugin.id);
                failed.extend(conflicts.into_iter().map(|other| other.plugin.id));
                continue;
            }
            match inspect_cached_bundle(&store, &candidate, &cache_registration) {
                Some(Ok(())) => {}
                Some(Err(error)) => record_identity_failure(&candidate, &error, &mut failed),
                None => misses.push(candidate),
            }
        }
        Ok::<_, PluginStoreError>((store, (misses, failed)))
    })
    .await??;
    let (misses, failed) = inspected;
    outcome.failed_remote_plugin_ids.extend(failed);

    let mut queued = misses.into_iter();
    let mut tasks = JoinSet::new();
    let mut install_error = None;
    loop {
        while tasks.len() < MAX_CONCURRENT_BUNDLE_INSTALLS {
            let Some(candidate) = queued.next() else {
                break;
            };
            tasks.spawn(install_bundle_group(
                store.clone(),
                config.clone(),
                Arc::clone(&registration),
                candidate,
            ));
        }
        let Some(result) = tasks.join_next().await else {
            break;
        };
        match result {
            Ok((installed, failed, error)) => {
                outcome.installed_plugin_ids.extend(installed);
                outcome.failed_remote_plugin_ids.extend(failed);
                if install_error.is_none() {
                    install_error = error;
                }
            }
            Err(error) => {
                install_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = install_error {
        return Err(error.into());
    }
    if let Some(error) = scope_failure {
        // Partial inventory can authorize installs, never the retirement of
        // any absent name: neither workspace nor user responses are disjoint.
        return Err(error.into());
    }

    let (removed, result) = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        let mut retired = Vec::new();
        let result = retire_stale_remote_plugin_caches(
            &codex_home,
            &installed_names,
            &registration,
            &mut removed,
            &mut retired,
        );
        drop(registration);
        // Detached paths are private and reserved. Their recursive disposal
        // neither owns the active sync nor delays logical-change notification.
        if !retired.is_empty() {
            runtime.spawn_blocking(move || dispose_retired_bundle_caches(retired));
        }
        (removed, result)
    })
    .await?;
    outcome.removed_cache_plugin_ids = removed;
    result.map_err(RemoteInstalledPluginBundleSyncError::CacheRemove)
}

fn record_identity_failure(
    candidate: &BundleCandidate,
    error: &PluginStoreError,
    failed: &mut Vec<String>,
) {
    warn!(
        remote_plugin_id = %candidate.plugin.id,
        plugin = %candidate.plugin.name,
        marketplace = %candidate.local_id.marketplace_name(),
        %error,
        "failed to persist identity for cached remote installed plugin"
    );
    failed.push(candidate.plugin.id.clone());
}

async fn install_bundle_group(
    store: PluginStore,
    config: RemotePluginServiceConfig,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
    candidate: BundleCandidate,
) -> (Vec<String>, Vec<String>, Option<tokio::task::JoinError>) {
    let mut installed = Vec::new();
    let mut failed = Vec::new();
    if !registration.is_current() {
        return (installed, failed, None);
    }
    let plugin = &candidate.plugin;
    let marketplace = candidate.local_id.marketplace_name();
    let bundle = match crate::remote_bundle::validate_remote_plugin_bundle(
        &plugin.id,
        marketplace,
        &plugin.name,
        candidate.release_version(),
        plugin.release.bundle_download_url.as_deref(),
        plugin.release.app_manifest.clone(),
    ) {
        Ok(bundle) => bundle,
        Err(error) => {
            warn!(
                remote_plugin_id = %plugin.id, plugin = %plugin.name, %marketplace, %error,
                "skipping remote installed plugin bundle download"
            );
            failed.push(plugin.id.clone());
            return (installed, failed, None);
        }
    };
    let mutation = acquire_remote_plugin_cache_mutation(
        Arc::clone(&registration.root),
        marketplace,
        &plugin.name,
        Some(Arc::clone(&registration)),
    );
    match crate::remote_bundle::download_and_install_remote_plugin_bundle_with_guard(
        store.codex_home().as_path().to_path_buf(),
        bundle,
        &config.http_clients,
        mutation,
    )
    .await
    {
        Ok(result) => installed.push(result.plugin_id.as_key()),
        Err(error) => {
            warn!(
                remote_plugin_id = %plugin.id, plugin = %plugin.name, %marketplace, %error,
                "failed to download remote installed plugin bundle"
            );
            failed.push(plugin.id.clone());
        }
    }
    (installed, failed, None)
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

impl RemoteInstalledPluginBundleSyncGuard {
    fn lock_for_publication(&self) -> Result<RemotePluginCachePublicationGuard<'_>, PluginStoreError> {
        self.root
            .lock_for_publication(Some(self), None)
            .map(|guard| guard.expect("unconditional publication after generation check"))
    }
}

impl RemotePluginCacheMutationGuard {
    pub(crate) fn lock_for_publication(
        &self,
    ) -> Result<RemotePluginCachePublicationGuard<'_>, PluginStoreError> {
        self.root
            .lock_for_publication(self.sync_registration.as_deref(), None)
            .map(|guard| guard.expect("unconditional publication after generation check"))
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

fn installed_cache_entry_name(name: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(name.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(name)
    }
}

fn retire_stale_remote_plugin_caches(
    codex_home: &Path,
    installed_plugin_names_by_marketplace: &BTreeMap<String, BTreeSet<String>>,
    registration: &RemoteInstalledPluginBundleSyncGuard,
    removed_cache_plugin_ids: &mut Vec<String>,
    retired_dirs: &mut Vec<tempfile::TempDir>,
) -> Result<(), String> {
    if !registration.is_current() {
        return Ok(());
    }
    for marketplace_name in [
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
    ] {
        let marketplace_root = remote_plugin_cache_root(codex_home).join(marketplace_name);
        if !marketplace_root.exists() {
            continue;
        }
        let installed_plugin_names = installed_plugin_names_by_marketplace.get(marketplace_name);
        for entry in fs::read_dir(&marketplace_root).map_err(|err| {
            format!(
                "failed to read remote plugin cache directory {}: {err}",
                marketplace_root.display()
            )
        })? {
            if !registration.is_current() {
                return Ok(());
            }
            let entry = entry.map_err(|err| {
                format!(
                    "failed to enumerate remote plugin cache directory {}: {err}",
                    marketplace_root.display()
                )
            })?;
            let plugin_name = entry.file_name().into_string().map_err(|file_name| {
                format!(
                    "remote plugin cache entry under {} is not valid UTF-8: {:?}",
                    marketplace_root.display(),
                    file_name
                )
            })?;
            // A crashed replacement can leave only its record and private
            // backup. Reconcile the same logical entry even without a public
            // directory, or a later read could restore it after retirement.
            let plugin_name =
                if let Some(name) = plugin_cache_entry_from_transaction_record(&plugin_name) {
                    name.to_string()
                } else if is_reserved_plugin_cache_entry(&plugin_name) {
                    continue;
                } else {
                    plugin_name
                };
            if installed_plugin_names.is_some_and(|names|
                names.contains(installed_cache_entry_name(&plugin_name).as_ref())
            ) {
                continue;
            }

            let cache_path = marketplace_root.join(&plugin_name);
            let _entry_lock = match crate::store::try_lock_plugin_cache_entry(&cache_path) {
                Ok(lock) => lock,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(error) => {
                    return Err(format!(
                        "failed to own stale plugin cache entry {}: {error}",
                        cache_path.display()
                    ));
                }
            };
            let key = RemotePluginCacheMutationKey {
                marketplace_name: marketplace_name.to_string(),
                plugin_name: plugin_name.clone(),
            };
            let _publication = match registration
                .root
                .lock_for_publication(Some(registration), Some(&key))
            {
                Ok(Some(publication)) => publication,
                Ok(None) => continue,
                Err(_) => return Ok(()),
            };
            crate::store::recover_plugin_cache_entry(codex_home, &cache_path).map_err(|err| {
                format!("failed to recover stale plugin cache entry {}: {err}", cache_path.display())
            })?;
            if !cache_path.try_exists().map_err(|err| {
                format!("failed to inspect recovered plugin cache entry {}: {err}", cache_path.display())
            })? {
                continue;
            }
            let retired = tempfile::Builder::new()
                .prefix(".plugin-stale-")
                .tempdir_in(&marketplace_root)
                .map_err(|err| {
                    format!("failed to stage stale remote plugin cache removal: {err}")
                })?;
            fs::rename(&cache_path, retired.path().join("stale-plugin-root")).map_err(|err| {
                format!(
                    "failed to retire stale remote plugin cache entry {}: {err}",
                    cache_path.display()
                )
            })?;
            let plugin_key = PluginId::new(plugin_name.clone(), marketplace_name.to_string())
                .map(|plugin_id| plugin_id.as_key())
                .unwrap_or_else(|_| format!("{plugin_name}@{marketplace_name}"));
            removed_cache_plugin_ids.push(plugin_key);
            retired_dirs.push(retired);
        }
    }

    Ok(())
}

fn dispose_retired_bundle_caches(retired_dirs: Vec<tempfile::TempDir>) {
    for retired in retired_dirs {
        let retired_path = retired.path().to_path_buf();
        if let Err(error) = retired.close() {
            warn!(
                path = %retired_path.display(), %error,
                "failed to dispose of retired remote plugin cache"
            );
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
