//! Publishes the turn's current live phase to the client event queue.

use codex_protocol::protocol::NextSampleBlockReason;

use super::super::TurnTimingState;

/// Only current wait counts and the existing event sink, not an execution history.
#[derive(Default)]
pub(in crate::turn_timing) struct LiveTurnPhase {
    sink: Option<(
        String,
        async_channel::Sender<codex_protocol::protocol::Event>,
    )>,
    gates: [u32; 4],
    sampling: Option<NextSampleBlockReason>,
    published: Vec<codex_protocol::protocol::HarnessPhase>,
}

impl LiveTurnPhase {
    fn publish(&mut self) {
        use codex_protocol::protocol::HarnessPhase;
        let mut phases = [
            HarnessPhase::ResourceResolution,
            HarnessPhase::DiffTracker,
            HarnessPhase::WorkspaceGate,
            HarnessPhase::EvidenceTracker,
        ]
        .into_iter()
        .zip(self.gates)
        .filter_map(|(phase, count)| (count > 0).then_some(phase))
        .collect::<Vec<_>>();
        let sampling = match self.sampling {
            Some(NextSampleBlockReason::WaitingForDelivery) => Some(HarnessPhase::Delivery),
            Some(NextSampleBlockReason::WaitingForProcessCleanup) => {
                Some(HarnessPhase::ProcessCleanup)
            }
            Some(NextSampleBlockReason::WaitingForGate) => Some(HarnessPhase::WorkspaceGate),
            Some(NextSampleBlockReason::ReadyToSample) if phases.is_empty() => {
                Some(HarnessPhase::ReadyToSample)
            }
            _ => None,
        };
        if let Some(phase) = sampling
            && !phases.contains(&phase)
        {
            phases.push(phase);
        }
        if phases == self.published {
            return;
        }
        let Some((turn_id, sender)) = &self.sink else {
            return;
        };
        // A full event queue can reject this offer. Keep the last accepted snapshot
        // so a later update can retry the current phases without blocking.
        let event = codex_protocol::protocol::Event {
            id: turn_id.clone(),
            msg: codex_protocol::protocol::EventMsg::TurnPhaseChanged(
                codex_protocol::protocol::TurnPhaseChangedEvent {
                    turn_id: turn_id.clone(),
                    phases: phases.clone(),
                },
            ),
        };
        if sender.try_send(event).is_ok() {
            self.published = phases;
        }
    }
}

impl TurnTimingState {
    pub fn bind_live_phase_events(
        &self,
        turn_id: String,
        sender: async_channel::Sender<codex_protocol::protocol::Event>,
    ) {
        self.live_phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sink = Some((turn_id, sender));
    }

    pub fn adjust_live_gate(&self, gate: usize, entering: bool) {
        let mut live = self
            .live_phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.gates[gate] = if entering {
            live.gates[gate].saturating_add(1)
        } else {
            live.gates[gate].saturating_sub(1)
        };
        live.publish();
    }

    pub(in crate::turn_timing) fn set_live_sampling_phase(&self, reason: Option<NextSampleBlockReason>) {
        let mut live = self
            .live_phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.sampling = reason;
        live.publish();
    }
}
