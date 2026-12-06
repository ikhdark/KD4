use std::time::Duration;

use tokio::time::Instant;

pub(crate) const WEBSOCKET_PONG_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const WEBSOCKET_PONG_TIMEOUT_REASON: &str = "pong_timeout";

/// Tracks whether a WebSocket peer has acknowledged a keepalive ping.
pub(crate) struct WebSocketPongWatchdog {
    timeout: Duration,
    deadline: Option<Instant>,
}

impl WebSocketPongWatchdog {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            deadline: None,
        }
    }

    pub(crate) fn ping_sent(&mut self, now: Instant) {
        self.deadline.get_or_insert(now + self.timeout);
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(crate) fn received_pong(&mut self) {
        self.deadline = None;
    }

    /// Exclude only the time after the watchdog was armed and reads were paused.
    pub(crate) fn exclude_read_pause(&mut self, paused_at: Instant, now: Instant) {
        if let Some(deadline) = &mut self.deadline {
            let sent_at = *deadline - self.timeout;
            *deadline += now.saturating_duration_since(paused_at.max(sent_at));
        }
    }
}

/// Shared read/write ownership for ordinary, potentially 64 MiB WebSocket
/// messages. A Pong racing the Ping flush acknowledges that Ping as well.
pub(crate) struct WebSocketLiveness {
    state: std::sync::Mutex<(WebSocketPongWatchdog, u64)>,
    changed: tokio::sync::Notify,
}

impl WebSocketLiveness {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            state: std::sync::Mutex::new((WebSocketPongWatchdog::new(timeout), 0)),
            changed: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn pong_generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
    }

    pub(crate) fn ping_flushed(&self, generation: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.1 == generation && state.0.deadline().is_none() {
            state.0.ping_sent(Instant::now());
            self.changed.notify_one();
        }
    }

    pub(crate) fn received_pong(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1 = state.1.wrapping_add(1);
        if state.0.deadline.take().is_some() {
            self.changed.notify_one();
        }
    }

    pub(crate) async fn expired(&self) {
        loop {
            let changed = self.changed.notified();
            let deadline = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0
                .deadline();
            tokio::select! {
                biased;
                _ = changed => {},
                _ = async { match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }} => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WEBSOCKET_PONG_TIMEOUT;
    use super::WebSocketLiveness;
    use super::WebSocketPongWatchdog;
    use std::future::Future;
    use std::pin::pin;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;
    use std::time::Duration;
    use tokio::time::Instant;

    fn take_notification(liveness: &WebSocketLiveness) -> Poll<()> {
        pin!(liveness.changed.notified()).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn liveness_signals_only_changed_deadlines() {
        let liveness = WebSocketLiveness::new(WEBSOCKET_PONG_TIMEOUT);
        let first = liveness.pong_generation();
        liveness.ping_flushed(first);
        assert_eq!(take_notification(&liveness), Poll::Ready(()));
        liveness.ping_flushed(first);
        assert_eq!(take_notification(&liveness), Poll::Pending);

        liveness.received_pong();
        assert_eq!(take_notification(&liveness), Poll::Ready(()));
        liveness.received_pong();
        assert_eq!(take_notification(&liveness), Poll::Pending);

        // Pongs without an armed deadline must still fence an in-flight flush.
        liveness.ping_flushed(first);
        assert_eq!(take_notification(&liveness), Poll::Pending);
        liveness.ping_flushed(liveness.pong_generation());
        assert_eq!(take_notification(&liveness), Poll::Ready(()));
    }

    #[tokio::test]
    async fn armed_liveness_still_expires() {
        let liveness = WebSocketLiveness::new(Duration::ZERO);
        liveness.ping_flushed(liveness.pong_generation());
        tokio::time::timeout(Duration::from_secs(1), liveness.expired())
            .await
            .expect("an armed deadline must expire");
    }

    #[test]
    fn read_pause_only_excludes_time_after_ping() {
        let mut watchdog = WebSocketPongWatchdog::new(Duration::from_secs(60));
        let paused_at = Instant::now();
        let ping_at = paused_at + Duration::from_secs(5);
        watchdog.ping_sent(ping_at);
        let resumed_at = ping_at + Duration::from_secs(10);
        watchdog.exclude_read_pause(paused_at, resumed_at);
        assert_eq!(
            watchdog.deadline(),
            Some(resumed_at + Duration::from_secs(60))
        );
    }
}
