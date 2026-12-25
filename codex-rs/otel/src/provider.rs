//! Building the configured log, trace and metric providers.

mod export_failure;
mod global_publication;
pub(crate) mod resource_identity;
mod shutdown;
mod span_attributes;

use crate::config::OtelExporter;
use crate::config::OtelSettings;
use crate::config::OtelTlsConfig;
use crate::metrics::MetricsClient;
use crate::metrics::MetricsConfig;
use crate::targets::is_log_export_target;
use crate::targets::is_trace_safe_target;
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::LogExporter;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_TIMEOUT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT;
use opentelemetry_otlp::SpanExporter;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::runtime;
use opentelemetry_sdk::trace::BatchSpanProcessor;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanProcessor;
use opentelemetry_sdk::trace::Tracer;
use opentelemetry_sdk::trace::TracerProviderBuilder;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor as TokioBatchSpanProcessor;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::watch;
use tracing::debug;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;
pub use shutdown::OtelShutdownReport;
pub use shutdown::OtelSignalShutdown;
use export_failure::ExportFailure;
use export_failure::TrackedExporter;
use global_publication::publish_globals;
use resource_identity::ResourceKind;
use resource_identity::make_resource;
use span_attributes::SpanAttributesProcessor;

const STATSIG_UNRESOLVED: &str = "statsig exporter should be resolved";

pub struct OtelProvider {
    pub logger: Option<SdkLoggerProvider>,
    pub tracer_provider: Option<SdkTracerProvider>,
    pub tracer: Option<Tracer>,
    pub metrics: Option<MetricsClient>,
    trace_failure: ExportFailure,
    log_failure: ExportFailure,
    shutdown_report: OnceLock<watch::Receiver<Option<OtelShutdownReport>>>,
}

impl OtelProvider {
    pub fn from(settings: &OtelSettings) -> Result<Option<Self>, Box<dyn Error>> {
        if matches!(settings.exporter, OtelExporter::Statsig)
            || matches!(settings.trace_exporter, OtelExporter::Statsig)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Statsig is supported only for metrics",
            )
            .into());
        }
        let log_enabled = !matches!(settings.exporter, OtelExporter::None);
        let trace_enabled = !matches!(settings.trace_exporter, OtelExporter::None);
        let metric_exporter = crate::config::resolve_exporter(&settings.metrics_exporter);
        let metrics_enabled = !matches!(metric_exporter, OtelExporter::None);

        if !log_enabled && !trace_enabled && !metrics_enabled {
            publish_globals(BTreeMap::new(), /*tracer*/ None, /*metrics*/ None)?;
            debug!("No OTEL exporter enabled in settings.");
            return Ok(None);
        }

        // Provider setup installs process-global OTEL state that cannot be
        // rolled back. Validate trace metadata before any setup path can
        // mutate those globals, and keep span attribute checks aligned with
        // config loading when traces are exported.
        if trace_enabled {
            crate::config::validate_span_attributes(&settings.span_attributes)?;
        }
        crate::trace_context::validate_tracestate_entries(&settings.tracestate)?;

        let metrics = if matches!(metric_exporter, OtelExporter::None) {
            None
        } else {
            let config = MetricsConfig::otlp(
                settings.environment.clone(),
                settings.service_name.clone(),
                settings.service_version.clone(),
                metric_exporter,
            )
            .with_runtime_reader();
            Some(MetricsClient::new(config)?)
        };

        let log_failure = ExportFailure::default();
        let trace_failure = ExportFailure::default();
        let logger = log_enabled
            .then(|| {
                let resource = make_resource(settings, ResourceKind::Logs);
                build_logger(&resource, &settings.exporter, &log_failure)
            })
            .transpose()?;

        let tracer_provider = trace_enabled
            .then(|| {
                let resource = make_resource(settings, ResourceKind::Traces);
                build_tracer_provider(
                    &resource,
                    &settings.trace_exporter,
                    settings.span_attributes.clone(),
                    &trace_failure,
                )
            })
            .transpose()?;

        let tracer = tracer_provider
            .as_ref()
            .map(|provider| provider.tracer(settings.service_name.clone()));

        publish_globals(
            settings.tracestate.clone(),
            tracer_provider.clone(),
            metrics.clone(),
        )?;
        Ok(Some(Self {
            logger,
            tracer_provider,
            tracer,
            metrics,
            trace_failure,
            log_failure,
            shutdown_report: OnceLock::new(),
        }))
    }

    pub fn logger_layer<S>(&self) -> Option<impl Layer<S> + Send + Sync>
    where
        S: tracing::Subscriber + for<'span> LookupSpan<'span> + Send + Sync,
    {
        self.logger.as_ref().map(|logger| {
            OpenTelemetryTracingBridge::new(logger).with_filter(
                tracing_subscriber::filter::filter_fn(OtelProvider::log_export_filter),
            )
        })
    }

    pub fn tracing_layer<S>(&self) -> Option<impl Layer<S> + Send + Sync>
    where
        S: tracing::Subscriber + for<'span> LookupSpan<'span> + Send + Sync,
    {
        self.tracer.as_ref().map(|tracer| {
            tracing_opentelemetry::layer()
                .with_tracer(tracer.clone())
                .with_filter(tracing_subscriber::filter::filter_fn(
                    OtelProvider::trace_export_filter,
                ))
        })
    }

    pub fn log_export_filter(meta: &tracing::Metadata<'_>) -> bool {
        is_log_export_target(meta.target())
    }

    pub fn trace_export_filter(meta: &tracing::Metadata<'_>) -> bool {
        meta.is_span() || is_trace_safe_target(meta.target())
    }

    pub fn metrics(&self) -> Option<&MetricsClient> {
        self.metrics.as_ref()
    }
}

