mod items;
mod notifications;

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadTokenUsage;
use codex_app_server_protocol::TurnTiming;
use codex_core::config::Config;
use codex_protocol::protocol::SessionConfiguredEvent;

pub use crate::event_processor::CodexStatus;
use crate::event_processor::EventProcessor;
use crate::event_processor::FallibleStderr;
use crate::event_processor::handle_last_message;
use crate::exec_events::ErrorItem;
use crate::exec_events::ItemCompletedEvent;
use crate::exec_events::ThreadErrorEvent;
use crate::exec_events::ThreadEvent;
use crate::exec_events::ThreadItem as ExecThreadItem;
use crate::exec_events::ThreadItemDetails;
use crate::exec_events::ThreadStartedEvent;
use crate::exec_events::TodoItem;
use crate::exec_events::TodoListItem;
use crate::exec_events::TurnFailedEvent;
use crate::exec_events::TurnFailureDisposition;
use crate::exec_events::Usage;

pub struct EventProcessorWithJsonOutput {
    last_message_path: Option<PathBuf>,
    next_item_id: AtomicU64,
    raw_to_exec_item_id: HashMap<String, String>,
    running_todo_list: Option<RunningTodoList>,
    last_total_token_usage: Option<ThreadTokenUsage>,
    last_critical_error: Option<ThreadErrorEvent>,
    final_message: Option<String>,
    streamed_final_message: crate::event_processor::FinalMessageSelection,
    settled_items: HashMap<String, SettledItem>,
    tracking_limit_reached: bool,
    tracking_limit_reported: bool,
    record_buffer: Vec<u8>,
    stderr: FallibleStderr,
    output: Box<dyn Write + Send>,
    output_error: Option<std::io::Error>,
    stdout_failed: bool,
    emit_final_message_on_shutdown: bool,
    terminal_emitted: bool,
    processor_started_at_ns: Option<u64>,
    request_submitted_at_ns: Option<u64>,
    notification_received_at_ns: Option<u64>,
    observation_thread_id: Option<String>,
    observation_turn_id: Option<String>,
}

/// Additive JSONL metadata, not a new lifecycle event or a core timing mutation.
/// Emission starts before serialization/stdout write; it is NOT a flush, read, or render receipt.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientObservation<'a> {
    schema_version: u8,
    clock_domain_id: &'static str,
    thread_id: Option<&'a str>,
    turn_id: Option<&'a str>,
    processor_started_at_ns: Option<u64>,
    request_submitted_at_ns: Option<u64>,
    notification_received_at_ns: Option<u64>,
    emission_started_at_ns: Option<u64>,
}

#[derive(serde::Serialize)]
struct ObservedThreadEvent<'a> {
    #[serde(flatten)]
    event: &'a ThreadEvent,
    #[serde(rename = "clientObservation")]
    observation: ClientObservation<'a>,
}

fn observation_time_ns() -> Option<u64> {
    u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok()
}

struct SettledItem {
    exec_id: String,
    digest: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
struct RunningTodoList {
    item_id: String,
    items: Vec<TodoItem>,
}

#[derive(Debug, PartialEq)]
pub struct CollectedThreadEvents {
    pub events: Vec<ThreadEvent>,
    pub status: CodexStatus,
}

impl EventProcessorWithJsonOutput {
    pub fn new(last_message_path: Option<PathBuf>) -> Self {
        Self {
            last_message_path,
            next_item_id: AtomicU64::new(0),
            raw_to_exec_item_id: HashMap::new(),
            running_todo_list: None,
            last_total_token_usage: None,
            last_critical_error: None,
            final_message: None,
            streamed_final_message: Default::default(),
            settled_items: HashMap::new(),
            tracking_limit_reached: false,
            tracking_limit_reported: false,
            record_buffer: Vec::new(),
            stderr: FallibleStderr::default(),
            output: Box::new(std::io::stdout()),
            output_error: None,
            stdout_failed: false,
            emit_final_message_on_shutdown: false,
            terminal_emitted: false,
            processor_started_at_ns: observation_time_ns(),
            request_submitted_at_ns: None,
            notification_received_at_ns: None,
            observation_thread_id: None,
            observation_turn_id: None,
        }
    }

    pub fn final_message(&self) -> Option<&str> {
        self.final_message
            .as_deref()
            .or_else(|| self.streamed_final_message.message())
    }

