use codex_code_mode::CancellationCause;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

/// Runtime-owned recovery facts. Cancellation never implies rollback or grants
/// permission to replay an effectful request.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub(crate) struct ToolEffectRecovery {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) committed_effects: Vec<JsonValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) uncertain_effects: Vec<String>,
    pub(crate) safe_next_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observed_result: Option<JsonValue>,
}

impl ToolEffectRecovery {
    pub(crate) fn unknown(result: Option<&JsonValue>, error: Option<&str>) -> Self {
        Self {
            committed_effects: Vec::new(),
            uncertain_effects: vec![error.unwrap_or(
                "The runtime has not established which effects committed or stopped."
            ).to_string()],
            safe_next_actions: vec![
                "Inspect retained results and external state; do not replay the request automatically.".into(),
            ],
            observed_result: result.cloned(),
        }
    }

    pub(crate) fn committed(result: JsonValue) -> Self {
        Self {
            committed_effects: vec![result],
            uncertain_effects: Vec::new(),
            safe_next_actions: vec![
                "Reuse the committed result; retry only work explicitly reported as uncommitted."
                    .into(),
            ],
            observed_result: None,
        }
    }
}

/// Linearizes tool admission, ordinary completion, and cancellation. Keeping
/// these transitions in one atomic prevents combinations such as "cancelled
/// before admission" and "handler completed" from being observed together.
#[derive(Debug)]
pub(crate) struct ToolDispatchState {
    state: AtomicU8,
    retains_nested_deadline_attempt: AtomicBool,
    started_attempt: OnceLock<crate::tools::operation_history::OperationAttempt>,
    settlement: OnceLock<ToolDispatchSettlement>,
}

/// Registry-owned evidence for one dispatch. Displayed tool results may carry
/// a copy of this advice, but cannot publish or replace it.
#[derive(Debug)]
pub(crate) struct ToolDispatchSettlement {
    operation_history: JsonValue,
    failure: Option<codex_protocol::tool_failure::ToolFailure>,
    returned_error: bool,
}

impl ToolDispatchSettlement {
    pub(crate) fn operation_history(&self, call_id: &str) -> Option<&JsonValue> {
        let instance = self
            .operation_history
            .pointer("/instance/call_id")
            .and_then(JsonValue::as_str);
        (instance == Some(call_id)).then_some(&self.operation_history)
    }

