use super::*;
use core::cell::Cell;
use std::sync::{mpsc, Barrier};
use std::task::Wake;
use std::thread;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

fn completes(f: impl FnOnce() + Send + 'static) {
    // Old code can deadlock on recursive lock acquisition. Bound the
    // observation without blocking the test runner on a stuck owner.
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        f();
        done.send(()).unwrap();
    });
    match finished.recv_timeout(TIMEOUT) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => worker.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("executor did not make progress"),
    }
}

fn poll_once<F: Future>(f: Pin<&mut F>, waker: &Waker) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(waker))
}

#[test]
fn checking_a_fresh_executor_does_not_allocate_state() {
    let executor = Executor::new();
    assert!(executor.is_empty());
    assert!(executor.state.load(Ordering::Acquire).is_null());
    let task = executor.spawn(async { 17 });
    assert!(!executor.is_empty());
    assert!(executor.try_tick());
    assert_eq!(future::block_on(task), 17);
    assert!(executor.is_empty());
}

#[test]
fn audit_shutdown_waits_for_a_claimed_external_wake() {
    let drops = Cell::new(0);
    let local = LocalExecutor::new();
    let state = local.inner().state_as_arc();
    let owner = thread::current().id();
    let (captured, external) = mpsc::channel();
    let (claimed, claim) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let paused = Mutex::new(Some(paused));
    let (sentinel, shutting_down) = mpsc::channel();
    let (finished, done) = mpsc::channel();

    let cleanup = CallOnDrop(|| {
        assert_eq!(thread::current().id(), owner);
        drops.set(drops.get() + 1);
    });
    let task = async move {
        let _cleanup = cleanup;
        future::poll_fn(|cx| {
            captured.send(cx.waker().clone()).unwrap();
            Poll::<()>::Pending
        })
        .await;
    };
    let schedule = local.inner().schedule();
    let (runnable, task) = {
        let mut active = state.active();
        // SAFETY: This uses the LocalExecutor's usual queue and creator
        // thread. Only the async-task schedule callback pauses, before enqueue.
        unsafe {
            local.inner().register(task, &mut active, move |r| {
                if thread::current().id() != owner {
                    claimed.send(()).unwrap();
                    let gate = paused.lock().unwrap().take().unwrap();
                    gate.recv_timeout(TIMEOUT).unwrap();
                }
                schedule(r);
            })
        }
    };
    runnable.schedule();
    assert!(local.try_tick());
    let waker = external.recv_timeout(TIMEOUT).unwrap();

    let external_wake = thread::spawn(move || waker.wake_by_ref());
    claim.recv_timeout(TIMEOUT).unwrap();

    // Confirm the destructor has reached runnable disposal before allowing
    // the external callback to enqueue the pending future.
    let marker = CallOnDrop(move || sentinel.send(()).unwrap());
    local.spawn(async move { drop(marker) }).detach();
    let release = thread::spawn(move || {
        shutting_down.recv_timeout(TIMEOUT).unwrap();
        let premature = done.recv_timeout(Duration::from_millis(100)).is_ok();
        resume.send(()).unwrap();
        assert!(!premature, "drop returned before the claimed wake enqueued");
    });

    drop(local);
    finished.send(()).ok();
    release.join().unwrap();
    external_wake.join().unwrap();
    assert_eq!(drops.get(), 1);
    assert_eq!(future::block_on(task.fallible()), None);
}

#[test]
fn audit_shutdown_drains_forgotten_local_queue() {
    completes(|| {
        let drops = Cell::new(0);
        let executor = LocalExecutor::new();
        for _ in 0..1_000 {
            let marker = CallOnDrop(|| drops.set(drops.get() + 1));
            executor.spawn(async move { drop(marker) }).detach();
        }
        let mut run = Box::pin(executor.run(future::pending::<()>()));
        assert!(future::block_on(future::poll_once(&mut run)).is_none());
        assert_eq!(drops.get(), 200);
        core::mem::forget(run);
        drop(executor);
        assert_eq!(drops.get(), 1_000);
    });
}

