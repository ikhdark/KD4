use super::*;
use event_listener::Listener;
use event_listener_strategy::{Blocking, Strategy};
use futures_core::stream::FusedStream;
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver as Mailbox, SyncSender};
use std::task::{Wake, Waker};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl WakeCount {
    fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}

fn poll<F: Future>(future: Pin<&mut F>, wake: &Arc<WakeCount>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(&wake.clone().into()))
}

fn bounded(f: impl FnOnce() + std::marker::Send + 'static) {
    let (done, result) = mpsc::sync_channel(1);
    let thread = thread::spawn(move || {
        f();
        done.send(()).unwrap();
    });
    result.recv_timeout(TIMEOUT).expect("channel check stalled");
    thread.join().unwrap();
}

#[test]
fn stream_overflow_budget_yields_and_repolls_the_buffered_value() {
    let (mut sender, mut receiver) = broadcast(1);
    sender.set_overflow(true);
    assert_eq!(sender.try_broadcast(7), Ok(None));
    assert_eq!(sender.try_broadcast(11), Ok(Some(7)));
    let wake = Arc::new(WakeCount::default());
    let waker = Waker::from(wake.clone());
    let mut context = Context::from_waker(&waker);
    assert_eq!(
        Pin::new(&mut receiver).poll_next_with_budget(&mut context, 1),
        Poll::Pending
    );
    assert_eq!(wake.take(), 1);
    assert_eq!(
        Pin::new(&mut receiver).poll_next(&mut context),
        Poll::Ready(Some(11))
    );
    sender.close();
    assert_eq!(Pin::new(&mut receiver).poll_next(&mut context), Poll::Ready(None));
}

#[test]
fn capacity_growth_through_all_handles_wakes_senders() {
    for through in 0..3 {
        let (s, mut r) = broadcast(1);
        let mut other_sender = s.clone();
        let mut inactive = r.new_receiver().deactivate();
        s.try_broadcast(1).unwrap();
        let wake = Arc::new(WakeCount::default());
        let mut send = s.broadcast(2);
        assert_eq!(poll(send.as_mut(), &wake), Poll::Pending);

        match through {
            0 => other_sender.set_capacity(2),
            1 => r.set_capacity(2),
            _ => inactive.set_capacity(2),
        }
        assert!(wake.take() > 0);
        assert_eq!(poll(send.as_mut(), &wake), Poll::Ready(Ok(None)));
        assert_eq!(r.try_recv(), Ok(1));
        assert_eq!(r.try_recv(), Ok(2));
    }
}

#[test]
fn enabling_overflow_and_turning_off_wait_for_active_wake_all() {
    let (s, r) = broadcast(1);
    let mut settings = s.clone();
    s.try_broadcast(1).unwrap();
    let wake_a = Arc::new(WakeCount::default());
    let wake_b = Arc::new(WakeCount::default());
    let mut a = s.broadcast(2);
    let mut b = s.broadcast(3);
    assert_eq!(poll(a.as_mut(), &wake_a), Poll::Pending);
    assert_eq!(poll(b.as_mut(), &wake_b), Poll::Pending);
    settings.set_overflow(true);
    assert!(wake_a.take() > 0 && wake_b.take() > 0);
    assert_eq!(poll(a.as_mut(), &wake_a), Poll::Ready(Ok(Some(1))));
    assert_eq!(poll(b.as_mut(), &wake_b), Poll::Ready(Ok(Some(2))));

    let mut inactive = r.deactivate();
    let mut a = s.broadcast(4);
    let mut b = s.broadcast(5);
    assert_eq!(poll(a.as_mut(), &wake_a), Poll::Pending);
    assert_eq!(poll(b.as_mut(), &wake_b), Poll::Pending);
    inactive.set_await_active(false);
    assert!(wake_a.take() > 0 && wake_b.take() > 0);
    assert_eq!(poll(a.as_mut(), &wake_a), Poll::Ready(Err(SendError(4))));
    assert_eq!(poll(b.as_mut(), &wake_b), Poll::Ready(Err(SendError(5))));
    assert!(!s.is_closed());
    assert!(SendError(4).to_string().contains("no active receivers"));
}

