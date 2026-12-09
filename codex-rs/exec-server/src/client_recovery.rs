use futures::StreamExt;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::timeout_at;

use super::ActiveProcessStart;
use super::ConnectionStatus;
use super::ExecServerClient;
use super::ExecServerError;
use super::Inner;
use super::OrderedSessionEvents;
use super::SessionState;
use super::disconnected_message;
use super::fail_all_in_flight_work;
use super::handle_server_notification;
use super::is_transport_closed_error;
use crate::client_transport::ExecServerReconnectStrategy;
use crate::process::ExecProcessEvent;
use crate::protocol::EXEC_READ_METHOD;
use crate::protocol::ReadParams;
use crate::protocol::ReadResponse;
use crate::rpc::RpcClient;
use crate::rpc::RpcClientEvent;

// Leave margin inside the server's 30-second retention windows because the
// client and server start their disconnect clocks independently.
const SESSION_RECOVERY_TIMEOUT: Duration = Duration::from_secs(25);
const SESSION_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const REGISTRY_RECOVERY_INITIAL_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const REGISTRY_RECOVERY_MAX_RETRY_INTERVAL: Duration = Duration::from_secs(5);

enum RecoveryInstall {
    Installed,
    Retry,
    Superseded,
    Expired,
}

/// Validate an unbounded retained read using the same interpreter as connection
/// recovery. Nothing is exposed until the complete suffix has been validated.
/// `exit_known` refers only to an exit already delivered at or before `after_seq`.
pub fn replay_process_events(
    after_seq: u64,
    exit_known: bool,
    response: ReadResponse,
    trigger: Option<ExecProcessEvent>,
) -> Result<Vec<ExecProcessEvent>, ExecServerError> {
    let target = response
        .next_seq
        .checked_sub(1)
        .ok_or_else(|| recovery_gap_error(0))?;
    if (response.closed && !response.exited)
        || (response.exited != response.exit_code.is_some())
        || response
            .chunks
            .windows(2)
            .any(|pair| pair[0].seq >= pair[1].seq)
        || response
            .chunks
            .iter()
            .any(|chunk| chunk.seq == 0 || chunk.seq > target)
        || trigger
            .as_ref()
            .and_then(ExecProcessEvent::seq)
            .is_some_and(|seq| seq > target)
    {
        return Err(recovery_gap_error(target));
    }
    // The response is already transport-bounded. This private log must not evict
    // small events merely because the ordinary subscriber replay holds only 256.
    // Recovered events are the chunks plus exit, close, trigger and up to two
    // producer capture losses; each may be preceded by one eviction gap.
    let mut state = SessionState::with_event_log(false, crate::process::ExecProcessEventLog::new(
        response.chunks.len().saturating_mul(2).saturating_add(11),
        usize::MAX,
    ));
    {
        let ordered = state
            .ordered_events
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ordered.last_published_seq = after_seq;
        ordered.exit_published = exit_known;
        ordered.pending_byte_limit = Some(usize::MAX);
        if let Some(event) = trigger
            && event.seq().is_some_and(|seq| seq > after_seq)
        {
            ordered
                .insert_pending(event)
                .map_err(ExecServerError::Protocol)?;
        }
    }
    state.recover_events(response)?;
    if state.last_published_seq() < target {
        return Err(recovery_gap_error(target));
    }
    Ok(state.events.drain_owned())
}

impl SessionState {
    fn last_published_seq(&self) -> u64 {
        self.ordered_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_published_seq
    }

