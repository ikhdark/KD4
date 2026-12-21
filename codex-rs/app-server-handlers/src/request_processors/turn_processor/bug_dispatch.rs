mod classification;

use self::classification::BugClassificationFailure;
use self::classification::classify_bug_claim;

use super::TurnRequestProcessor;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::Arc;
use crate::request_processors::AuthManager;
use crate::request_processors::BugCreateParams;
use crate::request_processors::BugCreateResponse;
use crate::request_processors::CancellationToken;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::Config;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::load_thread;
use codex_app_server_protocol_types::BugCreateStatus;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_state::BugClaim;
use codex_state::BugCreateParams as StateBugCreateParams;
use codex_state::BugStore;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;

// Keep the original tracing filter target after extracting the dispatch worker.
const LOG_TARGET: &str = "codex_app_server_handlers::request_processors::turn_processor";

// Limit auxiliary provider work independently of regular turns. The durable store
// separately enforces one writer and a bounded attempt budget per report.
const MAX_CONCURRENT_BUG_CLASSIFIERS: usize = 4;
pub(super) struct BugDispatch {
    store: tokio::sync::OnceCell<BugStore>,
    started: std::sync::Once,
    wake: tokio::sync::watch::Sender<()>,
    /// A new process cannot infer the authorization behind another queue.
    owner: String,
    route_publication: tokio::sync::Semaphore,
    accepted_routes: tokio::sync::Mutex<BugClassifierRoutes>,
}

impl BugDispatch {
    pub(super) fn new() -> Self {
        Self {
            store: tokio::sync::OnceCell::new(),
            started: std::sync::Once::new(),
            wake: tokio::sync::watch::channel(()).0,
            owner: uuid::Uuid::new_v4().to_string(),
            route_publication: tokio::sync::Semaphore::new(1),
            accepted_routes: tokio::sync::Mutex::default(),
        }
    }
}

impl TurnRequestProcessor {
    pub(crate) async fn bug_create(
        &self,
        params: BugCreateParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.raw_text.trim().is_empty() {
            return Err(invalid_request("bug report text must not be empty"));
        }
        let (thread_id, thread) = load_thread(&self.thread_manager, &params.thread_id).await?;
        let (snapshot, config, auth_manager) = thread.config_snapshot_with_runtime_config().await;
        let cwd = snapshot.cwd().to_string_lossy().into_owned();
        let git_enrichment_cwd = PathUri::from_abs_path(snapshot.cwd()).to_string();
        // Capture identity, not the current credentials. A later login/logout
        // cannot authorize an already accepted report, but token refresh for
        // that same managed identity remains the provider owner's decision.
        let managed_auth_epoch = auth_manager
            .policy_auth_snapshot()
            .map_err(|_| internal_error("could not snapshot classifier authentication"))?
            .0;
        let route = BugClassifierRoute {
            config,
            auth_manager,
            managed_auth_epoch,
            requested_model: snapshot.model,
            session_source: snapshot.session_source,
            originator: snapshot.originator,
        };
        drop(thread);

        let store = self
            .bug_dispatch
            .store
            .get_or_try_init(|| BugStore::open(self.config.sqlite_home.as_path()))
            .await
            .map_err(|_| internal_error("failed to persist bug report"))?;
        // Register the route before the raw row can become visible. A caller
        // dropping the SQLite await cannot leave a committed row bound to a
        // different route. Only independently generated opaque IDs reach disk.
        let publication = self.bug_dispatch.route_publication.acquire().await
            .map_err(|_| internal_error("classifier route publication closed"))?;
        let route_id = self.bug_dispatch.accepted_routes.lock().await.record(thread_id, route);
        let created = store
            .create_for_classifier(StateBugCreateParams {
                raw_text: &params.raw_text,
                thread_id: &params.thread_id,
                cwd: Some(&cwd),
                git_enrichment_cwd: Some(&git_enrichment_cwd),
                repository_root: None,
                git_commit: None,
            }, &self.bug_dispatch.owner, &route_id)
            .await
            .map_err(|_| internal_error("failed to persist bug report"))?;
        drop(publication);
        self.wake_bug_workers(store);

        let response = BugCreateResponse {
            id: created.id,
            display_id: created.display_id,
            status: BugCreateStatus::Pending,
            durable_save_result: true,
        };
        Ok(Some(response.into()))
    }

