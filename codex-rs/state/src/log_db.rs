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

mod body_format;
mod inserter;

use std::sync::OnceLock;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::Event;
use tracing::level_filters::LevelFilter;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::registry::LookupSpan;
use uuid::Uuid;

use crate::LogEntry;
use crate::StateRuntime;
use body_format::SpanFieldVisitor;
use body_format::SpanLogContext;
use body_format::event_thread_id;
use body_format::format_feedback_log_body;
use body_format::format_span_fields;
use inserter::LogDbCommand;
use inserter::run_inserter;

const LOG_QUEUE_CAPACITY: usize = 512;
const LOG_BATCH_SIZE: usize = 128;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// Longest a request handler waits in [`LogDbLayer::flush_within`] for queued log inserts to settle
/// before proceeding without confirmation. A healthy flush completes in milliseconds; the bound only
/// matters when the log database is locked and each queued insert batch waits out the SQLite busy
/// timeout.
pub const REQUEST_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const SQLX_LOG_TARGETS: [&str; 3] = ["sqlx", "sqlx_core", "sqlx_sqlite"];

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
    process_uuid: String,
}

pub fn start(state_db: std::sync::Arc<StateRuntime>) -> LogDbLayer {
    LogDbLayer::start(state_db)
}

impl Clone for LogDbLayer {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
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
        tokio::spawn(run_inserter(state_db, receiver, config));
        Self {
            sender,
            process_uuid: current_process_log_uuid().to_string(),
        }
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

fn current_process_log_uuid() -> &'static str {
    static PROCESS_LOG_UUID: OnceLock<String> = OnceLock::new();
    PROCESS_LOG_UUID.get_or_init(|| {
        let pid = std::process::id();
        let process_uuid = Uuid::new_v4();
        format!("pid:{pid}:{process_uuid}")
    })
}
