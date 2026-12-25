//! Owns how streamed notifications are shown to the user.

use std::collections::HashMap;

use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::TurnStatus;

use super::CodexClient;

// Retain bounded evidence for de-duplication, not for rendering deltas.
const MAX_STREAMED_OUTPUT_ITEMS: usize = 128;

const MAX_STREAMED_OUTPUT_PREFIX_BYTES: usize = 64 << 20;

impl CodexClient {
    pub(crate) fn stream_turn(&mut self, thread_id: &str, turn_id: &str) -> Result<()> {
        let mut streamed_output = HashMap::<String, Option<String>>::new();
        let mut prefix_bytes = 0;
        loop {
            let notification = self.next_notification()?;

            let Ok(server_notification) = ServerNotification::try_from(notification) else {
                continue;
            };

            match server_notification {
                ServerNotification::ThreadStarted(payload) => {
                    if payload.thread.id == thread_id {
                        self.output.line(format_args!("< thread/started: {}", payload.thread.id))?;
                    }
                }
                ServerNotification::TurnStarted(payload) => {
                    if payload.thread_id == thread_id && payload.turn.id == turn_id {
                        self.output.line(format_args!("< turn/started notification: {:?}", payload.turn.status))?;
                    }
                }
                ServerNotification::AgentMessageDelta(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id {
                        continue;
                    }
                    self.output.write(format_args!("{}", delta.delta))?;
                }
                ServerNotification::CommandExecutionOutputDelta(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id || delta.delta.is_empty() {
                        continue;
                    }
                    self.output.write(format_args!("{}", delta.delta))?;
                    if streamed_output.len() >= MAX_STREAMED_OUTPUT_ITEMS
                        && !streamed_output.contains_key(&delta.item_id)
                    {
                        continue;
                    }
                    let prefix = streamed_output.entry(delta.item_id).or_insert_with(|| Some(String::new()));
                    if let Some(text) = prefix.as_mut() {
                        if delta.delta.len() <= MAX_STREAMED_OUTPUT_PREFIX_BYTES - prefix_bytes {
                            text.push_str(&delta.delta);
                            prefix_bytes += delta.delta.len();
                        } else {
                            prefix_bytes -= text.len();
                            *prefix = None;
                        }
                    }
                }
                ServerNotification::TerminalInteraction(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("[stdin sent: {}]", delta.stdin))?;
                }
                ServerNotification::ItemStarted(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("\n< item started: {}", payload.item.id()))?;
                }
                ServerNotification::ItemCompleted(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    if let ThreadItem::CommandExecution { id, aggregated_output, .. } = &payload.item {
                        let streamed = streamed_output.remove(id);
                        if let Some(Some(prefix)) = &streamed {
                            prefix_bytes -= prefix.len();
                        }
                        if let Some(output) = aggregated_output {
                            let remainder = match streamed.as_ref() {
                                Some(Some(prefix)) if prefix.starts_with(output.as_str()) => "",
                                Some(Some(prefix)) => {
                                    // Independently decoded/merged output is not always a prefix.
                                    // Keep the aggregate if overlap cannot be proved.
                                    output.strip_prefix(prefix.as_str()).unwrap_or(output)
                                }
                                _ => output.as_str(),
                            };
                            self.output.line(format_args!("{remainder}"))?;
                        }
                    } else if let ThreadItem::AgentMessage { text, .. } = &payload.item {
                        self.output.line(format_args!("{text}"))?;
                    }
                    self.output.line(format_args!("< item completed: {}", payload.item.id()))?;
                }
                ServerNotification::TurnCompleted(payload) => {
                    if payload.thread_id == thread_id && payload.turn.id == turn_id {
                        self.output.line(format_args!("\n< turn/completed notification: {:?}", payload.turn.status))?;
                        if payload.turn.status == TurnStatus::Failed
                            && let Some(error) = payload.turn.error.as_ref()
                        {
                            self.output.line(format_args!("[turn error] {}", error.message))?;
                        }
                        if payload.turn.status != TurnStatus::Completed {
                            bail!(
                                "turn {turn_id} ended with {:?}: {}",
                                payload.turn.status,
                                payload.turn.error.as_ref()
                                    .map(|error| error.message.as_str())
                                    .unwrap_or("no error details")
                            );
                        }
                        break;
                    }
                }
                ServerNotification::McpToolCallProgress(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("< MCP tool progress: {}", payload.message))?;
                }
                _ => {
                    if self.wire_dump {
                        self.output.line(format_args!("[UNKNOWN SERVER NOTIFICATION] {server_notification:?}"))?;
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) fn stream_notifications_forever(&mut self) -> Result<()> {
        self.wire_dump = true;
        loop {
            let _ = self.next_notification()?;
        }
    }
}
