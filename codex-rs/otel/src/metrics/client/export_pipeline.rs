//! Builds the meter provider that exports recorded metrics.

use codex_utils_string::sanitize_metric_tag_value;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_TIMEOUT;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::Temporality;
use tracing::debug;

use crate::config::OtelExporter;
use crate::metrics::MetricsError;
use crate::metrics::Result;

const METER_NAME: &str = "codex";

pub(super) fn os_resource_attributes() -> Vec<KeyValue> {
    let os_info = os_info::get();
    let os_type_raw = os_info.os_type().to_string();
    let os_type = sanitize_metric_tag_value(os_type_raw.as_str());
    let os_version_raw = os_info.version().to_string();
    let os_version = sanitize_metric_tag_value(os_version_raw.as_str());
    let mut attributes = Vec::new();
    if os_type != "unspecified" {
        attributes.push(KeyValue::new("os", os_type));
    }
    if os_version != "unspecified" {
        attributes.push(KeyValue::new("os_version", os_version));
    }
    attributes
}

pub(super) fn build_provider<E>(
    resource: Resource,
    exporter: E,
) -> (SdkMeterProvider, Meter)
where
    E: opentelemetry_sdk::metrics::exporter::PushMetricExporter + 'static,
{
    let reader = PeriodicReader::builder(exporter).build();
    let provider = SdkMeterProvider::builder()
        .with_resource(resource)
        .with_reader(reader)
        .build();
    let meter = provider.meter(METER_NAME);
    (provider, meter)
}

pub(super) fn build_otlp_metric_exporter(
    exporter: OtelExporter,
    temporality: Temporality,
) -> Result<opentelemetry_otlp::MetricExporter> {
    match exporter {
        OtelExporter::None => Err(MetricsError::ExporterDisabled),
        OtelExporter::Statsig => build_otlp_metric_exporter(
            crate::config::resolve_exporter(&OtelExporter::Statsig),
            temporality,
        ),
        OtelExporter::OtlpGrpc {
            endpoint,
            headers,
            tls,
        } => {
            debug!(target: super::LOG_TARGET, "Using OTLP Grpc exporter for metrics: {endpoint}");

            let header_map = crate::otlp::build_header_map(&headers).map_err(|err| {
                MetricsError::InvalidConfig {
                    message: err.to_string(),
                }
            })?;

            let (channel, timeout) = crate::otlp::build_grpc_channel(
                &endpoint,
                tls.as_ref(),
                OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
                OTEL_EXPORTER_OTLP_METRICS_INSECURE,
                OTEL_EXPORTER_OTLP_METRICS_TIMEOUT,
            )
            .map_err(|err| MetricsError::InvalidConfig {
                message: err.to_string(),
            })?;

            opentelemetry_otlp::MetricExporter::builder()
                .with_tonic()
                .with_channel(channel)
                .with_timeout(timeout)
                .with_temporality(temporality)
                .with_metadata(MetadataMap::from_headers(header_map))
                .build()
                .map_err(|source| MetricsError::ExporterBuild { source })
        }
        OtelExporter::OtlpHttp {
            endpoint,
            headers,
            protocol,
            tls,
        } => {
            debug!(target: super::LOG_TARGET, "Using OTLP Http exporter for metrics: {endpoint}");
            crate::otlp::build_header_map(&headers).map_err(|err| MetricsError::InvalidConfig {
                message: err.to_string(),
            })?;

            let mut exporter_builder = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_temporality(temporality)
                .with_protocol(crate::otlp::http_protocol(protocol))
                .with_headers(headers);

            let client = crate::otlp::build_http_client(
                tls.as_ref()
                    .unwrap_or(&crate::config::OtelTlsConfig::default()),
                OTEL_EXPORTER_OTLP_METRICS_TIMEOUT,
            )
            .map_err(|err| MetricsError::InvalidConfig {
                message: err.to_string(),
            })?;
            exporter_builder = exporter_builder.with_http_client(client);

            exporter_builder
                .build()
                .map_err(|source| MetricsError::ExporterBuild { source })
        }
    }
}
