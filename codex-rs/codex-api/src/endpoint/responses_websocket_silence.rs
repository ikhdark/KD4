//! Attributes a quiet Responses WebSocket to the provider, the network or this client.
//!
//! Silence looks the same whoever causes it, so a quiet response asks the connection to prove
//! it is alive: a WebSocket Ping, the kernel's TCP state, the way the connection ends and the
//! lateness of this client's own timers and socket task. These observations do not change when
//! a response fails or how it is retried.

use codex_websocket_client::TcpPathState;
use codex_websocket_client::WebSocketConnection;
use futures::SinkExt;
use serde::Deserialize;
use serde::Serialize;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::error::ProtocolError;

/// Longer than most waits for a first frame, so few healthy responses are probed.
const PROBE_AFTER: Duration = Duration::from_secs(15);
/// Judges the first Ping as soon as it can be, before someone gives up on the response.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(6);
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// A live path answers well within this.
const ANSWER_GRACE: Duration = Duration::from_secs(5);
const PROBE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// Longer than scheduling jitter.
const CLIENT_STALL: Duration = Duration::from_secs(1);
const MAX_FRAME_TYPE_BYTES: usize = 64;

/// What one period without a WebSocket data frame showed. Content-free and constant-size.
#[derive(Debug, Clone, Serialize)]
pub struct ResponseSilence {
    pub version: u32,
    /// `ongoing`, `recovered` (another data frame arrived) or `ended_response`.
    pub state: &'static str,
    /// `provider`, `network`, `client` or `undetermined`. `provider` covers everything that
    /// terminates the WebSocket on the remote side, including its edge.
    pub attribution: &'static str,
    /// The observation that decided `attribution`.
    pub reason: &'static str,
    /// Since the last data frame, or since the request was written if none arrived. If frames
    /// kept arriving without progress, since the last one that advanced the response.
    pub silence_us: u64,
    pub data_frames: u64,
    pub last_frame_type: Option<String>,
    pub pings_sent: u32,
    pub pongs_received: u32,
    pub last_pong_age_us: Option<u64>,
    pub max_ping_rtt_us: Option<u64>,
    /// Age of the oldest Ping that nothing has answered since.
    pub unanswered_ping_age_us: Option<u64>,
    /// How late this client's own timers fired during the silence, including host sleep.
    pub client_timer_lag_us: u64,
    /// How long this client's socket task left probes waiting during the silence.
    pub socket_task_lag_us: u64,
    pub tcp: Option<SilenceTcpState>,
}

/// TCP state since the last answered Ping, or since the first Ping of the silence.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct SilenceTcpState {
    /// The TCP peer is a proxy, so its acknowledgements do not prove the server was reached.
    pub proxied: bool,
    pub unacknowledged: bool,
    pub retransmitted: bool,
    pub received_bytes: bool,
    pub rtt_us: u64,
}

/// How the connection under a quiet response ended.
#[derive(Debug, Clone, Copy)]
pub(super) enum ConnectionEnd {
    /// A Close frame, which only the WebSocket server sends.
    Closed,
    /// The TCP peer finished sending without one.
    Eof,
    /// A reset, which the server and any device on the path can send.
    Reset,
    /// This host gave up on an unresponsive peer or lost its own link.
    Lost,
}

impl ConnectionEnd {
    pub(super) fn from_error(error: &WsError) -> Option<Self> {
        match error {
            WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => Some(Self::Eof),
            WsError::Io(error) => match error.kind() {
                ErrorKind::UnexpectedEof => Some(Self::Eof),
                ErrorKind::ConnectionReset => Some(Self::Reset),
                // Windows reports exhausted retransmissions as an aborted connection.
                ErrorKind::ConnectionAborted
                | ErrorKind::TimedOut
                | ErrorKind::HostUnreachable
                | ErrorKind::NetworkUnreachable
                | ErrorKind::NetworkDown => Some(Self::Lost),
                _ => None,
            },
            _ => None,
        }
    }
}

struct OutstandingPing {
    id: u64,
    sent_at: Instant,
    written: bool,
}

#[derive(Default)]
struct LinkState {
    /// Never reset, so a late Pong cannot answer a Ping of a newer silence.
    last_ping_id: u64,
    /// When the oldest probe that the socket task has not started was requested.
    waiting_since: Option<Instant>,
    /// How long the current response may go without progress.
    idle_timeout: Duration,
    /// TCP may resend for `idle_timeout` until the next request is sent.
    resend_extended: bool,
    observation: LinkObservation,
}

