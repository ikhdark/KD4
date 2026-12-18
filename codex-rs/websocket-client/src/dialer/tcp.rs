use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use codex_http_client::TransportIntervalObserver;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio::time::sleep_until;

use crate::TcpNodelay;
use super::observe_dial_interval;
use super::resolver::resolve_host;

const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
/// How long a dial leads with the address family that last beat the resolver's first choice.
/// The age counts from that observation and later wins do not extend it, so the resolver's
/// order is tried again at least this often, including after a network change.
const FAMILY_LEAD_MAX_AGE: Duration = Duration::from_secs(60);
const MAX_FAMILY_LEADS: usize = 64;

struct FamilyLead {
    ipv4: bool,
    observed_at: std::time::Instant,
}

static FAMILY_LEADS: LazyLock<StdMutex<HashMap<String, FamilyLead>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn family_leads() -> std::sync::MutexGuard<'static, HashMap<String, FamilyLead>> {
    FAMILY_LEADS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Moves the first address of the family that recently won for `target` to the front. Every
/// other address keeps its place and is still raced after the usual delay. Returns the
/// resolver's first family when the answer has both, which is the only case with a choice.
fn lead_with_recent_family(target: &str, addresses: &mut [SocketAddr]) -> Option<bool> {
    let resolver_first_ipv4 = addresses.first()?.is_ipv4();
    if addresses.iter().all(|address| address.is_ipv4() == resolver_first_ipv4) {
        return None;
    }
    let lead_ipv4 = family_leads()
        .get(target)
        .filter(|lead| lead.observed_at.elapsed() < FAMILY_LEAD_MAX_AGE)
        .map(|lead| lead.ipv4);
    if lead_ipv4.is_some_and(|ipv4| ipv4 != resolver_first_ipv4)
        && let Some(index) = addresses
            .iter()
            .position(|address| address.is_ipv4() != resolver_first_ipv4)
    {
        addresses[..=index].rotate_right(1);
    }
    Some(resolver_first_ipv4)
}

fn record_family_outcome(target: &str, resolver_first_ipv4: bool, winner_ipv4: bool) {
    let mut leads = family_leads();
    if winner_ipv4 == resolver_first_ipv4 {
        // The resolver's choice connected first again, whether or not it led.
        leads.remove(target);
        return;
    }
    let now = std::time::Instant::now();
    let fresh = |lead: &FamilyLead| now.duration_since(lead.observed_at) < FAMILY_LEAD_MAX_AGE;
    if leads.get(target).is_some_and(|lead| lead.ipv4 == winner_ipv4 && fresh(lead)) {
        return;
    }
    leads.retain(|_, lead| fresh(lead));
    if leads.len() < MAX_FAMILY_LEADS {
        leads.insert(
            target.to_string(),
            FamilyLead {
                ipv4: winner_ipv4,
                observed_at: now,
            },
        );
    }
}

pub(super) async fn connect_tcp(
    address: String,
    tcp_nodelay: TcpNodelay,
    observer: Option<&TransportIntervalObserver>,
) -> io::Result<TcpStream> {
    // Numeric addresses do not run DNS. For names this measures resolver wall
    // time (including cache/hosts-file resolution and any wait for a shared
    // or queued lookup), not DNS packet time.
    let resolver_observer = observer.filter(|_| address.parse::<SocketAddr>().is_err());
    let mut addresses = observe_dial_interval(
        resolver_observer,
        "dns_lookup",
        "websocket_host_resolver",
        resolve_host(address.clone()),
    )
    .await?;
    let resolver_first_ipv4 = lead_with_recent_family(&address, &mut addresses);
    // This is the elapsed Happy Eyeballs dial, not each parallel socket's RTT.
    let stream = observe_dial_interval(
        observer,
        "tcp_connect",
        "websocket_happy_eyeballs_dial",
        connect_happy_eyeballs(addresses, TcpStream::connect),
    )
    .await?;
    if let Some(resolver_first_ipv4) = resolver_first_ipv4
        && let Ok(peer) = stream.peer_addr()
    {
        record_family_outcome(&address, resolver_first_ipv4, peer.is_ipv4());
    }
    if tcp_nodelay == TcpNodelay::Enabled {
        stream.set_nodelay(/*nodelay*/ true)?;
    }
    Ok(stream)
}

async fn connect_happy_eyeballs<T, F, Fut>(
    addresses: Vec<SocketAddr>,
    mut connect: F,
) -> io::Result<T>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut addresses = addresses.into_iter();
    let Some(first_address) = addresses.next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "could not resolve to any address",
        ));
    };

    let first_is_ipv4 = first_address.is_ipv4();
    let mut preferred = VecDeque::new();
    let mut alternate = VecDeque::new();
    for address in addresses {
        if address.is_ipv4() == first_is_ipv4 {
            preferred.push_back(address);
        } else {
            alternate.push_back(address);
        }
    }

    let mut addresses = VecDeque::new();
    while !preferred.is_empty() || !alternate.is_empty() {
        if let Some(address) = alternate.pop_front() {
            addresses.push_back(address);
        }
        if let Some(address) = preferred.pop_front() {
            addresses.push_back(address);
        }
    }

    let mut attempts = FuturesUnordered::new();
    attempts.push(connect(first_address));
    let mut next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
    let mut last_error = None;

    loop {
        if addresses.is_empty() {
            match attempts.next().await {
                Some(Ok(stream)) => return Ok(stream),
                Some(Err(error)) => {
                    if attempts.is_empty() {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
                None => {
                    return Err(last_error.unwrap_or_else(|| {
                        io::Error::other("connection attempts ended without an error")
                    }));
                }
            }
            continue;
        }

        tokio::select! {
            result = attempts.next() => {
                match result {
                    Some(Ok(stream)) => return Ok(stream),
                    Some(Err(error)) => {
                        last_error = Some(error);
                        let address = take_next_address(&mut addresses)?;
                        attempts.push(connect(address));
                        next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
                    }
                    None => {
                        let address = take_next_address(&mut addresses)?;
                        attempts.push(connect(address));
                        next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
                    }
                }
            }
            _ = sleep_until(next_attempt_at) => {
                let address = take_next_address(&mut addresses)?;
                attempts.push(connect(address));
                next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
            }
        }
    }
}

fn take_next_address(addresses: &mut VecDeque<SocketAddr>) -> io::Result<SocketAddr> {
    addresses
        .pop_front()
        .ok_or_else(|| io::Error::other("connection address queue unexpectedly empty"))
}
