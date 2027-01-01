//! Owns which facts of a turn the index keeps: what was asked and answered, what it changed and ran.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;

use codex_protocol::ThreadId;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::FileChangeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::protocol::strip_user_message_prefix;
use codex_state::TurnCommand;
use codex_state::TurnEdit;
use codex_state::TurnHistoryEntry;
use serde::Deserialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

/// The type names of a record stand before its content. Most records are told apart without parsing them.
const HEADER_BYTES: usize = 1200;
/// Prompts and answers can quote whole files. The rollout has the rest.
const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_COMMAND_BYTES: usize = 400;
const MAX_FAILURE_BYTES: usize = 400;
const MAX_COMMANDS: usize = 80;
const MAX_EDITS: usize = 400;
/// Patches that run side by side can record their events before their results.
const MAX_PAYLOADS_KEPT: usize = 6;
const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const CUT: &str = " [cut; the rollout has the rest]";
/// The assignment of a worker. Its objective is what was asked, the rest is a contract.
const CAPSULE_START: &str = "<task_capsule_v1>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    NewTurn,
    Rollback,
    Other,
}

#[derive(Deserialize)]
struct Record<'a, T> {
    #[serde(borrow)]
    timestamp: Cow<'a, str>,
    payload: T,
}

#[derive(Deserialize)]
struct Started {
    turn_id: String,
}

#[derive(Deserialize)]
struct Completed {
    thread_id: ThreadId,
    turn_id: String,
    item: TurnItem,
}

struct Turn {
    entry: TurnHistoryEntry,
    /// A fork starts with a copy of the turns of another thread. They are history of that thread.
    is_copy: bool,
}

pub(super) struct Extraction<'a> {
    rollout: &'a Path,
    thread: ThreadId,
    turns: Vec<Turn>,
    /// Turns with an instruction that a rollback removed and this pass did not read.
    removed_before: u32,
    /// The last events that were too large for a line. One can hold the changes of a large patch.
    payloads: VecDeque<String>,
}

impl<'a> Extraction<'a> {
    pub(super) fn new(rollout: &'a Path, thread: ThreadId) -> Self {
        Self { rollout, thread, turns: Vec::new(), removed_before: 0, payloads: VecDeque::new() }
    }

    pub(super) fn finish(self) -> (Vec<TurnHistoryEntry>, u32) {
        let turns = self.turns.into_iter().filter(|turn| !turn.is_copy).map(|turn| turn.entry)
            // A later rollback counts a turn with an instruction, whatever became of it.
            .filter(|turn| turn.instructed || turn.outcome.is_some() || !turn.edits.is_empty() || !turn.commands.is_empty())
            .collect();
        (turns, self.removed_before)
    }

