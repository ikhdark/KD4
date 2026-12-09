use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;

use crate::ExecProcessEvent;
use crate::ExecServerError;
use crate::ReadResponse;
use crate::process::ExecProcessEventLog;

const MAX_PENDING_REPLAY_EVENTS: usize = 256;
const MAX_PENDING_REPLAY_EVENT_BYTES: usize = 1024 * 1024;

struct ReplayState {
    events: ExecProcessEventLog,
    ordered_events: StdMutex<OrderedReplayEvents>,
}

#[derive(Default)]
struct OrderedReplayEvents {
    last_published_seq: u64,
    // A producer-declared missing output interval, not a single missing event.
    // Keep already-buffered output and lifecycle events inside that interval.
    output_gap_through: u64,
    exit_published: bool,
    closed_published: bool,
    pending: BTreeMap<u64, ExecProcessEvent>,
    pending_bytes: usize,
    // A private retained-read validator already owns the bounded response.
    pending_byte_limit: Option<usize>,
    failure: Option<String>,
}

impl ReplayState {
    fn with_event_log(events: ExecProcessEventLog) -> Self {
        Self {
            events,
            ordered_events: StdMutex::new(OrderedReplayEvents::default()),
        }
    }

    fn publish_ready(&self, ordered_events: &mut OrderedReplayEvents) -> bool {
        let mut published_closed = false;
        while let Some(next_seq) = ordered_events.last_published_seq.checked_add(1) {
            let Some(event) = ordered_events.pending.remove(&next_seq) else {
                if next_seq <= ordered_events.output_gap_through {
                    // Never jump over a retained exit/output/close. Only the
                    // absent prefix covered by the producer's gap may advance.
                    let through_seq = ordered_events.pending.first_key_value()
                        .map_or(ordered_events.output_gap_through, |(seq, _)| seq.saturating_sub(1))
                        .min(ordered_events.output_gap_through);
                    ordered_events.last_published_seq = through_seq;
                    self.events.publish(ExecProcessEvent::OutputGap {
                        through_seq,
                        capture_incomplete: None,
                    });
                    continue;
                }
                break;
            };
            ordered_events.pending_bytes = ordered_events
                .pending_bytes
                .saturating_sub(pending_process_event_bytes(&event));
            ordered_events.last_published_seq = next_seq;
            ordered_events.exit_published |= matches!(&event, ExecProcessEvent::Exited { .. });
            let is_closed = matches!(&event, ExecProcessEvent::Closed { .. });
            ordered_events.closed_published |= is_closed;
            published_closed |= is_closed;
            self.events.publish(event);
            if is_closed {
                // Closed is terminal, including for later events buffered before
                // the missing prefix arrived or recovery supplied the close.
                ordered_events.pending.clear();
                ordered_events.pending_bytes = 0;
                break;
            }
        }
        published_closed
    }

}

impl OrderedReplayEvents {
    fn insert_pending(&mut self, event: ExecProcessEvent) -> Result<(), String> {
        let Some(seq) = event.seq() else {
            return Err("cannot reorder an unsequenced process event".to_string());
        };
        if self.pending.contains_key(&seq) {
            return Ok(());
        }

        let next_seq = self.last_published_seq.saturating_add(1);
        // The next expected event is synchronously published by every caller,
        // so it can drain a full buffer without becoming retained state.
        let closes_gap = seq == next_seq;
        if !closes_gap && self.pending.len() >= MAX_PENDING_REPLAY_EVENTS {
            return Err(format!(
                "process event reorder buffer exceeds {MAX_PENDING_REPLAY_EVENTS} entries"
            ));
        }

        let event_bytes = pending_process_event_bytes(&event);
        let byte_limit = self
            .pending_byte_limit
            .unwrap_or(MAX_PENDING_REPLAY_EVENT_BYTES);
        if event_bytes > byte_limit {
            return Err(format!(
                "process event exceeds {MAX_PENDING_REPLAY_EVENT_BYTES} bytes"
            ));
        }
        let pending_bytes = self.pending_bytes.saturating_add(event_bytes);
        if !closes_gap && pending_bytes > byte_limit {
            return Err(format!(
                "process event reorder buffer exceeds {MAX_PENDING_REPLAY_EVENT_BYTES} bytes"
            ));
        }

        self.pending.insert(seq, event);
        self.pending_bytes = pending_bytes;
        Ok(())
    }
}

fn pending_process_event_bytes(event: &ExecProcessEvent) -> usize {
    match event {
        ExecProcessEvent::Output(chunk) => chunk.chunk.0.len(),
        ExecProcessEvent::Failed(message) => message.len(),
        ExecProcessEvent::Exited { .. }
        | ExecProcessEvent::Closed { .. }
        | ExecProcessEvent::OutputGap { .. } => 0,
    }
}


/// Validate a retained process read. Nothing is exposed until the complete suffix
/// has been validated.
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
    // The local process already bounds retained output. This private log must not evict
    // small events merely because the ordinary subscriber replay holds only 256.
    // Recovered events are the chunks plus exit, close, trigger and up to two
    // producer capture losses; each may be preceded by one eviction gap.
    let mut state = ReplayState::with_event_log(crate::process::ExecProcessEventLog::new(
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

impl ReplayState {
    fn last_published_seq(&self) -> u64 {
        self.ordered_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_published_seq
    }

    fn recover_events(&self, response: ReadResponse) -> Result<bool, ExecServerError> {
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
        // Merge the bounded retained suffix with the triggering event.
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
            .map(pending_process_event_bytes)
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
        Ok(closed)
    }
}

fn first_missing_seq(events: &OrderedReplayEvents, target_seq: u64) -> u64 {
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

