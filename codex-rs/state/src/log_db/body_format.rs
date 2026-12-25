//! Owns the bounded text stored for an event with its span context.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fmt;

use tracing::Event;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::format::DefaultFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::registry::LookupSpan;

// The queue has a bounded count; cap the variable-size body in each slot.
// Flush very large batches sooner without changing normal count-based batching.
const MAX_LOG_BODY_BYTES: usize = 64 * 1024;

// Span records are diagnostic history, not an unbounded event log. Retain the
// newest UTF-8 suffix; thread identity is stored separately in SpanLogContext.
const MAX_SPAN_FIELDS_BYTES: usize = 16 * 1024;

#[derive(Debug)]
pub(super) struct SpanLogContext {
    pub(super) formatted_fields: String,
    pub(super) thread_id: Option<Option<String>>,
}

#[derive(Default)]
pub(super) struct SpanFieldVisitor {
    // Some(None) is a present, oversized ID. Do not misattribute such an
    // event to an ancestor or invent an ID by truncating into another one.
    pub(super) thread_id: Option<Option<String>>,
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

pub(super) fn event_thread_id<S>(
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

pub(super) fn format_feedback_log_body<S>(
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
    pub(super) fn new(limit: usize) -> Self {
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

pub(super) fn format_span_fields<R: RecordFields>(previous: String, fields: R) -> String {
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
