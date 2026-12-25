use std::future::poll_fn;
use std::num::NonZero;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Poll;

use codex_app_server_protocol_types::FuzzyFileSearchIncompletenessDetail;
use codex_app_server_protocol_types::FuzzyFileSearchIncompletenessReason;
use codex_app_server_protocol_types::FuzzyFileSearchMatchType;
use codex_app_server_protocol_types::FuzzyFileSearchResponse;
use codex_app_server_protocol_types::FuzzyFileSearchResult;
use codex_app_server_protocol_types::FuzzyFileSearchSessionCompletedNotification;
use codex_app_server_protocol_types::FuzzyFileSearchSessionUpdatedNotification;
use codex_app_server_protocol_types::FuzzyFileSearchWalkLimit;
use codex_app_server_protocol_types::ServerNotification;
use codex_file_search as file_search;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessageSender;

const MATCH_LIMIT_NONZERO: &str = "MATCH_LIMIT should be a valid non-zero usize";

const MATCH_LIMIT: usize = 50;
const MAX_THREADS: usize = 12;

/// One-shot and session fuzzy searches alive in this server.
static LIVE_SEARCHES: AtomicUsize = AtomicUsize::new(0);

/// One search's share of the server-wide matcher thread budget. Each search
/// still owns its matcher pool, index and cancellation; only the pool size
/// depends on how many other searches were alive when it started.
struct SearchThreadShare(());

impl SearchThreadShare {
    /// `replaces_live_search` leaves out the search this one supersedes, which
    /// is still alive while its replacement starts.
    fn acquire(replaces_live_search: bool) -> (Self, NonZero<usize>) {
        let others = LIVE_SEARCHES
            .fetch_add(1, Ordering::Relaxed)
            .saturating_sub(usize::from(replaces_live_search));
        let cores = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(1);
        let threads = cores.min(MAX_THREADS) / (others + 1);
        (
            Self(()),
            NonZero::new(threads).unwrap_or(NonZero::<usize>::MIN),
        )
    }
}

