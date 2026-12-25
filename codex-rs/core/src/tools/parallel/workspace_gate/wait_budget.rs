//! Owns how long a nested call may wait for a workspace lease.

use std::time::Duration;

use tokio::time::Instant as TokioInstant;

// Admission is not execution. Leave half the remaining budget for the handler
// within these bounds; do not hide minutes of waiting behind a long poll.
const NESTED_WORKSPACE_GATE_MIN_GRACE: Duration = Duration::from_secs(1);

const NESTED_WORKSPACE_GATE_MAX_GRACE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(in crate::tools::parallel) enum GateBudget {
    Launch { started: TokioInstant },
    Read(Duration),
    Ordinary,
}

impl GateBudget {
    pub(in crate::tools::parallel) fn for_native(name: Option<&str>) -> Self {
        if name.is_some_and(codex_code_mode::is_command_launch_name) {
            // An interrupted acquisition must not renew the launch's handoff
            // allowance when it retries under the conservative global gate.
            Self::Launch { started: TokioInstant::now() }
        } else if let Some(ms) = name.and_then(codex_code_mode::workspace_read_admission_ms) {
            Self::Read(Duration::from_millis(ms))
        } else {
            Self::Ordinary
        }
    }

    pub(super) fn grace(self, remaining: Duration) -> Duration {
        let half = remaining / 2;
        let ordinary = half.clamp(NESTED_WORKSPACE_GATE_MIN_GRACE, NESTED_WORKSPACE_GATE_MAX_GRACE);
        match self {
            Self::Launch { .. } => half.min(Duration::from_millis(codex_code_mode::WORKSPACE_HANDOFF_MS)),
            Self::Read(admission) => {
                // Leave a dispatch window for the read without shrinking ordinary admission.
                let window = Duration::from_millis(codex_code_mode::NESTED_TOOL_TIMEOUT_GRACE_MS);
                remaining.saturating_sub(window).clamp(ordinary, admission.max(ordinary))
            }
            Self::Ordinary => ordinary,
        }
    }
}
