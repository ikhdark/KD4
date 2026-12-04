use reqwest::{Client, Proxy};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

const GUARD: Duration = Duration::from_secs(5);
const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

async fn headers(io: &mut (impl AsyncRead + Unpin)) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        assert!(request.len() < 8192);
        request.push(io.read_u8().await.unwrap());
    }
    String::from_utf8(request).unwrap()
}

async fn serve_http(io: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> String {
    let request = headers(io).await;
    io.write_all(RESPONSE).await.unwrap();
    io.flush().await.unwrap();
    request
}

#[cfg(not(feature = "__tls"))]
#[tokio::test]
async fn no_tls_rejects_https_before_proxy_or_named_pipe_dial() {
    timeout(GUARD, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Proxy::all(format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let client = Client::builder().no_proxy().proxy(proxy).build().unwrap();
        assert!(client
            .get("https://origin.invalid/")
            .send()
            .await
            .unwrap_err()
            .is_connect());
        assert!(timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err());

        let (response, ()) = tokio::join!(client.get("http://origin.invalid/").send(), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(serve_http(&mut stream)
                .await
                .starts_with("GET http://origin.invalid/ "));
        });
        assert_eq!(response.unwrap().text().await.unwrap(), "ok");

        let path = format!(r"\\.\pipe\reqwest-no-tls-{}", std::process::id());
        let mut pipe = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&path)
            .unwrap();
        let client = Client::builder()
            .no_proxy()
            .proxy(Proxy::custom(|_| Some("not a proxy URL")))
            .windows_named_pipe(path)
            .build()
            .unwrap();
        assert!(client
            .get("https://origin.invalid/")
            .send()
            .await
            .unwrap_err()
            .is_connect());
        assert!(timeout(Duration::from_millis(100), pipe.connect())
            .await
            .is_err());
        let (response, ()) = tokio::join!(client.get("http://origin.invalid/").send(), async {
            pipe.connect().await.unwrap();
            assert!(serve_http(&mut pipe).await.starts_with("GET / "));
        });
        assert_eq!(response.unwrap().text().await.unwrap(), "ok");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_timeout_waits_for_layer_readiness_and_releases_permit() {
    use tokio::sync::Semaphore;
    use tower::limit::GlobalConcurrencyLimitLayer;

    timeout(GUARD, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let semaphore = Arc::new(Semaphore::new(1));
        let hold = semaphore.acquire().await.unwrap();
        let client = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(125))
            .connector_layer(GlobalConcurrencyLimitLayer::with_semaphore(
                semaphore.clone(),
            ))
            .build()
            .unwrap();
        let err = client.get(&url).send().await.unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
        assert_eq!(semaphore.available_permits(), 0);
        drop(hold);
        let (response, ()) = tokio::join!(client.get(&url).send(), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(serve_http(&mut stream).await.starts_with("GET / "));
        });
        assert_eq!(response.unwrap().text().await.unwrap(), "ok");
        assert_eq!(semaphore.available_permits(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connection_timing_is_preserved_with_and_without_observer() {
    use hyper_util::kd4_timing::{self, Observer};
    use std::sync::Mutex;

    timeout(GUARD, async {
        let events = Arc::new(Mutex::new(Vec::new()));
        let observer: Observer = {
            let events = events.clone();
            Arc::new(move |event| events.lock().unwrap().push(event))
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // A resolver override keeps the lookup path deterministic and offline.
        let client = Client::builder()
            .no_proxy()
            .resolve("origin.invalid", addr)
            .build()
            .unwrap();
        for observe in [false, true] {
            let (response, ()) = tokio::join!(
                kd4_timing::scope(
                    observe.then(|| kd4_timing::request(&observer)),
                    client.get("http://origin.invalid/").send(),
                ),
                async {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    serve_http(&mut stream).await;
                }
            );
            assert_eq!(response.unwrap().text().await.unwrap(), "ok");
            let facts = events.lock().unwrap();
            if !observe {
                assert!(facts.is_empty());
                continue;
            }
            let dns = facts.iter().find(|event| event.phase == "dns_lookup").unwrap();
            let tcp = facts.iter().find(|event| event.phase == "tcp_connect").unwrap();
            assert_eq!(dns.outcome, "success");
            assert_eq!(tcp.outcome, "success");
            assert!(dns.connection_scoped && tcp.connection_scoped);
            assert_ne!(dns.connection_id, 0);
            assert_eq!(dns.connection_id, tcp.connection_id);
            assert!(dns.completed_at <= tcp.started_at);
        }
    })
    .await
    .unwrap();
}

#[cfg(feature = "socks")]
mod socks {
    use super::*;

    pub(super) async fn read_v5(conn: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> (String, u16) {
        let mut negotiation = [0; 3];
        conn.read_exact(&mut negotiation).await.unwrap();
        assert_eq!(negotiation, [5, 1, 0]);
        conn.write_all(&[5, 0]).await.unwrap();
        let mut prefix = [0; 4];
        conn.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix[..3], &[5, 1, 0]);
        let host = match prefix[3] {
            1 => {
                let mut data = [0; 4];
                conn.read_exact(&mut data).await.unwrap();
                std::net::Ipv4Addr::from(data).to_string()
            }
            4 => {
                let mut data = [0; 16];
                conn.read_exact(&mut data).await.unwrap();
                std::net::Ipv6Addr::from(data).to_string()
            }
            3 => {
                let len = conn.read_u8().await.unwrap();
                let mut data = vec![0; usize::from(len)];
                conn.read_exact(&mut data).await.unwrap();
                String::from_utf8(data).unwrap()
            }
            x => panic!("unexpected SOCKS address type {x}"),
        };
        (host, conn.read_u16().await.unwrap())
    }

    async fn read_v4(conn: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> (String, u16) {
        let mut frame = [0; 9];
        conn.read_exact(&mut frame).await.unwrap();
        assert_eq!(&frame[..2], &[4, 1]);
        assert_eq!(frame[8], 0);
        let ip: [u8; 4] = frame[4..8].try_into().unwrap();
        let host = if ip[..3] == [0; 3] {
            let mut name = Vec::new();
            loop {
                let b = conn.read_u8().await.unwrap();
                if b == 0 {
                    break;
                }
                assert!(name.len() < 256);
                name.push(b);
            }
            String::from_utf8(name).unwrap()
        } else {
            std::net::Ipv4Addr::from(ip).to_string()
        };
        (host, u16::from_be_bytes([frame[2], frame[3]]))
    }

    pub(super) async fn reply_v5(conn: &mut (impl AsyncWrite + Unpin), code: u8) {
        conn.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn socks_routes_keep_dns_mode_and_apply_ports() {
        timeout(GUARD, async {
            for (scheme, url, resolved, host, port) in [
                ("socks4", "http://origin.invalid/", 8443, "127.0.0.1", 8443),
                (
                    "socks4a",
                    "http://origin.invalid/",
                    8443,
                    "origin.invalid",
                    80,
                ),
                (
                    "socks5",
                    "http://origin.invalid:8080/",
                    8443,
                    "127.0.0.1",
                    8080,
                ),
                ("socks5", "http://origin.invalid/", 0, "127.0.0.1", 80),
                (
                    "socks5h",
                    "http://origin.invalid:8080/",
                    0,
                    "origin.invalid",
                    8080,
                ),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let proxy =
                    Proxy::all(format!("{scheme}://{}", listener.local_addr().unwrap())).unwrap();
                let client = Client::builder()
                    .no_proxy()
                    .proxy(proxy)
                    .resolve_to_addrs(
                        "origin.invalid",
                        &[
                            format!("[::1]:{resolved}").parse().unwrap(),
                            format!("127.0.0.1:{resolved}").parse().unwrap(),
                        ][usize::from(scheme == "socks5")..],
                    )
                    .build()
                    .unwrap();
                let (response, ()) = tokio::join!(client.get(url).send(), async {
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let dst = if scheme.starts_with("socks4") {
                        let dst = read_v4(&mut conn).await;
                        conn.write_all(&[0, 90, 0, 0, 0, 0, 0, 0]).await.unwrap();
                        dst
                    } else {
                        let dst = read_v5(&mut conn).await;
                        reply_v5(&mut conn, 0).await;
                        dst
                    };
                    assert_eq!(dst, (host.to_owned(), port));
                    assert!(serve_http(&mut conn).await.starts_with("GET / "));
                });
                assert_eq!(response.unwrap().text().await.unwrap(), "ok");
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn socks5_tries_next_target_but_does_not_retry_method_rejection() {
        timeout(GUARD, async {
            for method_rejected in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let proxy =
                    Proxy::all(format!("socks5://{}", listener.local_addr().unwrap())).unwrap();
                let client = Client::builder()
                    .no_proxy()
                    .proxy(proxy)
                    .resolve_to_addrs(
                        "origin.invalid",
                        &[
                            "127.0.0.2:8080".parse().unwrap(),
                            "[::1]:8081".parse().unwrap(),
                        ],
                    )
                    .build()
                    .unwrap();
                let (response, ()) =
                    tokio::join!(client.get("http://origin.invalid/").send(), async {
                        let (mut conn, _) = listener.accept().await.unwrap();
                        if method_rejected {
                            let mut negotiation = [0; 3];
                            conn.read_exact(&mut negotiation).await.unwrap();
                            assert_eq!(negotiation, [5, 1, 0]);
                            conn.write_all(&[5, 255]).await.unwrap();
                            assert!(timeout(Duration::from_millis(125), listener.accept())
                                .await
                                .is_err());
                        } else {
                            assert_eq!(read_v5(&mut conn).await, ("127.0.0.2".to_owned(), 8080));
                            reply_v5(&mut conn, 5).await;
                            drop(conn);
                            let (mut conn, _) = listener.accept().await.unwrap();
                            assert_eq!(read_v5(&mut conn).await, ("::1".to_owned(), 8081));
                            reply_v5(&mut conn, 0).await;
                            serve_http(&mut conn).await;
                        }
                    });
                if method_rejected {
                    assert!(response.unwrap_err().is_connect());
                } else {
                    assert_eq!(response.unwrap().text().await.unwrap(), "ok");
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn empty_local_dns_does_not_open_a_socks_tunnel() {
        timeout(GUARD, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = Proxy::all(format!("socks5://{}", listener.local_addr().unwrap())).unwrap();
            let client = Client::builder()
                .no_proxy()
                .proxy(proxy)
                .resolve_to_addrs("origin.invalid", &[])
                .build()
                .unwrap();
            assert!(client
                .get("http://origin.invalid/")
                .send()
                .await
                .unwrap_err()
                .is_connect());
            assert!(timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err());
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "rustls")]
mod tls {
    use super::*;
    use reqwest::{
        tls::{CertificateRevocationList, TlsInfo},
        Certificate,
    };
    use base64::Engine;
    use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::TlsAcceptor;

    // Generated in memory for this fixture; the CA never leaves the test's
    // trust configuration. The embedded server key is only for loopback.
    const ROOT: &str = concat!(
        "MIIBYjCCAQigAwIBAgIJAPiDhKIVGGuKMAoGCCqGSM49BAMCMCMxITAfBgNVBAMTGFJlcXdlc3QgTG9v",
        "cGJhY2sgVGVzdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8yMDUwMDEwMTAwMDAwMFowIzEhMB8GA1UEAxMY",
        "UmVxd2VzdCBMb29wYmFjayBUZXN0IENBMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEmuGusPYxNnDT",
        "ATD6tdBMQnmTpSwhYP8C5G3VfF80zoKB/6zrEG5xLOT8B1kNAJAoOA8RsBGkrLvOVhHbBjVHmqMjMCEw",
        "DwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDSAAwRQIgBsRGrBkR+zUs",
        "FVFDkPWbl0Z0e8CCn+20doAHK10/Zz4CIQD4+1HDiCGggBSN1DK8M4HOXJU3FP4d38ufTFKTArnuPw==",
    );
    const LEAF: &str = concat!(
        "MIIBZzCCAQygAwIBAgIBATAKBggqhkjOPQQDAjAjMSEwHwYDVQQDExhSZXF3ZXN0IExvb3BiYWNrIFRl",
        "c3QgQ0EwIBcNMjAwMTAxMDAwMDAwWhgPMjA1MDAxMDEwMDAwMDBaMBQxEjAQBgNVBAMTCWxvY2FsaG9z",
        "dDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABI6n82dFWXtQgE/EhlcUxAK4fPtUgsAh9wBI/ofPPAax",
        "6Gt7D7io5Nms8btjfPzOySvoRC/uZc3Aa5Ojow+s+3mjPjA8MCwGA1UdEQQlMCOCCWxvY2FsaG9zdIcE",
        "fwAAAYcQAAAAAAAAAAAAAAAAAAAAATAMBgNVHRMBAf8EAjAAMAoGCCqGSM49BAMCA0kAMEYCIQCy7Np6",
        "Ec7h9ngpEKgSDzq3HChMXt+teBNZAm63ooz1GwIhAOC6Jm/pTptcu5qlPyEZqXw1HNFaq9RStWE0sUt5",
        "nuOp",
    );
    const LEAF_KEY: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgLsvJGzz8nfU/1LsGZcgT5axzOj/EzIOg",
        "d3RIQf8Ovp2hRANCAASOp/NnRVl7UIBPxIZXFMQCuHz7VILAIfcASP6HzzwGsehrew+4qOTZrPG7Y3z8",
        "zskr6EQv7mXNwGuTo6MPrPt5",
    );
    const CRL: &str = concat!(
        "MIIBITCBxwIBATAKBggqhkjOPQQDAjAjMSEwHwYDVQQDExhSZXF3ZXN0IExvb3BiYWNrIFRlc3QgQ0EX",
        "DTIwMDEwMTAwMDAwMFoYDzIwNTAwMTAxMDAwMDAwWjAiMCACAQEXDTIwMDEwMTAwMDAwMFowDDAKBgNV",
        "HRUEAwoBAaBNMEswPQYDVR0jBDYwNKEnpCUwIzEhMB8GA1UEAxMYUmVxd2VzdCBMb29wYmFjayBUZXN0",
        "IENBggkA+IOEohUYa4owCgYDVR0UBAMCAQEwCgYIKoZIzj0EAwIDSQAwRgIhAMnBsjtW5+fX3NhrKjKm",
        "w5By7/phnSmZJi+U41Y+c5VJAiEAywEl/aAj3tJHo1aRwv2EX32t2lHCxMakMzfQN7mKllY=",
    );

    fn decode(s: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(s).unwrap()
    }

    fn trust() -> Certificate {
        Certificate::from_der(&decode(ROOT)).unwrap()
    }

    fn acceptor(protocols: &[&[u8]]) -> TlsAcceptor {
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![decode(LEAF).into()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(decode(LEAF_KEY))),
        )
        .unwrap();
        config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
        TlsAcceptor::from(Arc::new(config))
    }

    #[tokio::test]
    async fn rustls_ipv6_direct_and_proxy_routes_keep_origin_tls_info() {
        timeout(GUARD, async {
            for route in [
                "direct",
                "connect",
                #[cfg(feature = "socks")]
                "socks5h",
            ] {
                for tls_info in [false, true] {
                    let listener = TcpListener::bind(if route == "direct" {
                        "[::1]:0"
                    } else {
                        "127.0.0.1:0"
                    })
                    .await
                    .unwrap();
                    let addr = listener.local_addr().unwrap();
                    let mut client = Client::builder()
                        .no_proxy()
                        .tls_backend_rustls()
                        .tls_certs_only([trust()])
                        .tls_info(tls_info)
                        .user_agent("origin-ua");
                    let url = if route == "direct" {
                        format!("https://{addr}/")
                    } else {
                        let scheme = if route == "connect" { "http" } else { route };
                        let mut custom = http::HeaderMap::new();
                        custom.insert(http::header::USER_AGENT, "proxy-ua".parse().unwrap());
                        custom.insert("x-test-proxy", "kept".parse().unwrap());
                        client = client.proxy(
                            Proxy::all(format!("{scheme}://{addr}"))
                                .unwrap()
                                .headers(custom),
                        );
                        "https://[::1]/".to_owned()
                    };
                    let client = client.build().unwrap();
                    let (response, ()) = tokio::join!(client.get(url).send(), async {
                        let (mut conn, _) = listener.accept().await.unwrap();
                        if route == "connect" {
                            let request = headers(&mut conn).await.to_ascii_lowercase();
                            assert!(
                                request.starts_with("connect [::1]:443 http/1.1\r\n"),
                                "{request}"
                            );
                            assert!(
                                request.contains("\r\nuser-agent: proxy-ua\r\n"),
                                "{request}"
                            );
                            assert!(request.contains("\r\nx-test-proxy: kept\r\n"), "{request}");
                            assert!(!request.contains("origin-ua"), "{request}");
                            conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                        }
                        #[cfg(feature = "socks")]
                        if route == "socks5h" {
                            assert_eq!(
                                super::socks::read_v5(&mut conn).await,
                                ("::1".to_owned(), 443)
                            );
                            super::socks::reply_v5(&mut conn, 0).await;
                        }
                        let mut conn = acceptor(&[]).accept(conn).await.unwrap();
                        let request = serve_http(&mut conn).await.to_ascii_lowercase();
                        assert!(
                            request.contains("\r\nuser-agent: origin-ua\r\n"),
                            "{request}"
                        );
                    });
                    let response = response.unwrap();
                    if tls_info {
                        let info = response.extensions().get::<TlsInfo>().unwrap();
                        assert_eq!(info.peer_certificate().unwrap(), decode(LEAF));
                        assert!(info.version().is_some());
                    } else {
                        assert!(response.extensions().get::<TlsInfo>().is_none());
                    }
                    assert_eq!(response.text().await.unwrap(), "ok");
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn replacing_custom_roots_removes_earlier_trust() {
        let client = Client::builder()
            .no_proxy()
            .tls_backend_rustls()
            .tls_certs_only([trust()])
            .tls_certs_only([])
            .build()
            .unwrap();
        timeout(GUARD, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("https://{}", listener.local_addr().unwrap());
            let (result, server_result) = tokio::join!(client.get(url).send(), async {
                let (stream, _) = listener.accept().await.unwrap();
                acceptor(&[]).accept(stream).await
            });
            assert!(server_result.is_err());
            assert!(format!("{:?}", result.unwrap_err()).contains("UnknownIssuer"));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn crl_conflicts_with_disabled_rustls_hostname_validation() {
        let pem = format!("-----BEGIN X509 CRL-----\n{CRL}\n-----END X509 CRL-----\n");
        let parse_crl = || CertificateRevocationList::from_pem(pem.as_bytes()).unwrap();
        let builder = || {
            Client::builder()
                .no_proxy()
                .tls_backend_rustls()
                .tls_certs_only([trust()])
        };
        assert!(builder()
            .tls_danger_accept_invalid_hostnames(true)
            .build()
            .is_ok());
        let client = builder().tls_crls_only([parse_crl()]).build().unwrap();
        timeout(GUARD, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("https://{}", listener.local_addr().unwrap());
            let (result, server_result) = tokio::join!(client.get(url).send(), async {
                let (stream, _) = listener.accept().await.unwrap();
                acceptor(&[]).accept(stream).await
            });
            assert!(server_result.is_err(), "revoked TLS handshake succeeded");
            let err = result.unwrap_err();
            assert!(format!("{err:?}").contains("Revoked"), "{err:?}");
        })
        .await
        .unwrap();

        let err = builder()
            .tls_crls_only([parse_crl()])
            .tls_danger_accept_invalid_hostnames(true)
            .build()
            .unwrap_err();
        assert!(err.is_builder());
        assert!(format!("{err:?}").contains("hostname verification"));
    }

    #[cfg(feature = "__native-tls-alpn")]
    #[tokio::test]
    async fn prebuilt_native_rejects_incompatible_proxy_alpn_before_connect_bytes() {
        timeout(GUARD, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let proxy = Proxy::all(format!("https://localhost:{}", addr.port())).unwrap();
            let mut tls = native_tls_crate::TlsConnector::builder();
            tls.add_root_certificate(native_tls_crate::Certificate::from_der(&decode(ROOT)).unwrap());
            tls.request_alpns(&["h2"]);
            let client = Client::builder()
                .no_proxy()
                .proxy(proxy)
                .resolve("localhost", addr)
                .tls_backend_preconfigured(tls.build().unwrap())
                .build()
                .unwrap();
            let (result, ()) = tokio::join!(client.get("https://localhost/").send(), async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut outer = acceptor(&[b"h2"]).accept(stream).await.unwrap();
                assert_eq!(outer.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
                assert!(outer.read_u8().await.is_err(), "unexpected HTTP/1.1 bytes");
            });
            let err = result.unwrap_err();
            assert!(format!("{err:?}").contains("did not negotiate HTTP/1.1"), "{err:?}");
        })
        .await
        .unwrap();
    }

    #[cfg(all(feature = "__native-tls-alpn", feature = "http2"))]
    #[tokio::test]
    async fn native_connect_proxy_cannot_negotiate_h2_and_keeps_tls_info() {
        use hyper::server::conn::http2;
        use hyper_util::rt::{TokioExecutor, TokioIo};
        use std::convert::Infallible;

        timeout(GUARD, async {
            for tls_info in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let mut custom = http::HeaderMap::new();
                custom.insert(http::header::USER_AGENT, "proxy-ua".parse().unwrap());
                let proxy = Proxy::all(format!("https://localhost:{}", addr.port()))
                    .unwrap()
                    .headers(custom);
                let client = Client::builder()
                    .no_proxy()
                    .proxy(proxy)
                    .resolve("localhost", addr)
                    .tls_backend_native()
                    .tls_certs_only([trust()])
                    .tls_info(tls_info)
                    .user_agent("origin-ua")
                    .build()
                    .unwrap();
                let (stop, stopped) = tokio::sync::oneshot::channel();
                let ((), ()) = tokio::join!(
                    async {
                        let response = client.get("https://localhost/").send().await.unwrap();
                        assert_eq!(response.version(), http::Version::HTTP_2);
                        if tls_info {
                            let info = response.extensions().get::<TlsInfo>().unwrap();
                            assert_eq!(info.peer_certificate().unwrap(), decode(LEAF));
                        } else {
                            assert!(response.extensions().get::<TlsInfo>().is_none());
                        }
                        assert_eq!(response.text().await.unwrap(), "ok");
                        stop.send(()).unwrap();
                    },
                    async {
                        let (stream, _) = listener.accept().await.unwrap();
                        let mut outer = acceptor(&[b"h2", b"http/1.1"])
                            .accept(stream)
                            .await
                            .unwrap();
                        assert_ne!(outer.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
                        let request = headers(&mut outer).await.to_ascii_lowercase();
                        assert!(request.starts_with("connect localhost:443 http/1.1\r\n"));
                        assert!(request.contains("\r\nuser-agent: proxy-ua\r\n"), "{request}");
                        outer.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                        let inner = acceptor(&[b"h2"]).accept(outer).await.unwrap();
                        assert_eq!(inner.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
                        let service = hyper::service::service_fn(|request: http::Request<_>| {
                            assert_eq!(request.headers()[http::header::USER_AGENT], "origin-ua");
                            std::future::ready(Ok::<_, Infallible>(http::Response::new(
                                http_body_util::Full::new(bytes::Bytes::from_static(b"ok")),
                            )))
                        });
                        let serve = http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(inner), service);
                        tokio::pin!(serve);
                        tokio::select! {
                            _ = stopped => {}
                            early = &mut serve => panic!("origin h2 server stopped: {early:?}"),
                        }
                    }
                );
            }
        })
        .await
        .unwrap();
    }}
