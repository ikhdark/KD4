//! Owns the live queue depth counters copied into each lifecycle event.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use codex_protocol::protocol::ToolLifecycleContext;

use super::super::TurnTimingState;

impl TurnTimingState {
    pub fn lifecycle_context(&self) -> ToolLifecycleContext {
        ToolLifecycleContext {
            relay_queue_depth: self.relay_queue_depth.load(Ordering::Acquire),
            parallel_gate_waiter_count: self.parallel_gate_waiter_count.load(Ordering::Acquire),
            sampling_gate_waiter_count: self.sampling_gate_waiter_count.load(Ordering::Acquire),
            process_output_waiter_count: self.process_output_waiter_count.load(Ordering::Acquire),
            active_tool_count: self.active_tool_count.load(Ordering::Acquire),
        }
    }

    pub fn adjust_relay_queue_depth(&self, delta: i32) {
        self.adjust_counter(&self.relay_queue_depth, delta);
    }

    pub fn adjust_parallel_gate_waiters(&self, delta: i32) {
        self.adjust_counter(&self.parallel_gate_waiter_count, delta);
    }

    pub fn adjust_sampling_gate_waiters(&self, delta: i32) {
        self.adjust_counter(&self.sampling_gate_waiter_count, delta);
    }

    pub fn adjust_process_output_waiters(&self, delta: i32) {
        self.adjust_counter(&self.process_output_waiter_count, delta);
    }

    pub fn adjust_active_tools(&self, delta: i32) {
        self.adjust_counter(&self.active_tool_count, delta);
    }

    #[expect(
        clippy::expect_used,
        reason = "The update closure unconditionally returns Some"
    )]
    fn adjust_counter(&self, counter: &AtomicU32, delta: i32) {
        let magnitude = delta.unsigned_abs();
        let previous = counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(if delta >= 0 {
                    value.saturating_add(magnitude)
                } else {
                    value.saturating_sub(magnitude)
                })
            })
            .expect("counter updates always return a value");
        let exact = if delta >= 0 {
            previous.checked_add(magnitude)
        } else {
            previous.checked_sub(magnitude)
        };
        if exact.is_none() {
            self.state().saturated();
        }
    }
}
