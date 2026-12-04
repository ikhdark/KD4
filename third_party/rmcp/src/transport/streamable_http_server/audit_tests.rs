use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use http::{StatusCode, header};
use tokio::sync::Notify;

use super::*;
use crate::{
    ServerHandler,
    model::{CustomNotification, InitializeResult},
    transport::streamable_http_server::session::{
        EventStream, SessionStoreError, local::LocalSessionManager, never::NeverSessionManager,
        store::SessionLease,
    },
};

const WAIT: Duration = Duration::from_secs(5);
const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"fixture","version":"1"},"capabilities":{}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const PING: &str = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;


fn request(method: Method, id: Option<&str>, data: &'static str) -> Request<Full<Bytes>> {
    let mut builder = Request::builder().method(method)
        .uri("http://localhost/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, JSON_MIME_TYPE);
    if let Some(id) = id {
        builder = builder.header(HEADER_SESSION_ID, id);
    }
    builder.body(Full::new(Bytes::from_static(data.as_bytes()))).unwrap()
}

#[derive(Default)]
struct Fixture {
    restore_started: Notify,
    allow_restore: Notify,
    restores: AtomicUsize,
    custom: Notify,
    init_client: Mutex<Option<String>>,
}

#[derive(Clone, Default)]
struct Handler(Arc<Fixture>);

impl ServerHandler for Handler {
    async fn initialize(
        &self,
        params: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        if context.extensions.get::<SessionRestoreMarker>().is_some() {
            self.0.restores.fetch_add(1, Ordering::SeqCst);
            self.0.restore_started.notify_one();
            self.0.allow_restore.notified().await;
        }
        *self.0.init_client.lock().unwrap() = context.peer.peer_info()
            .map(|info| info.client_info.name.clone());
        context.peer.set_peer_info(params.clone());
        self.negotiate_initialize(&params)
    }

    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        context: NotificationContext<RoleServer>,
    ) {
        assert_eq!(notification.method, "notifications/fixture");
        assert!(context.extensions.get::<http::request::Parts>().is_some());
        self.0.custom.notify_one();
    }
}

#[derive(Default)]
struct Store {
    sessions: Mutex<HashMap<String, SessionLease>>,
    fail_revoke: AtomicBool,
}

#[async_trait::async_trait]
impl SessionStore for Store {
    async fn load(&self, id: &str) -> Result<Option<SessionLease>, SessionStoreError> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|lease| SessionLease::new(lease.state.clone(), lease.revoked.clone())))
    }

    async fn store(
        &self,
        id: &str,
        state: &SessionState,
    ) -> Result<CancellationToken, SessionStoreError> {
        use std::collections::hash_map::Entry;
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.entry(id.to_owned()) {
            Entry::Vacant(entry) => {
                let revoked = CancellationToken::new();
                entry.insert(SessionLease::new(state.clone(), revoked.clone()));
                Ok(revoked)
            }
            Entry::Occupied(_) => Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into()),
        }
    }

    async fn revoke(&self, id: &str) -> Result<bool, SessionStoreError> {
        if self.fail_revoke.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("controlled store failure").into());
        }
        let mut sessions = self.sessions.lock().unwrap();
        let Some(lease) = sessions.remove(id) else {
            return Ok(false);
        };
        lease.revoked.cancel();
        Ok(true)
    }
}

