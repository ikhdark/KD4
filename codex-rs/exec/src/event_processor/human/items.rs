//! Render live item prefixes and reconcile them with completed or recovered items.

use codex_app_server_protocol_types::CommandExecutionStatus;
use codex_app_server_protocol_types::ContextCompactionStatus;
use codex_app_server_protocol_types::McpToolCallStatus;
use codex_app_server_protocol_types::PatchApplyStatus;
use codex_app_server_protocol_types::ThreadItem;
use owo_colors::OwoColorize;

use super::EventProcessorWithHumanOutput;
use crate::event_processor::MAX_ITEM_ID_BYTES;
use crate::event_processor::bounded_progress_text;
use crate::event_processor::can_track_output_item;

impl EventProcessorWithHumanOutput {
    pub(super) fn finish_live_line(&mut self) {
        if self.live_item.take().is_some() {
            stderrln!(self, );
        }
    }

    pub(super) fn clear_live_output(&mut self) {
        self.finish_live_line();
        self.live_output.clear();
        self.live_output_bytes = 0;
        self.live_output_limit_reported = false;
    }

    pub(super) fn render_live_text(&mut self, item_id: &str, text: String, label: &str) {
        const MAX_ITEMS: usize = 64;
        const MAX_ITEM_BYTES: usize = 64 * 1024;
        const MAX_TOTAL_BYTES: usize = 1024 * 1024;
        if text.is_empty() {
            return;
        }
        let item_count = self.live_output.len();
        let output = if let Some(output) = self.live_output.get_mut(item_id) {
            output
        } else {
            if item_count >= MAX_ITEMS || item_id.len() > MAX_ITEM_ID_BYTES {
                if !self.live_output_limit_reported {
                    self.finish_live_line();
                    stderrln!(self, "[live output limit reached; completed items remain authoritative]");
                    self.live_output_limit_reported = true;
                }
                return;
            }
            self.live_output.entry(item_id.to_owned()).or_default()
        };
        if output.stopped {
            return;
        }
        let (text, mut truncated) = bounded_progress_text(text);
        let available = MAX_ITEM_BYTES
            .saturating_sub(output.prefix.len())
            .min(MAX_TOTAL_BYTES.saturating_sub(self.live_output_bytes));
        let mut end = text.len().min(available);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        truncated |= end < text.len();
        output.prefix.push_str(&text[..end]);
        output.stopped = truncated;
        self.live_output_bytes += end;
        if end > 0 {
            if self.live_item.as_deref() != Some(item_id) {
                self.finish_live_line();
                stderrln!(self, "{}", label.style(self.italic).style(self.magenta));
                self.live_item = Some(item_id.to_string());
            }
            stderr!(self, "{}", &text[..end]);
        }
        if truncated {
            self.finish_live_line();
            stderrln!(self, "[live output truncated; completed item remains authoritative]");
        }
    }

    fn render_completed_text(&mut self, item_id: &str, text: &str, label: &str) {
        if let Some(output) = self.live_output.remove(item_id) {
            self.live_output_bytes -= output.prefix.len();
            if let Some(remaining) = text.strip_prefix(output.prefix.as_str()) {
                if !remaining.is_empty() {
                    if self.live_item.as_deref() != Some(item_id) {
                        self.finish_live_line();
                        stderrln!(self, "{}", label.style(self.italic).style(self.magenta));
                        self.live_item = Some(item_id.to_string());
                    }
                    stderr!(self, "{remaining}");
                }
                if self.live_item.as_deref() == Some(item_id) {
                    self.finish_live_line();
                }
                return;
            }
            self.finish_live_line();
            stderrln!(self, "[canonical output differs from live progress]");
        }
        stderrln!(self, "{}\n{text}", label.style(self.italic).style(self.magenta));
    }

