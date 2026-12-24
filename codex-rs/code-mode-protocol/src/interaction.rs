//! Process interaction intent, independent of native admission and output ownership.
use serde_json::Value;

pub fn is_passive(chars: &str, terminate: bool, close_stdin: bool) -> bool {
    chars.is_empty() && !terminate && !close_stdin
}

pub struct InteractionIntent {
    pub passive: bool,
    pub explicit_wait: Option<bool>,
    pub has_yield: bool,
}

impl InteractionIntent {
    pub fn from_args(args: &Value) -> Self {
        Self {
            passive: is_passive(
                args["chars"].as_str().unwrap_or_default(),
                args["terminate"] == true,
                args["close_stdin"] == true,
            ),
            explicit_wait: args["wait_for_output"].as_bool(),
            has_yield: !args["yield_time_ms"].is_null(),
        }
    }

    pub fn waits_for_output(&self) -> bool {
        self.explicit_wait.unwrap_or(self.passive && !self.has_yield)
    }
}

/// Status observations and filtered subscriptions have their own deadlines.
pub fn ordinary_interaction(args: &Value) -> Option<InteractionIntent> {
    (args["status_only"] != true && args["event_filter"].is_null())
        .then(|| InteractionIntent::from_args(args))
}
