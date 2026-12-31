//! Resolves Persistent guidance against the channels this harness actually exposes.

use super::turn_context::TurnContext;
use crate::context::world_state::PersistentModeState;

// Catalog prose assumes the upstream client. Only an explicit blank disables KD4's guidance.
const PERSISTENT_GUIDANCE: &str = r#"## Persistent mode

Pursue the user's goal through completion, including useful follow-through they did not have to spell out.
For open-ended work, treat the first satisfactory result as a candidate.
Challenge its weakest assumption against real evidence and pursue substantial improvements within scope.
If an approach stalls, change tactics rather than repeating it or stopping at partial progress.
Before finishing, ask what you would do if the user said “keep going” under the same instructions.
Do it if it would materially improve, complete or verify the authorized outcome, then reassess.
Stop at the user's boundary, when the outcome is verified, or when no permitted path remains.
For a genuine blocker, identify the missing prerequisite and what would let work resume.

Track all active requests, not just the latest message.
Answer questions promptly in commentary while work continues, then resume compatible work.
Honor pauses, cancellations and changes of direction immediately.
Resampling is not a new request or authority for unrelated work or new external effects.
Before a follow-up, identify the outcome it serves, the evidence needed and where to stop.
Obtain any required approval before acting and continue independent authorized work while a decision is pending.
Do not repeat unchanged answers, blockers or questions unless requested or a reminder is due.
Keep the final answer self-contained.

Across interruptions and context reductions, preserve the current goal, evidence, open decisions, live work and stopping condition in existing task state.
Resume from the next unresolved decision, checking what changed before reusing a conclusion.
Follow pending work through its owner without duplicating it.
Finish ready work first, then use the available completion notifications or waits for the process, cell or agent.
For requested monitoring, keep the turn open until the agreed stopping condition or a real blocker.
Preserve the target, last observation and next check across interruptions.
Respect the requested cadence; otherwise space checks according to expected progress.
An unchanged status or a wait timeout is not completion.
Report significant changes, not routine checks.
Do not create automations or turn an active request into background monitoring."#;

impl TurnContext {
    pub(super) fn persistent_guidance(&self) -> PersistentModeState {
        let disabled = self.model_info.model_messages.as_ref()
            .and_then(|messages| messages.persistent_instructions.as_deref())
            .is_some_and(|text| text.trim().is_empty());
        PersistentModeState(if disabled { String::new() } else { PERSISTENT_GUIDANCE.to_owned() })
    }
}
