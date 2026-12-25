//! Owns the pool of prewarmed isolates.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::create_spare_runtime;
use super::super::RuntimeStart;

/// Most idle prewarmed runtimes the process keeps. Each is a fresh isolate on
/// its own thread that runs one cell and is never returned to the pool.
const MAX_SPARE_RUNTIMES: usize = 4;

/// A pool grown for a burst gives one spare back for each time this long
/// passes without an arrival that found the pool empty.
const SPARE_DEMAND_TTL: Duration = Duration::from_secs(60);

pub(super) struct SpareRuntime {
    prewarming: usize,
    senders: VecDeque<std_mpsc::Sender<RuntimeStart>>,
    /// Spares to keep ready: one, plus one for each recent arrival that found
    /// none because cells were starting faster than a single spare refills.
    target: usize,
    demand_observed: Option<Instant>,
}

impl SpareRuntime {
    pub(super) fn take(&mut self) -> Option<std_mpsc::Sender<RuntimeStart>> {
        let sender = self.senders.pop_front();
        if sender.is_none() {
            self.target = (self.target + 1).min(spare_runtime_ceiling());
            self.demand_observed = Some(Instant::now());
        }
        sender
    }

    /// Reserves the prewarms still owed to the target. `senders` plus
    /// `prewarming` never exceeds the ceiling, which bounds idle isolates.
    ///
    /// Also returns the ready spares beyond the target. Dropping a sender
    /// closes its one-use channel, so that spare's thread drops its unused
    /// isolate itself; the caller drops them after releasing the pool lock.
    fn reserve(&mut self) -> (usize, VecDeque<std_mpsc::Sender<RuntimeStart>>) {
        // The pool is only examined here, so one call settles every whole
        // period that passed since the last miss.
        let lapsed = self.demand_observed.map_or(0, |observed| {
            observed.elapsed().as_secs() / SPARE_DEMAND_TTL.as_secs().max(1)
        });
        if self.target > 1 && lapsed > 0 {
            self.target = self
                .target
                .saturating_sub(usize::try_from(lapsed).unwrap_or(usize::MAX))
                .max(1);
            // Advance by whole periods only; a reserve is not a new miss.
            self.demand_observed = self.demand_observed.and_then(|observed| {
                let periods = u32::try_from(lapsed).ok()?;
                observed.checked_add(SPARE_DEMAND_TTL.checked_mul(periods)?)
            });
        }
        let surplus = self
            .senders
            .split_off(self.target.min(self.senders.len()));
        let wanted = self
            .target
            .saturating_sub(self.senders.len() + self.prewarming);
        self.prewarming += wanted;
        (wanted, surplus)
    }
}

/// Prewarming competes with the cells that just started, so it may use at
/// most half the cores and never more than the fixed idle-isolate ceiling.
fn spare_runtime_ceiling() -> usize {
    static CEILING: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CEILING.get_or_init(|| {
        (thread::available_parallelism().map_or(2, usize::from) / 2).clamp(1, MAX_SPARE_RUNTIMES)
    })
}

pub(super) fn lock_spare_runtime() -> std::sync::MutexGuard<'static, SpareRuntime> {
    static SPARE: Mutex<SpareRuntime> = Mutex::new(SpareRuntime {
        prewarming: 0,
        senders: VecDeque::new(),
        target: 1,
        demand_observed: None,
    });
    SPARE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Own one prewarm reservation even if the executor discards queued work.
struct SparePrewarm(Option<std_mpsc::Sender<RuntimeStart>>);

impl SparePrewarm {
    fn run(mut self) {
        match create_spare_runtime() {
            Ok(sender) => self.0 = Some(sender),
            Err(error) => tracing::warn!(target: super::super::TRACE_TARGET, %error, "code mode runtime prewarm failed"),
        }
    }
}

impl Drop for SparePrewarm {
    fn drop(&mut self) {
        let mut spare = lock_spare_runtime();
        spare.senders.extend(self.0.take());
        spare.prewarming = spare.prewarming.saturating_sub(1);
    }
}

pub(crate) fn prewarm_runtime() {
    let reservations = {
        // The lock guard is a temporary of this statement only.
        let (wanted, surplus) = lock_spare_runtime().reserve();
        drop(surplus);
        (0..wanted).map(|_| SparePrewarm(None)).collect::<Vec<_>>()
    };
    if reservations.is_empty() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        // Even dispatch to Tokio's blocking pool can start a worker thread.
        // Defer it so an async caller can finish registering its session first.
        drop(handle.spawn(async move {
            for reservation in reservations {
                drop(tokio::task::spawn_blocking(move || reservation.run()));
            }
        }));
    } else {
        reservations.into_iter().for_each(SparePrewarm::run);
    }
}