#[test]
fn sender_new_receiver_wakes_an_inactive_sender() {
    let (s, r) = broadcast(1);
    let _inactive = r.deactivate();
    let mut send = s.broadcast(1);
    let wake = Arc::new(WakeCount::default());
    assert_eq!(poll(send.as_mut(), &wake), Poll::Pending);
    let mut r = s.new_receiver();
    assert!(wake.take() > 0);
    assert_eq!(poll(send.as_mut(), &wake), Poll::Ready(Ok(None)));
    assert_eq!(r.try_recv(), Ok(1));
}

#[test]
fn a_full_send_waits_with_await_active_false_then_rejects_inactivity() {
    let (s, mut r) = broadcast(1);
    let mut inactive = r.new_receiver().deactivate();
    r.set_await_active(false);
    s.try_broadcast(1).unwrap();
    let wake = Arc::new(WakeCount::default());
    let mut send = s.broadcast(2);
    assert_eq!(poll(send.as_mut(), &wake), Poll::Pending);
    drop(r);
    assert!(wake.take() > 0);
    assert_eq!(poll(send.as_mut(), &wake), Poll::Ready(Err(SendError(2))));
    assert!(!s.is_closed());
    let mut r = inactive.activate_cloned();
    s.try_broadcast(3).unwrap();
    assert_eq!(r.try_recv(), Ok(3));
    inactive.set_await_active(true);
}

#[test]
fn retained_completion_and_cancellation_leave_no_sender_stuck() {
    let (s, mut r) = broadcast(2);
    s.try_broadcast(10).unwrap();
    s.try_broadcast(20).unwrap();
    let wake_a = Arc::new(WakeCount::default());
    let wake_b = Arc::new(WakeCount::default());
    let mut a = s.broadcast(30);
    let mut b = s.broadcast(40);
    assert_eq!(poll(a.as_mut(), &wake_a), Poll::Pending);
    assert_eq!(poll(b.as_mut(), &wake_b), Poll::Pending);

    assert_eq!(r.try_recv(), Ok(10));
    assert!(wake_a.take() > 0);
    assert_eq!(wake_b.take(), 0);
    assert_eq!(r.try_recv(), Ok(20));
    assert_eq!(poll(a.as_mut(), &wake_a), Poll::Ready(Ok(None)));
    assert!(wake_b.take() > 0);
    assert_eq!(poll(b.as_mut(), &wake_b), Poll::Ready(Ok(None)));

    let mut cancelled = s.broadcast(50);
    let mut successor = s.broadcast(60);
    assert_eq!(poll(cancelled.as_mut(), &wake_a), Poll::Pending);
    assert_eq!(poll(successor.as_mut(), &wake_b), Poll::Pending);
    assert_eq!(r.try_recv(), Ok(30));
    assert_eq!(wake_b.take(), 0);
    drop(cancelled);
    assert!(wake_b.take() > 0);
    assert_eq!(poll(successor.as_mut(), &wake_b), Poll::Ready(Ok(None)));
    assert_eq!(r.try_recv(), Ok(40));
    assert_eq!(r.try_recv(), Ok(60));
    drop((a, b)); // Completed futures did not have to be destroyed.
}

// Signal the exact listen-before-wait boundary and then delegate to the same
// Blocking strategy that broadcast_blocking uses. No sleep guesses at parking.
struct ObservedBlocking {
    native: Blocking,
    registered: Option<SyncSender<()>>,
}

impl<'a> Strategy<'a> for ObservedBlocking {
    type Context = ();
    type Future = <Blocking as Strategy<'a>>::Future;

    fn poll<T, L: Listener<T> + Unpin>(
        &mut self,
        listener: &mut Option<L>,
        context: &mut (),
    ) -> Poll<T> {
        assert!(listener.is_some());
        if let Some(registered) = self.registered.take() {
            registered.send(()).unwrap();
        }
        self.native.poll(listener, context)
    }

    fn wait(&mut self, listener: EventListener) -> Self::Future {
        self.native.wait(listener)
    }
}

