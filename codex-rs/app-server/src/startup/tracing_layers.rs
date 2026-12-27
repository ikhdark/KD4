//! Owns installing the server's tracing layers.

use crate::APP_SERVER_LOG_TARGET;
use crate::stderr_log;
use codex_rollout::state_integration::StateDbHandle;
use codex_state::log_db;
use codex_state::log_db::LogDbLayer;
use tracing::warn;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Returns the standalone server’s log database writer.
pub(crate) fn install_tracing(
    state_db: &StateDbHandle,
    otel: Option<&codex_otel::OtelProvider>,
) -> LogDbLayer {
    let stderr_fmt = stderr_log::layer();

    let log_db = log_db::start(state_db.clone());
    let log_db_layer = log_db.clone().with_filter(log_db::default_filter());
    let otel_logger_layer = otel.and_then(|o| o.logger_layer());
    let otel_tracing_layer = otel.and_then(|o| o.tracing_layer());
    if let Err(error) = tracing_subscriber::registry()
        .with(stderr_fmt)
        .with(log_db_layer)
        .with(otel_logger_layer)
        .with(otel_tracing_layer)
        .try_init()
        && error.subscriber_installed()
    {
        warn!(target: APP_SERVER_LOG_TARGET, %error, "tracing is active without the log bridge");
    }
    log_db
}
