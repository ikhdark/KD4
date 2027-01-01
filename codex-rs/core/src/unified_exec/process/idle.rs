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
    /// Where the spell began, or the last sample of a tree that worked.
    from: Option<(Instant, TreeActivity)>,
    idle_for: Option<Duration>,
}

impl IdleSpell {
    /// Judges the spell as a whole. Windows tidies up in every waiting program some five minutes
    /// after its start. That looks like work in a single sample, but not over a longer time,
    /// while steady work shows in both. Without a measurement nothing is known, and the spell ends.
    pub(super) fn sample(&mut self, now: Instant, activity: Option<TreeActivity>) {
        let Some(activity) = activity else {
            *self = Self::default();
            return;
        };
        self.idle_for = self.from.map(|(at, from)| {
            let elapsed = now.saturating_duration_since(at);
            if activity.is_idle_since(&from, elapsed) { elapsed } else { Duration::ZERO }
        });
        if self.idle_for.is_none_or(|idle| idle.is_zero()) {
            self.from = Some((now, activity));
        }
    }

    /// Up to the last sample. Zero for a tree that works, None for one that was not measured twice.
    pub(super) fn idle_for(&self) -> Option<Duration> {
        self.idle_for
    }
}