    pub(super) fn render_item_started(&mut self, item: &ThreadItem) {
        match item {
            ThreadItem::AgentMessage { id, text, .. } => {
                self.render_live_text(id, text.clone(), "codex (streaming)");
            }
            ThreadItem::CommandExecution { id, command, cwd, .. } => {
                if can_track_output_item(id, self.displayed_command_starts.len()) {
                    self.displayed_command_starts.insert(id.clone());
                }
                stderrln!(self,
                    "{}\n{} in {cwd}",
                    "exec".style(self.italic).style(self.magenta),
                    command.style(self.bold),
                );
            }
            ThreadItem::McpToolCall { server, tool, .. } => {
                stderrln!(self,
                    "{} {} {}",
                    "mcp:".style(self.bold),
                    format!("{server}/{tool}").style(self.cyan),
                    "started".style(self.dimmed)
                );
            }
            ThreadItem::WebSearch(item) => {
                stderrln!(self, "{} {}", "web search:".style(self.bold), item.query);
            }
            ThreadItem::FileChange { .. } => {
                stderrln!(self, "{}", "apply patch".style(self.bold));
            }
            ThreadItem::CollabAgentToolCall { tool, .. } => {
                stderrln!(self, "{} {:?}", "collab:".style(self.bold), tool);
            }
            _ => {}
        }
    }

