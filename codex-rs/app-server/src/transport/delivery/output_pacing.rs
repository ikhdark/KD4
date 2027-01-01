//! Paces live command output to a remote connection, so small chunks travel together.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

use super::StdioStagedMessage;
use super::coalesce_stdio_text;
use super::text_order::Follows;
use super::text_order::TextItem;
use super::text_order::TextSource;
use super::text_order::streamed_text;

/// The first chunk of a quiet command is sent at once. Chunks that follow
/// within this interval are appended to one frame, without losing any text.
const OUTPUT_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct OutputPacer {
    /// In arrival order. Chunks of one command share one release time.
    held: VecDeque<HeldOutput>,
    released_at: HashMap<TextItem, Instant>,
}

struct HeldOutput {
    command: TextItem,
    due: Instant,
    staged: StdioStagedMessage,
}

impl OutputPacer {
    /// Adds to `ready`, in wire order, everything that may be sent now.
    pub(super) fn push(
        &mut self,
        staged: StdioStagedMessage,
        now: Instant,
        ready: &mut VecDeque<StdioStagedMessage>,
    ) {
        let Some(command) = streamed_text(&staged.message.message)
            .map(|(item, _)| item)
            .filter(|item| item.source == TextSource::Command)
        else {
            let follows = Follows::of(&staged.message.message);
            self.release(now, ready, |held| follows.closes(&held.command));
            ready.push_back(staged);
            return;
        };
        if let Some(last) = self.held.iter_mut().rev().find(|held| held.command == command) {
            if !last.staged.single_frame
                && !staged.single_frame
                && coalesce_stdio_text(&mut last.staged.message, &staged.message, /*remote_preview*/ true)
            {
                last.staged.credit.merge(staged.credit);
                return;
            }
            let due = last.due;
            self.held.push_back(HeldOutput { command, due, staged });
            return;
        }
        match self.released_at.get(&command) {
            Some(&released) if now < released + OUTPUT_INTERVAL => {
                let due = released + OUTPUT_INTERVAL;
                self.held.push_back(HeldOutput { command, due, staged });
            }
            _ => {
                self.note_release(command, now);
                ready.push_back(staged);
            }
        }
    }

    /// Completes when held output is due. Never completes while nothing is held.
    pub(super) async fn due(&self) {
        match self.held.iter().map(|held| held.due).min() {
            Some(due) => tokio::time::sleep_until(due).await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn release_due(&mut self, now: Instant, ready: &mut VecDeque<StdioStagedMessage>) {
        self.release(now, ready, |held| held.due <= now);
    }

    pub(super) fn release_all(&mut self, now: Instant, ready: &mut VecDeque<StdioStagedMessage>) {
        self.release(now, ready, |_| true);
    }

    fn release(
        &mut self,
        now: Instant,
        ready: &mut VecDeque<StdioStagedMessage>,
        select: impl Fn(&HeldOutput) -> bool,
    ) {
        if !self.held.iter().any(&select) {
            return;
        }
        for held in std::mem::take(&mut self.held) {
            if select(&held) {
                ready.push_back(held.staged);
                self.note_release(held.command, now);
            } else {
                self.held.push_back(held);
            }
        }
    }

    fn note_release(&mut self, command: TextItem, now: Instant) {
        self.released_at.retain(|_, released| now < *released + OUTPUT_INTERVAL);
        self.released_at.insert(command, now);
    }
}