fn blocked_send(
    s: Sender<i32>,
    msg: i32,
) -> (Mailbox<()>, Mailbox<Result<Option<i32>, SendError<i32>>>) {
    let (park, parked) = mpsc::sync_channel(1);
    let (done, result) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut send = Box::pin(SendInner {
            sender: &s,
            listener: None,
            msg: Some(msg),
            _pin: PhantomPinned,
        });
        let mut strategy = ObservedBlocking {
            native: Blocking::default(),
            registered: Some(park),
        };
        let result = send.as_mut().poll_with_strategy(&mut strategy, &mut ());
        let result = match result {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("blocking strategy returned Pending"),
        };
        let _ = done.send(result);
    });
    (parked, result)
}

#[test]
fn all_readiness_changes_release_registered_blocking_senders() {
    for transition in 0..4 {
        let (mut settings, r) = broadcast(1);
        let initially_inactive = transition >= 2;
        let (mut receiver, mut inactive) = if initially_inactive {
            (None, Some(r.deactivate()))
        } else {
            settings.try_broadcast(1).unwrap();
            (Some(r), None)
        };
        let (parked, sent) = blocked_send(settings.clone(), 2);
        parked.recv_timeout(TIMEOUT).unwrap();
        match transition {
            0 => settings.set_capacity(2),
            1 => settings.set_overflow(true),
            2 => inactive.as_mut().unwrap().set_await_active(false),
            _ => receiver = Some(settings.new_receiver()),
        }
        let result = sent.recv_timeout(TIMEOUT);
        if result.is_err() {
            settings.close();
        }
        let expected = match transition {
            1 => Ok(Some(1)),
            2 => Err(SendError(2)),
            _ => Ok(None),
        };
        assert_eq!(result.unwrap(), expected);
        drop((receiver, inactive));
    }
}

#[test]
fn first_activation_releases_both_registered_overflow_senders() {
    let (mut s, r) = broadcast(1);
    s.set_overflow(true);
    let inactive = r.deactivate();
    let (parked_a, sent_a) = blocked_send(s.clone(), 10);
    let (parked_b, sent_b) = blocked_send(s.clone(), 20);
    parked_a.recv_timeout(TIMEOUT).unwrap();
    parked_b.recv_timeout(TIMEOUT).unwrap();

    let mut r = inactive.activate_cloned();
    let a = sent_a.recv_timeout(TIMEOUT);
    let b = sent_b.recv_timeout(TIMEOUT);
    if a.is_err() || b.is_err() {
        s.close();
    }
    match (a.unwrap(), b.unwrap()) {
        (Ok(None), Ok(Some(10))) => {
            assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(1)));
            assert_eq!(r.recv_blocking(), Ok(20));
        }
        (Ok(Some(20)), Ok(None)) => {
            assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(1)));
            assert_eq!(r.recv_blocking(), Ok(10));
        }
        other => panic!("unexpected blocking send results: {:?}", other),
    }
    assert!(s.broadcast_blocking(30).unwrap().is_none());
    assert_eq!(r.recv_blocking(), Ok(30));
}

#[test]
fn invalid_capacity_does_not_modify_or_poison_the_channel() {
    let (mut s, mut r) = broadcast(2);
    let mut inactive = r.new_receiver().deactivate();
    s.try_broadcast(1).unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| s.set_capacity(0))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| r.set_capacity(0))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| inactive.set_capacity(0))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| s.set_capacity(usize::MAX))).is_err());
    assert_eq!(s.capacity(), 2);
    assert_eq!(r.try_recv(), Ok(1));
    s.set_overflow(true);
    for i in 0..20 {
        assert_eq!(
            s.try_broadcast(i),
            Ok(if i < 2 { None } else { Some(i - 2) })
        );
        assert!(s.len() <= s.capacity());
    }
    assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(18)));
    assert_eq!(r.try_recv(), Ok(18));
    assert_eq!(r.try_recv(), Ok(19));
}

#[test]
fn capacity_growth_reserves_against_len() {
    let (mut s, mut r) = broadcast::<usize>(8);
    let initial_allocation = s.inner.lock().queue.capacity();
    let new_capacity = initial_allocation + 1;
    s.set_capacity(new_capacity);
    let reserved = s.inner.lock().queue.capacity();
    assert!(reserved >= new_capacity);
    for item in 0..new_capacity {
        s.try_broadcast(item).unwrap();
    }
    assert_eq!(s.inner.lock().queue.capacity(), reserved);
    assert_eq!(r.try_recv(), Ok(0));
}

