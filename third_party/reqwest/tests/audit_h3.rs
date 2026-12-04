#![cfg(feature = "http3")]

use base64::{engine::general_purpose::STANDARD, Engine as _};
use bytes::Bytes;
use http::{HeaderMap, Response, StatusCode};
use http_body_util::{BodyExt as _, StreamBody};
use reqwest::{Body, Client, ClientBuilder};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{
    convert::Infallible,
    future::{self, Future},
    io,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle, time};

const LIMIT: Duration = Duration::from_secs(5);

// Self-contained loopback-only fixture, not a production certificate/key.
const CA: &str = concat!(
    "MIIBRjCB7aADAgECAggfI4MJNyX4wjAKBggqhkjOPQQDAjAWMRQwEgYDVQQDEwtLRDQgVGVzdCBD",
    "QTAgFw0yMDAxMDEwMDAwMDBaGA8yMDUwMDEwMTAwMDAwMFowFjEUMBIGA1UEAxMLS0Q0IFRlc3Qg",
    "Q0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASuPwq8B3JTnURL9/6PiO6OAZG03+CwWUcligQT",
    "orx5cRk6rJM5Sbi/JqXyXYfBTtjEp896C+apGtt5HfS+BX5+oyMwITAPBgNVHRMBAf8EBTADAQH/",
    "MA4GA1UdDwEB/wQEAwICBDAKBggqhkjOPQQDAgNIADBFAiEA8jKXBKMBDcytWmFxe4s9eHEUuU5U",
    "Ckli+hz0477yX4sCIAdZFSM02w94ZRALd37qmNH+y4szp0stWVIij0Km4+UH",
);

const LEAF: &str = concat!(
    "MIIBVTCB+6ADAgECAgEHMAoGCCqGSM49BAMCMBYxFDASBgNVBAMTC0tENCBUZXN0IENBMB4XDTIw",
    "MDEwMjAwMDAwMFoXDTQ5MDEwMTAwMDAwMFowFDESMBAGA1UEAxMJbG9jYWxob3N0MFkwEwYHKoZI",
    "zj0CAQYIKoZIzj0DAQcDQgAE/wgBfMhgJmGVd3qr2ogFnvMMKoMPViXB98EYwCbn0O8nZWqVcDEa",
    "/IUbb3igJKImDfiHpgNd8ldMZnrCDoYQ46M8MDowKgYDVR0RBCMwIYIJbG9jYWxob3N0gg5rZHIt",
    "aDMuaW52YWxpZIcEfwAAATAMBgNVHRMBAf8EAjAAMAoGCCqGSM49BAMCA0kAMEYCIQD+A/6fY9IM",
    "nmrhk1W+ZNvSTtaUhlGjPt0V6Z4cKFphfAIhAJqAM4OBVv9TihTKRL2fifYJtyOij6PO+Wr70qNE",
    "Lurk",
);

const KEY: &str = concat!(
    "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgIdFHoAe1iOSDfa+ImHdmBlaKCprZ",
    "UHG6qQ9hXTGpLbmhRANCAAT/CAF8yGAmYZV3eqvaiAWe8wwqgw9WJcH3wRjAJufQ7ydlapVwMRr8",
    "hRtveKAkoiYN+IemA13yV0xmesIOhhDj",
);

fn client() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_der(&STANDARD.decode(CA).unwrap()).unwrap()])
        .http3_prior_knowledge()
        .timeout(LIMIT)
}

struct TestServer {
    endpoint: quinn::Endpoint,
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    release: Arc<Notify>,
    task: JoinHandle<()>,
}

fn server_endpoint() -> quinn::Endpoint {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(STANDARD.decode(LEAF).unwrap())],
        PrivatePkcs8KeyDer::from(STANDARD.decode(KEY).unwrap()).into(),
    )
    .unwrap()
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let config = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(config)),
        (Ipv4Addr::LOCALHOST, 0).into(),
    )
    .unwrap();
}

impl TestServer {
    fn bind() -> Self {
        Self::bind_with_stream_reset(None)
    }

