use std::future::Future;
use std::net::SocketAddr;
use std::pin::pin;
use std::time::Duration;

use futures_util::future::{Either, select};
use tokio::sync::Semaphore;

/// Dial in input order, with at most one speculative dial on a separate lease.
/// The caller holds the primary lease for the entire call.
pub(super) async fn connect<T, E, F>(
    addresses: impl Iterator<Item = SocketAddr>,
    delay: Duration,
    budget: &Semaphore,
    mut dial: impl FnMut(SocketAddr) -> F,
) -> Result<T, Option<E>>
where
    F: Future<Output = Result<T, E>>,
{
    let mut addresses = addresses.fuse();
    let Some(first) = addresses.next() else {
        return Err(None);
    };

    // Keep the lease alive until both dial slots are dropped on success or cancellation.
    let mut extra_lease = None;
    let mut primary = pin!(Some(dial(first)));
    let mut speculative = pin!(None);
    let mut wait = delay;
    let mut first_error = None;

    loop {
        let primary_dial = primary.as_mut().as_pin_mut().expect("primary dial");
        let (result, was_primary) =
            if let Some(speculative_dial) = speculative.as_mut().as_pin_mut() {
                match select(primary_dial, speculative_dial).await {
                    Either::Left((result, _)) => (result, true),
                    Either::Right((result, _)) => (result, false),
                }
            } else {
                let result = if addresses.size_hint().1 == Some(0) {
                    primary_dial.await
                } else {
                    let spare_lease = async move {
                        if !wait.is_zero() {
                            tokio::time::sleep(wait).await;
                        }
                        budget.acquire().await
                    };
                    // A saturated budget must not stop the primary or lose the candidate.
                    // Race for a spare lease in semaphore order, canceling the acquisition
                    // if the primary wins the race.
                    match select(primary_dial, pin!(spare_lease)).await {
                        Either::Left((result, _)) => result,
                        Either::Right((lease, primary_dial)) => {
                            if let Ok(lease) = lease {
                                if let Some(addr) = addresses.next() {
                                    extra_lease = Some(lease);
                                    speculative.as_mut().set(Some(dial(addr)));
                                    continue;
                                }
                            }
                            // The budget is closed or there is nothing left to dial.
                            primary_dial.await
                        }
                    }
                };
                (result, true)
            };

        match result {
            Ok(value) => return Ok(value),
            Err(error) if was_primary => {
                // The first dial always occupies the primary slot until it completes.
                // Preserve its actual error even if a later dial finished first.
                first_error.get_or_insert(error);
                primary.as_mut().set(None);
                if extra_lease.is_some() {
                    // Promote the live dial without moving its future or acquiring a new lease.
                    std::mem::swap(&mut primary, &mut speculative);
                    drop(extra_lease.take());
                    wait = Duration::ZERO;
                } else if let Some(addr) = addresses.next() {
                    primary.as_mut().set(Some(dial(addr)));
                    wait = delay;
                } else {
                    return Err(first_error);
                }
            }
            Err(_) => {
                speculative.as_mut().set(None);
                drop(extra_lease.take());
                // A failed dial opens a slot immediately; don't wait the stagger again.
                wait = Duration::ZERO;
            }
        }
    }
}
