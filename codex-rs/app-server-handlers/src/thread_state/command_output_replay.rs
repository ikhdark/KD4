//! Bounded command display tails for one live listener, independent of durable output.

use super::ThreadState;
use codex_app_server_protocol_types::CommandExecutionOutputDeltaNotification;
use codex_app_server_protocol_types::CommandExecutionStatus;
use codex_app_server_protocol_types::CommandOutputDisplay;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use codex_protocol::protocol::ExecOutputStream;
use std::collections::HashMap;
use std::collections::VecDeque;

// Allow background commands to outlive the launching turn. Bound identities,
// bytes and nodes independently; a noisy stdout cannot evict a quiet stderr.
const MAX_COMMANDS: usize = 128;
const MAX_ID_BYTES: usize = 4096;
const STREAM_BYTES: usize = 8 * 1024;
const STREAM_EVENTS: usize = 8;

#[derive(Default)]
pub(crate) struct CommandOutputReplay {
    commands: HashMap<(String, String), Command>,
    order: u64,
}

struct Command {
    incarnation: String,
    stdout: Tail,
    stderr: Tail,
}

#[derive(Default)]
struct Tail {
    /// The next delta does not follow on the one before.
    has_gap: bool,
    next: u32,
    bytes: usize,
    frames: VecDeque<(u64, CommandExecutionOutputDeltaNotification)>,
}

impl CommandOutputReplay {
    pub(crate) fn start(&mut self, turn: &str, item: &str) {
        if turn.len().saturating_add(item.len()) > MAX_ID_BYTES {
            return;
        }
        let key = (turn.to_owned(), item.to_owned());
        if self.commands.len() < MAX_COMMANDS || self.commands.contains_key(&key) {
            self.commands.insert(key, Command {
                incarnation: uuid::Uuid::now_v7().to_string(),
                stdout: Tail::default(),
                stderr: Tail::default(),
            });
        }
    }

    pub(crate) fn finish(&mut self, turn: &str, item: &str) {
        self.commands.remove(&(turn.to_owned(), item.to_owned()));
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&str, &str) -> bool) {
        self.commands.retain(|(turn, item), _| keep(turn, item));
    }

    pub(crate) fn mark_gap(&mut self, turn: &str, item: &str, stream: &ExecOutputStream) {
        if let Some(command) = self.commands.get_mut(&(turn.to_owned(), item.to_owned())) {
            match stream {
                ExecOutputStream::Stdout => command.stdout.has_gap = true,
                ExecOutputStream::Stderr => command.stderr.has_gap = true,
            }
        }
    }

    pub(crate) fn record(&mut self, notice: &mut CommandExecutionOutputDeltaNotification) {
        let key = (notice.turn_id.clone(), notice.item_id.clone());
        let Some(command) = self.commands.get_mut(&key) else {
            // No listener-observed start: deliver live but never guess an owner.
            return;
        };
        let tail = match notice.stream {
            ExecOutputStream::Stdout => &mut command.stdout,
            ExecOutputStream::Stderr => &mut command.stderr,
        };
        notice.display = Some(CommandOutputDisplay {
            incarnation: command.incarnation.clone(),
            sequence: tail.next,
            replayed: false,
            gap: std::mem::take(&mut tail.has_gap),
            truncated: false,
        });
        // Core caps a single command's live bytes well below u32::MAX, even
        // after UTF-8 replacement. Count what the decoder actually publishes.
        tail.next += notice.delta.len() as u32;
        self.order += 1;
        tail.bytes += notice.delta.len();
        tail.frames.push_back((self.order, notice.clone()));
        while tail.frames.len() > STREAM_EVENTS || tail.bytes > STREAM_BYTES {
            let too_many = tail.frames.len() > STREAM_EVENTS;
            let Some((_, first)) = tail.frames.front_mut() else { break };
            let excess = tail.bytes.saturating_sub(STREAM_BYTES);
            // One more byte after a full frame must not evict the whole frame.
            if !too_many && excess < first.delta.len() {
                let cut = first.delta.ceil_char_boundary(excess);
                if cut < first.delta.len() {
                    first.delta = first.delta[cut..].to_owned();
                    if let Some(display) = &mut first.display {
                        display.sequence += cut as u32;
                    }
                    tail.bytes -= cut;
                    break;
                }
            }
            tail.bytes -= first.delta.len();
            tail.frames.pop_front();
        }
    }

    pub(crate) fn append_to(&self, state: &ThreadState, prefix: &mut Vec<ServerNotification>) {
        let mut frames = Vec::new();
        for ((turn, item), command) in &self.commands {
            // Resume seeding can itself discard a stale implicit turn.
            if !state.has_running_command(turn, item) {
                continue;
            }
            for tail in [&command.stdout, &command.stderr] {
                for (index, (order, frame)) in tail.frames.iter().enumerate() {
                    let mut notice = frame.clone();
                    if let Some(display) = &mut notice.display {
                        display.replayed = true;
                        display.truncated = index == 0 && display.sequence != 0;
                        display.gap |= display.truncated;
                    }
                    frames.push((*order, notice));
                }
            }
        }
        frames.sort_unstable_by_key(|(order, _)| *order);
        prefix.extend(frames.into_iter().map(|(_, notice)| {
            ServerNotification::CommandExecutionOutputDelta(notice)
        }));
    }
}

impl ThreadState {
    pub(crate) fn has_running_command(&self, turn: &str, item: &str) -> bool {
        matches!(
            self.turn_index.history.item(turn, item),
            Some(ThreadItem::CommandExecution { status: CommandExecutionStatus::InProgress, .. })
        )
    }
}