struct InspectCollection<'a, F> {
    inspect: F,
    tasks: &'a mut Vec<Task<()>>,
}

impl<F: FnMut()> Extend<Task<()>> for InspectCollection<'_, F> {
    fn extend<I: IntoIterator<Item = Task<()>>>(&mut self, tasks: I) {
        (self.inspect)();
        self.tasks.extend(tasks);
        (self.inspect)();
    }
}

#[test]
fn audit_spawn_many_iterator_and_collection_can_reenter() {
    completes(|| {
        macro_rules! check {
            ($ex:expr) => {{
                let ex = $ex;
                let mut tasks = Vec::new();
                let futures = (0..1_001).map(|_| {
                    ex.spawn(future::ready(())).detach();
                    future::ready(())
                });
                ex.spawn_many(
                    futures,
                    &mut InspectCollection {
                        inspect: || {
                            let _ = ex.is_empty();
                        },
                        tasks: &mut tasks,
                    },
                );
                assert_eq!(tasks.len(), 1_001);
                while ex.try_tick() {}
                assert!(ex.is_empty());
                for task in tasks {
                    future::block_on(task);
                }
            }};
        }
        check!(Executor::new());
        check!(LocalExecutor::new());
    });
}

struct InspectOnWake(Arc<Executor<'static>>);

impl Wake for InspectOnWake {
    fn wake(self: Arc<Self>) {
        assert!(!self.0.is_empty());
    }
}

#[test]
fn audit_spawning_can_wake_a_reentrant_driver() {
    completes(|| {
        let ex = Arc::new(Executor::new());
        let waker = Waker::from(Arc::new(InspectOnWake(ex.clone())));
        let mut tick = Box::pin(ex.tick());
        assert!(poll_once(tick.as_mut(), &waker).is_pending());
        let task = ex.spawn(future::ready(()));
        assert!(poll_once(tick.as_mut(), &waker).is_ready());
        future::block_on(task);
        assert!(ex.is_empty());
    });
}

struct SpawnOnDrop(Arc<Executor<'static>>);

impl Wake for SpawnOnDrop {
    fn wake(self: Arc<Self>) {}
}

impl Drop for SpawnOnDrop {
    fn drop(&mut self) {
        self.0.spawn(future::ready(())).detach();
    }
}

#[test]
fn audit_sleeper_waker_can_reenter_on_removal_or_replacement() {
    completes(|| {
        for replace in [false, true] {
            let ex = Arc::new(Executor::new());
            let mut tick = Box::pin(ex.tick());
            {
                let waker = Waker::from(Arc::new(SpawnOnDrop(ex.clone())));
                assert!(poll_once(tick.as_mut(), &waker).is_pending());
            }
            if replace {
                let waker = Waker::from(Arc::new(InspectOnWake(ex.clone())));
                assert!(poll_once(tick.as_mut(), &waker).is_pending());
                assert!(poll_once(tick.as_mut(), &waker).is_ready());
                assert!(ex.is_empty());
            } else {
                drop(tick);
                assert!(ex.try_tick());
                assert!(ex.is_empty());
            }
        }
    });
}

#[test]
fn audit_tick_and_try_tick_can_drive_a_paused_runs_local_queue() {
    macro_rules! check {
        ($ex:expr, $state:expr) => {{
            let ex = $ex;
            let count = Arc::new(core::sync::atomic::AtomicUsize::new(0));
            for _ in 0..1_000 {
                let count = count.clone();
                ex.spawn(async move { count.fetch_add(1, Ordering::Relaxed) })
                    .detach();
            }
            let mut run = Box::pin(ex.run(future::pending::<()>()));
            assert!(future::block_on(future::poll_once(&mut run)).is_none());
            // Empty only the global queue so the next tick must find local work.
            while let Ok(runnable) = $state.queue.pop() {
                runnable.run();
            }
            assert!(count.load(Ordering::Relaxed) < 1_000);
            assert!(future::block_on(future::poll_once(ex.tick())).is_some());
            while ex.try_tick() {}
            assert_eq!(count.load(Ordering::Relaxed), 1_000);
            drop(run);
        }};
    }
    let ex = Executor::new();
    check!(&ex, ex.state());
    let local = LocalExecutor::new();
    check!(&local, local.inner().state());
    #[cfg(feature = "static")]
    {
        // Keep Arc<State> handles before conversion to expose the queues.
        let ordinary = Executor::new();
        let state = ordinary.state_as_arc();
        check!(ordinary.leak(), state);
        let ordinary = LocalExecutor::new();
        let state = ordinary.inner().state_as_arc();
        check!(ordinary.leak(), state);
    }
}

struct CountWake(core::sync::atomic::AtomicUsize);

impl Wake for CountWake {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn audit_contended_registry_prompts_async_retry() {
    let ex = Executor::new();
    let state = ex.state();
    let owner = Runner::new(state);
    let mut peer = Runner::new(state);
    let task = ex.spawn(future::ready(29));
    owner.local.push(state.queue.pop().unwrap()).unwrap();
    let mut rng = fastrand::Rng::new();
    let mut run = Box::pin(peer.runnable(&mut rng));
    let mut tick = Box::pin(ex.tick());
    let count = Arc::new(CountWake(core::sync::atomic::AtomicUsize::new(0)));
    let waker = Waker::from(count.clone());
    let held = Barrier::new(2);
    let release = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            let guard = state.local_queues.write().unwrap();
            held.wait();
            release.wait();
            drop(guard);
        });
        held.wait();
        let pending_run = poll_once(run.as_mut(), &waker).is_pending();
        let pending_tick = poll_once(tick.as_mut(), &waker).is_pending();
        let wakes = count.0.load(Ordering::Relaxed);
        release.wait();
        assert!(pending_run && pending_tick);
        assert_eq!(wakes, 2);
    });
    let runnable = match poll_once(run.as_mut(), &waker) {
        Poll::Ready(runnable) => runnable,
        Poll::Pending => panic!("runner did not retry the local queue scan"),
    };
    runnable.run();
    assert_eq!(future::block_on(task), 29);
}

