use super::PendingObservation;
use super::SessionTelemetry;
use super::ToolResultOutputStats;
use crate::ToolDecisionSource;
use crate::events::emission::log_event;
use crate::events::emission::trace_event;
use crate::metrics::TOOL_CALL_COUNT_METRIC;
use crate::metrics::TOOL_CALL_DURATION_METRIC;
use codex_protocol::protocol::ReviewDecision;
use std::future::Future;
use std::time::Duration;

#[derive(Default)]
struct OutputDimensionWriter {
    utf8_bytes: usize,
    newlines: usize,
    ends_with_newline: bool,
}

impl std::fmt::Write for OutputDimensionWriter {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.utf8_bytes += text.len();
        self.newlines += text.bytes().filter(|byte| *byte == b'\n').count();
        if !text.is_empty() {
            self.ends_with_newline = text.ends_with('\n');
        }
        Ok(())
    }
}

impl ToolResultOutputStats {
    fn from_display(error: &impl std::fmt::Display) -> Self {
        let mut writer = OutputDimensionWriter::default();
        if std::fmt::write(&mut writer, format_args!("{error}")).is_err() {
            panic!("Display returned an error while collecting tool result dimensions");
        }
        Self {
            utf8_bytes: writer.utf8_bytes,
            line_count: writer.newlines
                + usize::from(writer.utf8_bytes != 0 && !writer.ends_with_newline),
        }
    }
}

impl From<&str> for ToolResultOutputStats {
    fn from(output: &str) -> Self {
        Self {
            utf8_bytes: output.len(),
            line_count: output.lines().count(),
        }
    }
}

impl From<String> for ToolResultOutputStats {
    fn from(output: String) -> Self {
        Self::from(output.as_str())
    }
}

impl From<(usize, usize)> for ToolResultOutputStats {
    fn from((utf8_bytes, line_count): (usize, usize)) -> Self {
        Self { utf8_bytes, line_count }
    }
}

fn trace_field_value<'a>(fields: &'a [(&str, &str)], key: &str) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|(field_key, value)| (*field_key == key).then_some(*value))
}

fn tool_result_events_enabled() -> bool {
    tracing::enabled!(
        target: crate::targets::OTEL_LOG_ONLY_TARGET,
        tracing::Level::INFO
    ) || tracing::enabled!(
        target: crate::targets::OTEL_TRACE_SAFE_TARGET,
        tracing::Level::INFO
    )
}

impl SessionTelemetry {
    pub fn tool_decision(
        &self,
        tool_name: &str,
        call_id: &str,
        decision: &ReviewDecision,
        source: ToolDecisionSource,
    ) {
        log_event!(
            self,
            event.name = "codex.tool_decision",
            tool_name = %tool_name,
            call_id = %call_id,
            decision = %decision.clone().to_string().to_lowercase(),
            source = %source.to_string(),
        );
    }

    pub fn sandbox_outcome(
        &self,
        tool_name: &str,
        call_id: &str,
        outcome: &str,
        initial_duration: Duration,
        escalated_duration: Option<Duration>,
    ) {
        let initial_duration_ms = initial_duration.as_millis().min(i64::MAX as u128) as i64;
        let escalated_duration_ms =
            escalated_duration.map(|duration| duration.as_millis().min(i64::MAX as u128) as i64);
        log_event!(
            self,
            event.name = "codex.sandbox_outcome",
            tool_name = %tool_name,
            call_id = %call_id,
            outcome = %outcome,
            initial_duration_ms = initial_duration_ms,
            escalated_duration_ms = escalated_duration_ms,
        );
        trace_event!(
            self,
            event.name = "codex.sandbox_outcome",
            tool_name = %tool_name,
            call_id = %call_id,
            outcome = %outcome,
            initial_duration_ms = initial_duration_ms,
            escalated_duration_ms = escalated_duration_ms,
        );
    }

