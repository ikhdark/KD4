//! Native DNS and transport exercise; no machine-wide DNS configuration is used.
use super::{HickoryDnsResolver, ResolverState, SystemResolver};
use crate::Client;
use hickory_resolver::config::{NameServerConfig, ResolveHosts, ResolverConfig, ResolverOpts};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::oneshot;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);
const A: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const AAAA: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
const CANDIDATE: &str = "early.stream-dns.test.";

struct DnsFixture {
    socket: UdpSocket,
    resolver: Arc<HickoryDnsResolver>,
}

impl DnsFixture {
    async fn new() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let mut upstream = NameServerConfig::udp(addr.ip());
        upstream.connections[0].port = addr.port();
        let mut config = ResolverConfig::from_name_servers(vec![upstream]);
        config.add_search("stream-dns.test.".parse().unwrap());
        let mut options = ResolverOpts::default();
        options.use_hosts_file = ResolveHosts::Never;
        options.timeout = LIMIT * 2;
        options.attempts = 1;
        options.edns0 = false;
        let resolver = SystemResolver::build(config, options).unwrap();
        let state = Arc::new(ResolverState::default());
        state.ready.set(resolver).unwrap();
        Self {
            socket,
            resolver: Arc::new(HickoryDnsResolver { state }),
        }
    }

    // Serve both queries regardless of arrival order. The late answer is
    // blocked until the test proves the earlier address was used.
    async fn serve(
        &self,
        fast: IpAddr,
        slow: Option<IpAddr>,
        held: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    ) {
        let mut data = [0; 512];
        let mut sent_fast = false;
        let mut pending = None;
        while !sent_fast || pending.is_none() {
            let (size, peer) = self.socket.recv_from(&mut data).await.unwrap();
            let data = &data[..size];
            let (name, qtype, end) = question(data);
            assert_eq!(name, CANDIDATE);
            let ready = qtype == if fast.is_ipv4() { 1 } else { 28 };
            let response = answer(&data[..end], qtype, if ready { Some(fast) } else { slow });
            if ready {
                assert!(!sent_fast, "duplicate fast DNS question");
                self.socket.send_to(&response, peer).await.unwrap();
                sent_fast = true;
            } else {
                assert!(
                    pending.replace((response, peer)).is_none(),
                    "duplicate delayed DNS question"
                );
            }
        }
        held.send(()).unwrap();
        if release.await.is_ok() {
            let (data, peer) = pending.unwrap();
            self.socket.send_to(&data, peer).await.unwrap();
        }
    }
}

fn question(data: &[u8]) -> (String, u16, usize) {
    assert_eq!(&data[4..6], &[0, 1], "expected one DNS question");
    let mut name = String::new();
    let mut end = 12;
    while data[end] != 0 {
        let len = usize::from(data[end]);
        end += 1;
        name.push_str(std::str::from_utf8(&data[end..end + len]).unwrap());
        name.push('.');
        end += len;
    }
    end += 1;
    let qtype = u16::from_be_bytes([data[end], data[end + 1]]);
    assert!(matches!(qtype, 1 | 28));
    assert_eq!(&data[end + 2..end + 4], &[0, 1], "expected class IN");
    (name.to_ascii_lowercase(), qtype, end + 4)
}

fn answer(query: &[u8], ty: u16, ip: Option<IpAddr>) -> Vec<u8> {
    let mut reply = query.to_vec();
    reply[2..4].copy_from_slice(&[0x81, 0x80]); // standard response, recursion available
    reply[6..12].fill(0);
    if let Some(ip) = ip {
        let rdata = match ip {
            IpAddr::V4(ip) if ty == 1 => ip.octets().to_vec(),
            IpAddr::V6(ip) if ty == 28 => ip.octets().to_vec(),
            _ => panic!("answer did not match DNS family"),
        };
        reply[7] = 1;
        reply.extend_from_slice(&[0xc0, 12]); // owner is the question name
        reply.extend_from_slice(&ty.to_be_bytes());
        reply.extend_from_slice(&[0, 1, 0, 0, 0, 30]); // IN, 30-second TTL
        reply.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        reply.extend_from_slice(&rdata);
    }
    reply
}

