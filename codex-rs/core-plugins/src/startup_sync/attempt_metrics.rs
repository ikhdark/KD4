//! Owns the counters that record how each sync transport ended.

use codex_otel::CURATED_PLUGINS_STARTUP_SYNC_FINAL_METRIC;
use codex_otel::CURATED_PLUGINS_STARTUP_SYNC_METRIC;

use super::SyncError;

pub(super) enum SyncTransport {
    Git,
    Http,
    ExportArchive,
}

/// Both counters describe the transport result, even when a concurrently
/// published local revision lets the caller recover from an HTTP failure.
pub(super) struct SyncAttempt {
    transport: SyncTransport,
    pub(super) result: Result<String, SyncError>,
}

impl SyncAttempt {
    pub(super) fn record(transport: SyncTransport, result: Result<String, SyncError>) -> Self {
        let attempt = Self { transport, result };
        attempt.emit_counter(CURATED_PLUGINS_STARTUP_SYNC_METRIC);
        attempt
    }

    pub(super) fn finish(self) -> Result<String, SyncError> {
        self.record_final();
        self.result
    }

    pub(super) fn record_final(&self) {
        self.emit_counter(CURATED_PLUGINS_STARTUP_SYNC_FINAL_METRIC);
    }

    fn emit_counter(&self, metric_name: &str) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let transport = match self.transport {
            SyncTransport::Git => "git",
            SyncTransport::Http => "http",
            SyncTransport::ExportArchive => "export_archive",
        };
        let status = match &self.result {
            Ok(_) => "success",
            Err(_) => "failure",
        };
        let tags = [("transport", transport), ("status", status)];
        let _ = metrics.counter(metric_name, /*inc*/ 1, &tags);
    }
}