fn tracer_provider_builder<P: SpanProcessor + 'static>(
    resource: &Resource,
    span_attributes: BTreeMap<String, String>,
    processor: P,
) -> TracerProviderBuilder {
    let builder = SdkTracerProvider::builder().with_resource(resource.clone());
    if span_attributes.is_empty() {
        builder.with_span_processor(processor)
    } else {
        builder.with_span_processor(SpanAttributesProcessor {
            attributes: span_attributes
                .into_iter()
                .map(|(key, value)| KeyValue::new(Arc::<str>::from(key), Arc::<str>::from(value)))
                .collect(),
            inner: processor,
        })
    }
}

fn build_logger(
    resource: &Resource,
    exporter: &OtelExporter,
    failure: &ExportFailure,
) -> Result<SdkLoggerProvider, Box<dyn Error>> {
    let builder = SdkLoggerProvider::builder().with_resource(resource.clone());

    let exporter = match crate::config::resolve_exporter(exporter) {
        OtelExporter::None => return Ok(builder.build()),
        OtelExporter::Statsig => unreachable!("{STATSIG_UNRESOLVED}"),
        OtelExporter::OtlpGrpc {
            endpoint,
            headers,
            tls,
        } => {
            debug!("Using OTLP Grpc exporter: {endpoint}");

            let header_map = crate::otlp::build_header_map(&headers)?;
            let (channel, timeout) = crate::otlp::build_grpc_channel(
                &endpoint,
                tls.as_ref(),
                OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
                OTEL_EXPORTER_OTLP_LOGS_INSECURE,
                OTEL_EXPORTER_OTLP_LOGS_TIMEOUT,
            )?;

            LogExporter::builder()
                .with_tonic()
                .with_channel(channel)
                .with_timeout(timeout)
                .with_metadata(MetadataMap::from_headers(header_map))
                .build()?
        }
        OtelExporter::OtlpHttp {
            endpoint,
            headers,
            protocol,
            tls,
        } => {
            debug!("Using OTLP Http exporter: {endpoint}");
            crate::otlp::build_header_map(&headers)?;

            let mut exporter_builder = LogExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_protocol(crate::otlp::http_protocol(protocol))
                .with_headers(headers);

            let client = crate::otlp::build_http_client(
                tls.as_ref().unwrap_or(&OtelTlsConfig::default()),
                OTEL_EXPORTER_OTLP_LOGS_TIMEOUT,
            )?;
            exporter_builder = exporter_builder.with_http_client(client);

            exporter_builder.build()?
        }
    };

    Ok(builder
        .with_batch_exporter(TrackedExporter {
            inner: exporter,
            failure: failure.clone(),
        })
        .build())
}

fn build_tracer_provider(
    resource: &Resource,
    exporter: &OtelExporter,
    span_attributes: BTreeMap<String, String>,
    failure: &ExportFailure,
) -> Result<SdkTracerProvider, Box<dyn Error>> {
    let span_exporter = match crate::config::resolve_exporter(exporter) {
        OtelExporter::None => {
            return Ok(SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .build());
        }
        OtelExporter::Statsig => unreachable!("{STATSIG_UNRESOLVED}"),
        OtelExporter::OtlpGrpc {
            endpoint,
            headers,
            tls,
        } => {
            debug!("Using OTLP Grpc exporter for traces: {endpoint}");

            let header_map = crate::otlp::build_header_map(&headers)?;
            let (channel, timeout) = crate::otlp::build_grpc_channel(
                &endpoint,
                tls.as_ref(),
                OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
                OTEL_EXPORTER_OTLP_TRACES_INSECURE,
                OTEL_EXPORTER_OTLP_TRACES_TIMEOUT,
            )?;

            SpanExporter::builder()
                .with_tonic()
                .with_channel(channel)
                .with_timeout(timeout)
                .with_metadata(MetadataMap::from_headers(header_map))
                .build()?
        }
        OtelExporter::OtlpHttp {
            endpoint,
            headers,
            protocol,
            tls,
        } => {
            debug!("Using OTLP Http exporter for traces: {endpoint}");
            crate::otlp::build_header_map(&headers)?;

            let mut exporter_builder = SpanExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_protocol(crate::otlp::http_protocol(protocol))
                .with_headers(headers);

            if crate::otlp::current_tokio_runtime_is_multi_thread() {
                let client = crate::otlp::build_async_http_client(
                    tls.as_ref(),
                    OTEL_EXPORTER_OTLP_TRACES_TIMEOUT,
                )?;
                exporter_builder = exporter_builder.with_http_client(client);

                let processor = TokioBatchSpanProcessor::builder(
                    TrackedExporter {
                        inner: exporter_builder.build()?,
                        failure: failure.clone(),
                    },
                    runtime::Tokio,
                )
                .build();

                return Ok(tracer_provider_builder(resource, span_attributes, processor).build());
            }

            let client = crate::otlp::build_http_client(
                tls.as_ref().unwrap_or(&OtelTlsConfig::default()),
                OTEL_EXPORTER_OTLP_TRACES_TIMEOUT,
            )?;
            exporter_builder = exporter_builder.with_http_client(client);

            exporter_builder.build()?
        }
    };

    let processor = BatchSpanProcessor::builder(TrackedExporter {
        inner: span_exporter,
        failure: failure.clone(),
    })
    .build();

    Ok(tracer_provider_builder(resource, span_attributes, processor).build())
}
