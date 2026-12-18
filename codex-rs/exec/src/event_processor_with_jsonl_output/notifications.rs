//! Translate server notifications into the same ordered events for collection and streaming.

use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnStatus;

use super::EventProcessorWithJsonOutput;
use super::RunningTodoList;
use crate::event_processor::CodexStatus;
use crate::event_processor::authoritative_final_message;
use crate::event_processor::bounded_progress_text;
use crate::event_processor::final_message_candidate;
use crate::exec_events::ErrorItem;
use crate::exec_events::ItemCompletedEvent;
use crate::exec_events::ItemStartedEvent;
use crate::exec_events::ItemUpdatedEvent;
use crate::exec_events::ThreadErrorEvent;
use crate::exec_events::ThreadEvent;
use crate::exec_events::ThreadItem as ExecThreadItem;
use crate::exec_events::ThreadItemDetails;
use crate::exec_events::TodoListItem;
use crate::exec_events::TurnCompletedEvent;
use crate::exec_events::TurnFailedEvent;
use crate::exec_events::TurnStartedEvent;

impl EventProcessorWithJsonOutput {
    fn map_turn_error(error: codex_app_server_protocol::TurnError) -> ThreadErrorEvent {
        ThreadErrorEvent {
            message: match error.additional_details {
                Some(details) if !details.is_empty() => {
                    format!("{} ({details})", error.message)
                }
                _ => error.message,
            },
            ..Default::default()
        }
    }

