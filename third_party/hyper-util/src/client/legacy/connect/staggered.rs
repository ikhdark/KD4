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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::{pending, ready};
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    use tokio::sync::oneshot;
    use tokio::time::{self, Instant};

    use super::*;

    const DELAY: Duration = Duration::from_millis(50);

    fn candidates() -> [SocketAddr; 3] {
        [
            SocketAddr::from(([127, 0, 0, 1], 3)),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 1)),
            SocketAddr::from(([127, 0, 0, 1], 2)),
        ]
    }

    fn poll_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    async fn advance(duration: Duration) {
        time::advance(duration).await;
        tokio::task::yield_now().await;
    }

    struct DropProbe<'a> {
        addr: SocketAddr,
        dropped: &'a RefCell<Vec<(SocketAddr, usize)>>,
        budget: &'a Semaphore,
    }

    impl Drop for DropProbe<'_> {
        fn drop(&mut self) {
            self.dropped
                .borrow_mut()
                .push((self.addr, self.budget.available_permits()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn empty_and_single_candidate() {
        let budget = Semaphore::new(1);
        let _primary = budget.try_acquire().unwrap();
        let mut started = Vec::new();
        let mut dial = |addr| {
            started.push(addr);
            ready(Ok::<_, SocketAddr>(addr))
        };

        assert_eq!(
            connect(std::iter::empty(), DELAY, &budget, &mut dial).await,
            Err(None)
        );
        let [first, ..] = candidates();
        assert_eq!(
            connect(std::iter::once(first), DELAY, &budget, &mut dial).await,
            Ok(first)
        );
        assert_eq!(started, [first]);
    }

    #[tokio::test(start_paused = true)]
    async fn late_winner_respects_delay_order_and_two_dial_limit() {
        let budget = Semaphore::new(3);
        let _primary = budget.try_acquire().unwrap();
        let order @ [first, second, _] = candidates();
        let (win, receive) = oneshot::channel();
        let mut receive = Some(receive);
        let started = RefCell::new(Vec::new());
        let dropped = RefCell::new(Vec::new());
        let mut connecting = pin!(connect(order.into_iter(), DELAY, &budget, |addr| {
            started.borrow_mut().push(addr);
            let probe = DropProbe {
                addr,
                dropped: &dropped,
                budget: &budget,
            };
            let receive = if addr == second { receive.take() } else { None };
            async move {
                let _probe = probe;
                match receive {
                    Some(receive) => receive.await.unwrap(),
                    None => pending::<Result<SocketAddr, ()>>().await,
                }
            }
        }));

        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*started.borrow(), [first]);
        assert_eq!(budget.available_permits(), 2);
        advance(DELAY - Duration::from_millis(1)).await;
        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*started.borrow(), [first]);

        advance(Duration::from_millis(2)).await;
        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*started.borrow(), [first, second]);
        assert_eq!(budget.available_permits(), 1);
        advance(DELAY * 2).await;
        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*started.borrow(), [first, second]);

        win.send(Ok(second)).unwrap();
        assert_eq!(poll_once(connecting.as_mut()), Poll::Ready(Ok(second)));
        assert_eq!(budget.available_permits(), 2);
        let dropped = dropped.borrow();
        assert_eq!(dropped.len(), 2);
        assert!(dropped.contains(&(first, 1)));
        assert!(dropped.contains(&(second, 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_zero_delay_keeps_candidate_for_sequential_fallback() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        let _other_connection = budget.try_acquire().unwrap();
        let [first, second, _] = candidates();
        let (fail, receive) = oneshot::channel::<()>();
        let mut receive = Some(receive);
        let consumed = RefCell::new(Vec::new());
        let order = [first, second]
            .into_iter()
            .inspect(|addr| consumed.borrow_mut().push(*addr));
        let mut connecting = pin!(connect(order, Duration::ZERO, &budget, |addr| {
            let receive = receive.take();
            async move {
                match receive {
                    Some(receive) => {
                        receive.await.unwrap();
                        Err(addr)
                    }
                    None => Ok(addr),
                }
            }
        }));

        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*consumed.borrow(), [first]);
        assert_eq!(budget.available_permits(), 0);
        // Even with a saturated budget, the caller's lease permits the next sequential dial.
        fail.send(()).unwrap();
        assert_eq!(poll_once(connecting.as_mut()), Poll::Ready(Ok(second)));
        assert_eq!(*consumed.borrow(), [first, second]);
        assert_eq!(budget.available_permits(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_released_after_the_stagger_wakes_the_fallback() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        let other_connection = budget.try_acquire().unwrap();
        let [first, second, _] = candidates();
        let consumed = RefCell::new(Vec::new());
        let order = [first, second]
            .into_iter()
            .inspect(|addr| consumed.borrow_mut().push(*addr));

        let racing = connect(order, DELAY, &budget, |addr| async move {
            if addr == first {
                pending::<Result<SocketAddr, ()>>().await
            } else {
                Ok(addr)
            }
        });
        let wait_for_capacity = async {
            // Queue another borrower before the speculative dial can request credit.
            let earlier_borrower = budget.acquire();
            let mut earlier_borrower = pin!(earlier_borrower);
            assert!(poll_once(earlier_borrower.as_mut()).is_pending());
            time::sleep(DELAY * 2).await;
            assert_eq!(*consumed.borrow(), [first]);
            drop(other_connection);
            let earlier_lease = earlier_borrower.await.unwrap();
            // The speculation cannot use the permit while it belongs to the earlier waiter.
            tokio::task::yield_now().await;
            assert_eq!(*consumed.borrow(), [first]);
            drop(earlier_lease);
        };

        let (result, ()) = tokio::join!(time::timeout(DELAY * 3, racing), wait_for_capacity);
        assert_eq!(result.unwrap(), Ok(second));
        assert_eq!(*consumed.borrow(), [first, second]);
        assert_eq!(budget.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn primary_success_cancels_a_queued_speculation_without_consuming_it() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        let other_connection = budget.try_acquire().unwrap();
        let [first, second, _] = candidates();
        let (win, receive) = oneshot::channel::<()>();
        let mut receive = Some(receive);
        let consumed = RefCell::new(Vec::new());
        let order = [first, second]
            .into_iter()
            .inspect(|addr| consumed.borrow_mut().push(*addr));
        let mut connecting = pin!(connect(order, Duration::ZERO, &budget, |addr| {
            let receive = receive.take();
            async move {
                receive
                    .expect("only the primary should start")
                    .await
                    .unwrap();
                Ok::<_, ()>(addr)
            }
        }));

        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*consumed.borrow(), [first]);
        win.send(()).unwrap();
        drop(other_connection);
        assert_eq!(poll_once(connecting.as_mut()), Poll::Ready(Ok(first)));
        assert_eq!(*consumed.borrow(), [first]);
        assert_eq!(budget.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn closed_budget_keeps_sequential_fallback() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        budget.close();
        let [first, second, _] = candidates();
        let (fail, receive) = oneshot::channel::<()>();
        let mut receive = Some(receive);
        let consumed = RefCell::new(Vec::new());
        let order = [first, second]
            .into_iter()
            .inspect(|addr| consumed.borrow_mut().push(*addr));
        let mut connecting = pin!(connect(order, Duration::ZERO, &budget, |addr| {
            let receive = receive.take();
            async move {
                if let Some(receive) = receive {
                    receive.await.unwrap();
                    Err(addr)
                } else {
                    Ok(addr)
                }
            }
        }));

        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*consumed.borrow(), [first]);
        fail.send(()).unwrap();
        assert_eq!(poll_once(connecting.as_mut()), Poll::Ready(Ok(second)));
        assert_eq!(*consumed.borrow(), [first, second]);
    }

    #[tokio::test(start_paused = true)]
    async fn immediate_failure_accelerates_the_next_address() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        let [first, second, _] = candidates();
        let mut started = Vec::new();
        let now = Instant::now();
        let result = connect([first, second].into_iter(), DELAY, &budget, |addr| {
            started.push((addr, budget.available_permits()));
            ready(if addr == first {
                Err(first)
            } else {
                Ok(second)
            })
        })
        .await;

        assert_eq!(result, Ok(second));
        assert_eq!(started, [(first, 1), (second, 1)]);
        assert_eq!(Instant::now(), now);
    }

    #[tokio::test(start_paused = true)]
    async fn failure_preserves_the_first_address_error_instead_of_the_first_completion() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        let order @ [first, second, third] = candidates();
        let (fail, receive) = oneshot::channel();
        let mut receive = Some(receive);
        let started = RefCell::new(Vec::new());
        let mut connecting = pin!(connect(order.into_iter(), DELAY, &budget, |addr| {
            started.borrow_mut().push(addr);
            let receive = receive.take();
            async move {
                match receive {
                    Some(receive) => receive.await.unwrap(),
                    None => Err::<(), _>(addr),
                }
            }
        }));

        assert!(poll_once(connecting.as_mut()).is_pending());
        advance(DELAY + Duration::from_millis(1)).await;
        assert!(poll_once(connecting.as_mut()).is_pending());
        assert_eq!(*started.borrow(), [first, second, third]);
        assert_eq!(budget.available_permits(), 1);
        fail.send(Err(first)).unwrap();
        assert_eq!(
            poll_once(connecting.as_mut()),
            Poll::Ready(Err(Some(first)))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn primary_failure_promotes_the_pending_dial_and_cancellation_cleans_up() {
        let budget = Semaphore::new(2);
        let _primary = budget.try_acquire().unwrap();
        let order @ [first, second, third] = candidates();
        let (fail, receive) = oneshot::channel::<()>();
        let mut receive = Some(receive);
        let started = RefCell::new(Vec::new());
        let dropped = RefCell::new(Vec::new());

        {
            let mut connecting = pin!(connect(order.into_iter(), DELAY, &budget, |addr| {
                started.borrow_mut().push(addr);
                let probe = DropProbe {
                    addr,
                    dropped: &dropped,
                    budget: &budget,
                };
                let receive = receive.take();
                async move {
                    let _probe = probe;
                    match receive {
                        Some(receive) => {
                            receive.await.unwrap();
                            Err(addr)
                        }
                        None => pending::<Result<(), SocketAddr>>().await,
                    }
                }
            }));
            assert!(poll_once(connecting.as_mut()).is_pending());
            advance(DELAY + Duration::from_millis(1)).await;
            assert!(poll_once(connecting.as_mut()).is_pending());
            assert_eq!(*started.borrow(), [first, second]);
            assert_eq!(budget.available_permits(), 0);

            fail.send(()).unwrap();
            assert!(poll_once(connecting.as_mut()).is_pending());
            assert_eq!(*started.borrow(), [first, second, third]);
            assert_eq!(*dropped.borrow(), [(first, 0)]);
            assert_eq!(budget.available_permits(), 0);
        }

        assert_eq!(budget.available_permits(), 1);
        let dropped = dropped.borrow();
        assert_eq!(dropped.len(), 3);
        assert!(dropped.contains(&(second, 0)));
        assert!(dropped.contains(&(third, 0)));
    }
}
