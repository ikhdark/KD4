use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io::IsTerminal;
use std::path::PathBuf;

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::ThreadTokenUsage;
use codex_app_server_protocol_types::TurnStatus;
use codex_core::config::Config;
use codex_protocol::protocol::FinalOutput;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_utils_sandbox_summary::summarize_permission_profile;
use owo_colors::OwoColorize;
use owo_colors::Style;

use crate::event_processor::CodexStatus;
use crate::event_processor::EventProcessor;
use crate::event_processor::FallibleStderr;
use crate::event_processor::bounded_progress_text;
use crate::event_processor::handle_last_message;
use crate::event_processor::no_last_message_warning;

macro_rules! stderr {
    ($this:ident, $($arg:tt)*) => { $this.stderr.write(format_args!($($arg)*)); }
}

macro_rules! stderrln {
    ($this:ident,) => { stderr!($this, "\n") };
    ($this:ident, $($arg:tt)*) => { stderr!($this, "{}\n", format_args!($($arg)*)) };
}

mod items;

pub(crate) struct EventProcessorWithHumanOutput {
    stderr: FallibleStderr,
    terminal_items: HashSet<String>,
    displayed_command_starts: HashSet<String>,
    terminal_items_limit_reported: bool,
    bold: Style,
    cyan: Style,
    dimmed: Style,
    green: Style,
    italic: Style,
    magenta: Style,
    red: Style,
    yellow: Style,
    show_agent_reasoning: bool,
    show_raw_agent_reasoning: bool,
    last_message_path: Option<PathBuf>,
    final_message: Option<String>,
    streamed_final_message: crate::event_processor::FinalMessageSelection,
    final_message_rendered: bool,
    emit_final_message_on_shutdown: bool,
    last_total_token_usage: Option<ThreadTokenUsage>,
    displayed_warnings: VecDeque<String>,
    last_non_retry_error: Option<(String, String)>,
    live_output: HashMap<String, LiveOutput>,
    live_output_bytes: usize,
    live_item: Option<String>,
    live_output_limit_reported: bool,
}

#[derive(Default)]
struct LiveOutput {
    prefix: String,
    stopped: bool,
}

impl EventProcessorWithHumanOutput {
    pub(crate) fn create_with_ansi(
        with_ansi: bool,
        config: &Config,
        last_message_path: Option<PathBuf>,
    ) -> Self {
        let style = |styled: Style, plain: Style| if with_ansi { styled } else { plain };
        Self {
            stderr: FallibleStderr::default(),
            terminal_items: HashSet::new(),
            displayed_command_starts: HashSet::new(),
            terminal_items_limit_reported: false,
            bold: style(Style::new().bold(), Style::new()),
            cyan: style(Style::new().cyan(), Style::new()),
            dimmed: style(Style::new().dimmed(), Style::new()),
            green: style(Style::new().green(), Style::new()),
            italic: style(Style::new().italic(), Style::new()),
            magenta: style(Style::new().magenta(), Style::new()),
            red: style(Style::new().red(), Style::new()),
            yellow: style(Style::new().yellow(), Style::new()),
            show_agent_reasoning: !config.hide_agent_reasoning,
            show_raw_agent_reasoning: config.show_raw_agent_reasoning,
            last_message_path,
            final_message: None,
            streamed_final_message: Default::default(),
            final_message_rendered: false,
            emit_final_message_on_shutdown: false,
            last_total_token_usage: None,
            displayed_warnings: VecDeque::new(),
            last_non_retry_error: None,
            live_output: HashMap::new(),
            live_output_bytes: 0,
            live_item: None,
            live_output_limit_reported: false,
        }
    }
}

impl EventProcessor for EventProcessorWithHumanOutput {
    fn set_output_cancellation(&mut self, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.stderr.set_cancellation(cancelled);
    }

    fn has_streamed_final_message(&self) -> bool {
        self.streamed_final_message.message().is_some()
    }

    fn print_config_summary(
        &mut self,
        config: &Config,
        prompt: &str,
        session_configured_event: &SessionConfiguredEvent,
    ) {
        const VERSION: &str = codex_utils_build_info::CODEX_VERSION;
        stderrln!(self, "OpenAI Codex v{VERSION}\n--------");
        for (key, value) in config_summary_entries(config, session_configured_event) {
            stderrln!(self, "{} {}", format!("{key}:").style(self.bold), value);
        }
        stderrln!(self, "--------");
        stderrln!(self, "{}\n{}", "user".style(self.cyan), prompt);
    }