    fn next_item_id(&self) -> String {
        format!("item_{}", self.next_item_id.fetch_add(1, Ordering::SeqCst))
    }

    fn emit(&mut self, event: ThreadEvent) {
        if self.stdout_failed || self.stderr.cancelled() {
            return;
        }
        // Bound telemetry to lifecycle/error records, not every streamed delta.
        self.record_buffer.clear();
        let serialized = if matches!(&event, ThreadEvent::ThreadStarted(_)
            | ThreadEvent::TurnStarted(_) | ThreadEvent::TurnCompleted(_)
            | ThreadEvent::TurnFailed(_) | ThreadEvent::Error(_)) {
            serde_json::to_writer(&mut self.record_buffer, &ObservedThreadEvent {
                event: &event,
                observation: ClientObservation {
                    schema_version: 1,
                    clock_domain_id: codex_protocol::timing::process_clock_domain_id(),
                    thread_id: self.observation_thread_id.as_deref(),
                    turn_id: self.observation_turn_id.as_deref(),
                    processor_started_at_ns: self.processor_started_at_ns,
                    request_submitted_at_ns: self.request_submitted_at_ns,
                    notification_received_at_ns: self.notification_received_at_ns,
                    emission_started_at_ns: observation_time_ns(),
                },
            })
        } else {
            serde_json::to_writer(&mut self.record_buffer, &event)
        };
        let result = serialized
            .map_err(std::io::Error::other)
            .and_then(|()| {
                self.record_buffer.push(b'\n');
                self.output.write_all(&self.record_buffer)
            });
        if self.record_buffer.capacity() > 256 * 1024 {
            self.record_buffer = Vec::new();
        }
        if let Err(error) = result {
            self.stdout_failed = true;
            self.output_error = Some(error);
            self.clear_final_message();
        }
    }

    fn clear_final_message(&mut self) {
        self.final_message = None;
        self.streamed_final_message = Default::default();
        self.emit_final_message_on_shutdown = false;
    }

    fn usage_from_last_total(&self) -> Option<Usage> {
        let usage = self.last_total_token_usage.as_ref()?;
        Some(Usage {
            coverage: usage.total.coverage,
            input_tokens: usage.total.input_tokens,
            cached_input_tokens: usage.total.cached_input_tokens,
            output_tokens: usage.total.output_tokens,
            reasoning_output_tokens: usage.total.reasoning_output_tokens,
        })
    }

    pub fn map_todo_items(plan: &[codex_app_server_protocol::TurnPlanStep]) -> Vec<TodoItem> {
        plan.iter()
            .map(|step| TodoItem {
                text: step.step.clone(),
                completed: step.status == codex_app_server_protocol::TurnPlanStepStatus::Completed,
            })
            .collect()
    }

    fn tracking_warning(&mut self) -> Option<ThreadEvent> {
        if !self.tracking_limit_reached || self.tracking_limit_reported {
            return None;
        }
        self.tracking_limit_reported = true;
        // Tracking bounds do not fail the turn; publish the same item shape
        // used by other warnings instead of the fatal stream error envelope.
        Some(self.warning_event(
            "item tracking limit reached; untracked items have stable IDs but may repeat during recovery".to_owned(),
        ))
    }

    pub fn thread_started_event(session_configured: &SessionConfiguredEvent) -> ThreadEvent {
        ThreadEvent::ThreadStarted(ThreadStartedEvent {
            thread_id: session_configured.thread_id.to_string(),
        })
    }

    pub fn collect_warning(&mut self, message: String) -> CollectedThreadEvents {
        CollectedThreadEvents {
            events: vec![self.warning_event(message)],
            status: CodexStatus::Running,
        }
    }

    fn warning_event(&self, message: String) -> ThreadEvent {
        ThreadEvent::ItemCompleted(ItemCompletedEvent {
            item: ExecThreadItem {
                id: self.next_item_id(),
                details: ThreadItemDetails::Error(ErrorItem { message }),
            },
        })
    }

    fn take_todo_completion(&mut self) -> Option<ThreadEvent> {
        let running = self.running_todo_list.take()?;
        Some(ThreadEvent::ItemCompleted(ItemCompletedEvent {
            item: ExecThreadItem {
                id: running.item_id,
                details: ThreadItemDetails::TodoList(TodoListItem {
                    items: running.items,
                }),
            },
        }))
    }

