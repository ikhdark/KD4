//! Tracing log export into the local SQLite log database.
//!
//! This module provides a `tracing_subscriber::Layer` that captures events,
//! formats each one into a `LogEntry`, and sends entries to a bounded background
//! queue. The background task inserts into the dedicated `logs` SQLite database
//! in batches to keep logging overhead low.
//!
//! ## Usage
//!
//! ```text
//! use codex_state::log_db;
//! use tracing_subscriber::prelude::*;
//!
//! # async fn example(state_db: std::sync::Arc<codex_state::StateRuntime>) {
//! let layer = log_db::start(state_db);
//! let _ = tracing_subscriber::registry()
//!     .with(layer)
//!     .try_init();
//! # }
//! ```

use std::collections::VecDeque;
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;
use tracing::Event;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::level_filters::LevelFilter;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;
use tracing_subscriber::Layer;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::format::DefaultFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::registry::LookupSpan;
use uuid::Uuid;

use crate::LogEntry;
use crate::StateRuntime;
use crate::runtime::LogRetentionScope;

const LOG_QUEUE_CAPACITY: usize = 512;
const LOG_BATCH_SIZE: usize = 128;
// The queue has a bounded count; cap the variable-size body in each slot.
// Flush very large batches sooner without changing normal count-based batching.
const MAX_LOG_BODY_BYTES: usize = 64 * 1024;
const TARGET_LOG_BATCH_BODY_BYTES: usize = 2 * 1024 * 1024;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// Longest a request handler waits in [`LogDbLayer::flush_within`] for queued log inserts to settle
/// before proceeding without confirmation. A healthy flush completes in milliseconds; the bound only
/// matters when the log database is locked and each queued insert batch waits out the SQLite busy
/// timeout.
pub const REQUEST_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const SQLX_LOG_TARGETS: [&str; 3] = ["sqlx", "sqlx_core", "sqlx_sqlite"];
// Span records are diagnostic history, not an unbounded event log. Retain the
// newest UTF-8 suffix; thread identity is stored separately in SpanLogContext.
const MAX_SPAN_FIELDS_BYTES: usize = 16 * 1024;

pub fn default_filter() -> Targets {
    Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_targets(SQLX_LOG_TARGETS.map(|target| (format!("{target}::"), LevelFilter::OFF)))
        .with_target("codex_http_client::transport", LevelFilter::OFF)
        .with_target("hyper_util", LevelFilter::WARN)
        // Per-frame HTTP/2 traces would fill the per-process row budget and
        // evict every other row; h2's protocol anomalies are WARN.
        .with_target("h2", LevelFilter::WARN)
        .with_target("log", LevelFilter::OFF)
        .with_target("codex_otel.log_only", LevelFilter::OFF)
        .with_target("codex_otel.trace_safe", LevelFilter::OFF)
        .with_target("rmcp::service", LevelFilter::INFO)
        .with_target("codex_core::post_sampling_token_estimate", LevelFilter::OFF)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogSinkQueueConfig {
    pub queue_capacity: usize,
    pub batch_size: usize,
    pub flush_interval: Duration,
}

impl Default for LogSinkQueueConfig {
    fn default() -> Self {
        Self {
            queue_capacity: LOG_QUEUE_CAPACITY,
            batch_size: LOG_BATCH_SIZE,
            flush_interval: LOG_FLUSH_INTERVAL,
        }
    }
}

impl LogSinkQueueConfig {
    fn normalized(self) -> Self {
        Self {
            queue_capacity: self.queue_capacity.clamp(1, tokio::sync::Semaphore::MAX_PERMITS),
            batch_size: self.batch_size.max(1),
            flush_interval: if self.flush_interval.is_zero()
                || tokio::time::Instant::now().checked_add(self.flush_interval).is_none()
            {
                LOG_FLUSH_INTERVAL
            } else {
                self.flush_interval
            },
        }
    }
}

pub struct LogDbLayer {
    sender: mpsc::Sender<LogDbCommand>,
    has_write_failure: Arc<AtomicBool>,
    process_uuid: String,
}

pub fn start(state_db: std::sync::Arc<StateRuntime>) -> LogDbLayer {
    LogDbLayer::start(state_db)
}

impl Clone for LogDbLayer {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            has_write_failure: self.has_write_failure.clone(),
            process_uuid: self.process_uuid.clone(),
        }
    }
}

