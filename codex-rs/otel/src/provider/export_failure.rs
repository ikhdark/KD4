//! Remembers export errors that the SDK processors swallow.

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use opentelemetry::logs::Severity;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::LogBatch;
use opentelemetry_sdk::logs::LogExporter as SdkLogExporter;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanExporter as SdkSpanExporter;

use super::shutdown::OtelSignalShutdown;
use super::shutdown::sdk_shutdown_status;

// SDK 0.33's standard trace and log batch processors acknowledge shutdown
// without forwarding the final export result. Remember the first known export
// error reported by the exporter, including errors in earlier batches.
#[derive(Clone, Debug, Default)]
pub(super) struct ExportFailure(Arc<OnceLock<OtelSignalShutdown>>);

impl ExportFailure {
    fn observe(&self, result: OTelSdkResult) -> OTelSdkResult {
        if let Err(error) = &result {
            self.0.get_or_init(|| match error {
                OTelSdkError::Timeout(_) => OtelSignalShutdown::TimedOut,
                error => OtelSignalShutdown::Failed(error.to_string()),
            });
        }
        result
    }

    pub(super) fn shutdown_status(&self, result: OTelSdkResult) -> OtelSignalShutdown {
        match result {
            Ok(()) => self
                .0
                .get()
                .cloned()
                .unwrap_or(OtelSignalShutdown::SdkComplete),
            Err(error @ OTelSdkError::Timeout(_)) => sdk_shutdown_status(error),
            Err(error) => self
                .0
                .get()
                .cloned()
                .unwrap_or_else(|| sdk_shutdown_status(error)),
        }
    }
}

#[derive(Debug)]
pub(super) struct TrackedExporter<E> {
    pub(super) inner: E,
    pub(super) failure: ExportFailure,
}

impl<E: SdkSpanExporter> SdkSpanExporter for TrackedExporter<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.failure.observe(self.inner.export(batch).await)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.failure.observe(self.inner.shutdown_with_timeout(timeout))
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.failure.observe(self.inner.shutdown())
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

impl<E: SdkLogExporter> SdkLogExporter for TrackedExporter<E> {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        self.failure.observe(self.inner.export(batch).await)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.failure.observe(self.inner.shutdown_with_timeout(timeout))
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.failure.observe(self.inner.shutdown())
    }

    fn event_enabled(&self, level: Severity, target: &str, name: Option<&str>) -> bool {
        self.inner.event_enabled(level, target, name)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}