    fn recover_events(&self, response: ReadResponse) -> Result<bool, ExecServerError> {
        self.observe_read_facts(&response);
        if response.output_gap.is_some() && response.failure.is_none() {
            return self.recover_output_gap(response);
        }
        let ReadResponse {
            chunks,
            next_seq,
            exited,
            exit_code,
            closed,
            failure,
            output_gap: _,
            sandbox_denied,
        } = response;
        if let Some(message) = failure {
            return Err(ExecServerError::Protocol(format!(
                "process failed while recovering: {message}"
            )));
        }

        let target_seq = next_seq.saturating_sub(1);
        let published_closed = {
            let mut ordered_events = self
                .ordered_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ordered_events.failure.is_some()
                || ordered_events.closed_published
                || target_seq <= ordered_events.last_published_seq
            {
                return Ok(false);
            }
            let pending_exit = ordered_events.pending.range_mut(..=target_seq).find_map(
                |(_, event)| match event {
                    ExecProcessEvent::Exited {
                        sandbox_denied: pending_sandbox_denied,
                        ..
                    } => Some(pending_sandbox_denied),
                    _ => None,
                },
            );
            let exit_pending = pending_exit.is_some();
            if let Some(pending_sandbox_denied) = pending_exit {
                *pending_sandbox_denied = if sandbox_denied || closed {
                    Some(pending_sandbox_denied.unwrap_or(false) || sandbox_denied)
                } else {
                    *pending_sandbox_denied
                };
            }
            let mut exit_known = ordered_events.exit_published || exit_pending;
            if closed
                && (matches!(
                    ordered_events.pending.get(&target_seq),
                    Some(event) if !matches!(event, ExecProcessEvent::Closed { .. })
                ) || chunks.iter().any(|chunk| chunk.seq == target_seq))
            {
                return Err(ExecServerError::Protocol(format!(
                    "process close sequence {target_seq} conflicts with recovered output"
                )));
            }
            // An exit may occupy exactly one absent sequence. Validate the union
            // of retained output and pending notifications before publishing it:
            // retention can also remove output, which must not become a false exit.
            let inferred_exit = if exited && !exit_known {
                if chunks.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
                    || chunks.iter().any(|chunk| chunk.seq > target_seq)
                {
                    return Err(recovery_gap_error(target_seq));
                }
                let first = ordered_events.last_published_seq.saturating_add(1);
                let mut output = chunks
                    .iter()
                    .map(|chunk| chunk.seq)
                    .filter(|seq| *seq >= first)
                    .chain(closed.then_some(target_seq))
                    .peekable();
                let mut pending = ordered_events
                    .pending
                    .range(first..=target_seq)
                    .map(|(seq, _)| *seq)
                    .peekable();
                let mut expected = first;
                let mut missing = 0;
                let mut exit_seq = None;
                while let Some(seq) = match (output.peek(), pending.peek()) {
                    (Some(a), Some(b)) if a <= b => output.next(),
                    (Some(_), Some(_)) | (None, Some(_)) => pending.next(),
                    (Some(_), None) => output.next(),
                    (None, None) => None,
                } {
                    if seq > expected {
                        missing += seq - expected;
                        exit_seq = Some(expected);
                    }
                    expected = expected.max(seq.saturating_add(1));
                }
                if expected <= target_seq {
                    missing += target_seq - expected + 1;
                    exit_seq = Some(expected);
                }
                if missing != 1 {
                    return Err(recovery_gap_error(target_seq));
                }
                exit_seq
            } else {
                None
            };
            let mut published_closed = false;
            for chunk in chunks {
                if chunk.seq > target_seq {
                    return Err(ExecServerError::Protocol(format!(
                        "recovered process output sequence {} exceeds target sequence {target_seq}",
                        chunk.seq
                    )));
                }
                let next_seq = ordered_events.last_published_seq.saturating_add(1);
                if !exit_known && inferred_exit == Some(next_seq) && chunk.seq > next_seq {
                    let exit_code = exit_code.ok_or_else(|| {
                        ExecServerError::Protocol(
                            "recovering exited process did not include its exit code".to_string(),
                        )
                    })?;
                    ordered_events
                        .insert_pending(ExecProcessEvent::Exited {
                            seq: next_seq,
                            exit_code,
                            sandbox_denied: (sandbox_denied || closed).then_some(sandbox_denied),
                        })
                        .map_err(ExecServerError::Protocol)?;
                    published_closed |= self.publish_ready(&mut ordered_events);
                    exit_known = true;
                }
                if chunk.seq > ordered_events.last_published_seq {
                    ordered_events
                        .insert_pending(ExecProcessEvent::Output(chunk))
                        .map_err(ExecServerError::Protocol)?;
                    published_closed |= self.publish_ready(&mut ordered_events);
                }
            }
            if closed
                && !ordered_events.closed_published
                && !matches!(
                    ordered_events.pending.get(&target_seq),
                    Some(ExecProcessEvent::Closed { .. })
                )
            {
                ordered_events
                    .insert_pending(ExecProcessEvent::Closed {
                        seq: target_seq,
                        sandbox_denied: Some(sandbox_denied),
                    })
                    .map_err(ExecServerError::Protocol)?;
            }

            let event_count = target_seq.saturating_sub(ordered_events.last_published_seq);
            let first_unpublished_seq = ordered_events.last_published_seq.saturating_add(1);
            let retained_count = if first_unpublished_seq <= target_seq {
                ordered_events
                    .pending
                    .range(first_unpublished_seq..=target_seq)
                    .count() as u64
            } else {
                0
            };
            let missing_count = event_count.saturating_sub(retained_count);
            if exited && !exit_known {
                if missing_count != 1 {
                    return Err(recovery_gap_error(target_seq));
                }
                let seq = first_missing_seq(&ordered_events, target_seq);
                let exit_code = exit_code.ok_or_else(|| {
                    ExecServerError::Protocol(
                        "recovering exited process did not include its exit code".to_string(),
                    )
                })?;
                ordered_events
                    .insert_pending(ExecProcessEvent::Exited {
                        seq,
                        exit_code,
                        sandbox_denied: (sandbox_denied || closed).then_some(sandbox_denied),
                    })
                    .map_err(ExecServerError::Protocol)?;
            } else if missing_count != 0 {
                return Err(recovery_gap_error(target_seq));
            }
            published_closed |= self.publish_ready(&mut ordered_events);
            published_closed
        };

        self.note_change(target_seq);
        Ok(published_closed)
    }