impl Drop for SearchThreadShare {
    fn drop(&mut self) {
        LIVE_SEARCHES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) async fn run_fuzzy_file_search(
    query: String,
    roots: Vec<String>,
    cancellation_flag: Arc<AtomicBool>,
    replaces_live_search: bool,
) -> anyhow::Result<FuzzyFileSearchResponse> {
    if roots.is_empty() || query.is_empty() {
        return Ok(FuzzyFileSearchResponse {
            walk_complete: roots.is_empty(),
            incompleteness_reasons: (!roots.is_empty())
                .then(|| vec![FuzzyFileSearchIncompletenessReason::SkippedEmptyQuery]),
            ..Default::default()
        });
    }

    #[expect(clippy::expect_used)]
    let limit = NonZero::new(MATCH_LIMIT).expect(MATCH_LIMIT_NONZERO);

    let (thread_share, threads) = SearchThreadShare::acquire(replaces_live_search);
    let search_dirs: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();

    let result = tokio::task::spawn_blocking(move || {
        // Held until the search returns, including after its request is dropped.
        let _thread_share = thread_share;
        file_search::run(
            query.as_str(),
            search_dirs,
            file_search::FileSearchOptions {
                limit,
                threads,
                compute_indices: true,
                ..Default::default()
            },
            Some(cancellation_flag),
        )
    })
    .await??;
    Ok(FuzzyFileSearchResponse {
        files: collect_files(&result.matches),
        total_match_count: result.total_match_count,
        scanned_file_count: result.scanned_file_count,
        walk_complete: result.walk_complete,
        incompleteness_reasons: collect_incompleteness_reasons(&result.incompleteness_reasons),
        incompleteness_details: collect_incompleteness_details(&result.incompleteness_details),
    })
}

pub(crate) struct FuzzyFileSearchSession {
    session: file_search::FileSearchSession,
    shared: Arc<SessionShared>,
    delivery_relay: DeliveryRelay,
    _thread_share: SearchThreadShare,
}

impl FuzzyFileSearchSession {
    pub(crate) fn update_query(&self, query: String, query_id: Option<String>) {
        if self.shared.canceled.load(Ordering::Relaxed) {
            return;
        }
        {
            #[expect(clippy::unwrap_used)]
            let mut latest_query = self.shared.latest_query.lock().unwrap();
            let generation = self.session.update_query(&query);
            *latest_query = SessionQuery {
                text: query,
                generation,
                id: query_id,
            };
            self.shared.query_changed.notify_waiters();
        }
    }
}

impl Drop for FuzzyFileSearchSession {
    fn drop(&mut self) {
        {
            // Stop and replacement take the same fence as notification admission.
            let _latest_query = self
                .shared
                .latest_query
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.shared.canceled.store(true, Ordering::Relaxed);
        }
        self.delivery_relay.cancel();
    }
}

pub(crate) fn start_fuzzy_file_search_session(
    connection_id: ConnectionId,
    session_id: String,
    roots: Vec<String>,
    outgoing: Arc<OutgoingMessageSender>,
    replaces_live_session: bool,
) -> anyhow::Result<FuzzyFileSearchSession> {
    #[expect(clippy::expect_used)]
    let limit = NonZero::new(MATCH_LIMIT).expect(MATCH_LIMIT_NONZERO);
    let (thread_share, threads) = SearchThreadShare::acquire(replaces_live_session);
    let search_dirs: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    let canceled = Arc::new(AtomicBool::new(false));

    let shared = Arc::new(SessionShared {
        connection_id,
        session_id,
        latest_query: Mutex::new(SessionQuery::default()),
        outgoing,
        pending_deliveries: Mutex::new(PendingDeliveries::default()),
        delivery_ready: Notify::new(),
        query_changed: Notify::new(),
        completion_ready: Notify::new(),
        delivery_cancellation: CancellationToken::new(),
        canceled: canceled.clone(),
    });

    let reporter = Arc::new(SessionReporterImpl {
        shared: shared.clone(),
    });
    let session = file_search::create_session(
        search_dirs,
        file_search::FileSearchOptions {
            limit,
            threads,
            compute_indices: true,
            ..Default::default()
        },
        reporter,
        Some(canceled),
    )?;
    let delivery_relay = DeliveryRelay::start(shared.clone());

    Ok(FuzzyFileSearchSession {
        session,
        shared,
        delivery_relay,
        _thread_share: thread_share,
    })
}

struct SessionShared {
    connection_id: ConnectionId,
    session_id: String,
    latest_query: Mutex<SessionQuery>,
    outgoing: Arc<OutgoingMessageSender>,
    pending_deliveries: Mutex<PendingDeliveries>,
    delivery_ready: Notify,
    query_changed: Notify,
    completion_ready: Notify,
    delivery_cancellation: CancellationToken,
    canceled: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
struct SessionQuery {
    text: String,
    generation: usize,
    id: Option<String>,
}

impl SessionQuery {
    fn matches(&self, query: &str, generation: usize) -> bool {
        self.text == query && self.generation == generation
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliveryKind {
    Update,
    Completion,
}

struct QueuedDelivery {
    kind: DeliveryKind,
    query: String,
    generation: usize,
    notification: ServerNotification,
}

#[derive(Default)]
struct PendingDeliveries {
    update: Option<QueuedDelivery>,
    completion: Option<QueuedDelivery>,
}

impl PendingDeliveries {
    fn enqueue(&mut self, kind: DeliveryKind, delivery: QueuedDelivery) {
        match kind {
            DeliveryKind::Update => {
                if !self.completion.as_ref().is_some_and(|completion| completion.generation == delivery.generation) {
                    self.update = Some(delivery);
                }
            }
            DeliveryKind::Completion => {
                if self.update.as_ref().is_some_and(|update| update.generation == delivery.generation) {
                    self.update = None;
                }
                self.completion = Some(delivery);
            }
        }
    }

    fn take_next(&mut self) -> Option<QueuedDelivery> {
        self.completion.take().or_else(|| self.update.take())
    }
}

impl SessionShared {
    fn enqueue_delivery(
        &self,
        kind: DeliveryKind,
        query: String,
        generation: usize,
        notification: ServerNotification,
    ) {
        if self.canceled.load(Ordering::Relaxed) {
            return;
        }
        #[expect(clippy::unwrap_used)]
        self.pending_deliveries.lock().unwrap().enqueue(
            kind,
            QueuedDelivery {
                kind,
                query,
                generation,
                notification,
            },
        );
        if kind == DeliveryKind::Completion {
            self.completion_ready.notify_waiters();
        }
        self.delivery_ready.notify_one();
    }

    async fn progress_superseded(&self, generation: usize) {
        loop {
            let completed = self.completion_ready.notified();
            tokio::pin!(completed);
            completed.as_mut().enable();
            #[expect(clippy::unwrap_used)]
            let superseded = self.pending_deliveries.lock().unwrap().completion.as_ref()
                .is_some_and(|completion| completion.generation == generation);
            if superseded {
                return;
            }
            completed.await;
        }
    }

    fn query_is_current(&self, query: &str, generation: usize) -> bool {
        #[expect(clippy::unwrap_used)]
        let latest_query = self.latest_query.lock().unwrap();
        latest_query.matches(query, generation)
    }
}

struct DeliveryRelay {
    cancellation: CancellationToken,
    task: JoinHandle<()>,
}

impl DeliveryRelay {
    fn start(shared: Arc<SessionShared>) -> Self {
        let cancellation = shared.delivery_cancellation.clone();
        let task = tokio::spawn(run_delivery_relay(shared));
        Self { cancellation, task }
    }

    fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for DeliveryRelay {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.task.abort();
    }
}

async fn run_delivery_relay(shared: Arc<SessionShared>) {
    let mut last_progress = None;
    loop {
        let notified = shared.delivery_ready.notified();
        let delivery = {
            #[expect(clippy::unwrap_used)]
            shared.pending_deliveries.lock().unwrap().take_next()
        };
        let Some(delivery) = delivery else {
            tokio::select! {
                biased;
                _ = shared.delivery_cancellation.cancelled() => return,
                _ = notified => continue,
            }
        };
        let query_changed = shared.query_changed.notified();
        tokio::pin!(query_changed);
        query_changed.as_mut().enable();
        if shared.canceled.load(Ordering::Relaxed) || !shared.query_is_current(&delivery.query, delivery.generation) {
            continue;
        }
        // A new count alone does not warrant sending the same files again.
        // Compare to the last send, not a snapshot the relay may have superseded.
        let progress = if let ServerNotification::FuzzyFileSearchSessionUpdated(update) =
            &delivery.notification
        {
            if last_progress.as_ref().is_some_and(|(generation, files, walk_complete)| {
                *generation == delivery.generation
                    && files == &update.files
                    && *walk_complete == update.walk_complete
            }) {
                continue;
            }
            Some((delivery.generation, update.files.clone(), update.walk_complete))
        } else {
            None
        };
        let recipients = [shared.connection_id];
        let mut send = shared
            .outgoing
            .send_server_notification_to_connections(&recipients, delivery.notification);
        let send_if_current = poll_fn(|cx| {
            #[expect(clippy::unwrap_used)]
            let latest_query = shared.latest_query.lock().unwrap();
            if shared.canceled.load(Ordering::Relaxed)
                || !latest_query.matches(&delivery.query, delivery.generation)
            {
                return Poll::Ready(false);
            }

            // The sender admits the envelope synchronously during a poll.
            // Share this fence with update and stop until that poll returns,
            // but never hold it while waiting for transport capacity.
            send.as_mut().poll(cx).map(|()| true)
        });
        tokio::select! {
            biased;
            _ = shared.delivery_cancellation.cancelled() => return,
            _ = query_changed => continue,
            _ = shared.progress_superseded(delivery.generation), if delivery.kind == DeliveryKind::Update => continue,
            attempted = send_if_current => {
                if attempted && let Some(progress) = progress {
                    last_progress = Some(progress);
                }
            }
        }
    }
}

struct SessionReporterImpl {
    shared: Arc<SessionShared>,
}

impl SessionReporterImpl {
    fn current_query(&self, snapshot: &file_search::FileSearchSnapshot) -> Option<SessionQuery> {
        if self.shared.canceled.load(Ordering::Relaxed) {
            return None;
        }
        #[expect(clippy::unwrap_used)]
        let latest = self.shared.latest_query.lock().unwrap();
        latest
            .matches(&snapshot.query, snapshot.generation)
            .then(|| latest.clone())
    }

    fn send_snapshot(&self, snapshot: &file_search::FileSearchSnapshot) {
        let Some(SessionQuery { text: query, id, .. }) = self.current_query(snapshot) else {
            return;
        };

        let files = if query.is_empty() {
            Vec::new()
        } else {
            collect_files(&snapshot.matches)
        };

        let notification = ServerNotification::FuzzyFileSearchSessionUpdated(
            FuzzyFileSearchSessionUpdatedNotification {
                session_id: self.shared.session_id.clone(),
                query: query.clone(),
                query_id: id,
                files,
                total_match_count: if query.is_empty() {
                    0
                } else {
                    snapshot.total_match_count
                },
                scanned_file_count: snapshot.scanned_file_count,
                walk_complete: snapshot.walk_complete
                    && snapshot.match_complete
                    && !snapshot.cancelled,
            },
        );
        self.shared
            .enqueue_delivery(DeliveryKind::Update, query, snapshot.generation, notification);
    }

    fn send_complete(&self, snapshot: &file_search::FileSearchSnapshot) {
        let Some(SessionQuery { text: query, id, .. }) = self.current_query(snapshot) else {
            return;
        };
        let notification = ServerNotification::FuzzyFileSearchSessionCompleted(
            FuzzyFileSearchSessionCompletedNotification {
                session_id: self.shared.session_id.clone(),
                query: query.clone(),
                query_id: id,
                results: Some(FuzzyFileSearchResponse {
                    files: if query.is_empty() {
                        Vec::new()
                    } else {
                        collect_files(&snapshot.matches)
                    },
                    total_match_count: if query.is_empty() {
                        0
                    } else {
                        snapshot.total_match_count
                    },
                    scanned_file_count: snapshot.scanned_file_count,
                    walk_complete: snapshot.walk_complete
                        && snapshot.match_complete
                        && !snapshot.cancelled,
                    incompleteness_reasons: collect_incompleteness_reasons(
                        &snapshot.incompleteness_reasons,
                    ),
                    incompleteness_details: collect_incompleteness_details(
                        &snapshot.incompleteness_details,
                    ),
                }),
                cancelled: snapshot.cancelled,
            },
        );
        self.shared
            .enqueue_delivery(DeliveryKind::Completion, query, snapshot.generation, notification);
    }
}

impl file_search::SessionReporter for SessionReporterImpl {
    fn on_update(&self, snapshot: &file_search::FileSearchSnapshot) {
        self.send_snapshot(snapshot);
    }

    fn on_complete(&self, _query: &str) {}

    fn on_complete_snapshot(&self, snapshot: &file_search::FileSearchSnapshot) {
        self.send_complete(snapshot);
    }
}

fn collect_incompleteness_reasons(
    reasons: &[file_search::FileSearchIncompletenessReason],
) -> Option<Vec<FuzzyFileSearchIncompletenessReason>> {
    (!reasons.is_empty()).then(|| reasons.iter().copied().map(incompleteness_reason).collect())
}

fn incompleteness_reason(
    reason: file_search::FileSearchIncompletenessReason,
) -> FuzzyFileSearchIncompletenessReason {
    use file_search::FileSearchIncompletenessReason as Reason;
    match reason {
        Reason::WalkLimit => FuzzyFileSearchIncompletenessReason::WalkLimit,
        Reason::TraversalError => FuzzyFileSearchIncompletenessReason::TraversalError,
        Reason::IgnoreFileError => FuzzyFileSearchIncompletenessReason::IgnoreFileError,
        Reason::UnsupportedPath => FuzzyFileSearchIncompletenessReason::UnsupportedPath,
        Reason::Cancelled => FuzzyFileSearchIncompletenessReason::Cancelled,
    }
}

fn collect_incompleteness_details(
    details: &[file_search::FileSearchIncompletenessDetail],
) -> Option<Vec<FuzzyFileSearchIncompletenessDetail>> {
    use file_search::FileSearchWalkLimit as Limit;
    (!details.is_empty()).then(|| {
        details
            .iter()
            .map(|detail| FuzzyFileSearchIncompletenessDetail {
                reason: incompleteness_reason(detail.reason),
                walk_limit: detail.walk_limit.map(|limit| match limit {
                    Limit::Depth => FuzzyFileSearchWalkLimit::Depth,
                    Limit::Directories => FuzzyFileSearchWalkLimit::Directories,
                    Limit::Entries => FuzzyFileSearchWalkLimit::Entries,
                    Limit::RawEntries => FuzzyFileSearchWalkLimit::RawEntries,
                }),
                occurrences: detail.occurrences,
                path: detail.path.clone(),
                message: detail.message.clone(),
            })
            .collect()
    })
}

fn collect_files(matches: &[file_search::FileMatch]) -> Vec<FuzzyFileSearchResult> {
    // The engine chooses top-k using the full relevance key. Keep its ordering.
    matches
        .iter()
        .map(|m| {
            let file_name = m.path.file_name().unwrap_or_default();
            FuzzyFileSearchResult {
                root: m.root.to_string_lossy().to_string(),
                path: m.path.to_string_lossy().to_string(),
                match_type: match m.match_type {
                    file_search::MatchType::File => FuzzyFileSearchMatchType::File,
                    file_search::MatchType::Directory => FuzzyFileSearchMatchType::Directory,
                },
                file_name: file_name.to_string_lossy().to_string(),
                score: m.score,
                indices: m.indices.clone(),
            }
        })
        .collect()
}