fn client(dns: &DnsFixture) -> crate::ClientBuilder {
    Client::builder()
        .no_proxy()
        .dns_resolver(dns.resolver.clone())
        .connect_timeout(LIMIT)
}

async fn respond(mut stream: TcpStream) {
    let mut end = [0; 4];
    for _ in 0..8192 {
        end.rotate_left(1);
        end[3] = stream.read_u8().await.unwrap();
        if &end == b"\r\n\r\n" {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            return;
        }
    }
    panic!("fixture did not receive complete HTTP request headers");
}

async fn early_http(fast: IpAddr, slow: IpAddr, name: &str) {
    let dns = DnsFixture::new().await;
    let listener = TcpListener::bind((fast, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://{name}:{port}/");
    let client = client(&dns).build().unwrap();
    let (held, is_held) = oneshot::channel();
    let (release, keep_held) = oneshot::channel();
    timeout(LIMIT, async {
        tokio::join!(
            dns.serve(fast, Some(slow), held, keep_held),
            async {
                let (socket, _) = listener.accept().await.unwrap();
                respond(socket).await;
            },
            async {
                let response = client.get(url).send().await.unwrap();
                assert_eq!(response.status(), 200);
                assert_eq!(response.text().await.unwrap(), "ok");
                // Observe that the other question really arrived at the
                // DNS server and can still be withheld at this point.
                is_held.await.unwrap();
                drop(release);
            },
        );
    })
    .await
    .expect("request should finish before the delayed DNS reply is released");
}

#[tokio::test]
async fn ipv4_can_connect_before_ipv6_reply_with_search_suffix() {
    early_http(A, AAAA, "early").await;
}

#[tokio::test]
async fn ipv6_can_connect_before_ipv4_reply_for_fqdn() {
    early_http(AAAA, A, CANDIDATE).await;
}

#[tokio::test]
async fn late_family_recovers_from_initial_connection_failure() {
    for (fast, slow) in [(A, AAAA), (AAAA, A)] {
        let dns = DnsFixture::new().await;
        let listener = TcpListener::bind((slow, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // An owned, bound but not listening TCP endpoint prevents an
        // unrelated listener from taking the first family's target port.
        let refusing = if fast.is_ipv4() {
            TcpSocket::new_v4().unwrap()
        } else {
            TcpSocket::new_v6().unwrap()
        };
        refusing.bind((fast, port).into()).unwrap();
        let client = client(&dns).build().unwrap();
        let (held, is_held) = oneshot::channel();
        let (release, keep_held) = oneshot::channel();
        timeout(LIMIT, async {
            tokio::join!(
                dns.serve(fast, Some(slow), held, keep_held),
                async {
                    let (socket, _) = listener.accept().await.unwrap();
                    respond(socket).await;
                },
                async {
                    let request = client.get(format!("http://early:{port}/")).send();
                    tokio::pin!(request);
                    tokio::select! {
                        result = &mut request => panic!("exhausted addresses before late reply: {result:?}"),
                        held = is_held => held.unwrap(),
                    }
                    assert!(
                        timeout(Duration::from_millis(100), &mut request).await.is_err(),
                        "failure of the first family must not terminate the request"
                    );
                    release.send(()).unwrap();
                    assert_eq!(request.await.unwrap().text().await.unwrap(), "ok");
                    drop(refusing);
                },
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn no_second_suffix_after_a_successful_family() {
    use crate::dns::Resolve;
    use hyper_util::client::legacy::connect::dns::Resolution;

    let dns = DnsFixture::new().await;
    let (held, is_held) = oneshot::channel();
    let (release, keep_held) = oneshot::channel();
    timeout(LIMIT, async {
        tokio::join!(dns.serve(A, None, held, keep_held), async {
            let Resolution::Streaming(mut batches) = dns.resolver.resolve_mode("early".parse().unwrap()) else {
                panic!("Hickory did not stream");
            };
            assert_eq!(
                batches.next().await.unwrap().unwrap().collect::<Vec<_>>(),
                [std::net::SocketAddr::new(A, 0)],
            );
            is_held.await.unwrap();
            release.send(()).unwrap();
            // The only upstream fixture will not answer any search query
            // after the successful name. Exhaustion must still be immediate.
            assert!(batches.next().await.is_none());
        });
    })
    .await
    .unwrap();
}

#[cfg(feature = "socks")]
#[tokio::test]
async fn local_socks_retries_delayed_destination_address_after_proxy_refusal() {
    async fn target(listener: &TcpListener, ip: IpAddr, port: u16) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut greeting = [0; 3];
        socket.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 0]);
        socket.write_all(&[5, 0]).await.unwrap();
        let mut header = [0; 4];
        socket.read_exact(&mut header).await.unwrap();
        let (kind, ip) = match ip {
            IpAddr::V4(ip) => (1, ip.octets().to_vec()),
            IpAddr::V6(ip) => (4, ip.octets().to_vec()),
        };
        assert_eq!(header, [5, 1, 0, kind]);
        let mut actual = vec![0; ip.len()];
        socket.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, ip);
        assert_eq!(socket.read_u16().await.unwrap(), port);
        socket
    }

    let dns = DnsFixture::new().await;
    let listener = TcpListener::bind((A, 0)).await.unwrap();
    let proxy = crate::Proxy::all(format!("socks5://{}", listener.local_addr().unwrap())).unwrap();
    let client = client(&dns).proxy(proxy).build().unwrap();
    let (held, is_held) = oneshot::channel();
    let (release, keep_held) = oneshot::channel();
    let port = 18243;
    timeout(LIMIT, async {
        tokio::join!(
            dns.serve(A, Some(AAAA), held, keep_held),
            async {
                let mut first = target(&listener, A, port).await;
                is_held.await.unwrap();
                // SOCKS5 connection refused for the first destination.
                first.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                release.send(()).unwrap();
                let mut second = target(&listener, AAAA, port).await;
                second.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                respond(second).await;
            },
            async {
                let request = client.get(format!("http://early:{port}/")).send();
                assert_eq!(request.await.unwrap().text().await.unwrap(), "ok");
            },
        );
    })
    .await
    .expect("SOCKS must send an IPv4 request before releasing the DNS IPv6 reply");
}

#[cfg(feature = "http3")]
#[tokio::test]
async fn h3_starts_quic_before_second_family_reply() {
    let dns = DnsFixture::new().await;
    let sink = UdpSocket::bind((A, 0)).await.unwrap();
    let url = format!("https://early:{}/", sink.local_addr().unwrap().port());
    let client = client(&dns).http3_prior_knowledge().build().unwrap();
    let (held, is_held) = oneshot::channel();
    let (release, keep_held) = oneshot::channel();
    timeout(LIMIT, async {
        tokio::join!(dns.serve(A, Some(AAAA), held, keep_held), async {
            let request = client.get(url).send();
            let mut packet = [0; 2048];
            let mut request = std::pin::pin!(request);
            let (length, peer) = tokio::select! {
                result = &mut request => panic!("request finished before QUIC Initial: {result:?}"),
                result = sink.recv_from(&mut packet) => result.unwrap(),
            };
            assert!(peer.ip().is_loopback());
            assert!(length >= 1200, "QUIC Initial must have minimum datagram padding");
            assert_eq!(packet[0] & 0xf0, 0xc0, "expected QUIC v1 Initial");
            assert_eq!(&packet[1..5], &[0, 0, 0, 1]);
            is_held.await.unwrap();
            // Intentionally no handshake peer: test native QUIC initiation
            // and cancellation by dropping the in-progress request.
            drop(release);
        });
    })
    .await
    .expect("QUIC Initial must arrive before the delayed DNS reply is released");
}
