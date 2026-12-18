use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;

use tracing::Event;
use tracing::Level;
use tracing::field::Visit;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::FormattedFields;
use tracing_subscriber::fmt::format::DefaultFields;
use tracing_subscriber::fmt::format::FormatEvent;
use tracing_subscriber::fmt::format::FormatFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::registry::LookupSpan;

use crate::BoundedText;
use crate::BoundedTextWriter;
use crate::CodexFeedback;
use crate::FEEDBACK_TAGS_TARGET;
use crate::FeedbackInner;
use crate::MAX_FEEDBACK_TAGS;
use crate::MAX_FEEDBACK_TAG_VALUE_BYTES;
use crate::bounded_str;

impl CodexFeedback {
    /// Returns a [`tracing_subscriber`] layer that captures logs in the feedback ring buffer,
    /// bounding formatted records and stored span fields before they reach the ring.
    pub fn logger_layer<S>(&self) -> impl Layer<S> + Send + Sync + 'static
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        tracing_subscriber::fmt::layer()
            .with_writer(self.make_writer())
            .event_format(BoundedFeedbackEvent(
                tracing_subscriber::fmt::format()
                    .with_timer(tracing_subscriber::fmt::time::SystemTime)
                    .with_ansi(false)
                    .with_target(false),
            ))
            .fmt_fields(BoundedFeedbackFields(DefaultFields::new()))
            // Capture everything, regardless of the caller's `RUST_LOG`, so feedback includes the
            // full trace when the user uploads a report. OTel export-only targets stay with their
            // exporters, as in the SQLite log sink: accepting them here would keep telemetry
            // builders enabled without an exporter and flood the buffer with per-event records.
            .with_filter(
                Targets::new()
                    .with_default(Level::TRACE)
                    .with_target("codex_http_client::transport", LevelFilter::OFF)
                    .with_target("codex_core::post_sampling_token_estimate", LevelFilter::OFF)
                    .with_target("codex_otel.log_only", LevelFilter::OFF)
                    .with_target("codex_otel.trace_safe", LevelFilter::OFF),
            )
    }

    /// Returns a [`tracing_subscriber`] layer that collects structured metadata for feedback.
    ///
    /// Events with `target: "feedback_tags"` are treated as key/value tags to attach to feedback
    /// uploads later.
    pub fn metadata_layer<S>(&self) -> impl Layer<S> + Send + Sync + 'static
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        FeedbackMetadataLayer {
            inner: self.inner.clone(),
        }
        .with_filter(Targets::new().with_target(FEEDBACK_TAGS_TARGET, Level::TRACE))
    }
}

const FEEDBACK_EVENT_FORMAT_BYTES: usize = 4 * 1024 * 1024;
const FEEDBACK_SPAN_FORMAT_BYTES: usize = 16 * 1024;
const FORMAT_TRUNCATED: &str = " [truncated]";
const FORMAT_INTERRUPTED: &str = " [formatting interrupted]";
// Leave room for either marker without growing past the budget.
const FORMAT_MARKER_BYTES: usize = FORMAT_INTERRUPTED.len();

struct BoundedFeedbackEvent<F>(F);

impl<S, N, F> FormatEvent<S, N> for BoundedFeedbackEvent<F>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut output = BoundedTextWriter::with_limit(
            writer,
            FEEDBACK_EVENT_FORMAT_BYTES - FORMAT_MARKER_BYTES - 1,
        );
        let result = self.0.format_event(ctx, Writer::new(&mut output), event);
        if output.truncated {
            writeln!(output.output, "{FORMAT_TRUNCATED}")
        } else if result.is_err() {
            writeln!(output.output, "{FORMAT_INTERRUPTED}")
        } else {
            Ok(())
        }
    }
}

struct BoundedFeedbackFields(DefaultFields);

impl BoundedFeedbackFields {
    fn write<'a>(
        &self,
        writer: Writer<'a>,
        written: usize,
        fields: impl RecordFields,
    ) -> fmt::Result {
        let Some(available) =
            (FEEDBACK_SPAN_FORMAT_BYTES - FORMAT_MARKER_BYTES).checked_sub(written)
        else {
            return Ok(());
        };
        let mut output = BoundedTextWriter::with_limit(writer, available);
        let result = (|| {
            if written != 0 {
                output.write_char(' ')?;
            }
            self.0.format_fields(Writer::new(&mut output), fields)
        })();
        if output.truncated {
            output.output.write_str(FORMAT_TRUNCATED)
        } else if result.is_err() {
            // Returning a formatting error on a new span makes tracing-subscriber
            // try to format the same fields again through an unbounded fallback.
            output.output.write_str(FORMAT_INTERRUPTED)
        } else {
            Ok(())
        }
    }
}

impl<'a> FormatFields<'a> for BoundedFeedbackFields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'a>, fields: R) -> fmt::Result {
        self.write(writer, 0, fields)
    }

    fn add_fields(
        &self,
        current: &'a mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        // A truncated record plus its marker already exceeds the payload budget.
        // Don't interpret identical text in an ordinary field as the marker.
        let written = current.fields.len();
        self.write(current.as_writer(), written, fields)
    }
}

#[derive(Clone)]
struct FeedbackMetadataLayer {
    inner: Arc<FeedbackInner>,
}

impl<S> Layer<S> for FeedbackMetadataLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        // This layer is filtered by `Targets`, but keep the guard anyway in case it is used without
        // the filter.
        if event.metadata().target() != FEEDBACK_TAGS_TARGET {
            return;
        }

        let mut visitor = FeedbackTagsVisitor::default();
        event.record(&mut visitor);
        if visitor.tags.is_empty() {
            return;
        }

        #[allow(clippy::expect_used)]
        let mut guard = self.inner.tags.lock().expect("mutex poisoned");
        for (key, value) in visitor.tags {
            if guard.len() >= MAX_FEEDBACK_TAGS && !guard.contains_key(&key) {
                continue;
            }
            guard.insert(key, value);
        }
    }
}

#[derive(Default)]
struct FeedbackTagsVisitor {
    tags: BTreeMap<String, String>,
}

impl Visit for FeedbackTagsVisitor {
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.tags.insert(
            field.name().to_string(),
            bounded_str(value, MAX_FEEDBACK_TAG_VALUE_BYTES).to_owned(),
        );
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let mut formatted = BoundedText::new(MAX_FEEDBACK_TAG_VALUE_BYTES);
        let _ = write!(formatted, "{value:?}");
        self.tags
            .insert(field.name().to_string(), formatted.into_string());
    }
}
