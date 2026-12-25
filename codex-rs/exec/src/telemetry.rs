//! Owns exec's tracing filter, root span and OpenTelemetry provider defaults.

use std::future::Future;

use codex_core::config::Config;
use tracing::field;
use tracing::info_span;
use tracing_subscriber::EnvFilter;

// The exit flush uploads metrics before the process can end, adding the network
// round trip to every run. As for app-server, `[analytics] enabled = true` opts in.
const DEFAULT_ANALYTICS_ENABLED: bool = false;

const EXEC_DEFAULT_LOG_FILTER: &str = "error,opentelemetry_sdk=off,opentelemetry_otlp=off";

pub(super) async fn build_exec_otel_provider(config: &Config) -> Option<codex_otel::OtelProvider> {
    let mut build = std::pin::pin!(codex_core::otel_init::build_provider_async(
        config,
        env!("CARGO_PKG_VERSION"),
        /*service_name_override*/ None,
        DEFAULT_ANALYTICS_ENABLED,
    ));
    // Catch panics from polling the provider, not just from creating its future.
    let result = std::future::poll_fn(|cx| {
        let poll = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            build.as_mut().poll(cx)
        }))?;
        poll.map(Ok::<_, Box<dyn std::any::Any + Send>>)
    })
    .await;
    match result {
        Ok(Ok(otel)) => otel,
        Ok(Err(e)) => {
            eprintln!("Could not create otel exporter: {e}");
            None
        }
        Err(_) => {
            eprintln!("Could not create otel exporter: panicked during initialization");
            None
        }
    }
}

pub(super) fn exec_root_span() -> tracing::Span {
    info_span!(
        target: super::EXEC_LOG_TARGET, "codex.exec",
        otel.kind = "internal",
        thread.id = field::Empty,
        turn.id = field::Empty,
    )
}

pub(super) fn exec_stderr_env_filter() -> EnvFilter {
    // OTEL export is best-effort; keep exporter self-diagnostics out of
    // headless command output unless the caller opts in with RUST_LOG.
    EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(EXEC_DEFAULT_LOG_FILTER))
        .unwrap_or_else(|_| EnvFilter::new("error"))
}
