//! Owns since when the process tree of a silent command has only been waiting.

use std::time::Duration;
use std::time::Instant;

use codex_utils_pty::TreeActivity;

/// Long enough that the timers of a waiting runtime do not look like work. The wait in
/// command_collection.js looks again no sooner than this.
pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

/// Facts only. Whoever waits for the command decides how much idleness is too much.
#[derive(Debug, Default)]
pub(super) struct IdleSpell {
    last: Option<(Instant, TreeActivity)>,
    /// What the last two samples say: since when it is idle, or that it worked. None for too few.
    compared: Option<Option<Instant>>,
}

impl IdleSpell {
    /// Without a measurement nothing is known, and the spell ends.
    pub(super) fn sample(&mut self, now: Instant, activity: Option<TreeActivity>) {
        self.compared = self.last.zip(activity).map(|((at, last), activity)| {
            let is_idle = activity.is_idle_since(&last, now.saturating_duration_since(at));
            is_idle.then(|| self.compared.flatten().unwrap_or(at))
        });
        self.last = activity.map(|activity| (now, activity));
    }

    /// Up to the last sample. Zero for a tree that works, None for one that was not measured twice.
    pub(super) fn idle_for(&self) -> Option<Duration> {
        let (at, _) = self.last?;
        Some(self.compared?.map_or(Duration::ZERO, |since| at.saturating_duration_since(since)))
    }
}
