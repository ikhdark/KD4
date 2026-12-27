//! Owns the limited blocking slots for parser work.

use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc;
use std::time::Instant;

use super::MAX_SPARE_PARSERS;

type BlockingJob = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct BlockingSlot {
    tx: Option<mpsc::Sender<BlockingJob>>,
    busy: bool,
}

#[derive(Default)]
pub(super) struct BlockingParserWork {
    slots: Mutex<[BlockingSlot; MAX_SPARE_PARSERS + 1]>,
    available: Condvar,
}

pub(super) static BLOCKING_PARSER_WORK: LazyLock<BlockingParserWork> = LazyLock::new(Default::default);

impl BlockingParserWork {
    pub(super) fn run<T: Send + 'static>(
        &'static self,
        deadline: Instant,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let index = loop {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if let Some(index) = slots.iter().position(|slot| !slot.busy) {
                break index;
            }
            slots = self
                .available
                .wait_timeout(slots, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        let slot = &mut slots[index];
        let sender = match &mut slot.tx {
            Some(sender) => sender,
            empty @ None => {
                let (tx, rx) = mpsc::channel::<BlockingJob>();
                std::thread::Builder::new()
                    .name("powershell-parser-blocking".to_owned())
                    .spawn(move || {
                        while let Ok(job) = rx.recv() {
                            job();
                        }
                    })
                    .ok()?;
                empty.insert(tx)
            }
        };

        // Reserve one slot until the blocking work returns, not just until the
        // request stops waiting. There is no unbounded queue of abandoned work.
        let (tx, rx) = mpsc::sync_channel(0);
        slot.busy = true;
        let job = Box::new(move || {
            struct Release(&'static BlockingParserWork, usize);
            impl Drop for Release {
                fn drop(&mut self) {
                    self.0.slots.lock().unwrap_or_else(PoisonError::into_inner)[self.1].busy = false;
                    self.0.available.notify_one();
                }
            }
            let _release = Release(self, index);
            if Instant::now() < deadline {
                let result = work();
                // A late child is dropped here on the worker; it cannot enter
                // the process cache of an expired caller.
                if Instant::now() < deadline {
                    let _ = tx.send(result);
                }
            }
        });
        if sender.send(job).is_err() {
            slot.tx = None;
            slot.busy = false;
            self.available.notify_one();
            return None;
        }
        drop(slots);
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
    }
}