impl LinkState {
    fn socket_task_ran(&mut self) {
        if let Some(since) = self.waiting_since.take() {
            self.observation.socket_task_lag += since.elapsed();
        }
    }
}

/// Reset when a silence is first probed.
#[derive(Default)]
struct LinkObservation {
    outstanding: VecDeque<OutstandingPing>,
    pings_sent: u32,
    pongs_received: u32,
    last_pong_at: Option<Instant>,
    last_rtt: Option<Duration>,
    max_rtt: Option<Duration>,
    /// The last answer arrived late and only after TCP had to resend.
    late_after_retransmission: bool,
    socket_task_lag: Duration,
    tcp_before: Option<TcpPathState>,
    tcp_latest: Option<(Instant, TcpPathState)>,
    /// When the peer's TCP stack was first seen to have the oldest unanswered Ping.
    delivered_at: Option<Instant>,
}

/// Probe bookkeeping shared by the socket task, which owns the connection, and the response
/// reader, which decides when to probe. It is untouched while data frames keep arriving.
#[derive(Clone, Default)]
pub(super) struct LinkProbe(Arc<StdMutex<LinkState>>);

impl LinkProbe {
    fn state(&self) -> std::sync::MutexGuard<'_, LinkState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Call before queueing a probe, so that the socket task cannot start it first.
    pub(super) fn requested(&self) {
        self.state().waiting_since.get_or_insert_with(Instant::now);
    }

    /// Sends one Ping. A failed write is recorded, not raised: the read side reports a broken
    /// connection, as it does without probes.
    pub(super) async fn ping(&self, connection: &mut WebSocketConnection) {
        let tcp = connection.tcp_path_state();
        let (id, idle_timeout) = {
            let mut state = self.state();
            state.socket_task_ran();
            state.resend_extended = true;
            state.last_ping_id += 1;
            let (id, idle_timeout) = (state.last_ping_id, state.idle_timeout);
            let observation = &mut state.observation;
            if observation.tcp_before.is_none() {
                observation.tcp_before = tcp;
            }
            observation.pings_sent = observation.pings_sent.saturating_add(1);
            observation.outstanding.push_back(OutstandingPing {
                id,
                sent_at: Instant::now(),
                written: false,
            });
            (id, idle_timeout)
        };
        // An unacknowledged Ping must not fail the connection before the response times out: an
        // outage that a quiet response survives without probes may still end in time.
        connection.set_tcp_resend_limit(Some(idle_timeout));
        let payload = id.to_be_bytes().to_vec().into();
        let written = matches!(
            tokio::time::timeout(PROBE_WRITE_TIMEOUT, connection.send(Message::Ping(payload)))
                .await,
            Ok(Ok(()))
        );
        if let Some(ping) = self
            .state()
            .observation
            .outstanding
            .iter_mut()
            .find(|ping| ping.id == id)
        {
            ping.written = written;
        }
    }

    /// Call before sending a request, which should find a dead connection as soon as ever.
    pub(super) fn request_starting(&self, connection: &WebSocketConnection) {
        if std::mem::take(&mut self.state().resend_extended) {
            connection.set_tcp_resend_limit(None);
        }
    }

    pub(super) fn pong(&self, payload: &[u8], connection: &WebSocketConnection) {
        let Ok(id) = <[u8; 8]>::try_from(payload).map(u64::from_be_bytes) else {
            return;
        };
        let now = Instant::now();
        let tcp = connection.tcp_path_state();
        let mut state = self.state();
        let observation = &mut state.observation;
        let Some(position) = observation
            .outstanding
            .iter()
            .position(|ping| ping.id == id)
        else {
            return;
        };
        // A peer may answer only the most recent Ping, so this also settles the older ones.
        let Some(answered) = observation.outstanding.drain(..=position).next_back() else {
            return;
        };
        let rtt = now.duration_since(answered.sent_at);
        observation.pongs_received = observation.pongs_received.saturating_add(1);
        observation.last_pong_at = Some(now);
        observation.last_rtt = Some(rtt);
        observation.max_rtt = Some(observation.max_rtt.unwrap_or_default().max(rtt));
        observation.late_after_retransmission = rtt >= ANSWER_GRACE
            && tcp
                .zip(observation.tcp_before)
                .is_some_and(|(tcp, before)| tcp.retransmitted > before.retransmitted);
        // Later comparisons start from the last moment the path was known to work.
        observation.tcp_before = tcp;
        observation.tcp_latest = tcp.map(|tcp| (now, tcp));
        observation.delivered_at = None;
    }

