use reqwest::header::{HeaderMap, HeaderValue};

#[tokio::test]
async fn shared_connect_budget_queues_and_cancels_without_contacting_tcp_origin() {
    use std::{future::Future, sync::Arc, task::Poll, time::Duration};
    use tokio::sync::Semaphore;

    let (url, server) = capture_request().await;
    let budget = Arc::new(Semaphore::new(1));
    let permit = budget.acquire().await.unwrap();
    let builder = || {
        reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .connect_budget(Arc::clone(&budget))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    };
    let first = builder();
    let second = builder();
    let mut canceled = Box::pin(first.get(&url).send());
    let mut pending = Box::pin(second.get(&url).send());
    assert!(std::future::poll_fn(|cx| Poll::Ready(canceled.as_mut().poll(cx))).await.is_pending());
    assert!(std::future::poll_fn(|cx| Poll::Ready(pending.as_mut().poll(cx))).await.is_pending());
    assert!(!server.is_finished());
    drop(canceled);
    drop(permit);
    assert_eq!(pending.await.unwrap().status(), reqwest::StatusCode::OK);
    assert!(server.await.unwrap().starts_with("GET / HTTP/1.1"));
    assert_eq!(budget.available_permits(), 1);
}

#[tokio::test]
async fn tcp_connect_timeout_covers_the_budget_queue() {
    use std::{sync::Arc, time::Duration};
    use tokio::{net::TcpListener, sync::Semaphore, time};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let budget = Arc::new(Semaphore::new(1));
    let permit = budget.acquire().await.unwrap();
    let client = reqwest::Client::builder()
        .http1_only()
        .no_proxy()
        .connect_budget(Arc::clone(&budget))
        .connect_timeout(Duration::from_millis(100))
        .build()
        .unwrap();

    let result = time::timeout(Duration::from_secs(2), client.post(url).body("payload").send())
        .await
        .expect("connection timeout should expire while the permit is still held");
    let err = result.unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
    assert!(err.is_connect(), "{err:?}");
    drop(permit);
    assert_eq!(budget.available_permits(), 1);
    assert!(time::timeout(Duration::from_millis(30), listener.accept()).await.is_err());
}

#[tokio::test]
async fn tcp_connect_timeout_does_not_limit_a_reused_connection_response() {
    use std::{sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::Semaphore,
        time,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let connect_timeout = Duration::from_millis(300);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        for path in ["/first", "/second"] {
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let n = socket.read(&mut buffer).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&buffer[..n]);
            }
            assert!(request.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
            if path == "/second" {
                time::sleep(connect_timeout + Duration::from_millis(50)).await;
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nyes")
                .await
                .unwrap();
        }
    });

    let budget = Arc::new(Semaphore::new(1));
    let client = reqwest::Client::builder()
        .http1_only()
        .no_proxy()
        .connect_budget(Arc::clone(&budget))
        .connect_timeout(connect_timeout)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    assert_eq!(
        client.get(format!("{url}/first")).send().await.unwrap().bytes().await.unwrap(),
        "yes",
    );
    let permit = budget.try_acquire().expect("idle sockets do not hold the permit");
    assert_eq!(
        client.get(format!("{url}/second")).send().await.unwrap().bytes().await.unwrap(),
        "yes",
    );
    server.await.unwrap();
    drop(permit);
    assert_eq!(budget.available_permits(), 1);
}

#[tokio::test]
async fn budgeted_tcp_connect_uses_the_next_same_family_address() {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpSocket;
    use tokio::sync::Semaphore;

    // Keep this port reserved to our test but do not listen, so failure of
    // the first address is deterministic and never contacts another service.
    let unused = TcpSocket::new_v4().unwrap();
    unused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let first = unused.local_addr().unwrap();
    let (url, server) = capture_request().await;
    let second = url.strip_prefix("http://").unwrap().parse().unwrap();

    // With no credit for a second live socket, an immediate primary error
    // must still advance by reusing the already-held establishment permit.
    let budget = Arc::new(Semaphore::new(1));
    let client = reqwest::Client::builder()
        .http1_only()
        .no_proxy()
        .connect_budget(Arc::clone(&budget))
        .resolve_to_addrs("resolver.test", &[first, second])
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let response = client.get("http://resolver.test/").send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.remote_addr(), Some(second));
    assert!(server.await.unwrap().starts_with("GET / HTTP/1.1"));
    assert_eq!(budget.available_permits(), 1);
}

fn repeated_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.append("x-audit", HeaderValue::from_static("first"));
    headers.append("x-audit", HeaderValue::from_static("second"));
    headers
}

async fn capture_request() -> (String, tokio::task::JoinHandle<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.unwrap();
                assert_ne!(read, 0);
                request.extend_from_slice(&buffer[..read]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        })
        .await
        .unwrap()
    });
    (url, task)
}

#[tokio::test]
async fn read_timeout_applies_to_each_redirect_attempt() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/start", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for response in [
            &b"HTTP/1.1 302 Found\r\nLocation: /finish\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
            &b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let n = socket.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&chunk[..n]);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            socket.write_all(response).await.unwrap();
        }
    });

    let response = reqwest::Client::builder()
        .no_proxy()
        .read_timeout(Duration::from_millis(350))
        .timeout(Duration::from_secs(5))
        .build().unwrap().get(url).send().await.unwrap();
    assert_eq!(response.url().path(), "/finish");
    assert_eq!(response.status(), 200);
    tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
}

