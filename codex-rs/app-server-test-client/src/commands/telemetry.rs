//! Owns the telemetry setup and trace summary of the test client.

use anyhow::Context;
use anyhow::Result;
use codex_core::config::Config;
use codex_otel::OtelProvider;
use codex_otel::current_span_w3c_trace_context;
use codex_protocol::protocol::W3cTraceContext;
use codex_utils_cli::CliConfigOverrides;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::native_io::CommandOutput;

const DEFAULT_ANALYTICS_ENABLED: bool = true;

const OTEL_SERVICE_NAME: &str = "codex-app-server-test-client";

const TRACE_DISABLED_MESSAGE: &str =
    "Not enabled - enable tracing in $CODEX_HOME/config.toml to get a trace URL!";

pub(super) struct TestClientTracing {
    pub(super) otel_provider: Option<OtelProvider>,
    pub(super) traces_enabled: bool,
}

impl TestClientTracing {
    pub(super) async fn initialize(config_overrides: &[String]) -> Result<Self> {
        let cli_kv_overrides = CliConfigOverrides {
            raw_overrides: config_overrides.to_vec(),
        }
        .parse_overrides()
        .map_err(|e| anyhow::anyhow!("error parsing -c overrides: {e}"))?;
        let config = Config::load_with_cli_overrides(cli_kv_overrides)
            .await
            .context("error loading config")?;
        let otel_provider = codex_core::otel_init::build_provider_async(
            &config,
            env!("CARGO_PKG_VERSION"),
            Some(OTEL_SERVICE_NAME),
            DEFAULT_ANALYTICS_ENABLED,
        )
        .await
        .map_err(|e| anyhow::anyhow!("error loading otel config: {e}"))?;
        let traces_enabled = otel_provider
            .as_ref()
            .and_then(|provider| provider.tracer_provider.as_ref())
            .is_some();
        if let Some(provider) = otel_provider.as_ref()
            && traces_enabled
            && let Err(error) = tracing_subscriber::registry()
                .with(provider.tracing_layer())
                .try_init()
            && error.subscriber_installed()
        {
            tracing::warn!(target: crate::TRACE_TARGET, %error, "tracing is active without the log bridge");
        }
        Ok(Self {
            traces_enabled,
            otel_provider,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TraceSummary {
    Enabled { url: String },
    Disabled,
}

impl TraceSummary {
    pub(super) fn capture(traces_enabled: bool) -> Self {
        if !traces_enabled {
            return Self::Disabled;
        }
        current_span_w3c_trace_context()
            .as_ref()
            .and_then(trace_url_from_context)
            .map_or(Self::Disabled, |url| Self::Enabled { url })
    }
}

fn trace_url_from_context(trace: &W3cTraceContext) -> Option<String> {
    let traceparent = trace.traceparent.as_deref()?;
    let mut parts = traceparent.split('-');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(_version), Some(trace_id), Some(_span_id), Some(_trace_flags))
            if trace_id.len() == 32 =>
        {
            Some(format!("go/trace/{trace_id}"))
        }
        _ => None,
    }
}

pub(super) fn print_trace_summary(output: &CommandOutput, trace_summary: &TraceSummary) -> Result<()> {
    match trace_summary {
        TraceSummary::Enabled { url } => output.write(format_args!("\n[Datadog trace]\n{url}\n\n")),
        TraceSummary::Disabled => output.write(format_args!("\n[Datadog trace]\n{TRACE_DISABLED_MESSAGE}\n\n")),
    }
}