    /// Records a result, or an abandonment when the pending call is dropped.
    ///
    /// On completion, the recorder sets `tool` and `success`; `outcome` is
    /// a caller-owned extra tag and is not the recorder's cancellation state.
    /// On abandonment, the recorder replaces all three tags with its own.
    #[allow(clippy::too_many_arguments)]
    pub async fn log_tool_result_with_tags<F, Fut, T, E, IsSuccess, Describe, Output>(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: &str,
        extra_tags: &[(&str, &str)],
        extra_trace_fields: &[(&str, &str)],
        f: F,
        is_success: IsSuccess,
        describe: Describe,
    ) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        IsSuccess: FnOnce(&T) -> bool,
        Describe: FnOnce(&T) -> Output,
        Output: Into<ToolResultOutputStats>,
        E: std::fmt::Display,
    {
        let observation = PendingObservation::new(|duration| {
            if self.metrics.is_some() {
                let mut tags = Vec::with_capacity(3 + extra_tags.len());
                tags.extend(extra_tags.iter().copied().filter(|(key, _)| {
                    !matches!(*key, "tool" | "outcome" | "success")
                }));
                tags.extend([
                    ("tool", tool_name),
                    ("outcome", "abandoned"),
                    ("success", "unknown"),
                ]);
                self.record_count_and_duration(
                    TOOL_CALL_COUNT_METRIC,
                    TOOL_CALL_DURATION_METRIC,
                    1,
                    duration,
                    &tags,
                );
            }
            // An attempted tool whose future was dropped has no result payload.
            // Give that metric observation its own matching terminal event
            // rather than manufacturing an ordinary successful/failed result.
            trace_event!(self,
                event.name = "codex.tool_abandoned",
                tool_name = %tool_name,
                call_id = %call_id,
                outcome = "abandoned",
                duration_ms = %duration.as_millis(),
                result_available = false,
            );
        });
        let result = f().await;
        let duration = observation.finish();

        let success = match &result {
            Ok(value) => is_success(value),
            Err(_) => false,
        };
        self.record_tool_result_metrics(tool_name, duration, success, extra_tags);
        if tool_result_events_enabled() {
            let output: ToolResultOutputStats = match &result {
                Ok(value) => describe(value).into(),
                Err(error) => ToolResultOutputStats::from_display(error),
            };
            self.emit_tool_result_with_stats(
                tool_name,
                call_id,
                arguments,
                duration,
                success,
                output,
                extra_trace_fields,
            );
        }

        result
    }

    pub fn log_tool_failed(&self, tool_name: &str, error: &str) {
        if !tool_result_events_enabled() {
            return;
        }
        let output_line_count = error.lines().count() as i64;
        log_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            duration_ms = %Duration::ZERO.as_millis(),
            success = %false,
            output_length = error.len() as i64,
            output_utf8_bytes = error.len() as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            mcp_server = "",
            mcp_server_origin = "",
        );
        trace_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            duration_ms = %Duration::ZERO.as_millis(),
            success = %false,
            output_length = error.len() as i64,
            output_utf8_bytes = error.len() as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            tool_origin = %"builtin",
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tool_result_with_tags(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: &str,
        duration: Duration,
        success: bool,
        output: &str,
        extra_tags: &[(&str, &str)],
        extra_trace_fields: &[(&str, &str)],
    ) {
        self.record_tool_result_metrics(tool_name, duration, success, extra_tags);
        if !tool_result_events_enabled() {
            return;
        }
        self.emit_tool_result_with_stats(
            tool_name, call_id, arguments, duration, success, output.into(), extra_trace_fields,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_tool_result_with_stats(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: &str,
        duration: Duration,
        success: bool,
        output: ToolResultOutputStats,
        extra_trace_fields: &[(&str, &str)],
    ) {
        let output_line_count = output.line_count as i64;
        let success_str = if success { "true" } else { "false" };
        let mcp_server = trace_field_value(extra_trace_fields, "mcp_server").unwrap_or("");
        let mcp_server_origin =
            trace_field_value(extra_trace_fields, "mcp_server_origin").unwrap_or("");
        log_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            call_id = %call_id,
            duration_ms = %duration.as_millis(),
            success = %success_str,
            arguments_length = arguments.len() as i64,
            output_length = output.utf8_bytes as i64,
            output_utf8_bytes = output.utf8_bytes as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            mcp_server = %mcp_server,
            mcp_server_origin = %mcp_server_origin,
        );
        trace_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            call_id = %call_id,
            duration_ms = %duration.as_millis(),
            success = %success_str,
            arguments_length = arguments.len() as i64,
            output_length = output.utf8_bytes as i64,
            output_utf8_bytes = output.utf8_bytes as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            tool_origin = if mcp_server.is_empty() { "builtin" } else { "mcp" },
            mcp_tool = !mcp_server.is_empty(),
        );
    }

    fn record_tool_result_metrics(
        &self,
        tool_name: &str,
        duration: Duration,
        success: bool,
        extra_tags: &[(&str, &str)],
    ) {
        if self.metrics.is_none() {
            return;
        }
        let success_str = if success { "true" } else { "false" };
        let mut tags = Vec::with_capacity(2 + extra_tags.len());
        tags.extend(
            extra_tags
                .iter()
                .copied()
                .filter(|(key, _)| !matches!(*key, "tool" | "success")),
        );
        tags.extend([("tool", tool_name), ("success", success_str)]);
        self.record_count_and_duration(
            TOOL_CALL_COUNT_METRIC,
            TOOL_CALL_DURATION_METRIC,
            /*inc*/ 1,
            duration,
            &tags,
        );
    }
}