fn audit_values(request: &str) -> Vec<&str> {
    request.lines().filter_map(|line| line.strip_prefix("x-audit: ")).collect()
}

#[tokio::test]
async fn default_values_are_grouped_and_requests_override_the_group() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .default_headers(repeated_headers())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let (url, captured) = capture_request().await;
    client.get(url).send().await.unwrap();
    assert_eq!(audit_values(&captured.await.unwrap()), ["first", "second"]);

    let (url, captured) = capture_request().await;
    client.get(url).header("x-audit", "override").send().await.unwrap();
    assert_eq!(audit_values(&captured.await.unwrap()), ["override"]);
}

#[tokio::test]
async fn proxy_custom_values_retain_order_and_replace_defaults() {
    let (proxy, captured) = capture_request().await;
    let mut default = HeaderMap::new();
    default.insert("x-audit", HeaderValue::from_static("not-forwarded"));
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(proxy).unwrap().headers(repeated_headers()))
        .default_headers(default)
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    client.get("http://example.invalid/request").send().await.unwrap();
    let captured = captured.await.unwrap();
    assert!(captured.starts_with("GET http://example.invalid/request HTTP/1.1"));
    assert_eq!(audit_values(&captured), ["first", "second"]);
}

#[tokio::test]
async fn request_extensions_reach_the_connection_consumer() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let (url, captured) = capture_request().await;
    let mut request = http::Request::get(url).body(Vec::<u8>::new()).unwrap();
    let capture = hyper_util::client::legacy::connect::capture_connection(&mut request);
    client.execute(request.try_into().unwrap()).await.unwrap();
    assert!(!captured.await.unwrap().is_empty());
    assert!(capture.connection_metadata().is_some());
}

#[cfg(feature = "http2")]
#[test]
fn http2_settings_are_checked_before_connecting() {
    for size in [0, 16_383, 16_777_216] {
        assert!(reqwest::Client::builder().http2_max_frame_size(size).validate_configuration().is_err());
        assert!(reqwest::Client::builder().http2_max_frame_size(size).build().is_err());
    }
    for size in [16_384, 16_777_215] {
        assert!(reqwest::Client::builder().http2_max_frame_size(size).validate_configuration().is_ok());
        assert!(reqwest::Client::builder().http2_max_frame_size(size).build().is_ok());
    }
    assert!(reqwest::Client::builder().http2_initial_stream_window_size(0x8000_0000).validate_configuration().is_err());
    assert!(reqwest::Client::builder().http2_initial_connection_window_size(0x8000_0000).validate_configuration().is_err());
    assert!(reqwest::Client::builder().http2_initial_connection_window_size(0x8000_0000).http2_adaptive_window(true).validate_configuration().is_ok());
}

#[tokio::test]
async fn http1_only_does_not_dispatch_a_different_protocol() {
    let client = reqwest::Client::builder().http1_only().no_proxy().build().unwrap();
    for version in [http::Version::HTTP_2, http::Version::HTTP_3] {
        let err = client.get("http://127.0.0.1:1").version(version).send().await.unwrap_err();
        assert!(err.to_string().contains("error sending request"));
        assert!(std::error::Error::source(&err).unwrap().to_string().contains("HTTP/1-only"));
    }
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_idle_pool_timeout_expires_reuse_without_interrupting_an_active_stream() {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bytes::Bytes;
    use http_body_util::StreamBody;
    use hyper::body::Frame;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::task::JoinSet;

    let ttl = Duration::from_millis(500);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (finish, wait) = oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let server = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        let mut id = 0;
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            id += 1;
            let wait = Arc::clone(&wait);
            let service = service_fn(move |request: http::Request<hyper::body::Incoming>| {
                let wait = (request.uri().path() == "/stream")
                    .then(|| wait.lock().unwrap().take().unwrap());
                let data = futures_util::stream::once(async move {
                    let bytes = if let Some(wait) = wait {
                        wait.await.unwrap();
                        Bytes::from_static(b"resumed")
                    } else {
                        Bytes::from_static(b"quick")
                    };
                    Ok::<_, Infallible>(Frame::data(bytes))
                });
                std::future::ready(Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("x-connection", id.to_string())
                        .body(StreamBody::new(data))
                        .unwrap(),
                ))
            });
            connections.spawn(async move {
                hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await
            });
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .http2_prior_knowledge()
        .pool_idle_timeout(ttl)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let active = client.get(format!("{url}/stream")).send().await.unwrap();
    assert_eq!(active.version(), http::Version::HTTP_2);
    let first_id = active.headers()["x-connection"].clone();

    let before_expiry = client.get(&url).send().await.unwrap();
    assert_eq!(before_expiry.headers()["x-connection"], first_id);
    assert_eq!(before_expiry.text().await.unwrap(), "quick");

    tokio::time::sleep(ttl + Duration::from_millis(100)).await;
    let after_expiry = client.get(&url).send().await.unwrap();
    assert_eq!(after_expiry.version(), http::Version::HTTP_2);
    assert_ne!(after_expiry.headers()["x-connection"], first_id);
    assert_eq!(after_expiry.text().await.unwrap(), "quick");

    finish.send(()).unwrap();
    assert_eq!(active.text().await.unwrap(), "resumed");

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