#[tokio::test]
async fn overloaded_post_preserves_control_and_releases_sse_admission_on_drop() {
    let handler = Handler::default();
    let service = StreamableHttpService::new(
        {
            let handler = handler.clone();
            move || Ok(handler.clone())
        },
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig {
            legacy_session_mode: false,
            max_concurrent_request_streams: 1,
            ..Default::default()
        },
    );
    // Keep an actual MCP HTTP response body open, not merely a semaphore.
    let stalled = request(Method::POST, None, PING);
    let response = service.handle(stalled).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with(EVENT_STREAM_MIME_TYPE)
    );
    assert_eq!(
        service
            .clone()
            .handle(request(Method::POST, None, PING))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );
    let notification = request(
        Method::POST,
        None,
        r#"{"jsonrpc":"2.0","method":"notifications/fixture"}"#,
    );
    assert_eq!(
        service.handle(notification).await.status(),
        StatusCode::ACCEPTED
    );
    tokio::time::timeout(WAIT, handler.0.custom.notified())
        .await
        .unwrap();
    drop(response);
    assert_eq!(
        service
            .handle(request(Method::POST, None, PING))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn legacy_get_quota_does_not_starve_request_posts() {
    let service = StreamableHttpService::new(
        || Ok(Handler::default()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig {
            max_concurrent_request_streams: 1,
            ..Default::default()
        },
    );
    let initialize = service.handle(request(Method::POST, None, INIT)).await;
    let id = initialize.headers()[HEADER_SESSION_ID]
        .to_str()
        .unwrap()
        .to_owned();
    tokio::time::timeout(WAIT, initialize.into_body().collect())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .handle(request(Method::POST, Some(&id), INITIALIZED))
            .await
            .status(),
        StatusCode::ACCEPTED,
    );
    let listener = service.handle(request(Method::GET, Some(&id), "")).await;
    assert_eq!(listener.status(), StatusCode::OK);
    assert_eq!(
        service
            .clone()
            .handle(request(Method::GET, Some(&id), ""))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );
    let ping = service.handle(request(Method::POST, Some(&id), PING)).await;
    assert_eq!(ping.status(), StatusCode::OK);
    tokio::time::timeout(WAIT, ping.into_body().collect())
        .await
        .unwrap()
        .unwrap();
    drop(listener);
    assert_eq!(
        service
            .handle(request(Method::GET, Some(&id), ""))
            .await
            .status(),
        StatusCode::OK,
    );
}

fn stored(store: Arc<Store>) -> StreamableHttpServerConfig {
    let mut config = StreamableHttpServerConfig::default();
    config.session_store = Some(store);
    config
}

async fn seed(store: &Store, id: &str) {
    store.store(id, &SessionState::new(InitializeRequestParams {
        protocol_version: ProtocolVersion::V_2025_11_25,
        ..Default::default()
    })).await.unwrap();
}

#[tokio::test]
async fn concurrent_get_post_and_delete_wait_for_restore_and_share_its_handshake() {
    let store = Arc::new(Store::default());
    let id = uuid::Uuid::new_v4().to_string();
    seed(&store, &id).await;
    let handler = Handler::default();
    let manager = Arc::new(LocalSessionManager::default());
    let mk = || {
        let handler = handler.clone();
        StreamableHttpService::new(move || Ok(handler.clone()), manager.clone(), stored(store.clone()))
    };
    let (service, other) = (mk(), mk());
    let first = service.handle(request(Method::GET, Some(&id), ""));
    tokio::pin!(first);
    tokio::select! {
        _ = &mut first => panic!("restore completed before initialization gate"),
        result = tokio::time::timeout(WAIT, handler.0.restore_started.notified()) => result.unwrap(),
    }
    assert!(manager.has_session(&id.as_str().into()).await.unwrap());
    let second = other.handle(request(Method::POST, Some(&id), PING));
    tokio::pin!(second);
    assert!(futures::poll!(second.as_mut()).is_pending());
    let delete = other.handle(request(Method::DELETE, Some(&id), ""));
    tokio::pin!(delete);
    assert!(futures::poll!(delete.as_mut()).is_pending());
    handler.0.allow_restore.notify_one();
    let (first, second, delete) = tokio::time::timeout(WAIT, async {
        tokio::join!(first, second, delete)
    }).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(delete.status(), StatusCode::ACCEPTED);
    assert_eq!(handler.0.restores.load(Ordering::SeqCst), 1);
    assert_eq!(other.handle(request(Method::DELETE, Some(&id), "")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(other.handle(request(Method::GET, Some(&id), "")).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn existing_restore_handle_does_not_replace_durable_validity() {
    let store = Arc::new(Store::default());
    let id = uuid::Uuid::new_v4().to_string();
    seed(&store, &id).await;
    let lease = store.load(&id).await.unwrap().unwrap();
    let stale = SessionLease::new(lease.state.clone(), lease.revoked.clone());
    let session_id = id.as_str().into();
    let operation = SessionGate::acquire(&session_id).await;
    let manager = Arc::new(LocalSessionManager::default());
    let service = StreamableHttpService::new(
        || Ok(Handler::default()),
        manager.clone(),
        stored(store.clone()),
    );
    // A manager already installed the local handle after the caller loaded
    // its durable lease. Keep that transport alive for both checks.
    let RestoreOutcome::Restored(_transport) =
        manager.restore_session(session_id.clone()).await.unwrap()
    else {
        panic!("fixture did not allocate the local session");
    };
    let (parts, _) = request(Method::GET, Some(&id), "").into_parts();
    tokio::time::timeout(WAIT, async {
        assert!(
            service
                .restore_session(&operation.gate, lease, parts.clone(), Handler::default())
                .await
                .unwrap()
        );
        assert!(manager.has_session(&session_id).await.unwrap());
        assert!(store.revoke(&id).await.unwrap());
        assert!(stale.revoked.is_cancelled());
        assert!(
            !service
                .restore_session(&operation.gate, stale, parts, Handler::default())
                .await
                .unwrap()
        );
        assert!(!manager.has_session(&session_id).await.unwrap());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn factory_failure_does_not_publish_a_restoring_session() {
    let store = Arc::new(Store::default());
    let id = uuid::Uuid::new_v4().to_string();
    seed(&store, &id).await;
    let handler = Handler::default();
    handler.0.allow_restore.notify_one();
    let manager = Arc::new(LocalSessionManager::default());
    let fail = AtomicBool::new(true);
    let service = StreamableHttpService::new(move || {
        if fail.swap(false, Ordering::SeqCst) {
            Err(std::io::Error::other("controlled factory failure"))
        } else {
            Ok(handler.clone())
        }
    }, manager.clone(), stored(store));
    assert_eq!(service.handle(request(Method::GET, Some(&id), "")).await.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!manager.has_session(&id.as_str().into()).await.unwrap());
    let response = tokio::time::timeout(WAIT, service.handle(request(Method::GET, Some(&id), ""))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn durable_delete_failure_is_retriable_and_success_revokes_both_workers() {
    let store = Arc::new(Store::default());
    let id = uuid::Uuid::new_v4().to_string();
    seed(&store, &id).await;
    let handler = Handler::default();
    let mk = || {
        let handler = handler.clone();
        StreamableHttpService::new(move || Ok(handler.clone()), Arc::new(LocalSessionManager::default()), stored(store.clone()))
    };
    let (service, other) = (mk(), mk());
    handler.0.allow_restore.notify_one();
    assert_eq!(service.handle(request(Method::GET, Some(&id), "")).await.status(), StatusCode::OK);
    handler.0.allow_restore.notify_one();
    let open = other.handle(request(Method::GET, Some(&id), "")).await;
    assert_eq!(open.status(), StatusCode::OK);
    assert_eq!(handler.0.restores.load(Ordering::SeqCst), 2);
    store.fail_revoke.store(true, Ordering::SeqCst);
    assert_eq!(service.handle(request(Method::DELETE, Some(&id), "")).await.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(other.handle(request(Method::POST, Some(&id), PING)).await.status(), StatusCode::OK);
    store.fail_revoke.store(false, Ordering::SeqCst);
    assert_eq!(service.handle(request(Method::DELETE, Some(&id), "")).await.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(WAIT, open.into_body().collect()).await.unwrap().unwrap();
    assert_eq!(other.handle(request(Method::POST, Some(&id), PING)).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn durable_delete_reports_one_success_and_then_not_found() {
    let store = Arc::new(Store::default());
    let id = uuid::Uuid::new_v4().to_string();
    seed(&store, &id).await;
    let lease = store.load(&id).await.unwrap().unwrap();
    assert!(!lease.revoked.is_cancelled());
    let service = StreamableHttpService::new(
        || Ok(Handler::default()),
        Arc::new(LocalSessionManager::default()),
        stored(store.clone()),
    );

    tokio::time::timeout(WAIT, async {
        assert_eq!(
            service.handle(request(Method::DELETE, Some(&id), "")).await.status(),
            StatusCode::ACCEPTED,
        );
        assert!(lease.revoked.is_cancelled());
        assert!(store.load(&id).await.unwrap().is_none());
        assert!(!store.revoke(&id).await.unwrap());
        assert_eq!(
            service.handle(request(Method::DELETE, Some(&id), "")).await.status(),
            StatusCode::NOT_FOUND,
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn store_revocation_closes_open_sse_without_a_followup_request() {
    let store = Arc::new(Store::default());
    let initial = StreamableHttpService::new(
        || Ok(Handler::default()),
        Arc::new(LocalSessionManager::default()),
        stored(store.clone()),
    );
    let restored_id = uuid::Uuid::new_v4().to_string();
    seed(&store, &restored_id).await;
    let handler = Handler::default();
    handler.0.allow_restore.notify_one();
    let restored = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        stored(store.clone()),
    );

    let (id, fresh, recovered) = tokio::time::timeout(WAIT, async {
        let response = initial.handle(request(Method::POST, None, INIT)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let id = response.headers()[HEADER_SESSION_ID].to_str().unwrap().to_owned();
        response.into_body().collect().await.unwrap();
        assert_eq!(
            initial.handle(request(Method::POST, Some(&id), INITIALIZED)).await.status(),
            StatusCode::ACCEPTED,
        );
        let fresh = initial.handle(request(Method::GET, Some(&id), "")).await;
        let recovered = restored.handle(request(Method::GET, Some(&restored_id), "")).await;
        assert_eq!(fresh.status(), StatusCode::OK);
        assert_eq!(recovered.status(), StatusCode::OK);
        (id, fresh, recovered)
    })
    .await
    .unwrap();

    let fresh = fresh.into_body().collect();
    let recovered = recovered.into_body().collect();
    tokio::pin!(fresh, recovered);
    assert!(futures::poll!(fresh.as_mut()).is_pending());
    assert!(futures::poll!(recovered.as_mut()).is_pending());

    // Separate IDs prevent a shared process-local gate from masking a missing
    // backend watch on either the newly created or the restored session.
    assert!(store.revoke(&id).await.unwrap());
    tokio::time::timeout(WAIT, fresh)
        .await
        .expect("newly created SSE must reach EOF after backend revocation")
        .unwrap();
    assert!(futures::poll!(recovered.as_mut()).is_pending());

    assert!(store.revoke(&restored_id).await.unwrap());
    tokio::time::timeout(WAIT, recovered)
        .await
        .expect("restored SSE must reach EOF after backend revocation")
        .unwrap();
}

#[tokio::test]
async fn store_revocation_interrupts_paused_restore_without_publishing() {
    let store = Arc::new(Store::default());
    let id = uuid::Uuid::new_v4().to_string();
    seed(&store, &id).await;
    let handler = Handler::default();
    let manager = Arc::new(LocalSessionManager::default());
    let service = StreamableHttpService::new(
        {
            let handler = handler.clone();
            move || Ok(handler.clone())
        },
        manager.clone(),
        stored(store.clone()),
    );

    let restore = service.handle(request(Method::GET, Some(&id), ""));
    tokio::pin!(restore);
    tokio::select! {
        _ = &mut restore => panic!("restore completed before initialization gate"),
        result = tokio::time::timeout(WAIT, handler.0.restore_started.notified()) => result.unwrap(),
    }
    let session_id = id.as_str().into();
    assert!(manager.has_session(&session_id).await.unwrap());

    // Revoke outside Tower while initialization is blocked. Never release it.
    assert!(store.revoke(&id).await.unwrap());
    let response = tokio::time::timeout(WAIT, restore)
        .await
        .expect("backend revocation must interrupt the pending handshake");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!manager.has_session(&session_id).await.unwrap());
}

#[tokio::test]
async fn initial_session_and_delete_work_without_durable_storage() {
    let service = StreamableHttpService::new(|| Ok(Handler::default()),
        Arc::new(LocalSessionManager::default()), StreamableHttpServerConfig::default());
    let initialized = service.handle(request(Method::POST, None, INIT)).await;
    assert_eq!(initialized.status(), StatusCode::OK);
    let id = initialized.headers()[HEADER_SESSION_ID].to_str().unwrap();
    assert_eq!(service.handle(request(Method::POST, Some(id), INITIALIZED)).await.status(), StatusCode::ACCEPTED);
    let mut stale_cursor = request(Method::GET, Some(id), "");
    stale_cursor.headers_mut().insert(HEADER_LAST_EVENT_ID, "unused".parse().unwrap());
    assert_eq!(service.handle(stale_cursor).await.status(), StatusCode::GONE);
    assert_eq!(service.handle(request(Method::DELETE, Some(id), "")).await.status(), StatusCode::ACCEPTED);
    assert_eq!(service.handle(request(Method::DELETE, Some(id), "")).await.status(), StatusCode::NOT_FOUND);
}

struct EventFixture {
    blocked: bool,
    entered: Notify,
    released: Notify,
    saves: AtomicUsize,
}

impl EventFixture {
    fn new(blocked: bool) -> Self {
        Self { blocked, entered: Notify::new(), released: Notify::new(), saves: AtomicUsize::new(0) }
    }
}

#[async_trait::async_trait]
impl EventStore for EventFixture {
    async fn store_event(&self, _stream: &str, _event: &ServerSseMessage) -> Result<String, EventStoreError> {
        let saved = self.saves.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        if self.blocked {
            struct OnDrop<'a>(&'a Notify);
            impl Drop for OnDrop<'_> {
                fn drop(&mut self) { self.0.notify_one(); }
            }
            let _signal = OnDrop(&self.released);
            std::future::pending::<()>().await;
        }
        Ok(saved.to_string())
    }

    async fn replay_events_after(&self, _id: &str) -> Result<EventStream, EventStoreError> {
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "fixture cursor expired").into())
    }
}

fn stateless_with_store(config: StreamableHttpServerConfig, store: Arc<EventFixture>) -> StreamableHttpService<Handler, NeverSessionManager> {
    StreamableHttpService::new(|| Ok(Handler::default()),
        Arc::new(NeverSessionManager::default().with_event_store(store)),
        config.with_legacy_session_mode(false))
}

#[tokio::test]
async fn modern_response_drop_cancels_even_with_store_while_legacy_retains_replay() {
    let config = StreamableHttpServerConfig::default();
    let store = Arc::new(EventFixture::new(false));
    let service = stateless_with_store(config.clone(), store.clone());
    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    let ct = config.cancellation_token.child_token();
    drop(service.stateless_sse_response(None, rx, ct.clone(), false, None));
    assert!(ct.is_cancelled());
    assert_eq!(store.saves.load(Ordering::SeqCst), 0);

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let ct = config.cancellation_token.child_token();
    drop(service.stateless_sse_response(None, rx, ct.clone(), true, None));
    tokio::time::timeout(WAIT, store.entered.notified()).await.unwrap();
    assert!(!ct.is_cancelled());
    drop(tx);

    let mut reconnect = request(Method::GET, None, "");
    reconnect.headers_mut().insert(HEADER_LAST_EVENT_ID, "fixture".parse().unwrap());
    assert_eq!(service.handle(reconnect).await.status(), StatusCode::GONE);
    let mut modern = request(Method::GET, None, "");
    modern.headers_mut().insert(HEADER_LAST_EVENT_ID, "fixture".parse().unwrap());
    modern.headers_mut().insert(HEADER_MCP_PROTOCOL_VERSION, http::HeaderValue::from_static("2026-07-28"));
    assert_eq!(service.handle(modern).await.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn server_shutdown_interrupts_pending_event_persistence() {
    let config = StreamableHttpServerConfig::default();
    let store = Arc::new(EventFixture::new(true));
    let service = stateless_with_store(config.clone(), store.clone());
    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    let ct = config.cancellation_token.child_token();
    let response = service.stateless_sse_response(None, rx, ct.clone(), true, None);
    tokio::time::timeout(WAIT, store.entered.notified()).await.unwrap();
    config.cancellation_token.cancel();
    tokio::time::timeout(WAIT, store.released.notified()).await.unwrap();
    assert!(ct.is_cancelled());
    tokio::time::timeout(WAIT, response.into_body().collect()).await.unwrap().unwrap();
}

#[tokio::test]
async fn shutdown_rejects_new_work_and_interrupts_an_under_limit_body() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cc = calls.clone();
    let config = StreamableHttpServerConfig::default().with_legacy_session_mode(false);
    let service = StreamableHttpService::new(move || {
        cc.fetch_add(1, Ordering::SeqCst);
        Ok(Handler::default())
    }, Arc::new(NeverSessionManager::default()), config.clone());
    let (parts, _) = request(Method::POST, None, "").into_parts();
    let body = http_body_util::StreamBody::new(futures::stream::pending::<Result<http_body::Frame<Bytes>, Infallible>>());
    let response = service.handle(Request::from_parts(parts, body));
    tokio::pin!(response);
    assert!(futures::poll!(response.as_mut()).is_pending());
    config.cancellation_token.cancel();
    assert_eq!(tokio::time::timeout(WAIT, response).await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(service.handle(request(Method::POST, None, INIT)).await.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn legacy_stateless_preserves_initialize_peer_info_and_dispatches_notifications() {
    let handler = Handler::default();
    let factory = handler.clone();
    let service = StreamableHttpService::new(move || Ok(factory.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default().with_legacy_session_mode(false).with_json_response(true));
    let response = service.handle(request(Method::POST, None, INIT)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], JSON_MIME_TYPE);
    assert_eq!(handler.0.init_client.lock().unwrap().as_deref(), Some("fixture"));
    const NOTIFICATION: &str = r#"{"jsonrpc":"2.0","method":"notifications/fixture"}"#;
    assert_eq!(service.handle(request(Method::POST, None, NOTIFICATION)).await.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(WAIT, handler.0.custom.notified()).await.unwrap();
}

#[test]
fn serialized_origin_controls_preserve_exact_host_and_port_policy() {
    let config = StreamableHttpServerConfig::default()
        .with_allowed_origins(["https://example.test:443", "https://[::1]:8443", "null"]);
    let mut headers = HeaderMap::new();
    assert!(validate_origin_header(&headers, &config).is_ok());
    for origin in ["https://example.test", "https://[::1]:8443", "null"] {
        headers.insert(header::ORIGIN, http::HeaderValue::from_static(origin));
        assert!(validate_origin_header(&headers, &config).is_ok(), "{origin}");
    }
    assert!(parse_origin_value("https://example.test:65535").is_some());
    assert!(parse_origin_value("https://example.test:65536").is_none());
    assert!(parse_origin_value("https://example.test/").is_none());
}