    fn recover_output_gap(&self, response: ReadResponse) -> Result<bool, ExecServerError> {
        let target = response.next_seq.saturating_sub(1);
        let gap = response
            .output_gap
            .as_ref()
            .ok_or_else(|| recovery_gap_error(target))?;
        let evicted_through_seq = gap.evicted_through_seq.unwrap_or(gap.through_seq);
        if gap.through_seq > target
            || evicted_through_seq > gap.through_seq
            || gap.capture_incomplete.len() > 2
            || gap.evicted_through_seq.is_some() == gap.capture_incomplete.is_empty()
            || gap.capture_incomplete.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
            || gap.capture_incomplete.last().is_some_and(|capture| {
                evicted_through_seq.max(capture.seq) != gap.through_seq
            })
            || gap.capture_incomplete.iter().any(|capture| {
                capture.seq == 0 || Some(capture.seq) == gap.exit_seq
                    || (response.closed && capture.seq == target)
            })
            || response.exited != gap.exit_seq.is_some()
            || gap
                .exit_seq
                .is_some_and(|seq| seq == 0 || seq > target || response.exit_code.is_none())
            || (response.closed && gap.exit_seq.is_none_or(|seq| seq >= target))
            || response
                .chunks
                .windows(2)
                .any(|pair| pair[0].seq >= pair[1].seq)
            || response.chunks.iter().any(|chunk| {
                chunk.seq > target
                    || Some(chunk.seq) == gap.exit_seq
                    || (response.closed && chunk.seq == target)
            })
        {
            return Err(recovery_gap_error(target));
        }
        let mut ordered = self
            .ordered_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ordered.failure.is_some() || ordered.closed_published {
            return Ok(false);
        }
        // Merge the bounded retained suffix with notifications already received.
        // Exit position is authoritative: never infer it from an output hole.
        let mut recovered = std::collections::BTreeMap::new();
        for chunk in response.chunks {
            recovered.insert(chunk.seq, ExecProcessEvent::Output(chunk));
        }
        for capture in &gap.capture_incomplete {
            if recovered.insert(capture.seq, ExecProcessEvent::OutputGap {
                through_seq: capture.seq,
                capture_incomplete: Some(capture.stream),
            }).is_some() {
                return Err(recovery_gap_error(target));
            }
        }
        if let Some(seq) = gap.exit_seq {
            recovered.insert(
                seq,
                ExecProcessEvent::Exited {
                    seq,
                    exit_code: response
                        .exit_code
                        .ok_or_else(|| recovery_gap_error(target))?,
                    sandbox_denied: (response.sandbox_denied || response.closed)
                        .then_some(response.sandbox_denied),
                },
            );
        }
        if response.closed {
            recovered.insert(
                target,
                ExecProcessEvent::Closed {
                    seq: target,
                    sandbox_denied: Some(response.sandbox_denied),
                },
            );
        }
        for (seq, event) in ordered.pending.range(..=target) {
            recovered.entry(*seq).or_insert_with(|| event.clone());
        }
        let mut cursor = ordered.last_published_seq;
        let last_published_seq = cursor;
        // Validate all holes before publishing anything. Only server-declared
        // output eviction can advance the cursor without an event.
        for seq in recovered
            .keys()
            .copied()
            .filter(|seq| *seq > last_published_seq)
        {
            if seq > cursor.saturating_add(1) && seq - 1 > evicted_through_seq {
                return Err(recovery_gap_error(target));
            }
            cursor = seq;
        }
        if cursor < target && target > evicted_through_seq {
            return Err(recovery_gap_error(target));
        }
        ordered.pending.retain(|seq, _| *seq > target);
        ordered.pending_bytes = ordered
            .pending
            .values()
            .map(super::pending_process_event_bytes)
            .sum();
        let mut closed = false;
        for (seq, event) in recovered {
            if seq <= ordered.last_published_seq {
                continue;
            }
            if seq > ordered.last_published_seq.saturating_add(1) {
                self.events.publish(ExecProcessEvent::OutputGap {
                    through_seq: seq - 1,
                    capture_incomplete: None,
                });
                ordered.last_published_seq = seq - 1;
            }
            ordered
                .insert_pending(event)
                .map_err(ExecServerError::Protocol)?;
            closed |= self.publish_ready(&mut ordered);
        }
        if ordered.last_published_seq < target {
            self.events.publish(ExecProcessEvent::OutputGap {
                through_seq: target,
                capture_incomplete: None,
            });
            ordered.last_published_seq = target;
        }
        closed |= self.publish_ready(&mut ordered);
        drop(ordered);
        self.note_change(target);
        Ok(closed)
    }
}