    fn failed_turn_event(
        &mut self,
        error: ThreadErrorEvent,
        disposition: TurnFailureDisposition,
        timing: Option<TurnTiming>,
    ) -> ThreadEvent {
        self.clear_final_message();
        ThreadEvent::TurnFailed(Box::new(TurnFailedEvent {
            error,
            disposition,
            usage: self.usage_from_last_total(),
            timing,
        }))
    }

    pub fn collect_event_stream_error(&mut self, message: String) -> Vec<ThreadEvent> {
        if self.terminal_emitted {
            return Vec::new();
        }
        self.terminal_emitted = true;
        let mut events = Vec::new();
        events.extend(self.take_todo_completion());
        let error = ThreadErrorEvent {
            message,
            ..Default::default()
        };
        self.last_critical_error = Some(error.clone());
        events.push(ThreadEvent::Error(error.clone()));
        events.push(self.failed_turn_event(error, TurnFailureDisposition::TransportLost, None));
        events
    }

    pub fn collect_thread_events(
        &mut self,
        notification: ServerNotification,
    ) -> CollectedThreadEvents {
        let mut events = Vec::new();
        let status = self.visit_thread_events(notification, |_, event| events.push(event));
        CollectedThreadEvents { events, status }
    }
}

impl EventProcessor for EventProcessorWithJsonOutput {
    fn set_output_cancellation(&mut self, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.stderr.set_cancellation(cancelled);
    }

    fn has_streamed_final_message(&self) -> bool {
        self.streamed_final_message.message().is_some()
    }

    fn record_turn_submission(&mut self) {
        self.request_submitted_at_ns = observation_time_ns();
        self.notification_received_at_ns = None;
        self.observation_turn_id = None;
    }

    fn record_server_notification_received(&mut self, at_ns: Option<u64>) {
        self.notification_received_at_ns = at_ns;
    }

    fn take_output_error(&mut self) -> Option<std::io::Error> {
        self.output_error.take().or_else(|| self.stderr.take_error())
    }

    fn print_config_summary(
        &mut self,
        _: &Config,
        _: &str,
        session_configured: &SessionConfiguredEvent,
    ) {
        self.observation_thread_id = Some(session_configured.thread_id.to_string());
        self.emit(Self::thread_started_event(session_configured));
    }

    fn process_server_notification(&mut self, notification: ServerNotification) -> CodexStatus {
        match &notification {
            ServerNotification::TurnStarted(payload) => {
                self.observation_thread_id = Some(payload.thread_id.clone());
                self.observation_turn_id = Some(payload.turn.id.clone());
            }
            ServerNotification::TurnCompleted(payload) => {
                self.observation_thread_id = Some(payload.thread_id.clone());
                self.observation_turn_id = Some(payload.turn.id.clone());
            }
            _ => {}
        }
        let status = self.visit_thread_events(notification, Self::emit);
        if self.stdout_failed {
            // A failed stdout delivery stays authoritative: a later turn
            // completion must not re-arm the last message from undelivered items.
            self.final_message = None;
            self.emit_final_message_on_shutdown = false;
        }
        status
    }

    fn process_warning(&mut self, message: String) -> CodexStatus {
        self.notification_received_at_ns = None;
        let collected = self.collect_warning(message);
        for event in collected.events {
            self.emit(event);
        }
        collected.status
    }

    fn process_event_stream_error(&mut self, message: String) {
        self.notification_received_at_ns = None;
        for event in self.collect_event_stream_error(message) {
            self.emit(event);
        }
    }

    fn print_final_output(
        &mut self,
        output: Option<codex_file_system::BoundOutput>,
    ) -> std::io::Result<()> {
        if let Some(error) = self.take_output_error() {
            return Err(error);
        }
        if self.emit_final_message_on_shutdown
            && let (Some(path), Some(output)) = (self.last_message_path.as_deref(), output)
            && handle_last_message(self.final_message.as_deref(), path, output)?
        {
            self.stderr.write(format_args!(
                "Warning: no last agent message; wrote empty content to {}\n",
                path.display()
            ));
        }
        Ok(())
    }

    fn process_invocation_error(&mut self, message: String) {
        self.notification_received_at_ns = None;
        self.emit(ThreadEvent::Error(ThreadErrorEvent {
            message,
            code: Some("session_persistence_unconfirmed".to_string()),
            phase: Some("finalization".to_string()),
        }));
    }
}
