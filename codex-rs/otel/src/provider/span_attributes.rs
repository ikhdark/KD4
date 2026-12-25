//! Stamps configured attributes on every span at start.

use std::time::Duration;

use opentelemetry::Context;
use opentelemetry::KeyValue;
use opentelemetry::trace::Span as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::Span;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanProcessor;

/// Applies configured attributes when spans start.
///
/// Resource attributes describe the provider process. These attributes are
/// per-span metadata, so they need to be attached before each span is exported.
/// Wrap the exporter processor so the SDK can move completed span data into one
/// processor instead of cloning it for a separate attribute-only processor.
#[derive(Debug)]
pub(super) struct SpanAttributesProcessor<P> {
    pub(super) inner: P,
    pub(super) attributes: Vec<KeyValue>,
}

impl<P: SpanProcessor> SpanProcessor for SpanAttributesProcessor<P> {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        for attribute in &self.attributes {
            span.set_attribute(attribute.clone());
        }
        self.inner.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        self.inner.on_end(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}
