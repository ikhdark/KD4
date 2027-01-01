//! Owns whether a launch's whole process tree did any work between two looks at it.

use std::time::Duration;

/// The part of the elapsed time that a tree may compute while it only waits. Over a sample of
/// 15 s this allows one tick of the Windows clock: programs that sleep, or look for a file five
/// times a second, used none or one, and one that received a small message every second two or
/// more. Windows does not count what sockets carry, so processor time has to show that.
const IDLE_CPU_PART: u32 = 600;
/// A shell that only sleeps still writes a few bytes now and then.
const IDLE_BYTES_PER_SECOND: u64 = 16;

/// Totals of all processes that the launch has contained. They only grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeActivity {
    cpu: Duration,
    /// Files, pipes and consoles, but not the network.
    moved_bytes: u64,
    processes: u32,
}

impl TreeActivity {
    /// Windows counts processor time in steps of 100 ns.
    pub(crate) fn new(cpu_ticks: u64, moved_bytes: u64, processes: u32) -> Self {
        Self { cpu: Duration::from_nanos(cpu_ticks.saturating_mul(100)), moved_bytes, processes }
    }

    /// Whether the tree did nothing but wait since `earlier`, which was `elapsed` ago. This
    /// does not tell a hung program from one that waits for a good reason.
    pub fn is_idle_since(&self, earlier: &Self, elapsed: Duration) -> bool {
        let moved = self.moved_bytes.saturating_sub(earlier.moved_bytes);
        self.processes == earlier.processes
            && self.cpu.saturating_sub(earlier.cpu) <= elapsed / IDLE_CPU_PART
            && moved <= IDLE_BYTES_PER_SECOND.saturating_mul(elapsed.as_secs())
    }
}