    pub(super) fn render_item_completed(&mut self, item: ThreadItem, recovered: bool) {
        let in_progress = crate::event_processor::item_is_in_progress(&item);
        if !in_progress {
            if matches!(&item, ThreadItem::OmittedTool { .. })
                || self.terminal_items.contains(item.id())
            {
                return;
            }
            if can_track_output_item(item.id(), self.terminal_items.len()) {
                self.terminal_items.insert(item.id().to_owned());
            } else if !self.terminal_items_limit_reported {
                self.terminal_items_limit_reported = true;
                stderrln!(self, "[item tracking limit reached; recovery may repeat outcomes]");
            }
        }
        if self.streamed_final_message.observe(&item) {
            self.final_message_rendered = matches!(&item, ThreadItem::AgentMessage { .. });
        }
        match item {
            ThreadItem::AgentMessage { id, text, interruption, .. } => {
                self.render_completed_text(&id, &text,
                    if interruption.is_some() { "codex (interrupted prefix)" } else { "codex" });
                if let Some(reason) = interruption {
                    stderrln!(self, "[partial assistant output was not finalized: {reason}]");
                }
            }
            ThreadItem::Reasoning {
                summary, content, ..
            } => {
                if self.show_agent_reasoning
                    && let Some(text) =
                        reasoning_text(&summary, &content, self.show_raw_agent_reasoning)
                    && !text.trim().is_empty()
                {
                    stderrln!(self, "{}", text.style(self.dimmed));
                }
            }
            ThreadItem::CommandExecution {
                id,
                command,
                cwd,
                aggregated_output,
                exit_code,
                status,
                duration_ms,
                output_metadata,
                ..
            } => {
                self.finish_live_line();
                let displayed_start = if in_progress {
                    self.displayed_command_starts.contains(&id)
                } else {
                    self.displayed_command_starts.remove(&id)
                };
                if recovered && !displayed_start {
                    stderrln!(self, "{}\n{} in {cwd}", "exec".style(self.italic).style(self.magenta), command.style(self.bold));
                }
                let duration_suffix = duration_ms
                    .map(|duration_ms| format!(" in {duration_ms}ms"))
                    .unwrap_or_default();
                match status {
                    CommandExecutionStatus::Completed => {
                        stderrln!(self,
                            "{}",
                            format!(" succeeded{duration_suffix}:").style(self.green)
                        );
                    }
                    CommandExecutionStatus::Failed
                        if output_metadata.as_ref().is_some_and(codex_protocol::items::CommandExecutionOutputMetadata::stopped_on_request) =>
                    {
                        let exit = exit_code.map(|code| format!(" (exit {code})")).unwrap_or_default();
                        stderrln!(self,
                            "{}",
                            format!(" stopped on request{exit}{duration_suffix}:").style(self.yellow)
                        );
                    }
                    CommandExecutionStatus::Failed => {
                        // Failures before spawn or without an observed exit carry no
                        // code; never present an invented one.
                        let outcome = match exit_code {
                            Some(exit_code) => format!(" exited {exit_code}{duration_suffix}:"),
                            None => format!(" failed without an exit code{duration_suffix}:"),
                        };
                        stderrln!(self, "{}", outcome.style(self.red));
                    }
                    CommandExecutionStatus::Declined => {
                        stderrln!(self,
                            "{}",
                            format!(" declined{duration_suffix}:").style(self.yellow)
                        );
                    }
                    CommandExecutionStatus::InProgress => {
                        stderrln!(self,
                            "{}",
                            format!(" in progress{duration_suffix}:").style(self.dimmed)
                        );
                    }
                }
                if let Some(output) = aggregated_output {
                    if in_progress {
                        let remaining = match self.live_output.get(&id) {
                            Some(live) if !live.stopped => {
                                output.strip_prefix(live.prefix.as_str()).map(str::to_string)
                            }
                            None => Some(output),
                            _ => None,
                        };
                        if let Some(remaining) = remaining {
                            self.render_live_text(&id, remaining, "output (streaming)");
                        }
                    } else if !output.trim().is_empty() || self.live_output.contains_key(&id) {
                        self.render_completed_text(&id, &output, "output");
                    }
                } else if !in_progress
                    && let Some(output) = self.live_output.remove(&id)
                {
                    self.live_output_bytes -= output.prefix.len();
                    stderrln!(self, "[completed output unavailable; live output is provisional]");
                }
            }
            ThreadItem::FileChange {
                changes, status, ..
            } => {
                let status_text = match status {
                    PatchApplyStatus::Completed => "completed",
                    PatchApplyStatus::Failed => "failed",
                    PatchApplyStatus::Declined => "declined",
                    PatchApplyStatus::InProgress => "in_progress",
                };
                stderrln!(self, "{} {}", "patch:".style(self.bold), status_text);
                for change in changes {
                    stderrln!(self, "{}", change.path.style(self.dimmed));
                }
            }
            ThreadItem::McpToolCall {
                server,
                tool,
                status,
                error,
                ..
            } => {
                let status_text = match status {
                    McpToolCallStatus::Completed => "completed".style(self.green),
                    McpToolCallStatus::Failed => "failed".style(self.red),
                    McpToolCallStatus::InProgress => "in_progress".style(self.dimmed),
                };
                stderrln!(self,
                    "{} {} {}",
                    "mcp:".style(self.bold),
                    format!("{server}/{tool}").style(self.cyan),
                    format!("({status_text})").style(self.dimmed)
                );
                if let Some(error) = error {
                    stderrln!(self, "{}", error.message.style(self.red));
                }
            }
            ThreadItem::WebSearch(item) => {
                stderrln!(self,
                    "{} {} ({})",
                    "web search:".style(self.bold),
                    item.query,
                    item.status.as_deref().unwrap_or("outcome unrecorded")
                );
                if let Some(error) = item.error {
                    stderrln!(self, "{error}");
                }
            }
            ThreadItem::ContextCompaction { status, .. } => {
                let text = match status {
                    ContextCompactionStatus::InProgress => "compacting context",
                    ContextCompactionStatus::Completed => "context compacted",
                    ContextCompactionStatus::Failed => "context compaction failed",
                    ContextCompactionStatus::Cancelled => "context compaction cancelled",
                    ContextCompactionStatus::Unknown => "context compaction outcome unknown",
                };
                stderrln!(self, "{}", text.style(self.dimmed));
            }
            _ => {}
        }
    }
}

fn reasoning_text(
    summary: &[String],
    content: &[String],
    show_raw_agent_reasoning: bool,
) -> Option<String> {
    let entries = if show_raw_agent_reasoning && !content.is_empty() {
        content
    } else {
        summary
    };
    if entries.is_empty() {
        None
    } else {
        Some(entries.join("\n"))
    }
}