    fn process_server_notification(&mut self, mut notification: ServerNotification) -> CodexStatus {
        let live_item = match &notification {
            ServerNotification::AgentMessageDelta(event) => Some(event.item_id.as_str()),
            ServerNotification::CommandExecutionOutputDelta(event) => Some(event.item_id.as_str()),
            ServerNotification::ItemCompleted(event) => Some(event.item.id()),
            _ => None,
        };
        if self.live_item.as_deref() != live_item {
            self.finish_live_line();
        }
        if let ServerNotification::TurnCompleted(event) = &mut notification {
            // Completed outcomes and displayed prefixes are separate evidence:
            // a silent tool, even one whose start was dropped, can be recovered.
            for item in std::mem::take(&mut event.turn.items) {
                if self.stderr.cancelled() {
                    return CodexStatus::InitiateShutdown;
                }
                if crate::event_processor::item_is_in_progress(&item)
                    || self.terminal_items.contains(item.id())
                {
                    continue;
                }
                if matches!(&item, ThreadItem::AgentMessage { .. })
                    && !self.live_output.contains_key(item.id())
                {
                    if self.streamed_final_message.observe(&item) {
                        self.final_message_rendered = false;
                    }
                } else {
                    self.render_item_completed(item, true);
                }
            }
            self.clear_live_output();
        } else if matches!(&notification, ServerNotification::TurnStarted(_)) {
            self.clear_live_output();
        }
        if let ServerNotification::TurnCompleted(notification) = &notification
            && let Some(assessment) = notification
                .timing
                .as_ref()
                .or(notification.turn.timing.as_ref())
                .and_then(|timing| timing.completion_assessment.as_ref())
        {
            // Optional warnings can be dropped; terminal metadata cannot. Keep
            // diagnostics on stderr, never in canonical stdout or answer files.
            if let Some(message) = assessment.verification_warning()
                && !self.displayed_warnings.contains(&message)
            {
                // Persistence diagnostics may already have been emitted as
                // individual warnings rather than the combined assessment.
                let mut missing = assessment.clone();
                missing
                    .failed_checks
                    .retain(|check| !self.displayed_warnings.contains(check));
                missing
                    .verification_gaps
                    .retain(|gap| !self.displayed_warnings.contains(gap));
                if let Some(message) = missing.verification_warning() {
                    self.process_warning(message);
                }
            }
        }
        match notification {
            ServerNotification::ConfigWarning(notification) => {
                let details = notification
                    .details
                    .map(|details| format!(" ({details})"))
                    .unwrap_or_default();
                stderrln!(self,
                    "{} {}{}",
                    "warning:".style(self.yellow).style(self.bold),
                    notification.summary,
                    details
                );
                CodexStatus::Running
            }
            ServerNotification::Warning(notification) => self.process_warning(notification.message),
            ServerNotification::Error(notification) => {
                if !notification.will_retry && !notification.error.message.trim().is_empty() {
                    self.last_non_retry_error = Some((
                        notification.turn_id.clone(),
                        notification.error.message.clone(),
                    ));
                }
                stderrln!(self,
                    "{} {}",
                    "ERROR:".style(self.red).style(self.bold),
                    notification.error
                );
                CodexStatus::Running
            }
            ServerNotification::DeprecationNotice(notification) => {
                stderrln!(self,
                    "{} {}",
                    "deprecated:".style(self.yellow).style(self.bold),
                    notification.summary
                );
                if let Some(details) = notification.details {
                    stderrln!(self, "{}", details.style(self.dimmed));
                }
                CodexStatus::Running
            }
            ServerNotification::HookStarted(notification) => {
                stderrln!(self,
                    "{} {}",
                    "hook:".style(self.bold),
                    format!("{:?}", notification.run.event_name).style(self.dimmed)
                );
                CodexStatus::Running
            }
            ServerNotification::HookCompleted(notification) => {
                stderrln!(self,
                    "{} {} {:?}",
                    "hook:".style(self.bold),
                    format!("{:?}", notification.run.event_name).style(self.dimmed),
                    notification.run.status
                );
                CodexStatus::Running
            }
            ServerNotification::ItemStarted(notification) => {
                self.render_item_started(&notification.item);
                CodexStatus::Running
            }
            ServerNotification::ItemCompleted(notification) => {
                self.render_item_completed(notification.item, false);
                CodexStatus::Running
            }
            ServerNotification::AgentMessageDelta(notification) => {
                self.render_live_text(
                    &notification.item_id,
                    notification.delta,
                    "codex (streaming)",
                );
                CodexStatus::Running
            }
            ServerNotification::CommandExecutionOutputDelta(notification) => {
                self.render_live_text(
                    &notification.item_id,
                    notification.delta,
                    "output (streaming)",
                );
                CodexStatus::Running
            }
            ServerNotification::McpToolCallProgress(notification) => {
                let (message, truncated) = bounded_progress_text(notification.message);
                let progress = match (notification.progress, notification.total) {
                    (Some(progress), Some(total)) => format!(" ({progress}/{total})"),
                    (Some(progress), None) => format!(" ({progress})"),
                    _ => String::new(),
                };
                stderrln!(self,
                    "{} {}{progress}: {message}{}",
                    "mcp progress:".style(self.cyan),
                    notification.item_id,
                    if truncated { " [truncated]" } else { "" },
                );
                CodexStatus::Running
            }
            ServerNotification::ModelRerouted(notification) => {
                stderrln!(self,
                    "{} {} -> {}",
                    "model rerouted:".style(self.yellow).style(self.bold),
                    notification.from_model,
                    notification.to_model
                );
                CodexStatus::Running
            }
            ServerNotification::ModelVerification(_) => CodexStatus::Running,
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                self.last_total_token_usage = Some(notification.token_usage);
                CodexStatus::Running
            }
            ServerNotification::TurnCompleted(notification) => match notification.turn.status {
                TurnStatus::Completed => {
                    if let Some(message) =
                        crate::event_processor::authoritative_final_message(&notification)
                    {
                        self.final_message_rendered &=
                            self.streamed_final_message.message() == message;
                        self.final_message = self.streamed_final_message.accept_receipt(message);
                    } else {
                        self.final_message = self.streamed_final_message.take_message();
                    }
                    self.emit_final_message_on_shutdown = true;
                    CodexStatus::InitiateShutdown
                }
                TurnStatus::Failed => {
                    self.final_message = None;
                    self.final_message_rendered = false;
                    self.emit_final_message_on_shutdown = false;
                    let detailed = notification
                        .turn
                        .error
                        .as_ref()
                        .filter(|error| !error.message.trim().is_empty());
                    let already_reported =
                        self.last_non_retry_error
                            .as_ref()
                            .is_some_and(|(turn_id, message)| {
                                turn_id == &notification.turn.id
                                    && detailed.is_none_or(|error| message == &error.message)
                            });
                    if !already_reported {
                        let message = detailed.map(|error| error.message.as_str()).unwrap_or("Turn failed. No error details were provided; partial output was retained.");
                        stderrln!(self, "{} {}", "ERROR:".style(self.red).style(self.bold), message);
                        self.last_non_retry_error =
                            Some((notification.turn.id.clone(), message.to_string()));
                    }
                    CodexStatus::InitiateShutdown
                }
                TurnStatus::Interrupted => {
                    self.final_message = None;
                    self.final_message_rendered = false;
                    self.emit_final_message_on_shutdown = false;
                    stderrln!(self, "{}", "turn interrupted".style(self.dimmed));
                    CodexStatus::InitiateShutdown
                }
                TurnStatus::InProgress => CodexStatus::Running,
            },
            ServerNotification::TurnDiffUpdated(notification) => {
                if !notification.diff.trim().is_empty() {
                    stderrln!(self, "{}", notification.diff);
                }
                CodexStatus::Running
            }
            ServerNotification::TurnPlanUpdated(notification) => {
                if let Some(explanation) = notification.explanation {
                    stderrln!(self, "{}", explanation.style(self.italic));
                }
                for step in notification.plan {
                    match step.status {
                        codex_app_server_protocol_types::TurnPlanStepStatus::Completed => {
                            stderrln!(self, "  {} {}", "✓".style(self.green), step.step);
                        }
                        codex_app_server_protocol_types::TurnPlanStepStatus::InProgress => {
                            stderrln!(self, "  {} {}", "→".style(self.cyan), step.step);
                        }
                        codex_app_server_protocol_types::TurnPlanStepStatus::Pending => {
                            stderrln!(self,
                                "  {} {}",
                                "•".style(self.dimmed),
                                step.step.style(self.dimmed)
                            );
                        }
                    }
                }
                CodexStatus::Running
            }
            ServerNotification::TurnStarted(_) => {
                self.displayed_warnings.clear();
                self.streamed_final_message = Default::default();
                self.final_message = None;
                self.final_message_rendered = false;
                self.emit_final_message_on_shutdown = false;
                self.last_total_token_usage = None;
                self.terminal_items.clear();
                self.displayed_command_starts.clear();
                self.terminal_items_limit_reported = false;
                self.last_non_retry_error = None;
                CodexStatus::Running
            }
            _ => CodexStatus::Running,
        }
    }

    fn process_warning(&mut self, message: String) -> CodexStatus {
        self.finish_live_line();
        if self.displayed_warnings.contains(&message) {
            return CodexStatus::Running;
        }
        // Bound both entry count and retained bytes. Oversize diagnostics still
        // print; they simply do not participate in replay deduplication.
        if message.len() <= 16 * 1024 {
            if self.displayed_warnings.len() == 64 {
                self.displayed_warnings.pop_front();
            }
            self.displayed_warnings.push_back(message.clone());
        }
        stderrln!(self,
            "{} {message}",
            "warning:".style(self.yellow).style(self.bold)
        );
        CodexStatus::Running
    }

    fn process_event_stream_error(&mut self, message: String) {
        self.clear_live_output();
        self.final_message = None;
        self.final_message_rendered = false;
        self.emit_final_message_on_shutdown = false;
        stderrln!(self, "{} {message}", "ERROR:".style(self.red).style(self.bold));
    }

    fn take_output_error(&mut self) -> Option<std::io::Error> {
        self.stderr.take_error()
    }

    fn process_invocation_error(&mut self, message: String) {
        stderrln!(self, "Session finalization failed: {message}");
    }

    fn print_final_stdout(&mut self) -> std::io::Result<()> {
        self.finish_live_line();

        let mut stdout_result = Ok(());
        if should_print_final_message_to_stdout(
            self.emit_final_message_on_shutdown
                .then_some(self.final_message.as_deref())
                .flatten(),
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        ) && let Some(message) = self.final_message.as_deref()
        {
            stdout_result = write_final_message(&mut std::io::stdout().lock(), message);
        } else if should_print_final_message_to_tty(
            self.emit_final_message_on_shutdown
                .then_some(self.final_message.as_deref())
                .flatten(),
            self.final_message_rendered,
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        ) && let Some(message) = self.final_message.as_deref()
        {
            stderrln!(self,
                "{}\n{}",
                "codex".style(self.italic).style(self.magenta),
                message
            );
        }
        if let Some(usage) = &self.last_total_token_usage {
            stderrln!(self, "{}", format_token_usage(usage).style(self.dimmed));
        }
        stdout_result
    }

    fn print_final_output(
        &mut self,
        output: Option<codex_file_system::BoundOutput>,
    ) -> std::io::Result<()> {
        if self.emit_final_message_on_shutdown
            && let (Some(path), Some(output)) = (self.last_message_path.as_deref(), output)
            && handle_last_message(self.final_message.as_deref(), path, output)?
        {
            stderrln!(self, "{}", no_last_message_warning(path));
        }
        Ok(())
    }
}

