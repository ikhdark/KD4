use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use parking_lot::Mutex;

use super::{Config, Nucleo, Status};

#[test]
fn completion_callback_does_not_hold_the_snapshot_lock() {
    let (complete_tx, complete_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let armed = Arc::new(AtomicBool::new(false));
    let notify = {
        let armed = Arc::clone(&armed);
        Arc::new(move || {
            if armed.swap(false, Ordering::Relaxed) {
                complete_tx.send(()).unwrap();
                // Model an event consumer polling as soon as it receives the
                // notification, while the producer has not returned yet.
                let _ = release_rx.lock().recv_timeout(Duration::from_secs(2));
            }
        })
    };
    let mut nucleo = Nucleo::new(Config::DEFAULT, notify, Some(1), 1);
    while nucleo.tick(10).running {}

    nucleo.injector().push(7, |_, columns| {
        columns[0] = "candidate".into();
    });
    armed.store(true, Ordering::Relaxed);
    assert!(nucleo.tick(0).running);
    complete_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let status = nucleo.tick(0);
    let _ = release_tx.send(());

    assert_eq!(
        status,
        Status {
            changed: true,
            running: false,
        }
    );
    assert_eq!(nucleo.snapshot().get_matched_item(0).unwrap().data, &7);
}

#[test]
fn a_timed_out_tick_requests_the_pending_completion() {
    let (complete_tx, complete_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let armed = Arc::new(AtomicBool::new(false));
    let pause_once = AtomicBool::new(true);
    let notify = {
        let armed = Arc::clone(&armed);
        Arc::new(move || {
            // Injector callbacks run on the caller. Only gate worker completions.
            if armed.load(Ordering::Relaxed)
                && std::thread::current()
                    .name()
                    .is_some_and(|name| name.starts_with("nucleo worker "))
            {
                complete_tx.send(()).unwrap();
                if pause_once.swap(false, Ordering::Relaxed) {
                    let _ = release_rx.lock().recv_timeout(Duration::from_secs(2));
                }
            }
        })
    };
    let mut nucleo = Nucleo::new(Config::DEFAULT, notify, Some(1), 1);
    while nucleo.tick(10).running {}

    let injector = nucleo.injector();
    injector.push(7, |_, columns| columns[0] = "first".into());
    armed.store(true, Ordering::Relaxed);
    assert!(nucleo.tick(0).running);
    complete_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // The only pool thread is still in the first callback. The second run
    // owns the matcher lock but cannot make progress until we release it.
    injector.push(8, |_, columns| columns[0] = "second".into());
    let start_second = nucleo.tick(0);
    let timed_out = nucleo.tick(0);
    let _ = release_tx.send(());

    assert!(start_second.changed && start_second.running);
    assert!(!timed_out.changed && timed_out.running);
    complete_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let done = nucleo.tick(0);
    assert!(done.changed && !done.running);
    let items: Vec<_> = nucleo
        .snapshot()
        .matched_items(..)
        .map(|item| *item.data)
        .collect();
    assert_eq!(items, [7, 8]);
}