    pub(super) fn observe(&mut self, number: u64, line: &[u8]) -> Seen {
        let header = &line[..line.len().min(HEADER_BYTES)];
        let has = |text: &[u8]| memchr::memmem::find(header, text).is_some();
        if has(br#""type":"item_completed""#) {
            let is_user = has(br#""type":"UserMessage""#);
            let is_patch = has(br#""type":"DynamicToolCall""#) && has(br#""tool_name":"apply_patch""#);
            return if is_user
                || is_patch
                || has(br#""type":"AgentMessage""#)
                || has(br#""type":"CommandExecution""#)
                || has(br#""type":"FileChange""#)
            {
                self.complete(number, line, is_user)
            } else {
                Seen::Other
            };
        }
        if has(br#""type":"task_started""#) {
            let Ok(record) = serde_json::from_slice::<Record<Started>>(line) else { return Seen::Other };
            let Some(at_ms) = millis(&record.timestamp) else { return Seen::Other };
            return self.start(record.payload.turn_id, number, at_ms).map_or(Seen::Other, |(_, seen)| seen);
        }
        if has(br#""type":"thread_rolled_back""#) {
            return self.roll_back(line);
        }
        if has(br#""type":"response_item""#) && has(br#""type":"agent_message""#) {
            // Mail instructs a worker. Its text is encrypted in the rollout.
            if let Some(turn) = self.turns.last_mut() {
                turn.entry.instructed = true;
            }
        } else if has(br#""type":"rollout_payload_artifact""#) && has(br#""item_type":"event_msg""#) {
            self.payloads.extend(std::str::from_utf8(line).ok().map(|line| line.trim_end().to_owned()));
            if self.payloads.len() > MAX_PAYLOADS_KEPT {
                self.payloads.pop_front();
            }
        }
        Seen::Other
    }

    /// The place of a turn, which this can begin. None for an earlier turn that this pass did not read.
    fn start(&mut self, turn_id: String, number: u64, at_ms: i64) -> Option<(usize, Seen)> {
        if let Some(known) = self.turns.iter().rposition(|turn| turn.entry.turn_id == turn_id) {
            return Some((known, Seen::Other));
        }
        // Turn IDs are in the order of time.
        if self.turns.last().is_some_and(|last| turn_id < last.entry.turn_id) {
            return None;
        }
        let entry = TurnHistoryEntry {
            turn_id,
            first_line: number,
            last_line: number,
            started_at_ms: at_ms,
            ended_at_ms: at_ms,
            instructed: false,
            request: String::new(),
            outcome: None,
            edits: Vec::new(),
            commands: Vec::new(),
        };
        self.turns.push(Turn { entry, is_copy: false });
        Some((self.turns.len() - 1, Seen::NewTurn))
    }

    fn complete(&mut self, number: u64, line: &[u8], is_user: bool) -> Seen {
        // A record of a later format is no reason to lose the other turns.
        let Ok(record) = serde_json::from_slice::<Record<Completed>>(line) else { return Seen::Other };
        let Some(at_ms) = millis(&record.timestamp) else { return Seen::Other };
        let Completed { thread_id, turn_id, item } = record.payload;
        // Only its start or an instruction begins a turn. A command can end after a rollback removed its turn.
        let place = if is_user {
            self.start(turn_id, number, at_ms)
        } else {
            self.turns.iter().rposition(|turn| turn.entry.turn_id == turn_id).map(|known| (known, Seen::Other))
        };
        let Some((index, seen)) = place else { return Seen::Other };
        if thread_id != self.thread {
            self.turns[index].is_copy = true;
            return seen;
        }
        let large_patch = match &item {
            TurnItem::DynamicToolCall(call) if is_retained_elsewhere(call) => self.large_patch(),
            _ => None,
        };
        let turn = &mut self.turns[index].entry;
        (turn.last_line, turn.ended_at_ms) = (number, at_ms);
        match item {
            TurnItem::UserMessage(message) => {
                turn.instructed = true;
                add_request(turn, &message.message());
            }
            TurnItem::AgentMessage(message)
                if message.phase == Some(MessagePhase::FinalAnswer) && message.interruption.is_none() =>
            {
                let text = message.content.iter()
                    .map(|AgentMessageContent::Text { text }| text.as_str()).collect::<Vec<_>>().join("\n");
                turn.outcome = Some(start_of(text.trim(), MAX_TEXT_BYTES));
            }
            TurnItem::CommandExecution(run) => add_command(turn, number, &run),
            TurnItem::FileChange(change) => add_file_change(turn, &change),
            TurnItem::DynamicToolCall(call) => match large_patch {
                Some(change) => add_file_change(turn, &change),
                None => add_patch(turn, &call),
            },
            _ => {}
        }
        seen
    }

    /// The changes of the patch whose result was just recorded. Its event comes before its result.
    fn large_patch(&mut self) -> Option<FileChangeItem> {
        while let Some(reference) = self.payloads.pop_back() {
            let event = crate::hydrate_verification_line(self.rollout, &reference, MAX_PAYLOAD_BYTES).ok()
                .and_then(|line| Some(serde_json::from_str::<Record<Completed>>(&line).ok()?.payload));
            if let Some(Completed { thread_id, item: TurnItem::FileChange(change), .. }) = event
                && thread_id == self.thread
            {
                return Some(change);
            }
        }
        None
    }

    /// Counts the turns that got an instruction, as the harness does, and drops all that came after them.
    fn roll_back(&mut self, line: &[u8]) -> Seen {
        let Ok(record) = serde_json::from_slice::<Record<ThreadRolledBackEvent>>(line) else { return Seen::Other };
        let count = usize::try_from(record.payload.num_turns).unwrap_or(usize::MAX);
        if count == 0 {
            return Seen::Other;
        }
        let instructed = self.turns.iter().enumerate()
            .filter(|(_, turn)| turn.entry.instructed).map(|(index, _)| index).collect::<Vec<_>>();
        if let Some(first) = instructed.len().checked_sub(count) {
            self.turns.truncate(instructed[first]);
        } else {
            self.turns.clear();
            let before = u32::try_from(count - instructed.len()).unwrap_or(u32::MAX);
            self.removed_before = self.removed_before.saturating_add(before);
        }
        Seen::Rollback
    }
}

fn millis(timestamp: &str) -> Option<i64> {
    Some(chrono::DateTime::parse_from_rfc3339(timestamp).ok()?.timestamp_millis())
}

/// The result of a large patch is a reference to an artifact, which is deleted after a while.
fn is_retained_elsewhere(call: &DynamicToolCallItem) -> bool {
    matches!(call.content_items.as_deref(), Some([DynamicToolCallOutputContentItem::InputText { text }])
        if text.starts_with(r#"{"evidence_reference""#))
}
/// The first bytes of a text, with a note if that is not all.
fn start_of(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    format!("{}{CUT}", &text[..text.floor_char_boundary(limit)])
}

fn end_of(text: &str, limit: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(limit))..]
}

/// A turn can get more than one message.
fn add_request(turn: &mut TurnHistoryEntry, message: &str) {
    let text = strip_user_message_prefix(message);
    let objective = text.strip_prefix(CAPSULE_START)
        .and_then(|capsule| serde_json::Deserializer::from_str(capsule).into_iter::<Value>().next()?.ok())
        .and_then(|capsule| Some(capsule.get("objective")?.as_str()?.to_owned()));
    let text = objective.as_deref().unwrap_or(text).trim();
    if text.is_empty() || turn.request.len() >= MAX_TEXT_BYTES {
        return;
    }
    if !turn.request.is_empty() {
        turn.request.push_str("\n\n");
    }
    turn.request.push_str(&start_of(text, MAX_TEXT_BYTES - turn.request.len().min(MAX_TEXT_BYTES)));
}

fn add_command(turn: &mut TurnHistoryEntry, number: u64, run: &CommandExecutionItem) {
    let only_reads = !run.parsed_cmd.is_empty()
        && run.parsed_cmd.iter().all(|command| !matches!(command, ParsedCommand::Unknown { .. }));
    if only_reads {
        return;
    }
    // A shell gets its script as the last argument.
    let is_script = run.command.iter().rev().nth(1)
        .is_some_and(|flag| ["-command", "-c", "/c"].iter().any(|known| flag.eq_ignore_ascii_case(known)));
    let command = match run.command.last() {
        Some(script) if is_script => script.clone(),
        _ => run.command.join(" "),
    };
    let failure = run.exit_code.filter(|code| *code != 0).and(run.aggregated_output.as_deref())
        .map(str::trim).filter(|output| !output.is_empty()).map(|output| end_of(output, MAX_FAILURE_BYTES).to_owned());
    turn.commands.push(TurnCommand {
        command: start_of(command.trim(), MAX_COMMAND_BYTES),
        line: number,
        exit_code: run.exit_code,
        duration_ms: run.duration.map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
        failure,
    });
    // The end of a turn shows what its result rests on.
    if turn.commands.len() > MAX_COMMANDS {
        turn.commands.remove(0);
    }
}

/// The last change of a file is the one that the turn left.
fn add_edit(turn: &mut TurnHistoryEntry, edit: TurnEdit) {
    turn.edits.retain(|known| !known.path.eq_ignore_ascii_case(&edit.path));
    if turn.edits.len() < MAX_EDITS {
        turn.edits.push(edit);
    }
}

/// The receipt of a patch made in Code Mode has the hash of each file it wrote.
fn add_patch(turn: &mut TurnHistoryEntry, call: &DynamicToolCallItem) {
    let texts = call.content_items.iter().flatten().filter_map(|item| match item {
        DynamicToolCallOutputContentItem::InputText { text } => Some(text),
        DynamicToolCallOutputContentItem::InputImage { .. } => None,
    });
    for receipt in texts.filter_map(|text| serde_json::from_str::<Value>(text).ok()) {
        for change in receipt["result"]["changes"].as_array().into_iter().flatten() {
            if change["outcome"] != "committed" {
                continue;
            }
            let Some(path) = change["path"].as_str() else { continue };
            let deleted = change["kind"] == "delete";
            let sha256 = change["write_receipt"]["sha256"].as_str().map(str::to_owned);
            if let Some(target) = change["move_path"].as_str() {
                add_edit(turn, TurnEdit { path: path.to_owned(), sha256: None, deleted: true });
                add_edit(turn, TurnEdit { path: target.to_owned(), sha256, deleted: false });
            } else {
                add_edit(turn, TurnEdit { path: path.to_owned(), sha256, deleted });
            }
        }
    }
}

/// The event of a patch has the texts themselves.
fn add_file_change(turn: &mut TurnHistoryEntry, change: &FileChangeItem) {
    for effect in change.effects.iter().flat_map(|effects| &effects.changes) {
        let Ok(path) = effect.path.to_abs_path() else { continue };
        add_edit(turn, TurnEdit {
            path: path.as_path().to_string_lossy().into_owned(),
            sha256: effect.after.as_ref().map(|text| hex::encode(Sha256::digest(text))),
            deleted: effect.after.is_none(),
        });
    }
}