    pub(super) fn observe(&self, connection: &WebSocketConnection) {
        let tcp = connection.tcp_path_state();
        let now = Instant::now();
        let mut state = self.state();
        state.socket_task_ran();
        let observation = &mut state.observation;
        if !observation.outstanding.is_empty() && tcp.is_some_and(|tcp| !tcp.unacknowledged) {
            observation.delivered_at.get_or_insert(now);
        }
        observation.tcp_latest = tcp.map(|tcp| (now, tcp));
    }

    fn begin_silence(&self) {
        self.state().observation = LinkObservation::default();
    }
}

/// Tracks the current silence of one response. Receiving a frame costs a few assignments.
pub(super) struct SilenceMonitor {
    link: LinkProbe,
    probe_after: Duration,
    probe_interval: Duration,
    silent_since: Instant,
    next_probe_at: Instant,
    /// When the timer that the reader is waiting on should fire.
    armed_for: Instant,
    timer_lag: Duration,
    probing: bool,
    data_frames: u64,
    last_frame: Option<Utf8Bytes>,
}

impl SilenceMonitor {
    pub(super) fn new(link: LinkProbe, idle_timeout: Duration) -> Self {
        let now = Instant::now();
        link.state().idle_timeout = idle_timeout;
        // Short configured timeouts still leave room to probe and to judge the answer.
        let probe_after = PROBE_AFTER.min(idle_timeout / 4);
        Self {
            link,
            probe_after,
            probe_interval: PROBE_INTERVAL
                .min(idle_timeout / 4)
                .max(Duration::from_secs(1)),
            silent_since: now,
            next_probe_at: now + probe_after,
            armed_for: now + probe_after,
            timer_lag: Duration::ZERO,
            probing: false,
            data_frames: 0,
            last_frame: None,
        }
    }

    pub(super) fn next_probe_at(&self) -> Instant {
        self.next_probe_at
    }

    /// Call when the reader starts to wait until `wake_at`, which it returns.
    pub(super) fn arm(&mut self, wake_at: Instant) -> Instant {
        self.armed_for = wake_at.max(Instant::now());
        wake_at
    }

    pub(super) fn timer_fired(&mut self) {
        self.timer_lag += Instant::now().saturating_duration_since(self.armed_for);
    }

    /// Prepares for a Ping and reports what the earlier ones of this silence have shown.
    pub(super) fn probe_due(&mut self) -> Option<ResponseSilence> {
        let now = Instant::now();
        if !self.probing {
            self.probing = true;
            self.next_probe_at = now + FIRST_CHECK_AFTER.min(self.probe_interval);
            self.link.begin_silence();
            return None;
        }
        self.next_probe_at = now + self.probe_interval;
        Some(self.evidence("ongoing", now, None))
    }

    /// Ends the current silence and returns evidence if it was long enough to probe.
    pub(super) fn frame_received(&mut self, received_at: Instant) -> Option<ResponseSilence> {
        // A resumed client can read the frame before its overdue timer fires.
        self.timer_lag += received_at.saturating_duration_since(self.armed_for);
        let silence = received_at.saturating_duration_since(self.silent_since);
        let evidence = (self.probing || silence >= self.probe_after).then(|| {
            if !self.probing {
                self.link.begin_silence();
            }
            self.evidence("recovered", received_at, None)
        });
        self.probing = false;
        self.timer_lag = Duration::ZERO;
        self.data_frames = self.data_frames.saturating_add(1);
        self.silent_since = received_at;
        self.next_probe_at = received_at + self.probe_after;
        evidence
    }

    pub(super) fn retain_frame(&mut self, frame: Utf8Bytes) {
        self.last_frame = Some(frame);
    }

    /// The response ended without completing. Returns evidence only if the silence was probed.
    pub(super) fn response_ended(&self, end: Option<ConnectionEnd>) -> Option<ResponseSilence> {
        self.probing
            .then(|| self.evidence("ended_response", Instant::now(), end))
    }

    /// The response ran out of time waiting for progress.
    pub(super) fn timed_out(&self) -> ResponseSilence {
        if !self.probing {
            self.link.begin_silence();
        }
        self.evidence("ended_response", Instant::now(), None)
    }