impl LogDbLayer {
    pub fn start(state_db: std::sync::Arc<StateRuntime>) -> Self {
        Self::start_with_config(state_db, LogSinkQueueConfig::default())
    }

    pub fn start_with_config(
        state_db: std::sync::Arc<StateRuntime>,
        config: LogSinkQueueConfig,
    ) -> Self {
        let config = config.normalized();
        let (sender, receiver) = mpsc::channel(config.queue_capacity);
        let has_write_failure = Arc::new(AtomicBool::new(false));
        tokio::spawn(run_inserter(
            state_db,
            receiver,
            config,
            has_write_failure.clone(),
        ));
        Self {
            sender,
            has_write_failure,
            process_uuid: current_process_log_uuid().to_string(),
        }
    }

    /// Whether this writer has lost logs or stopped, making SQLite incomplete for feedback.
    /// This remains true after subsequent successful writes and explicit flushes.
    pub fn has_write_failure(&self) -> bool {
        self.has_write_failure.load(Ordering::Relaxed) || self.sender.is_closed()
    }

    /// Wait for queued inserts and report a pending insertion failure, unless another flush
    /// has already claimed it.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(LogDbCommand::Flush(tx))
            .await
            .map_err(|_| anyhow::anyhow!("log inserter is closed"))?;
        let failure = rx
            .await
            .map_err(|_| anyhow::anyhow!("log inserter stopped before acknowledging flush"))?;
        let Some(failure) = failure else {
            return Ok(());
        };
        // Claim in the same poll that returns the error. Dropping an unread
        // reply (or cancelling while waiting for the lock) does not consume it.
        failure.lock().await.take().map_or(Ok(()), Err)
    }

    /// Like [`Self::flush`], but gives up after `timeout` (including time spent waiting for queue
    /// admission). The Flush command is serialized behind every queued insert batch, and each batch
    /// can wait the SQLite busy timeout when the log database is locked, so an unbounded flush lets a
    /// stalled log database stall callers that only need the buffered entries to settle on a
    /// best-effort basis. If the command was admitted, giving up only abandons the wait;
    /// the command still runs and leaves any unclaimed insertion failure available to later flushes.
    pub async fn flush_within(&self, timeout: Duration) -> anyhow::Result<()> {
        tokio::time::timeout(timeout, self.flush())
            .await
            .map_err(|_| {
                anyhow::anyhow!("timed out after {timeout:?} waiting for queued log inserts")
            })?
    }
}

impl<S> Layer<S> for LogDbLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &Attributes<'_>,
        id: &Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = SpanFieldVisitor::default();
        attrs.record(&mut visitor);

        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanLogContext {
                formatted_fields: format_span_fields(String::new(), attrs),
                thread_id: visitor.thread_id,
            });
        }
    }

    fn on_record(
        &self,
        id: &Id,
        values: &Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = SpanFieldVisitor::default();
        values.record(&mut visitor);

        if let Some(span) = ctx.span(id) {
            let mut extensions = span.extensions_mut();
            if let Some(log_context) = extensions.get_mut::<SpanLogContext>() {
                if visitor.thread_id.is_some() {
                    log_context.thread_id = visitor.thread_id;
                }
                log_context.formatted_fields =
                    format_span_fields(std::mem::take(&mut log_context.formatted_fields), values);
            } else {
                extensions.insert(SpanLogContext {
                    formatted_fields: format_span_fields(String::new(), values),
                    thread_id: visitor.thread_id,
                });
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let metadata = event.metadata();
        // The inserter and SQLx worker threads must never feed their diagnostics
        // back into the same database, even without an outer target filter.
        if metadata
            .target()
            .split("::")
            .next()
            .is_some_and(|target| SQLX_LOG_TARGETS.contains(&target))
        {
            return;
        }
        // `tracing-log` checks filters with the original log target before
        // dispatching an event whose tracing target is `log`, so the outer
        // target filter cannot reliably reject these bridged events.
        if matches!(metadata.target(), "log" | "codex_state::log_batch_observation" | "codex_storage_runtime")
        {
            return;
        }

        // The SDK emits DEBUG timer meta-events every second per process; these
        // were over 30% of retained logs in measured high-fanout Codex environments.
        if metadata.target() == "opentelemetry_sdk"
            && matches!(
                *metadata.level(),
                tracing::Level::TRACE | tracing::Level::DEBUG
            )
        {
            return;
        }

        let Ok(permit) = self.sender.try_reserve() else {
            self.has_write_failure.store(true, Ordering::Relaxed);
            return;
        };
        let mut visitor = SpanFieldVisitor::default();
        event.record(&mut visitor);
        let thread_id = visitor
            .thread_id
            .unwrap_or_else(|| event_thread_id(event, &ctx));
        let feedback_log_body = format_feedback_log_body(event, &ctx);

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| Duration::from_secs(0));
        let entry = LogEntry {
            ts: now.as_secs() as i64,
            ts_nanos: now.subsec_nanos() as i64,
            level: metadata.level().as_str().to_string(),
            target: metadata.target().to_string(),
            message: None,
            feedback_log_body: Some(feedback_log_body),
            thread_id,
            process_uuid: Some(self.process_uuid.clone()),
            module_path: metadata.module_path().map(ToString::to_string),
            file: metadata.file().map(ToString::to_string),
            line: metadata.line().map(|line| line as i64),
        };

        permit.send(LogDbCommand::Entry(Box::new(entry)));
    }
}