fn first_missing_seq(events: &OrderedSessionEvents, target_seq: u64) -> u64 {
    let mut expected = events.last_published_seq.saturating_add(1);
    for seq in events
        .pending
        .range(expected..=target_seq)
        .map(|(seq, _)| *seq)
    {
        if seq != expected {
            break;
        }
        expected = expected.saturating_add(1);
    }
    expected
}

fn recovery_gap_error(target_seq: u64) -> ExecServerError {
    ExecServerError::Protocol(format!(
        "process events are no longer retained while recovering through sequence {target_seq}"
    ))
}

impl Inner {
    pub(super) async fn rpc_client(self: &Arc<Self>) -> Result<Arc<RpcClient>, ExecServerError> {
        let mut connection_changed = self.connection_changed.subscribe();
        loop {
            if let Some(message) = self.failure_message() {
                return Err(ExecServerError::Disconnected(message));
            }

            let rpc_client = {
                let connection = self
                    .connection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &connection.status {
                    ConnectionStatus::Connected(rpc_client) => Some(Arc::clone(rpc_client)),
                    ConnectionStatus::Recovering | ConnectionStatus::Failed(_) => None,
                }
            };
            let Some(rpc_client) = rpc_client else {
                let _ = connection_changed.changed().await;
                continue;
            };
            if !rpc_client.is_disconnected() {
                return Ok(rpc_client);
            }

            let _ = connection_changed.changed().await;
        }
    }