    pub(super) fn visit_thread_events(
        &mut self,
        notification: ServerNotification,
        mut emit: impl FnMut(&mut Self, ThreadEvent),
    ) -> CodexStatus {
        let mut events = Vec::new();
        let status = match notification {
            ServerNotification::ConfigWarning(notification) => {
                let message = match notification.details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.summary)
                    }
                    _ => notification.summary,
                };
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem { message }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::Warning(notification) => {
                let warning = self.collect_warning(notification.message);
                events.extend(warning.events);
                warning.status
            }
            ServerNotification::Error(notification) => {
                let error = Self::map_turn_error(notification.error);
                if notification.will_retry {
                    events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                        item: ExecThreadItem {
                            id: self.next_item_id(),
                            details: ThreadItemDetails::Error(ErrorItem {
                                message: error.message,
                            }),
                        },
                    }));
                } else {
                    self.last_critical_error = Some(error.clone());
                    events.push(ThreadEvent::Error(error));
                }
                CodexStatus::Running
            }
            ServerNotification::DeprecationNotice(notification) => {
                let message = match notification.details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.summary)
                    }
                    _ => notification.summary,
                };
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem { message }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::HookStarted(_) | ServerNotification::HookCompleted(_) => {
                CodexStatus::Running
            }
            ServerNotification::ItemStarted(notification) => {
                if self.settled_items.contains_key(notification.item.id()) {
                    return CodexStatus::Running;
                }
                let already_started = self
                    .raw_to_exec_item_id
                    .contains_key(notification.item.id());
                if let Some(item) = self.map_started_item(notification.item) {
                    if already_started {
                        events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent { item }));
                    } else {
                        events.push(ThreadEvent::ItemStarted(ItemStartedEvent { item }));
                    }
                }
                CodexStatus::Running
            }
            ServerNotification::ItemCompleted(notification) => {
                events.extend(self.completion_event(notification.item, false, false));
                CodexStatus::Running
            }
            ServerNotification::AgentMessageDelta(notification) => {
                if let Some(item_id) = self.raw_to_exec_item_id.get(&notification.item_id) {
                    let (delta, truncated) = bounded_progress_text(notification.delta);
                    events.push(ThreadEvent::ItemProgress(
                        crate::exec_events::ItemProgressEvent {
                            item_id: item_id.clone(),
                            call_id: notification.item_id,
                            progress: crate::exec_events::ItemProgress::AgentMessage {
                                delta,
                                truncated,
                            },
                        },
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::CommandExecutionOutputDelta(notification) => {
                if let Some(item_id) = self.raw_to_exec_item_id.get(&notification.item_id) {
                    let (delta, truncated) = bounded_progress_text(notification.delta);
                    events.push(ThreadEvent::ItemProgress(
                        crate::exec_events::ItemProgressEvent {
                            item_id: item_id.clone(),
                            call_id: notification.item_id,
                            progress: crate::exec_events::ItemProgress::CommandOutput {
                                delta,
                                stream: notification.stream,
                                decoding_lossy: notification.decoding_lossy,
                                truncated,
                            },
                        },
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::McpToolCallProgress(notification) => {
                if let Some(item_id) = self.raw_to_exec_item_id.get(&notification.item_id) {
                    let (message, truncated) = bounded_progress_text(notification.message);
                    events.push(ThreadEvent::ItemProgress(
                        crate::exec_events::ItemProgressEvent {
                            item_id: item_id.clone(),
                            call_id: notification.item_id,
                            progress: crate::exec_events::ItemProgress::Mcp {
                                message,
                                progress: notification.progress,
                                total: notification.total,
                                truncated,
                            },
                        },
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::ModelRerouted(notification) => {
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem {
                            message: format!(
                                "model rerouted: {} -> {} ({:?})",
                                notification.from_model, notification.to_model, notification.reason
                            ),
                        }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::ModelVerification(_) => CodexStatus::Running,
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                self.last_total_token_usage = Some(notification.token_usage);
                CodexStatus::Running
            }
            ServerNotification::TurnCompleted(notification) => {
                if self.terminal_emitted {
                    return CodexStatus::InitiateShutdown;
                }
                if let Some(running) = self.running_todo_list.take() {
                    emit(self, ThreadEvent::ItemCompleted(ItemCompletedEvent {
                        item: ExecThreadItem {
                            id: running.item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem {
                                items: running.items,
                            }),
                        },
                    }));
                }
                if notification.turn.status != TurnStatus::InProgress {
                    self.terminal_emitted = true;
                }
                let authoritative = authoritative_final_message(&notification);
                let timing = notification.timing.as_ref().or(notification.turn.timing.as_ref());
                let receipt_item = timing
                    .and_then(|timing| timing.final_answer.as_ref())
                    .and_then(|answer| answer.message.as_ref());
                let mut accepted = None;
                if notification.turn.status == TurnStatus::Completed {
                    if let Some(message) = authoritative {
                        if let Some(receipt) = receipt_item
                            && message == Some(receipt.text.as_str())
                        {
                            accepted = notification.turn.items.iter().rposition(|item| {
                                item.id() == receipt.item_id
                                    && final_message_candidate(item)
                                        .is_some_and(|(text, _)| text == receipt.text)
                            });
                        }
                        self.final_message = self.streamed_final_message.accept_receipt(message);
                    } else {
                        for item in &notification.turn.items {
                            if !self.settled_items.contains_key(item.id())
                                || self.streamed_final_message.matches(item)
                            {
                                self.streamed_final_message.observe(item);
                            }
                        }
                        accepted = notification.turn.items.iter().rposition(|item| {
                            self.streamed_final_message.matches(item)
                        });
                        self.final_message = self.streamed_final_message.take_message();
                    }
                }
                for (index, item) in notification.turn.items.into_iter().enumerate() {
                    if self.stderr.cancelled() {
                        return CodexStatus::InitiateShutdown;
                    }
                    let accepted_item = accepted == Some(index);
                    // Do not guess which unseen assistant message was accepted
                    // from text alone. Reconcile visible starts independently.
                    if matches!(&item, ThreadItem::AgentMessage { .. })
                        && !accepted_item
                        && !self.raw_to_exec_item_id.contains_key(item.id())
                    {
                        continue;
                    }
                    if let Some(event) = self.completion_event(item, true, accepted_item && receipt_item.is_some()) {
                        emit(self, event);
                    }
                    if self.stdout_failed {
                        return CodexStatus::InitiateShutdown;
                    }
                }
                if let Some(warning) = self.tracking_warning() {
                    emit(self, warning);
                }
                let timing = notification.timing.or(notification.turn.timing);
                match notification.turn.status {
                    TurnStatus::Completed => {
                        self.emit_final_message_on_shutdown = true;
                        events.push(ThreadEvent::TurnCompleted(Box::new(TurnCompletedEvent {
                            usage: self
                                .last_total_token_usage
                                .as_ref()
                                .map(|_| self.usage_from_last_total()),
                            surfaced_result: notification
                                .surfaced_result
                                .or(notification.turn.surfaced_result),
                            timing,
                        })));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::Failed => {
                        self.final_message = None;
                        self.streamed_final_message = Default::default();
                        self.emit_final_message_on_shutdown = false;
                        let error = notification
                            .turn
                            .error
                            .map(Self::map_turn_error)
                            .or_else(|| self.last_critical_error.clone())
                            .unwrap_or_else(|| ThreadErrorEvent {
                                message: "turn failed".to_string(),
                                ..Default::default()
                            });
                        events.push(ThreadEvent::TurnFailed(Box::new(TurnFailedEvent {
                            error,
                            disposition: crate::exec_events::TurnFailureDisposition::Failed,
                            usage: self
                                .last_total_token_usage
                                .as_ref()
                                .map(|_| self.usage_from_last_total()),
                            timing,
                        })));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::Interrupted => {
                        self.final_message = None;
                        self.streamed_final_message = Default::default();
                        self.emit_final_message_on_shutdown = false;
                        let error = notification
                            .turn
                            .error
                            .map(Self::map_turn_error)
                            .or_else(|| self.last_critical_error.clone())
                            .unwrap_or_else(|| ThreadErrorEvent {
                                message: "turn interrupted".to_string(),
                                ..Default::default()
                            });
                        events.push(ThreadEvent::TurnFailed(Box::new(TurnFailedEvent {
                            error,
                            disposition: crate::exec_events::TurnFailureDisposition::Interrupted,
                            usage: self
                                .last_total_token_usage
                                .as_ref()
                                .map(|_| self.usage_from_last_total()),
                            timing,
                        })));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::InProgress => CodexStatus::Running,
                }
            }
            ServerNotification::TurnDiffUpdated(_) => CodexStatus::Running,
            ServerNotification::TurnPlanUpdated(notification) => {
                let items = Self::map_todo_items(&notification.plan);
                if let Some(running) = self.running_todo_list.as_mut() {
                    running.items = items.clone();
                    let item_id = running.item_id.clone();
                    events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent {
                        item: ExecThreadItem {
                            id: item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem { items }),
                        },
                    }));
                } else {
                    let item_id = self.next_item_id();
                    self.running_todo_list = Some(RunningTodoList {
                        item_id: item_id.clone(),
                        items: items.clone(),
                    });
                    events.push(ThreadEvent::ItemStarted(ItemStartedEvent {
                        item: ExecThreadItem {
                            id: item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem { items }),
                        },
                    }));
                }
                CodexStatus::Running
            }
            ServerNotification::TurnStarted(_) => {
                self.terminal_emitted = false;
                self.last_critical_error = None;
                self.streamed_final_message = Default::default();
                self.final_message = None;
                self.emit_final_message_on_shutdown = false;
                self.raw_to_exec_item_id.clear();
                self.settled_items.clear();
                self.tracking_limit_reached = false;
                self.tracking_limit_reported = false;
                self.last_total_token_usage = None;
                self.running_todo_list = None;
                events.push(ThreadEvent::TurnStarted(TurnStartedEvent {}));
                CodexStatus::Running
            }
            _ => CodexStatus::Running,
        };

        for event in events {
            emit(self, event);
        }
        if let Some(warning) = self.tracking_warning() {
            emit(self, warning);
        }
        status
    }
}