// Flush replies share a claim on the error at their queue barrier, not on
// whatever error the inserter might record next.
type InsertErrorClaim = Arc<Mutex<Option<anyhow::Error>>>;

enum LogDbCommand {
    Entry(Box<LogEntry>),
    Flush(oneshot::Sender<Option<InsertErrorClaim>>),
}

#[derive(Debug)]
struct SpanLogContext {
    formatted_fields: String,
    thread_id: Option<Option<String>>,
}

#[derive(Default)]
struct SpanFieldVisitor {
    // Some(None) is a present, oversized ID. Do not misattribute such an
    // event to an ancestor or invent an ID by truncating into another one.
    thread_id: Option<Option<String>>,
}

impl SpanFieldVisitor {
    fn record_field(&mut self, field: &Field, value: fmt::Arguments<'_>) {
        if field.name() == "thread_id" && self.thread_id.is_none() {
            let mut id = LogBodyPrefix::new(4 * 1024);
            self.thread_id = Some(id.write_fmt(value).ok().map(|()| id.text));
        }
    }
}

impl Visit for SpanFieldVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_field(field, format_args!("{value}"));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_field(field, format_args!("{value}"));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_field(field, format_args!("{value}"));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_field(field, format_args!("{value}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_field(field, format_args!("{value}"));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.record_field(field, format_args!("{value}"));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_field(field, format_args!("{value:?}"));
    }
}

fn event_thread_id<S>(
    event: &Event<'_>,
    ctx: &tracing_subscriber::layer::Context<'_, S>,
) -> Option<String>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    for span in ctx.event_scope(event)? {
        let extensions = span.extensions();
        if let Some(log_context) = extensions.get::<SpanLogContext>()
            && let Some(thread_id) = &log_context.thread_id
        {
            return thread_id.clone();
        }
    }
    None
}

fn format_feedback_log_body<S>(
    event: &Event<'_>,
    ctx: &tracing_subscriber::layer::Context<'_, S>,
) -> String
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    const MARKER: &str = "[log body truncated]";
    // Leave room for the message first, but retain the existing span: message
    // layout. Deep or verbose span context must not crowd the event out.
    let mut message = LogBodyPrefix::new(MAX_LOG_BODY_BYTES);
    let _ = DefaultFields::default().format_fields(Writer::new(&mut message), event);
    if message.truncated {
        let end = message.text.floor_char_boundary(MAX_LOG_BODY_BYTES - MARKER.len());
        message.text.truncate(end);
        message.text.push_str(MARKER);
        return message.text;
    }
    if let Some(scope) = ctx.event_scope(event) {
        let available = MAX_LOG_BODY_BYTES - message.text.len();
        let mut context = LogBodyPrefix::new(available);
        for span in scope.from_root() {
            let extensions = span.extensions();
            let result = match extensions.get::<SpanLogContext>() {
                Some(log) if !log.formatted_fields.is_empty() => {
                    write!(context, "{}{{{}}}:", span.metadata().name(), log.formatted_fields)
                }
                _ => write!(context, "{}:", span.metadata().name()),
            };
            if result.is_err() {
                break;
            }
        }
        if !context.text.is_empty() && context.text.len() == available {
            context.truncated = true;
        }
        if context.truncated {
            // Preserve a complete event even if only a few bytes remain.
            if available < MARKER.len() {
                return message.text;
            }
            let budget = available.saturating_sub(MARKER.len() + 1);
            context.text.truncate(context.text.floor_char_boundary(budget));
        }
        if !context.text.is_empty() {
            context.text.push(' ');
        }
        context.text.push_str(&message.text);
        if context.truncated {
            context.text.push_str(MARKER);
        }
        return context.text;
    }
    message.text
}

