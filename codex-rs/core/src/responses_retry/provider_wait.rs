//! Owns what the user is told while a request waits for the network, the provider or the account.

use std::time::Duration;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) const FOR_NETWORK: &str = "a connection to the model provider";
pub(super) const FOR_CAPACITY: &str = "the model provider, which is too busy at the moment";
pub(super) const FOR_LIMIT_RESET: &str = "the usage limit to reset or the account to change";
pub(super) const FOR_ACCOUNT: &str = "the account to change";
pub(super) const FOR_LOGIN: &str = "a login";
const STOP_TO_END: &str = "Stop the turn to stop waiting.";

/// What the turn waits for. Absent while a request runs.
pub(super) struct ProviderWait(&'static str);

impl ProviderWait {
    pub(super) fn set(turn: &TurnContext, subject: &'static str) {
        turn.extension_data.insert(Self(subject));
    }

    pub(super) fn clear(turn: &TurnContext) {
        turn.extension_data.remove::<Self>();
    }
}

/// The wait of this turn in words for the user, if it waits.
pub(crate) fn provider_wait(turn: &TurnContext) -> Option<String> {
    turn.extension_data.get::<ProviderWait>()
        .map(|wait| format!("This turn waits for {}. {STOP_TO_END}", wait.0))
}

/// One line when a wait stops being a short hiccup. The attempts are announced separately.
pub(super) async fn announce_long_wait(
    sess: &Session, turn: &TurnContext, subject: &str, waited: Duration, left: Duration,
) {
    let message = format!(
        "This turn has been waiting for {subject} for {}. KD4 tries for up to {} more and then goes on with the turn by itself. {STOP_TO_END}",
        length(Duration::from_secs(waited.as_secs() / 60 * 60)), length(left),
    );
    sess.send_event(turn, EventMsg::Warning(WarningEvent { message })).await;
}

pub(super) fn length(time: Duration) -> String {
    let seconds = time.as_millis().div_ceil(1000);
    if seconds < 120 {
        return format!("{seconds} seconds");
    }
    let minutes = seconds.div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes} minutes"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}
