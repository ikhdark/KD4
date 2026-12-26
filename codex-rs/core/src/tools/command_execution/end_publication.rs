//! End-publication evidence independent of process exit, capture and live dispatch.

use std::sync::OnceLock;

use tokio::sync::watch;

use crate::session::BackgroundCommandAppendReceipt;

pub(crate) const END_APPEND_UNCONFIRMED: &str = "Command End append was not confirmed";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EndPublication {
    Pending,
    /// The ordered writer accepted the canonical End; no flush is attested.
    AppendAccepted,
    AppendFailed,
    NotRequired,
    /// The publication owner could not confirm the append outcome.
    Unknown,
    /// A canonical End was read from history.
    Recorded,
    /// Historical evidence establishes only process facts, not an End.
    Unobserved,
}

impl EndPublication {
    pub(crate) fn from_append(receipt: &BackgroundCommandAppendReceipt) -> Self {
        match receipt {
            BackgroundCommandAppendReceipt::Accepted => Self::AppendAccepted,
            BackgroundCommandAppendReceipt::NotRequired => Self::NotRequired,
            BackgroundCommandAppendReceipt::Failed(_) => Self::AppendFailed,
        }
    }
}

/// The synchronous callback is authoritative even when the event emitter
/// returns Ok after attempting live delivery.
#[derive(Default)]
pub(crate) struct EndAppendObservation(OnceLock<Result<EndPublication, String>>);

impl EndAppendObservation {
    pub(crate) fn record(&self, receipt: &BackgroundCommandAppendReceipt) {
        let result = match receipt {
            BackgroundCommandAppendReceipt::Failed(error) => Err(error.clone()),
            receipt => Ok(EndPublication::from_append(receipt)),
        };
        let _ = self.0.set(result);
    }

    pub(crate) fn observed(&self) -> bool {
        self.0.get().is_some()
    }

    pub(crate) fn settle(self, emitted: codex_protocol::error::Result<()>) -> Result<EndPublication, String> {
        emitted.map_err(|error| error.to_string())?;
        self.0.into_inner().unwrap_or_else(|| Err(END_APPEND_UNCONFIRMED.to_owned()))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EndPublicationReceipt(watch::Receiver<EndPublication>);

impl EndPublicationReceipt {
    pub(crate) fn pending() -> (watch::Sender<EndPublication>, Self) {
        let (sender, receiver) = watch::channel(EndPublication::Pending);
        (sender, Self(receiver))
    }

    pub(crate) fn status(&self) -> EndPublication {
        // Check for closure first: the owner may have recorded its last
        // receipt just before dropping the sender.
        let closed = self.0.has_changed().is_err();
        match *self.0.borrow() {
            EndPublication::Pending if closed => EndPublication::Unknown,
            status => status,
        }
    }
}
