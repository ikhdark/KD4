//! Owns detecting a remote peer that no longer answers pings.

use std::io::Error as IoError;

use tokio::sync::oneshot;

use super::HEARTBEAT_INTERVAL;

pub(super) fn pause_heartbeat(
    closing: bool,
    heartbeat_deadline: &mut tokio::time::Instant,
    pending_ping: &mut Option<Vec<u8>>,
    pending_ping_write: &mut Option<oneshot::Receiver<Result<(), IoError>>>,
    can_read: bool,
) {
    if !can_read || closing {
        // Local event backpressure is not transport failure. A pong
        // cannot be observed while this coordinator pauses reads.
        *pending_ping = None;
        *pending_ping_write = None;
        *heartbeat_deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
    }
}