#[test]
fn closed_stream_termination_is_relative_to_its_cursor() {
    let (s, mut fast) = broadcast(3);
    let mut slow = fast.clone();
    for value in 1..=3 {
        s.try_broadcast(value).unwrap();
        assert_eq!(fast.try_recv(), Ok(value));
    }
    assert!(!fast.is_terminated());
    assert!(s.close());
    let mut at_tail = s.new_receiver();
    assert!(fast.is_terminated());
    assert!(at_tail.is_terminated());
    assert!(!slow.is_terminated());
    let waker = Waker::from(Arc::new(WakeCount::default()));
    let cx = &mut Context::from_waker(&waker);
    assert_eq!(Pin::new(&mut fast).poll_next(cx), Poll::Ready(None));
    assert_eq!(Pin::new(&mut at_tail).poll_next(cx), Poll::Ready(None));

    slow.set_capacity(1);
    assert!(!slow.is_terminated());
    assert_eq!(
        Pin::new(&mut slow).poll_recv(cx),
        Poll::Ready(Some(Err(RecvError::Overflowed(2))))
    );
    assert_eq!(Pin::new(&mut slow).poll_next(cx), Poll::Ready(Some(3)));
    assert_eq!(Pin::new(&mut slow).poll_next(cx), Poll::Ready(None));
    assert!(slow.is_terminated());
}

#[test]
fn payload_clone_and_discards_can_reenter_channel_state() {
    bounded(|| {
        #[derive(Clone, Debug)]
        struct MessageWithSender(Sender<MessageWithSender>);

        let (s, mut r) = broadcast(1);
        let mut other = r.clone();
        let sender_count = s.sender_count();
        s.try_broadcast(MessageWithSender(s.clone())).unwrap();
        let cloned = r.try_recv().unwrap();
        assert_eq!(cloned.0.sender_count(), sender_count + 2);
        let original = other.try_recv().unwrap();
        drop((original, cloned));
        assert_eq!(s.sender_count(), sender_count);

        #[derive(Clone, Debug)]
        struct DiscardProbe {
            sender: Sender<DiscardProbe>,
            state: Arc<AtomicUsize>,
        }

        impl Drop for DiscardProbe {
            fn drop(&mut self) {
                self.state
                    .fetch_add(self.sender.len() + 1, Ordering::Relaxed);
            }
        }

        let (mut s, r) = broadcast(2);
        let state = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            s.try_broadcast(DiscardProbe {
                sender: s.clone(),
                state: state.clone(),
            })
            .unwrap();
        }
        s.set_capacity(1);
        assert_eq!(state.load(Ordering::Relaxed), 2); // The shrink is visible.
        drop(r);
        assert_eq!(state.load(Ordering::Relaxed), 3); // The queue is empty.
        assert!(s.is_closed());
        assert_eq!(s.sender_count(), 1);
    });
}

#[test]
fn callback_panics_preserve_message_and_endpoint_state() {
    #[derive(Debug)]
    struct PanicClone;
    impl Clone for PanicClone {
        fn clone(&self) -> Self {
            panic!("intentional clone panic");
        }
    }

    let (s, mut cloning) = broadcast(1);
    let mut last = cloning.clone();
    s.try_broadcast(PanicClone).unwrap();
    let unwind = catch_unwind(AssertUnwindSafe(move || {
        let _sender_dropped_on_unwind = s;
        let _ = cloning.try_recv();
    }));
    assert!(unwind.is_err());
    assert_eq!(last.receiver_count(), 1);
    assert!(last.is_closed());
    assert!(last.try_recv().is_ok()); // The original was not lost or poisoned.
    assert!(matches!(last.try_recv(), Err(TryRecvError::Closed)));

    #[derive(Debug, Clone)]
    struct PanicDrop(bool);
    impl Drop for PanicDrop {
        fn drop(&mut self) {
            assert!(!self.0, "intentional drop panic");
        }
    }

    let (mut s, mut r) = broadcast(2);
    s.try_broadcast(PanicDrop(true)).unwrap();
    s.try_broadcast(PanicDrop(false)).unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| s.set_capacity(1))).is_err());
    assert_eq!(r.capacity(), 1);
    assert!(matches!(r.try_recv(), Err(TryRecvError::Overflowed(1))));
    assert!(!r.try_recv().unwrap().0);
    s.try_broadcast(PanicDrop(true)).unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| drop(r))).is_err());
    assert!(s.is_closed());
    assert_eq!(s.receiver_count(), 0);
    assert_eq!(s.len(), 0);
}