    pub(super) fn begin_process_start(
        self: &Arc<Self>,
        expected: &Arc<RpcClient>,
    ) -> Option<ActiveProcessStart> {
        let mut connection = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ConnectionStatus::Connected(current) = &connection.status else {
            return None;
        };
        if !Arc::ptr_eq(current, expected) || expected.is_disconnected() {
            return None;
        }
        connection.active_process_starts += 1;
        Some(ActiveProcessStart {
            inner: Arc::clone(self),
        })
    }

    pub(super) fn finish_process_start(&self) {
        {
            let mut connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if connection.active_process_starts == 0 {
                tracing::error!("finished an exec-server process start that was not active");
                return;
            }
            connection.active_process_starts -= 1;
        }
        self.notify_connection_changed();
    }

    pub(super) fn is_failed(&self) -> bool {
        self.failure_message().is_some()
    }

    pub(super) fn failure_message(&self) -> Option<String> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &connection.status {
            ConnectionStatus::Failed(message) => Some(message.clone()),
            ConnectionStatus::Connected(_) | ConnectionStatus::Recovering => None,
        }
    }

    fn request_recovery(
        self: &Arc<Self>,
        failed_rpc_client: Arc<RpcClient>,
        disconnect_message: String,
    ) {
        let should_recover = {
            let mut connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &connection.status {
                ConnectionStatus::Connected(current)
                    if Arc::ptr_eq(current, &failed_rpc_client) =>
                {
                    connection.status = ConnectionStatus::Recovering;
                    true
                }
                ConnectionStatus::Connected(_)
                | ConnectionStatus::Recovering
                | ConnectionStatus::Failed(_) => false,
            }
        };
        if !should_recover {
            return;
        }

        self.notify_connection_changed();
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            inner.recover(disconnect_message).await;
        });
    }

    async fn recover(self: &Arc<Self>, disconnect_message: String) {
        let deadline = Instant::now() + SESSION_RECOVERY_TIMEOUT;
        let timeout_error = || format!("recovery timed out after {SESSION_RECOVERY_TIMEOUT:?}");
        self.fail_all_http_body_streams(disconnect_message.clone())
            .await;
        if timeout_at(deadline, self.wait_for_process_starts())
            .await
            .is_err()
        {
            let message = format!(
                "{disconnect_message}; failed to resume exec-server session: {}",
                timeout_error()
            );
            self.fail_recovery(message).await;
            return;
        }
        if self.reconnect_strategy.is_none() {
            self.fail_recovery(disconnect_message).await;
            return;
        }

        let Some(session_id) = self.session_id.get().cloned() else {
            let message = format!(
                "{disconnect_message}; failed to resume exec-server session: missing session id"
            );
            self.fail_recovery(message).await;
            return;
        };
        let uses_registry_backoff = matches!(
            self.reconnect_strategy.as_ref(),
            Some(ExecServerReconnectStrategy::NoiseRendezvous { .. })
        );
        let mut registry_retry_attempt = 0;
        let last_error = loop {
            if Instant::now() >= deadline {
                break timeout_error();
            }
            let result = timeout_at(deadline, self.resume_once(&session_id)).await;
            // A ready inner future can win even when polled at or after the deadline.
            if Instant::now() >= deadline {
                break timeout_error();
            }
            let retry_after = match result {
                Ok(Ok(candidate)) if !candidate.is_disconnected() => {
                    match self.install_recovered_client(candidate, deadline) {
                        RecoveryInstall::Installed | RecoveryInstall::Superseded => return,
                        RecoveryInstall::Retry => {}
                        RecoveryInstall::Expired => break timeout_error(),
                    }
                    None
                }
                Ok(Ok(_)) => None,
                Ok(Err(error)) if !is_retryable_recovery_error(&error) => {
                    break error.to_string();
                }
                Ok(Err(error)) => match unwrapped_recovery_error(&error) {
                    ExecServerError::EnvironmentRegistryHttp { retry_after, .. } => *retry_after,
                    _ => None,
                },
                Err(_) => break timeout_error(),
            };

            let retry_delay = if uses_registry_backoff {
                let delay = registry_recovery_retry_delay(&session_id, registry_retry_attempt);
                registry_retry_attempt = registry_retry_attempt.saturating_add(1);
                delay.max(retry_after.unwrap_or_default())
            } else {
                SESSION_RECOVERY_RETRY_INTERVAL
            };

            let now = Instant::now();
            if now >= deadline {
                break timeout_error();
            }
            sleep(retry_delay.min(deadline - now)).await;
        };

        let message =
            format!("{disconnect_message}; failed to resume exec-server session: {last_error}");
        self.fail_recovery(message).await;
    }

    async fn wait_for_process_starts(&self) {
        let mut connection_changed = self.connection_changed.subscribe();
        loop {
            let starts_are_done = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active_process_starts
                == 0;
            if starts_are_done {
                return;
            }
            let _ = connection_changed.changed().await;
        }
    }

    fn install_recovered_client(
        &self,
        rpc_client: Arc<RpcClient>,
        deadline: Instant,
    ) -> RecoveryInstall {
        {
            let mut connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(connection.status, ConnectionStatus::Recovering) {
                return RecoveryInstall::Superseded;
            }
            if rpc_client.is_disconnected() {
                return RecoveryInstall::Retry;
            }
            // Lock acquisition and the transport check can consume the remaining budget.
            if Instant::now() >= deadline {
                return RecoveryInstall::Expired;
            }
            connection.status = ConnectionStatus::Connected(rpc_client);
        }
        self.notify_connection_changed();
        RecoveryInstall::Installed
    }

    fn notify_connection_changed(&self) {
        self.connection_changed.send_replace(());
    }

    async fn resume_once(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<Arc<RpcClient>, ExecServerError> {
        let reconnect_strategy = self
            .reconnect_strategy
            .as_ref()
            .ok_or_else(|| ExecServerError::Protocol("missing reconnect strategy".to_string()))?;
        let (connection, options) = reconnect_strategy.resume(session_id).await?;
        let (rpc_client, events_rx) = RpcClient::new(connection);
        let rpc_client = Arc::new(rpc_client);
        let client = ExecServerClient {
            inner: Arc::clone(self),
        };
        // Resuming a session redirects notifications from its running processes
        // to this connection during initialize. Drain them immediately so a
        // burst cannot fill the bounded event channel and block the initialize
        // response behind it.
        client.spawn_rpc_reader(&rpc_client, events_rx);
        client.initialize_rpc(&rpc_client, options).await?;

        self.recover_processes(&rpc_client).await?;
        Ok(rpc_client)
    }

    async fn recover_processes(
        self: &Arc<Self>,
        rpc_client: &RpcClient,
    ) -> Result<(), ExecServerError> {
        // Each read owns its process identity and state. Do not carry a borrowed
        // map iterator through the spawned recovery future's suspension points.
        let sessions = self
            .sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(_, session)| session.recoverable.load(Ordering::Acquire))
            .map(|(process_id, session)| (process_id.clone(), Arc::clone(session)))
            .collect::<Vec<_>>();
        let reads = futures::stream::iter(sessions)
            .map(|(process_id, session)| async move {
                let response = rpc_client
                    .call::<_, ReadResponse>(
                        EXEC_READ_METHOD,
                        &crate::protocol::OwnedProcessParams {
                            incarnation: Some(session.incarnation.clone()),
                            params: ReadParams {
                                process_id: process_id.clone(),
                                after_seq: Some(session.last_published_seq()),
                                max_bytes: None,
                                wait_ms: Some(0),
                            },
                        },
                    )
                    .await
                    .map_err(ExecServerError::from);
                (process_id, session, response)
            })
            .buffer_unordered(8);
        tokio::pin!(reads);
        while let Some((process_id, session, response)) = reads.next().await {
            let recovered = match response {
                Ok(response) => session.recover_events(response),
                Err(error) if is_transport_closed_error(&error) => return Err(error),
                Err(error) => Err(error),
            };
            match recovered {
                Ok(true) => self.remove_session_if(&process_id, &session),
                Ok(false) => {}
                Err(error) => {
                    // Publish the process-local failure now. Retain its identity until
                    // bounded cleanup completes, so a new start cannot reuse it.
                    session.recoverable.store(false, Ordering::Release);
                    session.set_failure(format!("failed to recover process {process_id}: {error}"));
                    let client = ExecServerClient {
                        inner: Arc::clone(self),
                    };
                    tokio::spawn(async move {
                        let ticket = crate::ProcessCleanupTicket::new(
                            process_id.clone(),
                            client.inner.session_id.get().cloned(),
                        );
                        super::cleanup_process_start(
                            &client,
                            &process_id,
                            &session,
                            &ticket,
                            &std::sync::atomic::AtomicBool::new(true),
                        )
                        .await;
                    });
                }
            }
        }
        Ok(())
    }

    async fn fail_recovery(self: &Arc<Self>, message: String) {
        {
            let mut connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(connection.status, ConnectionStatus::Recovering) {
                return;
            }
            connection.status = ConnectionStatus::Failed(message.clone());
        }
        self.notify_connection_changed();
        fail_all_in_flight_work(self, message).await;
    }
}