    fn bind_with_stream_reset(reset: Option<(h3::error::Code, Arc<AtomicUsize>)>) -> Self {
        let endpoint = server_endpoint();
        let addr = endpoint.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let task = tokio::spawn({
            let endpoint = endpoint.clone();
            let accepted = accepted.clone();
            let release = release.clone();
            async move {
                while let Some(incoming) = endpoint.accept().await {
                    let accepted = accepted.clone();
                    let release = release.clone();
                    let reset = reset.clone();
                    tokio::spawn(async move {
                        let conn = incoming.await.unwrap();
                        accepted.fetch_add(1, Ordering::SeqCst);
                        let mut driver =
                            h3::server::Connection::new(h3_quinn::Connection::new(conn))
                                .await
                                .unwrap();
                        while let Ok(Some(resolver)) = driver.accept().await {
                            let release = release.clone();
                            let reset = reset.clone();
                            tokio::spawn(async move {
                                let (req, mut stream) = match resolver.resolve_request().await {
                                    Ok(request) => request,
                                    Err(h3::error::StreamError::RemoteTerminate { code })
                                        if code == h3::error::Code::H3_REQUEST_CANCELLED =>
                                    {
                                        return;
                                    }
                                    Err(error) => panic!("failed to read request headers: {error}"),
                                };
                                let path = req.uri().path();
                                if let Some((code, attempts)) = reset {
                                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                                        stream.stop_stream(code);
                                        return;
                                    }
                                }
                                if path == "/peer-stops-upload" {
                                    release.notified().await;
                                    stream.stop_sending(h3::error::Code::H3_NO_ERROR);
                                    // Keep the response unsent until the upload has been dropped.
                                    release.notified().await;
                                }
                                if path == "/hold-upload-after-headers" {
                                    stream
                                        .send_response(Response::builder().status(200).body(()).unwrap())
                                        .await
                                        .unwrap();
                                    release.notified().await;
                                    return;
                                }
                                if path == "/peer-stops-after-headers" {
                                    stream.send_response(
                                        Response::builder().status(200).body(()).unwrap(),
                                    ).await.unwrap();
                                    release.notified().await;
                                    stream.stop_sending(h3::error::Code::H3_MESSAGE_ERROR);
                                    // Leave response data pending so only STOP_SENDING can
                                    // release the caller.
                                    release.notified().await;
                                    return;
                                }
                                if path == "/upload" {
                                    while stream.recv_data().await.unwrap().is_some() {}
                                    let trailers = stream.recv_trailers().await.unwrap().unwrap();
                                    assert_eq!(trailers["x-check"], "sent");
                                }
                                if path == "/hold-upload" {
                                    // Keep the response quiet while the producer is parked.
                                    let _ = stream.recv_data().await;
                                    return;
                                }
                                if path == "/upload" {
                                    stream
                                        .send_response(
                                            Response::builder().status(103).body(()).unwrap(),
                                        )
                                        .await
                                        .unwrap();
                                }
                                stream
                                    .send_response(
                                        Response::builder()
                                            .status(200)
                                            .header("content-length", "6")
                                            .body(())
                                            .unwrap(),
                                    )
                                    .await
                                    .unwrap();
                                if req.method() != http::Method::HEAD {
                                    stream.send_data(Bytes::from_static(b"ab")).await.unwrap();
                                    if path == "/hold" {
                                        release.notified().await;
                                    }
                                    stream.send_data(Bytes::from_static(b"cdef")).await.unwrap();
                                    if path == "/upload" {
                                        let mut trailers = HeaderMap::new();
                                        trailers.insert("x-check", "received".parse().unwrap());
                                        stream.send_trailers(trailers).await.unwrap();
                                    }
                                }
                                stream.finish().await.unwrap();
                            });
                        }
                    });
                }
            }
        });
        Self {
            endpoint,
            addr,
            accepted,
            release,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("https://{}{path}", self.addr)
    }

    fn count(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"test complete");
        self.task.abort();
    }
}

