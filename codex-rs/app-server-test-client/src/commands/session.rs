//! Owns the order in which one command connects, settles its result, then cleans up.

use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use tracing::info_span;

use crate::Endpoint;
use crate::FINITE_CLEANUP_TIMEOUT;
use crate::client::CodexClient;
use crate::native_io::CommandOutput;
use crate::until;
use super::telemetry::TestClientTracing;
use super::telemetry::TraceSummary;
use super::telemetry::print_trace_summary;

pub(super) async fn with_client<T>(
    command_name: &'static str,
    endpoint: &Endpoint,
    config_overrides: &[String],
    f: impl FnOnce(&mut CodexClient) -> Result<T>,
) -> Result<T> {
    let deadline = endpoint.deadline();
    let tracing = until(deadline, TestClientTracing::initialize(config_overrides))
        .await
        .context("initialize command configuration and telemetry")?;
    let command_span = info_span!(
        target: crate::TRACE_TARGET,
        "app_server_test_client.command",
        otel.kind = "client",
        otel.name = command_name,
        app_server_test_client.command = command_name,
    );
    let trace_summary = command_span.in_scope(|| TraceSummary::capture(tracing.traces_enabled));
    let output = CommandOutput::new(deadline);
    let mut client = None;
    let result = command_span.in_scope(|| {
        let mut connected = CodexClient::connect(endpoint, config_overrides)?;
        connected.output = output.clone();
        let client = client.insert(connected);
        match deadline {
            Some(deadline) => client.with_operation_deadline(deadline, f)
                .context("finite command failed; remote turn cancellation was not confirmed and it may still be running; do not automatically resubmit"),
            None => f(client),
        }
    });
    // A successful operation and its required stdout are settled before any
    // transport or telemetry teardown can consume time.
    let displayed = output.finish();
    let settled = result.is_ok() && displayed.is_ok();
    let cleanup_deadline = match endpoint {
        Endpoint::Budgeted(_, budget) => {
            if settled {
                budget.confirm();
            }
            Some((Instant::now() + FINITE_CLEANUP_TIMEOUT).min(budget.cleanup_limit()))
        }
        _ if !settled => Some(Instant::now() + FINITE_CLEANUP_TIMEOUT),
        _ => None,
    };
    if let Some(client) = &mut client {
        client.shutdown_deadline = cleanup_deadline;
    }
    drop(client);
    let diagnostic_output = output.with_deadline(cleanup_deadline);
    let diagnostics = print_trace_summary(&diagnostic_output, &trace_summary)
        .and_then(|()| diagnostic_output.finish());
    drop(command_span);
    if let Some(otel) = tracing.otel_provider {
        // Telemetry must not turn an already settled finite operation into a timeout.
        match until(cleanup_deadline, async { Ok(otel.shutdown().await) }).await {
            Ok(report) if !report.is_complete() => {
                tracing::warn!(target: "otel_shutdown", ?report, "OpenTelemetry shutdown incomplete");
            }
            Err(_) => {
                tracing::warn!(target: "otel_shutdown", "OpenTelemetry shutdown not confirmed by command deadline");
            }
            Ok(_) => {}
        }
    }
    // Don't obscure the operation error with an additional display failure.
    let value = result?;
    displayed?;
    if deadline.is_some() {
        if let Err(error) = diagnostics {
            tracing::warn!(target: crate::TRACE_TARGET, %error, "finite command diagnostic output incomplete");
        }
    } else {
        diagnostics?;
    }
    Ok(value)
}