impl ExecServerClient {
    pub(super) fn spawn_rpc_reader(
        &self,
        rpc_client: &Arc<RpcClient>,
        mut events_rx: mpsc::Receiver<RpcClientEvent>,
    ) {
        let inner = Arc::downgrade(&self.inner);
        let rpc_client = Arc::downgrade(rpc_client);
        tokio::spawn(async move {
            while let Some(event) = events_rx.recv().await {
                let (Some(inner), Some(rpc_client)) = (inner.upgrade(), rpc_client.upgrade())
                else {
                    return;
                };
                match event {
                    RpcClientEvent::Notification(notification) => {
                        if let Err(error) = handle_server_notification(&inner, notification).await {
                            rpc_client.close_transport().await;
                            inner.request_recovery(
                                rpc_client,
                                format!("exec-server notification handling failed: {error}"),
                            );
                            return;
                        }
                    }
                    RpcClientEvent::Disconnected { reason } => {
                        inner.request_recovery(rpc_client, disconnected_message(reason.as_deref()));
                        return;
                    }
                }
            }
        });
    }
}

fn unwrapped_recovery_error(mut error: &ExecServerError) -> &ExecServerError {
    while let ExecServerError::ConnectionAttempt(source) = error {
        error = source;
    }
    error
}

pub(super) fn is_retryable_recovery_error(error: &ExecServerError) -> bool {
    let error = unwrapped_recovery_error(error);
    is_transport_closed_error(error)
        || error.is_retryable_preparation_error()
        || matches!(error, ExecServerError::EnvironmentInfoTimedOut { .. })
}