    pub(crate) fn resume_durable_bug_dispatch(&self) {
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            let home = processor.config.sqlite_home.as_path();
            let restore = async {
                if !tokio::fs::try_exists(home.join(codex_state::BUGS_DB_FILENAME)).await? {
                    return Ok::<_, anyhow::Error>(None);
                }
                processor.bug_dispatch.store.get_or_try_init(|| BugStore::open(home))
                    .await.map(Some)
            };
            tokio::select! {
                biased;
                () = processor.bug_worker_shutdown.cancelled() => {}
                result = restore => match result {
                    Ok(Some(store)) => processor.wake_bug_workers(store),
                    Ok(None) => {},
                    Err(error) => tracing::warn!(target: LOG_TARGET, %error, "could not resume durable bug dispatch"),
                }
            }
        });
    }

    fn wake_bug_workers(&self, store: &BugStore) {
        if self.bug_worker_shutdown.is_cancelled() {
            return;
        }
        self.bug_dispatch.started.call_once(|| {
            for _ in 0..MAX_CONCURRENT_BUG_CLASSIFIERS {
                let processor = self.clone();
                let wake = self.bug_dispatch.wake.subscribe();
                let store = store.clone();
                self.background_tasks.spawn(async move {
                    processor.run_bug_classifier(store, wake).await;
                });
            }

            // Git discovery is optional and never competes for classifier slots.
            let wake = self.bug_dispatch.wake.subscribe();
            let store = store.clone();
            let shutdown = self.bug_worker_shutdown.clone();
            self.background_tasks.spawn(async move {
                run_bug_git_enrichment(store, shutdown, wake).await;
            });
        });
        // Wake idle workers without buffering IDs or thread handles. A
        // change racing an empty queue read is still observed.
        self.bug_dispatch.wake.send_replace(());
    }

    async fn run_bug_classifier(
        &self,
        store: BugStore,
        mut wake: tokio::sync::watch::Receiver<()>,
    ) {
        let shutdown = &self.bug_worker_shutdown;
        let owner = &self.bug_dispatch.owner;
        let mut cursor = 0;
        while !shutdown.is_cancelled() {
            let (id, route_id) = match store.next_unattempted_for(owner, cursor).await {
                Ok(Some(candidate)) => candidate,
                Ok(None) => {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return,
                        update = wake.changed() => {
                            if update.is_err() {
                                return;
                            }
                        }
                    }
                    cursor = 0;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, %error, "could not read durable bug classifier queue");
                    wait_for_bug_store_retry(shutdown).await;
                    continue;
                }
            };
            let claim = match store.claim_unattempted_for(owner, id).await {
                Ok(claim) => claim,
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, bug_id = id, %error, "could not claim durable bug report");
                    wait_for_bug_store_retry(shutdown).await;
                    continue;
                }
            };
            cursor = id;
            let Some(claim) = claim else { continue };
            self.classify_on_accepted_route(&store, claim, &route_id).await;

            if shutdown.is_cancelled() {
                return;
            }
            match store.claim_next_older_for(owner, id).await {
                Ok(Some((claim, route_id))) => {
                    self.classify_on_accepted_route(&store, claim, &route_id).await;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, bug_id = id, %error, "could not claim older bug report");
                }
            }
        }
    }

    async fn classify_on_accepted_route(&self, store: &BugStore, claim: BugClaim, route_id: &str) {
        let route = {
            let Ok(_publication) = self.bug_dispatch.route_publication.acquire().await else { return };
            self.bug_dispatch.accepted_routes.lock().await.get(route_id)
        };
        classify_bug_claim(store, &self.bug_worker_shutdown, claim, async {
            let route = route.ok_or(BugClassificationFailure::ProviderContextUnavailable)?;
            route.auth_manager.check_auth_load()
                .and_then(|()| route.auth_manager.with_policy_auth_epoch(route.managed_auth_epoch, || ()))
                .map_err(|_| BugClassificationFailure::ProviderContextUnavailable)?;
            self.bug_classifier_context(&route).await
        }).await;

        // Keep the exact route for the existing bounded older-retry policy.
        // Serialize retirement with accepted-route reuse and the raw insert.
        let Ok(_publication) = self.bug_dispatch.route_publication.acquire().await else { return };
        match store.has_pending_classifier_route(&self.bug_dispatch.owner, route_id).await {
            Ok(false) => self.bug_dispatch.accepted_routes.lock().await.remove(route_id),
            Ok(true) => {}
            Err(error) => tracing::warn!(target: LOG_TARGET, %error, "could not retire classifier route"),
        }
    }
}

// Store one immutable route per contiguous settings/identity epoch, not one
// CodexThread, task, report, or credential snapshot per row.
#[derive(Default)]
struct BugClassifierRoutes {
    latest: HashMap<ThreadId, String>,
    routes: HashMap<String, (ThreadId, Arc<BugClassifierRoute>)>,
}