/// Writes the final answer to stdout. Unlike `println!`, a closed reader
/// (for example `codex exec ... | head`) becomes an error exit instead of a panic.
fn write_final_message(output: &mut impl std::io::Write, message: &str) -> std::io::Result<()> {
    writeln!(output, "{message}")
        .and_then(|()| output.flush())
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("failed to write final message to stdout: {error}"),
            )
        })
}

fn config_summary_entries(
    config: &Config,
    session_configured_event: &SessionConfiguredEvent,
) -> Vec<(&'static str, String)> {
    let mut entries = vec![
        (
            "workdir",
            session_configured_event.cwd.display().to_string(),
        ),
        ("model", session_configured_event.model.clone()),
        (
            "provider",
            session_configured_event.model_provider_id.clone(),
        ),
        (
            "approval",
            session_configured_event.approval_policy.to_string(),
        ),
        (
            "sandbox",
            summarize_permission_profile(
                &session_configured_event.permission_profile,
                &session_configured_event.cwd,
                config.effective_workspace_roots().as_slice(),
            ),
        ),
    ];
    entries.push((
        "reasoning effort",
        session_configured_event
            .reasoning_effort
            .as_ref()
            .map(std::string::ToString::to_string)
            .unwrap_or_else(|| "none".to_string()),
    ));
    entries.push((
        "reasoning summaries",
        config
            .model_reasoning_summary
            .map(|summary| summary.to_string())
            .unwrap_or_else(|| "none".to_string()),
    ));
    entries.push((
        "session id",
        session_configured_event.session_id.to_string(),
    ));
    entries
}

fn format_token_usage(usage: &ThreadTokenUsage) -> String {
    let usage: codex_protocol::protocol::TokenUsage = usage.total.clone().into();
    FinalOutput::from(usage).to_string()
}

fn should_print_final_message_to_stdout(
    final_message: Option<&str>,
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
) -> bool {
    final_message.is_some() && !(stdout_is_terminal && stderr_is_terminal)
}

fn should_print_final_message_to_tty(
    final_message: Option<&str>,
    final_message_rendered: bool,
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
) -> bool {
    final_message.is_some() && !final_message_rendered && stdout_is_terminal && stderr_is_terminal
}