    fn evidence(
        &self,
        state: &'static str,
        now: Instant,
        end: Option<ConnectionEnd>,
    ) -> ResponseSilence {
        let mut silence = now.saturating_duration_since(self.silent_since);
        let last_frame_type = self.last_frame.as_deref().and_then(frame_type);
        let link = self.link.state();
        let observation = &link.observation;
        let age = |at: Instant| now.saturating_duration_since(at);
        let tcp =
            observation
                .tcp_latest
                .zip(observation.tcp_before)
                .map(|((_, latest), before)| SilenceTcpState {
                    proxied: latest.proxied,
                    unacknowledged: latest.unacknowledged,
                    retransmitted: latest.retransmitted > before.retransmitted,
                    received_bytes: latest.received_bytes > before.received_bytes,
                    rtt_us: latest.rtt_us,
                });
        let socket_task_lag =
            observation.socket_task_lag + link.waiting_since.map_or(Duration::ZERO, age);
        let explains_silence = |lag: Duration| lag >= CLIENT_STALL && lag * 2 >= silence;
        let (attribution, reason) = if explains_silence(self.timer_lag) {
            ("client", "client_timers_stalled")
        } else if explains_silence(socket_task_lag) {
            ("client", "socket_task_unresponsive")
        } else if let Some(end) = end {
            attribute_end(end, observation)
        } else if state == "ended_response" && silence < self.probe_after {
            // Only a timeout ends an unprobed silence, so progress stopped that long ago.
            silence = link.idle_timeout;
            ("undetermined", "frames_without_model_progress")
        } else {
            attribute_link(observation, tcp, now)
        };
        ResponseSilence {
            version: 1,
            state,
            attribution,
            reason,
            silence_us: micros(silence),
            data_frames: self.data_frames,
            last_frame_type,
            pings_sent: observation.pings_sent,
            pongs_received: observation.pongs_received,
            last_pong_age_us: observation.last_pong_at.map(age).map(micros),
            max_ping_rtt_us: observation.max_rtt.map(micros),
            unanswered_ping_age_us: observation
                .outstanding
                .front()
                .map(|ping| micros(age(ping.sent_at))),
            client_timer_lag_us: micros(self.timer_lag),
            socket_task_lag_us: micros(socket_task_lag),
            tcp,
        }
    }
}

fn attribute_end(
    end: ConnectionEnd,
    observation: &LinkObservation,
) -> (&'static str, &'static str) {
    match end {
        ConnectionEnd::Closed => ("provider", "connection_closed"),
        // A proxy can end the stream for reasons of its own.
        ConnectionEnd::Eof if observation.tcp_before.is_some_and(|tcp| !tcp.proxied) => {
            ("provider", "connection_closed")
        }
        ConnectionEnd::Eof => ("undetermined", "connection_closed"),
        ConnectionEnd::Reset => ("undetermined", "connection_reset"),
        ConnectionEnd::Lost => ("network", "connection_lost"),
    }
}

fn attribute_link(
    observation: &LinkObservation,
    tcp: Option<SilenceTcpState>,
    now: Instant,
) -> (&'static str, &'static str) {
    if observation.pings_sent == 0 {
        return ("undetermined", "not_probed");
    }
    if let Some(ping) = observation.outstanding.front()
        && now.saturating_duration_since(ping.sent_at) >= ANSWER_GRACE
    {
        // TCP state read before the Ping had time to be acknowledged says nothing about it.
        let tcp = tcp.filter(|_| {
            observation
                .tcp_latest
                .is_some_and(|(read_at, _)| read_at >= ping.sent_at + ANSWER_GRACE)
        });
        // An acknowledgement that took retransmissions can be too recent to have been answered.
        let had_time_to_answer = observation
            .delivered_at
            .is_some_and(|at| now.saturating_duration_since(at) >= ANSWER_GRACE);
        return match tcp {
            Some(tcp) if tcp.unacknowledged => ("network", "ping_not_acknowledged"),
            _ if !ping.written => ("undetermined", "ping_write_blocked"),
            Some(tcp) if tcp.received_bytes => ("undetermined", "bytes_received_without_frame"),
            Some(tcp) if tcp.proxied => ("undetermined", "proxy_acknowledged_unanswered_ping"),
            Some(tcp) if !tcp.retransmitted || had_time_to_answer => {
                ("provider", "acknowledged_ping_unanswered")
            }
            _ => ("undetermined", "ping_unanswered"),
        };
    }
    // Later quick answers prove the path recovered, so only the last one decides.
    match observation.last_rtt {
        None => ("undetermined", "ping_answer_pending"),
        Some(rtt) if rtt < ANSWER_GRACE => ("provider", "ping_answered"),
        Some(_) if observation.late_after_retransmission => {
            ("network", "ping_answered_after_retransmission")
        }
        Some(_) => ("undetermined", "ping_answered_late"),
    }
}

/// The protocol event name only, and only when it looks like one.
fn frame_type(frame: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Frame {
        r#type: String,
    }
    serde_json::from_str::<Frame>(frame)
        .ok()
        .map(|frame| frame.r#type)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= MAX_FRAME_TYPE_BYTES
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}