impl BugClassifierRoutes {
    fn record(&mut self, thread_id: ThreadId, route: BugClassifierRoute) -> String {
        if let Some(id) = self.latest.get(&thread_id)
            && let Some((_, existing)) = self.routes.get(id)
            && existing.same_as(&route)
        {
            return id.clone();
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.latest.insert(thread_id, id.clone());
        self.routes.insert(id.clone(), (thread_id, Arc::new(route)));
        id
    }

    fn get(&self, id: &str) -> Option<Arc<BugClassifierRoute>> {
        self.routes.get(id).map(|(_, route)| Arc::clone(route))
    }

    fn remove(&mut self, id: &str) {
        if let Some((thread_id, _)) = self.routes.remove(id)
            && self.latest.get(&thread_id).is_some_and(|latest| latest == id)
        {
            self.latest.remove(&thread_id);
        }
    }
}

struct BugClassifierRoute {
    config: Arc<Config>,
    auth_manager: Arc<AuthManager>,
    managed_auth_epoch: u64,
    requested_model: String,
    session_source: SessionSource,
    originator: String,
}

impl BugClassifierRoute {
    fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.config, &other.config)
            && Arc::ptr_eq(&self.auth_manager, &other.auth_manager)
            && self.managed_auth_epoch == other.managed_auth_epoch
            && self.requested_model == other.requested_model
            && self.session_source == other.session_source
            && self.originator == other.originator
    }
}

async fn wait_for_bug_store_retry(shutdown: &CancellationToken) {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
    }
}

async fn run_bug_git_enrichment(
    store: BugStore,
    shutdown: CancellationToken,
    mut wake: tokio::sync::watch::Receiver<()>,
) {
    while !shutdown.is_cancelled() {
        let (cwd, token) = match store.claim_git_enrichment().await {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                let delay = match store.git_lease_retry_delay().await {
                    Ok(delay) => delay,
                    Err(error) => {
                        tracing::warn!(target: LOG_TARGET, %error, "could not read bug Git enrichment leases");
                        wait_for_bug_store_retry(&shutdown).await;
                        continue;
                    }
                };
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    update = wake.changed() => {
                        if update.is_err() {
                            return;
                        }
                    }
                    _ = async {
                        match delay {
                            Some(delay) => tokio::time::sleep(delay).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {}
                }
                continue;
            }
            Err(error) => {
                tracing::warn!(target: LOG_TARGET, %error, "could not claim durable bug Git enrichment");
                wait_for_bug_store_retry(&shutdown).await;
                continue;
            }
        };

        let evidence = if shutdown.is_cancelled() {
            None
        } else if let Some(path) = cwd.parse::<PathUri>().ok().and_then(|uri| uri.to_abs_path().ok()) {
            let discovery = discover_bug_git(&shutdown, path);
            tokio::pin!(discovery);
            loop {
                tokio::select! {
                    biased;
                    evidence = &mut discovery => break evidence,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
                        if let Err(error) = store.renew_git_enrichment(&cwd, &token).await {
                            tracing::warn!(target: LOG_TARGET, %error, "could not renew bug Git enrichment lease");
                        }
                    }
                }
            }
        } else {
            // Never fall back to the display cwd (for example, if the database
            // has been moved across hosts).
            tracing::warn!(target: LOG_TARGET, "bug Git enrichment cwd is not a native path");
            Some((None, None))
        };

        if let Some((repository_root, git_commit)) = evidence {
            let captured_at = chrono::Utc::now().timestamp();
            match store
                .finish_git_enrichment(
                    &cwd,
                    &token,
                    repository_root.as_deref(),
                    git_commit.as_deref(),
                    captured_at,
                )
                .await
            {
                Ok(()) => continue,
                Err(error) => tracing::warn!(target: LOG_TARGET, %error, "could not enrich durable bug reports"),
            }
        }
        if let Err(error) = store.release_git_enrichment(&cwd, &token).await {
            tracing::warn!(target: LOG_TARGET, %error, "could not release bug Git enrichment lease");
        }
        wait_for_bug_store_retry(&shutdown).await;
    }
}

async fn discover_bug_git(
    shutdown: &CancellationToken,
    cwd: AbsolutePathBuf,
) -> Option<(Option<String>, Option<String>)> {
    let root_cwd = cwd.clone();
    let mut root_task = tokio::task::spawn_blocking(move || {
        codex_git_utils::get_git_repo_root(root_cwd.as_path())
            .map(|path| path.to_string_lossy().into_owned())
    });
    let root = async {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                // Abort only if blocking work has not started. Still join it
                // so admission lasts until the lookup actually stops.
                root_task.abort();
                root_task.await
            }
            result = &mut root_task => result,
        }
    };
    let head = async {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => None,
            head = codex_git_utils::get_head_commit_hash(cwd.as_path()) => head.map(|sha| sha.0),
        }
    };
    let (repository_root, git_commit) = tokio::join!(root, head);
    if shutdown.is_cancelled() {
        return None;
    }
    let repository_root = repository_root.unwrap_or_else(|error| {
        tracing::warn!(target: LOG_TARGET, %error, "could not discover bug report Git root");
        None
    });
    Some((repository_root, git_commit))
}