#[tokio::test]
async fn quinn_receive_keeps_identity_and_can_stop_after_pending() {
    use h3::quic::{Connection as _, OpenStreams as _, RecvStream as _, SendStreamUnframed as _};

    time::timeout(LIMIT, async {
        let server = server_endpoint();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(STANDARD.decode(CA).unwrap().into()).unwrap();
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
        let mut client = quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        client.set_default_client_config(quinn::ClientConfig::new(Arc::new(tls)));
        let (client, peer) = tokio::join!(
            client.connect(server.local_addr().unwrap(), "localhost").unwrap(),
            async { server.accept().await.unwrap().await.unwrap() },
        );
        let mut connection = h3_quinn::Connection::new(client.unwrap());
        let mut streams = <h3_quinn::Connection as h3::quic::Connection<Bytes>>::opener(&mut connection);
        let mut stream = future::poll_fn(|cx| streams.poll_open_bidi(cx)).await.unwrap();

        let mut ping = Bytes::from_static(b"?");
        assert_eq!(future::poll_fn(|cx| stream.poll_send(cx, &mut ping)).await.unwrap(), 1);
        let (mut peer_send, mut peer_recv) = peer.accept_bi().await.unwrap();
        assert_eq!(peer_recv.read_chunk(1, true).await.unwrap().unwrap().bytes, "?");
        let id = stream.recv_id();
        assert!(future::poll_fn(|cx| Poll::Ready(stream.poll_data(cx))).await.is_pending());
        assert_eq!(stream.recv_id(), id);

        peer_send.write_all(b"!").await.unwrap();
        assert_eq!(future::poll_fn(|cx| stream.poll_data(cx)).await.unwrap().unwrap(), "!");
        assert!(future::poll_fn(|cx| Poll::Ready(stream.poll_data(cx))).await.is_pending());
        let code = h3::error::Code::H3_REQUEST_CANCELLED.value();
        stream.stop_sending(code);
        assert_eq!(peer_send.stopped().await.unwrap().unwrap().into_inner(), code);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retries_only_confirmed_request_rejection() {
    for (code, expected_attempts) in [
        (h3::error::Code::H3_REQUEST_REJECTED, 2),
        (h3::error::Code::H3_REQUEST_CANCELLED, 1),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let server = TestServer::bind_with_stream_reset(Some((code, attempts.clone())));
        let result = client().build().unwrap().get(server.url("/")).send().await;
        if expected_attempts == 2 {
            assert_eq!(result.unwrap().bytes().await.unwrap(), "abcdef");
        } else {
            assert!(result.is_err());
        }
        assert_eq!(attempts.load(Ordering::SeqCst), expected_attempts);
    }
}

#[tokio::test]
async fn shared_connect_budget_only_queues_new_h3_origins_and_bounds_reuse() {
    let first = TestServer::bind();
    let overflow = TestServer::bind();
    let budget = Arc::new(tokio::sync::Semaphore::new(1));
    let client = client()
        .pool_max_idle_origins(1)
        .connect_budget(Arc::clone(&budget))
        .build()
        .unwrap();

    let request = |server: &TestServer| client.get(server.url("/ok")).send();
    let permit = budget.acquire().await.unwrap();
    let mut pending = Box::pin(request(&first));
    assert!(std::future::poll_fn(|cx| Poll::Ready(pending.as_mut().poll(cx))).await.is_pending());
    assert_eq!(first.count(), 0);
    drop(permit);
    let response = pending.await.unwrap();
    assert_eq!(response.version(), http::Version::HTTP_3);
    assert_eq!(response.bytes().await.unwrap(), "abcdef");
    assert_eq!(first.count(), 1);

    let permit = budget.acquire().await.unwrap();
    assert_eq!(request(&first).await.unwrap().bytes().await.unwrap(), "abcdef");
    let mut canceled = Box::pin(request(&overflow));
    assert!(std::future::poll_fn(|cx| Poll::Ready(canceled.as_mut().poll(cx))).await.is_pending());
    drop(canceled);
    assert_eq!(overflow.count(), 0);
    drop(permit);

    for _ in 0..2 {
        assert_eq!(request(&overflow).await.unwrap().bytes().await.unwrap(), "abcdef");
    }
    assert_eq!(overflow.count(), 2);
    assert_eq!(request(&first).await.unwrap().bytes().await.unwrap(), "abcdef");
    assert_eq!(first.count(), 1);
}

#[tokio::test]
async fn active_response_holds_lease_across_idle_deadline_and_client_drop() {
    let server = TestServer::bind();
    let client = client()
        .pool_idle_timeout(Duration::from_millis(40))
        .tls_info(true)
        .build()
        .unwrap();

    let mut first = client.get(server.url("/hold")).send().await.unwrap();
    assert_eq!(first.version(), http::Version::HTTP_3);
    assert_eq!(first.remote_addr(), Some(server.addr));
    assert_eq!(
        first
            .extensions()
            .get::<reqwest::tls::TlsInfo>()
            .unwrap()
            .peer_certificate()
            .unwrap(),
        STANDARD.decode(LEAF).unwrap()
    );
    assert_eq!(first.content_length(), Some(6));
    assert_eq!(first.chunk().await.unwrap().unwrap(), "ab");
    assert_eq!(first.content_length(), Some(4));
    time::sleep(Duration::from_millis(100)).await;

    let second = client.get(server.url("/ok")).send().await.unwrap();
    assert_eq!(second.bytes().await.unwrap(), "abcdef");
    assert_eq!(server.count(), 1);

    drop(client);
    server.release.notify_one();
    assert_eq!(first.bytes().await.unwrap(), "cdef");
}

#[tokio::test]
async fn request_and_response_trailers_follow_final_headers() {
    let server = TestServer::bind();
    let client = client()
        .resolve("kdr-h3.invalid", server.addr)
        .build()
        .unwrap();
    let mut trailing = HeaderMap::new();
    trailing.insert("x-check", "sent".parse().unwrap());
    let frames = futures_util::stream::iter([
        Ok::<_, Infallible>(http_body::Frame::data(Bytes::from_static(b"upload"))),
        Ok(http_body::Frame::trailers(trailing)),
    ]);
    let response = client
        .post("https://kdr-h3.invalid/upload")
        .body(Body::wrap(StreamBody::new(frames)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response: http::Response<Body> = response.into();
    let collected = response.into_body().collect().await.unwrap();
    assert_eq!(collected.trailers().unwrap()["x-check"], "received");
    assert_eq!(collected.to_bytes(), "abcdef");

    let response = client.head(server.url("/ok")).send().await.unwrap();
    assert_eq!(response.content_length(), Some(0));
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn zero_cap_does_not_reuse_and_matching_proxy_never_contacts_origin() {
    let server = TestServer::bind();
    let zero = client().pool_max_idle_per_host(0).build().unwrap();
    for _ in 0..2 {
        assert_eq!(
            zero.get(server.url("/ok"))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
            "abcdef"
        );
    }
    assert_eq!(server.count(), 2);

    let proxy = client()
        .proxy(reqwest::Proxy::https("http://127.0.0.1:9").unwrap())
        .build()
        .unwrap();
    let err = proxy.get(server.url("/ok")).send().await.unwrap_err();
    assert!(format!("{err:?}").contains("through a configured proxy"));
    assert_eq!(server.count(), 2);
}

struct Parked {
    polled: Arc<Notify>,
    dropped: Arc<Notify>,
}

impl http_body::Body for Parked {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
        self.polled.notify_one();
        Poll::Pending
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        self.dropped.notify_one();
    }
}

#[tokio::test]
async fn aborting_request_releases_parked_upload_with_client_alive() {
    let server = TestServer::bind();
    let client = client().build().unwrap();
    let polled = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let request = client
        .post(server.url("/hold-upload"))
        .body(Body::wrap(Parked {
            polled: polled.clone(),
            dropped: dropped.clone(),
        }));
    let task = tokio::spawn(request.send());
    time::timeout(LIMIT, polled.notified()).await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    time::timeout(LIMIT, dropped.notified()).await.unwrap();
    assert_eq!(
        client
            .get(server.url("/ok"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
        "abcdef"
    );
}

#[tokio::test]
async fn peer_stop_releases_parked_upload_before_any_response() {
    let server = TestServer::bind();
    let client = client().build().unwrap();
    let polled = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let task = tokio::spawn(
        client.post(server.url("/peer-stops-upload"))
            .body(Body::wrap(Parked { polled: polled.clone(), dropped: dropped.clone() }))
            .send(),
    );
    time::timeout(LIMIT, polled.notified()).await.unwrap();
    server.release.notify_one();

    time::timeout(Duration::from_secs(2), dropped.notified()).await.unwrap();
    assert!(!task.is_finished(), "upload stop must not complete the response");
    server.release.notify_one();
    let response = time::timeout(LIMIT, task).await.unwrap().unwrap().unwrap();
    assert_eq!(response.bytes().await.unwrap(), "abcdef");
}

#[tokio::test]
async fn peer_stop_error_wakes_a_pending_response_reader() {
    let server = TestServer::bind();
    let client = client().build().unwrap();
    let polled = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let mut response = client.post(server.url("/peer-stops-after-headers"))
        .body(Body::wrap(Parked { polled: polled.clone(), dropped: dropped.clone() }))
        .send().await.unwrap();
    time::timeout(LIMIT, polled.notified()).await.unwrap();
    let mut chunk = Box::pin(response.chunk());
    future::poll_fn(|cx| {
        assert!(std::future::Future::poll(chunk.as_mut(), cx).is_pending());
        Poll::Ready(())
    }).await;
    // This stream's upload stop must not affect a second stream on the pool.
    let other = client.get(server.url("/ok")).send().await.unwrap();
    server.release.notify_one();
    let error = time::timeout(Duration::from_secs(2), chunk).await.unwrap().unwrap_err();
    let mut source = std::error::Error::source(&error);
    let mut expected = false;
    while let Some(error) = source {
        if let Some(h3::error::StreamError::RemoteTerminate { code }) =
            error.downcast_ref::<h3::error::StreamError>()
        {
            expected = *code == h3::error::Code::H3_MESSAGE_ERROR;
            break;
        }
        source = error.source();
    }
    assert!(expected, "{error:?}");
    time::timeout(LIMIT, dropped.notified()).await.unwrap();
    server.release.notify_one();
    assert_eq!(other.bytes().await.unwrap(), "abcdef");
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn dropping_or_timing_out_the_response_releases_parked_upload() {
    for timeout in [false, true] {
        let server = TestServer::bind();
        let client = client().build().unwrap();
        let polled = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let request = client
            .post(server.url("/hold-upload-after-headers"))
            .body(Body::wrap(Parked {
                polled: polled.clone(),
                dropped: dropped.clone(),
            }));
        let mut response = if timeout {
            request.timeout(Duration::from_secs(1)).send().await.unwrap()
        } else {
            request.send().await.unwrap()
        };
        time::timeout(LIMIT, polled.notified()).await.unwrap();
        if timeout {
            assert!(response.chunk().await.unwrap_err().is_timeout());
            // Keep the response alive to distinguish deadline cleanup from
            // cleanup on drop.
            time::timeout(LIMIT, dropped.notified()).await.unwrap();
            drop(response);
        } else {
            drop(response);
            time::timeout(LIMIT, dropped.notified()).await.unwrap();
        }
        server.release.notify_one();
        assert_eq!(
            client.get(server.url("/ok")).send().await.unwrap().bytes().await.unwrap(),
            "abcdef"
        );
    }
}

// Feed independent address batches to the real H3 connector. The Hickory
// loopback tests separately drive the actual DNS producer with delayed UDP.
struct DelayedH3Addresses {
    first: SocketAddr,
    second: SocketAddr,
    release: Arc<Notify>,
}

impl reqwest::dns::Resolve for DelayedH3Addresses {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        panic!("H3 did not use streaming resolution");
    }

    fn resolve_mode(
        &self,
        _: reqwest::dns::Name,
    ) -> hyper_util::client::legacy::connect::dns::Resolution<reqwest::dns::Resolving> {
        use std::future::Future;
        use hyper_util::client::legacy::connect::dns::{AddressBatches, Resolution};

        let mut first = Some(self.first);
        let mut second = Some(self.second);
        let gate = self.release.clone();
        let mut wait = Box::pin(async move { gate.notified().await });
        Resolution::Streaming(AddressBatches::from_poll_fn(move |cx| {
            if let Some(addr) = first.take() {
                return Poll::Ready(Some(Ok(Box::new(std::iter::once(addr)))));
            }
            if second.is_none() {
                return Poll::Ready(None);
            }
            std::task::ready!(wait.as_mut().poll(cx));
            Poll::Ready(second.take().map(|addr| {
                Ok(Box::new(std::iter::once(addr)) as reqwest::dns::Addrs)
            }))
        }))
    }
}

#[tokio::test]
async fn h3_streaming_dns_completes_without_waiting_or_falls_back_after_a_stalled_handshake() {
    for stall_first in [false, true] {
        let server = TestServer::bind();
        let sink = tokio::net::UdpSocket::bind("[::1]:0").await.unwrap();
        let release = Arc::new(Notify::new());
        let client = client()
            .dns_resolver(DelayedH3Addresses {
                first: if stall_first { sink.local_addr().unwrap() } else { server.addr },
                second: if stall_first { server.addr } else { sink.local_addr().unwrap() },
                release: release.clone(),
            })
            .build()
            .unwrap();
        let send = client.get("https://kdr-h3.invalid/ok").send();
        tokio::pin!(send);
        time::timeout(LIMIT, async {
            if stall_first {
                let mut packet = [0u8; 2048];
                tokio::select! {
                    result = &mut send => panic!("request completed before delayed DNS: {result:?}"),
                    result = sink.recv_from(&mut packet) => assert!(result.unwrap().0 >= 1200),
                }
                release.notify_one();
            }
            let response = send.await.unwrap();
            assert_eq!(response.version(), http::Version::HTTP_3);
            assert_eq!(response.bytes().await.unwrap(), "abcdef");
        }).await.unwrap();
        assert_eq!(server.count(), 1);
    }
}

struct NeverResolve;

impl reqwest::dns::Resolve for NeverResolve {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(future::pending())
    }
}

#[tokio::test]
async fn connect_timeout_bounds_shared_budget_without_blocking_reuse() {
    let cached = TestServer::bind();
    let queued = TestServer::bind();
    let budget = Arc::new(tokio::sync::Semaphore::new(1));
    let client = client()
        .timeout(LIMIT * 2)
        .connect_budget(budget.clone())
        .connect_timeout(Duration::from_millis(250))
        .build()
        .unwrap();

    let request = |server: &TestServer| client.get(server.url("/ok")).send();
    assert_eq!(request(&cached).await.unwrap().bytes().await.unwrap(), "abcdef");
    let permit = budget.acquire().await.unwrap();
    let (leader, waiter) = time::timeout(LIMIT, async {
        tokio::join!(request(&queued), request(&queued))
    })
    .await
    .expect("connect timeout must also bound time waiting for a permit");
    for result in [leader, waiter] {
        let err = result.unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
    }
    assert_eq!(queued.count(), 0);
    assert_eq!(request(&cached).await.unwrap().bytes().await.unwrap(), "abcdef");
    assert_eq!(cached.count(), 1);

    drop(permit);
    assert_eq!(request(&queued).await.unwrap().bytes().await.unwrap(), "abcdef");
    assert_eq!(queued.count(), 1);
}

#[tokio::test]
async fn connect_timeout_bounds_dns_without_total_timeout() {
    let client = Client::builder()
        .no_proxy()
        .http3_prior_knowledge()
        .dns_resolver(Arc::new(NeverResolve))
        .connect_timeout(Duration::from_millis(60))
        .build()
        .unwrap();
    let err = time::timeout(LIMIT, client.get("https://kdr-h3.invalid/").send())
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
}

#[test]
fn validates_http3_configuration_without_runtime_resources() {
    client().validate_configuration().unwrap();
}