struct LogBodyPrefix {
    text: String,
    limit: usize,
    truncated: bool,
}

impl LogBodyPrefix {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            truncated: false,
        }
    }
}

impl fmt::Write for LogBodyPrefix {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.truncated {
            return Err(fmt::Error);
        }
        let remaining = self.limit - self.text.len();
        if text.len() <= remaining {
            self.text.push_str(text);
            return Ok(());
        }
        let mut end = remaining;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&text[..end]);
        self.truncated = true;
        Err(fmt::Error)
    }
}

const SPAN_TRUNCATION_MARKER: &str = "[earlier span fields truncated] ";
const SPAN_FORMAT_STOP_MARKER: &str = " [span formatting stopped]";

fn format_span_fields<R: RecordFields>(previous: String, fields: R) -> String {
    let mut tail = SpanFieldsTail {
        bytes: VecDeque::from(previous.into_bytes()),
        truncated: false,
        work_remaining: MAX_LOG_BODY_BYTES,
        stopped: false,
    };
    if !tail.bytes.is_empty() {
        let _ = tail.write_char(' ');
    }
    let _ = DefaultFields::default().format_fields(Writer::new(&mut tail), fields);
    if tail.stopped {
        tail.keep_suffix(
            MAX_SPAN_FIELDS_BYTES
                - SPAN_FORMAT_STOP_MARKER.len()
                - if tail.truncated { SPAN_TRUNCATION_MARKER.len() } else { 0 },
        );
    }
    if tail.truncated {
        for byte in SPAN_TRUNCATION_MARKER.bytes().rev() {
            tail.bytes.push_front(byte);
        }
    }
    if tail.stopped {
        tail.bytes.extend(SPAN_FORMAT_STOP_MARKER.bytes());
    }
    String::from_utf8(Vec::from(tail.bytes))
        .unwrap_or_else(|_| unreachable!("span fields contain only valid UTF-8"))
}

// Retain the same newest suffix as before, without allocating the whole
// formatted record or repeatedly copying the retained prefix.
struct SpanFieldsTail {
    bytes: VecDeque<u8>,
    truncated: bool,
    work_remaining: usize,
    stopped: bool,
}

impl SpanFieldsTail {
    fn keep_suffix(&mut self, limit: usize) {
        let excess = self.bytes.len().saturating_sub(limit);
        self.bytes.drain(..excess);
        while self.bytes.front().is_some_and(|byte| *byte & 0xc0 == 0x80) {
            self.bytes.pop_front();
        }
    }
}

impl fmt::Write for SpanFieldsTail {
    fn write_str(&mut self, mut text: &str) -> fmt::Result {
        // A contiguous large value still contributes its suffix. Bound work for
        // formatters that instead emit an arbitrarily long stream of fragments.
        let cost = text.len().min(MAX_SPAN_FIELDS_BYTES) + 1;
        if self.stopped || cost > self.work_remaining {
            self.stopped = true;
            return Err(fmt::Error);
        }
        self.work_remaining -= cost;
        if !self.truncated && text.len() > MAX_SPAN_FIELDS_BYTES - self.bytes.len() {
            self.truncated = true;
        }
        let limit = MAX_SPAN_FIELDS_BYTES
            - if self.truncated { SPAN_TRUNCATION_MARKER.len() } else { 0 };
        if text.len() >= limit {
            let mut start = text.len() - limit;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            self.bytes.clear();
            text = &text[start..];
        } else {
            self.keep_suffix(limit - text.len());
        }
        self.bytes.extend(text.bytes());
        Ok(())
    }
}