    pub(crate) fn failure(&self) -> Option<&codex_protocol::tool_failure::ToolFailure> {
        self.failure.as_ref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum ToolDispatchPhase {
    WaitingForAdmission = 0,
    Admitted = 1,
    Completed = 2,
    AbortedBeforeAdmission = 3,
    AbortedAfterAdmission = 4,
    AccountingUnconfirmed = 5,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum DispatchTerminal {
    Completed,
    AccountingUnconfirmed,
    AbortedBeforeAdmission,
    AbortedAfterAdmission,
    RejectedBeforeDispatch,
}

impl DispatchTerminal {
    fn is_aborted(self) -> bool {
        matches!(self, Self::AbortedBeforeAdmission | Self::AbortedAfterAdmission)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DispatchObservation {
    Queued,
    Admitted,
    Running,
    Terminal(DispatchTerminal),
    Unknown,
}

impl DispatchObservation {
    const TERMINAL: &'static str = "terminal";

    fn from_bits(bits: u8) -> Self {
        match bits & !HANDLER_STARTED {
            value if value == ToolDispatchPhase::WaitingForAdmission as u8 => Self::Queued,
            value if value == ToolDispatchPhase::Admitted as u8 => {
                if bits & HANDLER_STARTED != 0 { Self::Running } else { Self::Admitted }
            }
            value if value == ToolDispatchPhase::Completed as u8 => Self::Terminal(DispatchTerminal::Completed),
            value if value == ToolDispatchPhase::AccountingUnconfirmed as u8 =>
                Self::Terminal(DispatchTerminal::AccountingUnconfirmed),
            value if value == ToolDispatchPhase::AbortedBeforeAdmission as u8 =>
                Self::Terminal(DispatchTerminal::AbortedBeforeAdmission),
            value if value == ToolDispatchPhase::AbortedAfterAdmission as u8 =>
                Self::Terminal(DispatchTerminal::AbortedAfterAdmission),
            _ => Self::Unknown,
        }
    }

    fn receipt(self, handler_started: bool) -> JsonValue {
        let (state, terminal_outcome) = match self {
            Self::Queued => ("queued", None),
            Self::Admitted => ("admitted", None),
            Self::Running => ("running", None),
            Self::Terminal(outcome) => (Self::TERMINAL, Some(outcome)),
            Self::Unknown => ("unknown", None),
        };
        serde_json::json!({ "state": state, "terminal_outcome": terminal_outcome, "handler_started": handler_started })
    }
}

// Keep handler entry and abort in the same compare-exchange domain.
const HANDLER_STARTED: u8 = 1 << 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolDispatchAbort {
    BeforeAdmission,
    AfterAdmission,
    AlreadyTerminal,
}

impl ToolDispatchState {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicU8::new(ToolDispatchPhase::WaitingForAdmission as u8),
            retains_nested_deadline_attempt: AtomicBool::new(false),
            started_attempt: OnceLock::new(),
            settlement: OnceLock::new(),
        }
    }

    pub(crate) fn record_settlement(
        &self,
        operation_history: JsonValue,
        failure: Option<codex_protocol::tool_failure::ToolFailure>,
        returned_error: bool,
    ) {
        let inserted = self.settlement.set(ToolDispatchSettlement {
            operation_history,
            failure,
            returned_error,
        });
        debug_assert!(inserted.is_ok(), "dispatch settled more than once");
    }

    pub(crate) fn result_settlement(&self) -> Option<&ToolDispatchSettlement> {
        self.settlement(false)
    }

    pub(crate) fn error_settlement(&self) -> Option<&ToolDispatchSettlement> {
        self.settlement(true)
    }

    fn settlement(&self, returned_error: bool) -> Option<&ToolDispatchSettlement> {
        // The cancellation supervisor can deliver a different result, even if
        // its cleanup retained the original registry outcome.
        self.settlement
            .get()
            .filter(|settlement| !self.is_aborted() && settlement.returned_error == returned_error)
    }

    pub(crate) fn try_admit(&self) -> bool {
        self.state
            .compare_exchange(
                ToolDispatchPhase::WaitingForAdmission as u8,
                ToolDispatchPhase::Admitted as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn try_complete(&self) -> bool {
        self.try_finish(ToolDispatchPhase::Completed)
    }

    /// The handler settled, but required accounting did not confirm completion.
    /// This is terminal for cancellation without claiming ordinary completion.
    pub(crate) fn try_accounting_unconfirmed(&self) -> bool {
        self.try_finish(ToolDispatchPhase::AccountingUnconfirmed)
    }

    fn try_finish(&self, phase: ToolDispatchPhase) -> bool {
        self.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current & !HANDLER_STARTED == ToolDispatchPhase::Admitted as u8)
                    .then_some(phase as u8 | (current & HANDLER_STARTED))
            })
            .is_ok()
    }


    pub(crate) fn try_abort(&self) -> ToolDispatchAbort {
        loop {
            let current = self.state.load(Ordering::Acquire);
            let (next, outcome) = match current & !HANDLER_STARTED {
                value if value == ToolDispatchPhase::WaitingForAdmission as u8 => (
                    ToolDispatchPhase::AbortedBeforeAdmission,
                    ToolDispatchAbort::BeforeAdmission,
                ),
                value if value == ToolDispatchPhase::Admitted as u8 => (
                    ToolDispatchPhase::AbortedAfterAdmission,
                    ToolDispatchAbort::AfterAdmission,
                ),
                _ => return ToolDispatchAbort::AlreadyTerminal,
            };
            if self
                .state
                .compare_exchange(
                    current,
                    next as u8 | (current & HANDLER_STARTED),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return outcome;
            }
        }
    }

    pub(crate) fn retain_nested_deadline_attempt(&self) {
        self.retains_nested_deadline_attempt.store(true, Ordering::Release);
    }

    pub(crate) fn try_start_handler(
        &self,
        attempt: &crate::tools::operation_history::OperationAttempt,
    ) -> bool {
        if self.retains_nested_deadline_attempt.load(Ordering::Acquire) {
            // An abort that wins before the phase transition must not use this
            // prepared identity as evidence that the handler was entered.
            let _ = self.started_attempt.set(attempt.clone());
        }
        self.state
            .compare_exchange(
                ToolDispatchPhase::Admitted as u8,
                ToolDispatchPhase::Admitted as u8 | HANDLER_STARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn handler_started(&self) -> bool {
        self.state.load(Ordering::Acquire) & HANDLER_STARTED != 0
    }

    pub(crate) fn started_attempt(&self) -> Option<&crate::tools::operation_history::OperationAttempt> {
        self.handler_started().then(|| self.started_attempt.get()).flatten()
    }

    /// A finite nested call whose handler started needs exact
    /// cancellation accounting even if a transport teardown lost its cause.
    pub(crate) fn cancelled_nested_attempt(
        &self,
        cause: Option<CancellationCause>,
    ) -> Option<&crate::tools::operation_history::OperationAttempt> {
        if self.is_aborted()
            && matches!(cause, Some(CancellationCause::NestedDeadline | CancellationCause::RuntimeShutdown))
        {
            self.started_attempt()
        } else {
            None
        }
    }

    pub(crate) fn settled_history(&self, call_id: &str) -> Option<&JsonValue> {
        self.settlement.get()?.operation_history(call_id)
    }

    /// Observe the cancellation owner, not elapsed time or a caller's intent.
    pub(crate) fn execution_observation(&self) -> JsonValue {
        let bits = self.state.load(Ordering::Acquire);
        DispatchObservation::from_bits(bits).receipt(bits & HANDLER_STARTED != 0)
    }

    /// A packet closed while still queued was rejected by the packet owner,
    /// not admitted by dispatch. Publish both facts from the same snapshot.
    pub(crate) fn completed_packet_observation(&self) -> (JsonValue, bool) {
        let bits = self.state.load(Ordering::Acquire);
        let observation = DispatchObservation::from_bits(bits);
        if observation == DispatchObservation::Queued {
            let rejected = DispatchObservation::Terminal(DispatchTerminal::RejectedBeforeDispatch);
            return (rejected.receipt(false), false);
        }
        let completed = observation == DispatchObservation::Terminal(DispatchTerminal::Completed);
        (observation.receipt(bits & HANDLER_STARTED != 0), completed)
    }

    pub(crate) fn observation_is_aborted(execution: &JsonValue) -> bool {
        use serde::Deserialize;
        execution["state"] == DispatchObservation::TERMINAL
            && execution.get("terminal_outcome")
                .filter(|tag| tag.is_string())
                .and_then(|tag| DispatchTerminal::deserialize(tag).ok())
                .is_some_and(DispatchTerminal::is_aborted)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        matches!(DispatchObservation::from_bits(self.state.load(Ordering::Acquire)), DispatchObservation::Terminal(_))
    }

    pub(crate) fn is_aborted(&self) -> bool {
        matches!(DispatchObservation::from_bits(self.state.load(Ordering::Acquire)),
            DispatchObservation::Terminal(outcome) if outcome.is_aborted())
    }
}