#[test]
fn unrelated_state_progress_and_original_identity_during_concurrent_clone() {
    bounded(|| {
        #[derive(Debug)]
        struct CloneProbe {
            id: Cell<u32>, // Send, but not Sync.
            gate: Option<(SyncSender<()>, Arc<Mutex<Mailbox<()>>>)>,
        }

        impl Clone for CloneProbe {
            fn clone(&self) -> Self {
                let (started, released) = self.gate.as_ref().unwrap();
                started.send(()).unwrap();
                released.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
                Self {
                    id: Cell::new(42),
                    gate: None,
                }
            }
        }

        for overflow in [false, true] {
            let (mut s, mut r1) = broadcast(1);
            s.set_overflow(overflow);
            let mut r2 = r1.clone();
            let (started, start) = mpsc::sync_channel(1);
            let (release, released) = mpsc::sync_channel(1);
            s.try_broadcast(CloneProbe {
                id: Cell::new(7),
                gate: Some((started, Arc::new(Mutex::new(released)))),
            })
            .unwrap();
            let cloning = thread::spawn(move || r1.try_recv().unwrap());
            start.recv_timeout(TIMEOUT).unwrap();

            let (original_sent, original) = mpsc::sync_channel(1);
            let competing_sender = s.clone();
            let taking = thread::spawn(move || {
                let value = if overflow {
                    competing_sender
                        .try_broadcast(CloneProbe {
                            id: Cell::new(19),
                            gate: None,
                        })
                        .unwrap()
                        .unwrap()
                } else {
                    r2.try_recv().unwrap()
                };
                original_sent.send(value).unwrap();
            });
            let deadline = Instant::now() + TIMEOUT;
            while s.inner.lock().head_pos == 0 {
                assert!(
                    Instant::now() < deadline,
                    "competing operation held up by clone"
                );
                thread::yield_now();
            }
            // The last read/eviction has detached the original, but must
            // wait for the already committed clone before returning it.
            assert!(matches!(
                original.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            assert_eq!(s.capacity(), 1);
            release.send(()).unwrap();
            assert_eq!(cloning.join().unwrap().id.get(), 42);
            assert_eq!(original.recv_timeout(TIMEOUT).unwrap().id.get(), 7);
            taking.join().unwrap();
        }
    });
}

#[test]
fn channel_state_is_not_locked_when_notifying_wakers() {
    struct InspectingWaker(Sender<u8>, AtomicUsize);
    impl Wake for InspectingWaker {
        fn wake(self: Arc<Self>) {
            let _ = self.0.len(); // Would re-enter a held channel state mutex.
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }

    bounded(|| {
        let (s, mut r) = broadcast(1);
        let probe = Arc::new(InspectingWaker(s.clone(), AtomicUsize::new(0)));
        let waker = Waker::from(probe.clone());
        let cx = &mut Context::from_waker(&waker);

        let mut recv = r.recv();
        assert_eq!(recv.as_mut().poll(cx), Poll::Pending);
        s.try_broadcast(1).unwrap();
        assert_eq!(probe.1.load(Ordering::Relaxed), 1);
        assert_eq!(recv.as_mut().poll(cx), Poll::Ready(Ok(1)));
        drop(recv);
        s.try_broadcast(2).unwrap();
        let mut send = s.broadcast(3);
        assert_eq!(send.as_mut().poll(cx), Poll::Pending);
        assert!(s.close());
        assert_eq!(probe.1.load(Ordering::Relaxed), 2);
        assert_eq!(send.as_mut().poll(cx), Poll::Ready(Err(SendError(3))));
        assert_eq!(r.try_recv(), Ok(2));
        assert_eq!(r.try_recv(), Err(TryRecvError::Closed));
    });
}