#[cfg(feature = "static")]
#[test]
fn audit_leaking_idle_executors_releases_active_capacity() {
    let ex = Executor::new();
    let local = LocalExecutor::new();
    for _ in 0..32 {
        ex.spawn(future::ready(())).detach();
        local.spawn(future::ready(())).detach();
    }
    while ex.try_tick() {}
    while local.try_tick() {}
    let state = ex.state_as_arc();
    let local_state = local.inner().state_as_arc();
    assert!(state.active().capacity() > 0);
    assert!(local_state.active().capacity() > 0);
    let static_ex = ex.leak();
    let static_local = local.leak();
    assert_eq!(state.active().capacity(), 0);
    assert_eq!(local_state.active().capacity(), 0);
    let task = static_ex.spawn(future::ready(46));
    assert!(static_ex.try_tick());
    assert_eq!(future::block_on(task), 46);
    let task = static_local.spawn(future::ready(17));
    assert!(future::block_on(future::poll_once(static_local.tick())).is_some());
    assert_eq!(future::block_on(task), 17);
}

#[test]
fn audit_spawn_many_pulls_only_as_many_inputs_as_extend_requests() {
    struct First<T>(Option<T>);

    impl<T> Extend<T> for First<T> {
        fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
            self.0 = iter.into_iter().next();
        }
    }

    let count = Cell::new(0);
    let mut first = First(None);
    let local = LocalExecutor::new();
    let futures = (0..8).map(|index| {
        count.set(count.get() + 1);
        core::future::ready(index)
    });
    local.spawn_many(futures, &mut first);
    assert_eq!(count.get(), 1);
    assert!(local.try_tick());
    assert_eq!(future::block_on(first.0.unwrap()), 0);
    assert!(!local.try_tick());
}