fn current_process_log_uuid() -> &'static str {
    static PROCESS_LOG_UUID: OnceLock<String> = OnceLock::new();
    PROCESS_LOG_UUID.get_or_init(|| {
        let pid = std::process::id();
        let process_uuid = Uuid::new_v4();
        format!("pid:{pid}:{process_uuid}")
    })
}

async fn run_inserter(
    state_db: std::sync::Arc<StateRuntime>,
    mut receiver: mpsc::Receiver<LogDbCommand>,
    config: LogSinkQueueConfig,
    has_write_failure: Arc<AtomicBool>,
) {
    let mut buffer = Vec::with_capacity(config.batch_size.min(LOG_BATCH_SIZE));
    let mut buffered_body_bytes = 0;
    let mut insert_error = None;
    let mut ticker = tokio::time::interval(config.flush_interval);
    // Flush once after a stall, then wait a full interval rather than replaying
    // elapsed ticks and reopening retention retries back-to-back.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_retention = Some(LogRetentionScope::for_reconciliation());
    let mut continuations = VecDeque::new();
    let mut maintenance = None;
    let mut resume_on_tick = false;
    // Consume the immediate startup tick so entries flush after the interval.
    ticker.tick().await;
    start_retention_maintenance(
        &state_db,
        &mut continuations,
        &mut pending_retention,
        &mut maintenance,
    );
    loop {
        tokio::select! {
            maybe_command = receiver.recv() => {
                match maybe_command {
                    Some(LogDbCommand::Entry(entry)) => {
                        buffered_body_bytes += entry.feedback_log_body.as_ref().map_or(0, String::len);
                        buffer.push(*entry);
                        if tracing::enabled!(target: "codex_state::log_batch_observation", tracing::Level::TRACE)
                            && let Some(thread_id) = buffer.last().and_then(|entry| entry.thread_id.as_deref())
                        {
                            tracing::trace!(
                                target: "codex_state::log_batch_observation",
                                thread_id,
                                pending_entries = buffer.len(),
                                batch_limit = config.batch_size,
                                "log_entry_buffered"
                            );
                        }
                        if buffer.len() >= config.batch_size
                            || buffered_body_bytes >= TARGET_LOG_BATCH_BODY_BYTES
                        {
                            buffered_body_bytes = 0;
                            merge_pending_retention(
                                &state_db,
                                &mut pending_retention,
                                flush(&state_db, &mut buffer, &mut insert_error, &has_write_failure).await,
                            );
                        }
                    }
                    Some(LogDbCommand::Flush(reply)) => {
                        buffered_body_bytes = 0;
                        merge_pending_retention(
                            &state_db,
                            &mut pending_retention,
                            flush(&state_db, &mut buffer, &mut insert_error, &has_write_failure).await,
                        );
                        let _ = reply.send(insert_error.clone());
                    }
                    None => {
                        merge_pending_retention(
                            &state_db,
                            &mut pending_retention,
                            flush(&state_db, &mut buffer, &mut insert_error, &has_write_failure).await,
                        );
                        break;
                    }
                }
            }
            _ = ticker.tick() => {
                buffered_body_bytes = 0;
                resume_on_tick = false;
                merge_pending_retention(
                    &state_db,
                    &mut pending_retention,
                    flush(&state_db, &mut buffer, &mut insert_error, &has_write_failure).await,
                );
            }
            maintenance_result = async {
                if let Some(handle) = maintenance.as_mut() {
                    Some(handle.await)
                } else {
                    None
                }
            }, if maintenance.is_some() => {
                maintenance = None;
                let Some(maintenance_result) = maintenance_result else {
                    continue;
                };
                let unfinished = settle_retention_maintenance(&state_db, maintenance_result);
                resume_on_tick = unfinished.is_some();
                continuations.extend(unfinished);
            }
        }
        if !resume_on_tick {
            start_retention_maintenance(
                &state_db,
                &mut continuations,
                &mut pending_retention,
                &mut maintenance,
            );
        }
    }

    if let Some(handle) = maintenance.take() {
        continuations.extend(settle_retention_maintenance(&state_db, handle.await));
    }
    // Preserve the final cleanup opportunity after the queue closes. Keep
    // each quantum bounded and yield between quanta, even without the ticker.
    for mut scope in continuations.into_iter().chain(pending_retention) {
        loop {
            state_db.record_log_retention_event("cleanup_started");
            match state_db.prune_log_retention(&mut scope).await {
                Ok(true) => {
                    state_db.record_log_retention_event("cleanup_completed");
                    break;
                }
                Ok(false) => {
                    state_db.record_log_retention_event("cleanup_progress_pending");
                    tokio::task::yield_now().await;
                }
                Err(_err) => {
                    state_db.record_log_retention_event("cleanup_failed");
                    break;
                }
            }
        }
    }
}

