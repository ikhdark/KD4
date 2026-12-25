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

/// Returns the log database writer, when the server has a state database.
pub(crate) fn install_tracing(
    state_db: Option<&StateDbHandle>,
    otel: Option<&codex_otel::OtelProvider>,
) -> Option<LogDbLayer> {
    let stderr_fmt = stderr_log::layer();

    let log_db = state_db.cloned().map(log_db::start);
    let log_db_layer = log_db
        .clone()
        .map(|layer| layer.with_filter(log_db::default_filter()));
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
