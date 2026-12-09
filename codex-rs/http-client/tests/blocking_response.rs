#![cfg(windows)]

use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use codex_http_client::BlockingHttpClientBuilder;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use http::StatusCode;

#[test]
fn consumes_only_the_unread_body_through_the_public_blocking_client()
-> Result<(), Box<dyn std::error::Error>> {
    let client = BlockingHttpClientBuilder::new()
        .timeout(Duration::from_secs(5))
        .build(HttpClientFactory::new(), ClientRouteClass::Other)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let url = format!("http://localhost:{}/", listener.local_addr()?.port());
    let server = thread::spawn(move || -> std::io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut conn, _) = loop {
            match listener.accept() {
                Ok(conn) => break conn,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(err),
            }
        };
        conn.set_nonblocking(false)?;
        conn.set_read_timeout(Some(Duration::from_secs(5)))?;
        conn.set_write_timeout(Some(Duration::from_secs(5)))?;

        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") && request.len() < 4096 {
            let mut byte = [0u8];
            conn.read_exact(&mut byte)?;
            request.push(byte[0]);
        }
        assert!(request.starts_with(b"GET / HTTP/1.1\r\n"));
        conn.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\nprefix:remainder",
        )
    });
    let result = (|| -> Result<_, Box<dyn std::error::Error>> {
        let mut response = client.get(&url).send()?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut prefix = [0; 7];
        response.read_exact(&mut prefix)?;
        let length = response.content_length();
        let suffix = response.bytes()?;
        Ok((prefix, length, suffix))
    })();

    server.join().expect("loopback server panicked")?;
    let (prefix, length, suffix) = result?;
    assert_eq!(&prefix, b"prefix:");
    assert_eq!(length, Some(9));
    assert_eq!(suffix, "remainder");
    Ok(())
}

#[tokio::test]
async fn async_http_client_keeps_an_ordinary_direct_request_working()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    let client = codex_http_client::RouteAwareClientPool::with_builder(
        HttpClientFactory::new(),
        ClientRouteClass::Other,
        codex_http_client::HttpClientBuilder::new().timeout(Duration::from_secs(5)),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://localhost:{}/", listener.local_addr()?.port());
    let server = async {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") && request.len() < 4096 {
            request.push(conn.read_u8().await.unwrap());
        }
        assert!(request.starts_with(b"GET / HTTP/1.1\r\n"));
        conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
    };
    let request = async {
        let response = client.get(&url).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await?, "ok");
        Ok::<(), reqwest::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (response, ()) = tokio::join!(request, server);
        response
    })
    .await??;
    Ok(())
}