type RetentionResult = (LogRetentionScope, anyhow::Result<bool>);

fn settle_retention_maintenance(
    state_db: &StateRuntime,
    result: Result<RetentionResult, tokio::task::JoinError>,
) -> Option<LogRetentionScope> {
    match result {
        Ok((_scope, Ok(true))) => {
            state_db.record_log_retention_event("cleanup_completed");
            None
        }
        Ok((scope, Ok(false))) => {
            state_db.record_log_retention_event("cleanup_progress_pending");
            Some(scope)
        }
        Ok((scope, Err(_err))) => {
            state_db.record_log_retention_event("cleanup_failed");
            state_db.record_log_retention_event("cleanup_retry_pending");
            Some(scope)
        }
        Err(_join_err) => {
            state_db.record_log_retention_event("cleanup_failed");
            state_db.record_log_retention_event("cleanup_retry_pending");
            Some(LogRetentionScope::for_reconciliation())
        }
    }
}

fn merge_pending_retention(
    state_db: &StateRuntime,
    pending: &mut Option<LogRetentionScope>,
    scope: Option<LogRetentionScope>,
) {
    let Some(scope) = scope else {
        return;
    };
    if let Some(pending) = pending.as_mut() {
        pending.merge(scope);
        state_db.record_log_retention_event("cleanup_coalesced");
    } else {
        *pending = Some(scope);
    }
}

fn start_retention_maintenance(
    state_db: &std::sync::Arc<StateRuntime>,
    continuations: &mut VecDeque<LogRetentionScope>,
    pending: &mut Option<LogRetentionScope>,
    maintenance: &mut Option<tokio::task::JoinHandle<RetentionResult>>,
) {
    if maintenance.is_some() {
        return;
    }
    // Let new dirty keys make progress alongside a long-running reconciliation
    // without allowing an unbounded queue of parked work or resetting either cursor.
    if continuations.len() < 2
        && let Some(scope) = pending.take()
    {
        continuations.push_back(scope);
    }
    let Some(mut scope) = continuations.pop_front() else {
        return;
    };
    state_db.record_log_retention_event("cleanup_started");
    let state_db = std::sync::Arc::clone(state_db);
    *maintenance = Some(tokio::spawn(async move {
        let result = state_db.prune_log_retention(&mut scope).await;
        (scope, result)
    }));
}

async fn flush(
    state_db: &StateRuntime,
    buffer: &mut Vec<LogEntry>,
    insert_error: &mut Option<InsertErrorClaim>,
    has_write_failure: &AtomicBool,
) -> Option<LogRetentionScope> {
    if buffer.is_empty() {
        return None;
    }
    let result = state_db
        .insert_logs_deferred_retention(buffer.as_slice())
        .await;
    // Logging remains best-effort; replay after an ambiguous commit could
    // duplicate entries. Retain capacity and surface failure to explicit flush.
    buffer.clear();
    match result {
        Ok(scope) => Some(scope),
        Err(error) => {
            has_write_failure.store(true, Ordering::Relaxed);
            if let Some(claim) = insert_error.as_mut().and_then(Arc::get_mut) {
                // With no outstanding replies, coalesce failures as before,
                // or reuse the empty slot if its previous error was claimed.
                claim.get_mut().get_or_insert(error);
            } else {
                // An older reply cannot claim an error after its own barrier.
                // Keep that reply's slot intact and publish a new one.
                *insert_error = Some(Arc::new(Mutex::new(Some(error))));
            }
            None
        }
    }
}