pub(crate) fn is_retryable_registry_error(error: &ExecServerError) -> bool {
    matches!(
        error,
        ExecServerError::EnvironmentRegistryRequest(error)
            if error.is_connect() || error.is_timeout()
    ) || matches!(
        error,
        ExecServerError::EnvironmentRegistryHttp { status, code, .. }
            if status.is_server_error()
                || *status == http::StatusCode::REQUEST_TIMEOUT
                || *status == http::StatusCode::TOO_MANY_REQUESTS
                // TODO: Replace this coarse retry with an explicit registry/presence
                // recovery FSM so `environment_offline` is retried only while the
                // executor is expected to reconnect.
                || (*status == http::StatusCode::CONFLICT
                    && code.as_deref() == Some("environment_offline"))
    )
}

fn registry_recovery_retry_delay(session_id: &str, attempt: u32) -> Duration {
    let multiplier = 1_u32.checked_shl(attempt.min(4)).unwrap_or(u32::MAX);
    let base_delay = REGISTRY_RECOVERY_INITIAL_RETRY_INTERVAL
        .saturating_mul(multiplier)
        .min(REGISTRY_RECOVERY_MAX_RETRY_INTERVAL);
    let base_millis = base_delay.as_millis() as u64;
    let mut hasher = DefaultHasher::new();
    session_id.hash(&mut hasher);
    attempt.hash(&mut hasher);

    Duration::from_millis(base_millis + hasher.finish() % (base_millis / 2 + 1))
}

