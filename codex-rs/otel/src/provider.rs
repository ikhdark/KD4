use crate::config::OtelExporter;
use crate::config::OtelHttpProtocol;
use crate::config::OtelSettings;
use crate::config::OtelTlsConfig;
use crate::config::StatsigMetricsSettings;
use crate::metrics::MetricsClient;
use crate::metrics::MetricsConfig;
use crate::metrics::MetricsError;
use crate::targets::is_log_export_target;
use crate::targets::is_trace_safe_target;
use gethostname::gethostname;
use opentelemetry::Context;
use opentelemetry::KeyValue;
use opentelemetry::global;
use opentelemetry::logs::Severity;
use opentelemetry::trace::Span as _;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::trace::noop::NoopTracerProvider;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::LogExporter;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_TIMEOUT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT;
use opentelemetry_otlp::Protocol;
use opentelemetry_otlp::SpanExporter;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::LogBatch;
use opentelemetry_sdk::logs::LogExporter as SdkLogExporter;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::runtime;
use opentelemetry_sdk::trace::BatchSpanProcessor;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::Span;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanExporter as SdkSpanExporter;
use opentelemetry_sdk::trace::SpanProcessor;
use opentelemetry_sdk::trace::Tracer;
use opentelemetry_sdk::trace::TracerProviderBuilder;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor as TokioBatchSpanProcessor;
use opentelemetry_semantic_conventions as semconv;
use std::collections::BTreeMap;
use std::error::Error;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;
use tracing::debug;
use tracing::warn;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

const ENV_ATTRIBUTE: &str = "env";
const HOST_NAME_ATTRIBUTE: &str = "host.name";
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

// Serialize Codex publications and disable only the provider Codex owns.
static GLOBAL_PUBLICATION: Mutex<()> = Mutex::new(());
static CODEX_GLOBAL_TRACER: std::sync::RwLock<Option<SdkTracerProvider>> =
    std::sync::RwLock::new(None);

struct CodexGlobalTracer;

impl opentelemetry::trace::TracerProvider for CodexGlobalTracer {
    type Tracer = global::BoxedTracer;

    fn tracer_with_scope(&self, scope: opentelemetry::InstrumentationScope) -> Self::Tracer {
        let provider = CODEX_GLOBAL_TRACER
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match provider {
            Some(provider) => global::BoxedTracer::new(Box::new(provider.tracer_with_scope(scope))),
            None => global::BoxedTracer::new(Box::new(
                NoopTracerProvider::new().tracer_with_scope(scope),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResourceKind {
    Logs,
    Traces,
}

/// The outcome of one signal's final drain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtelSignalShutdown {
    Disabled,
    /// The SDK acknowledged shutdown without a known error in the drain. This
    /// does not prove collector persistence or account for SDK queue drops.
    SdkComplete,
    /// Completion could not be confirmed within the shutdown budget.
    TimedOut,
    Failed(String),
}

/// Final shutdown outcome for every configured telemetry signal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "inspect the shutdown report for incomplete telemetry"]
pub struct OtelShutdownReport {
    pub traces: OtelSignalShutdown,
    pub metrics: OtelSignalShutdown,
    pub logs: OtelSignalShutdown,
}

impl OtelShutdownReport {
    /// Whether every enabled signal acknowledged shutdown without a known error.
    pub fn is_complete(&self) -> bool {
        [&self.traces, &self.metrics, &self.logs]
            .into_iter()
            .all(|status| {
                matches!(
                    status,
                    OtelSignalShutdown::Disabled | OtelSignalShutdown::SdkComplete
                )
            })
    }

    fn from_signals([traces, metrics, logs]: [OtelSignalShutdown; 3]) -> Self {
        Self {
            traces,
            metrics,
            logs,
        }
    }
}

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
    /// Stop the enabled signals concurrently, allowing their Tokio exporters to
    /// make progress. The single deadline covers all three signals.
    ///
    /// Dropping this future after polling does not cancel shutdown. Calling it
    /// again awaits the same report; a timeout does not restart any SDK work.
    pub async fn shutdown(&self) -> OtelShutdownReport {
        let mut report = self.start_shutdown(/*best_effort*/ false).clone();
        match report.wait_for(Option::is_some).await {
            Ok(report) => report.as_ref().expect("shutdown report is available").clone(),
            Err(_) => self.failed_shutdown_report("telemetry shutdown coordinator stopped"),
        }
    }

    fn failed_shutdown_report(&self, message: &str) -> OtelShutdownReport {
        OtelShutdownReport::from_signals(
            [
                self.tracer_provider.is_some(),
                self.metrics.is_some(),
                self.logger.is_some(),
            ]
            .map(|enabled| {
                if enabled {
                    OtelSignalShutdown::Failed(message.to_owned())
                } else {
                    OtelSignalShutdown::Disabled
                }
            }),
        )
    }

    fn start_shutdown(&self, best_effort: bool) -> &watch::Receiver<Option<OtelShutdownReport>> {
        self.shutdown_report.get_or_init(|| {
            let deadline = Instant::now() + SHUTDOWN_BUDGET;
            if let Some(metrics) = &self.metrics {
                // Only remove this provider's publication; a newer provider
                // may have already installed a different client.
                crate::metrics::uninstall_global(metrics);
            }
            let trace_failure = self.trace_failure.clone();
            let log_failure = self.log_failure.clone();
            let trace: Option<ShutdownJob> = self.tracer_provider.clone().map(|provider| {
                Box::new(move |remaining| {
                    trace_failure.shutdown_status(provider.shutdown_with_timeout(remaining))
                }) as ShutdownJob
            });
            let metrics: Option<ShutdownJob> = self.metrics.clone().map(|metrics| {
                Box::new(move |_| match metrics.shutdown() {
                    Ok(()) => OtelSignalShutdown::SdkComplete,
                    Err(MetricsError::ProviderShutdown { source }) => sdk_shutdown_status(source),
                    Err(error) => OtelSignalShutdown::Failed(error.to_string()),
                }) as ShutdownJob
            });
            let logs: Option<ShutdownJob> = self.logger.clone().map(|provider| {
                Box::new(move |remaining| {
                    log_failure.shutdown_status(provider.shutdown_with_timeout(remaining))
                }) as ShutdownJob
            });
            let (sender, report) = watch::channel(None);
            let completion = sender.clone();
            let dispatch = best_effort.then(|| tracing::dispatcher::get_default(Clone::clone));
            // Some SDK paths ignore the passed timeout. A detached OS thread
            // also avoids making Tokio's runtime teardown join a stuck
            // spawn_blocking task after we have reported a deadline expiry.
            let coordinator = thread::Builder::new()
                .name("codex-otel-drain".into())
                .spawn(move || {
                    let report = drain_signals([trace, metrics, logs], deadline);
                    let incomplete = dispatch.filter(|_| !report.is_complete());
                    completion.send_replace(Some(report.clone()));
                    if let Some(dispatch) = incomplete {
                        tracing::dispatcher::with_default(&dispatch, || warn_incomplete(&report));
                    }
                });
            if let Err(error) = coordinator {
                let report = self.failed_shutdown_report(&format!(
                    "could not start telemetry shutdown coordinator: {error}"
                ));
                if best_effort {
                    warn_incomplete(&report);
                }
                sender.send_replace(Some(report));
            }
            report
        })
    }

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

        let statsig = matches!(settings.metrics_exporter, OtelExporter::Statsig).then(|| {
            StatsigMetricsSettings {
                environment: settings.environment.clone(),
            }
        });
        publish_globals(
            settings.tracestate.clone(),
            tracer_provider.clone(),
            metrics.clone().map(|metrics| (metrics, statsig)),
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

    pub fn codex_export_filter(meta: &tracing::Metadata<'_>) -> bool {
        Self::log_export_filter(meta)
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

fn publish_globals(
    tracestate: BTreeMap<String, BTreeMap<String, String>>,
    tracer: Option<SdkTracerProvider>,
    metrics: Option<(MetricsClient, Option<StatsigMetricsSettings>)>,
) -> Result<(), Box<dyn Error>> {
    let publication = GLOBAL_PUBLICATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::trace_context::set_tracestate_entries(tracestate)?;
    let enabled = tracer.is_some();
    let displaced_tracer = std::mem::replace(
        &mut *CODEX_GLOBAL_TRACER
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        tracer,
    );
    if enabled {
        global::set_tracer_provider(CodexGlobalTracer);
        global::set_text_map_propagator(TraceContextPropagator::new());
    }
    let displaced = crate::metrics::replace_global(metrics);
    drop(publication);
    drop(displaced_tracer);
    // Destruction can drain the displaced metric provider. Do not hold either
    // the publication mutex or the metrics lock while it runs.
    drop(displaced);
    Ok(())
}

impl Drop for OtelProvider {
    fn drop(&mut self) {
        // Do not wait in Drop: this may be the exporter runtime's only
        // worker. Normal process owners explicitly await shutdown.
        self.start_shutdown(/*best_effort*/ true);
    }
}

type ShutdownJob = Box<dyn FnOnce(Duration) -> OtelSignalShutdown + Send>;

fn drain_signals(jobs: [Option<ShutdownJob>; 3], deadline: Instant) -> OtelShutdownReport {
    let mut outcomes = jobs.each_ref().map(|job| {
        if job.is_some() {
            OtelSignalShutdown::TimedOut
        } else {
            OtelSignalShutdown::Disabled
        }
    });
    let (complete, completed) = mpsc::channel();
    for (index, job) in jobs.into_iter().enumerate() {
        let Some(job) = job else {
            continue;
        };
        let complete = complete.clone();
        let worker = thread::Builder::new()
            .name("codex-otel-signal".into())
            .spawn(move || {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let outcome = catch_unwind(AssertUnwindSafe(|| job(remaining)))
                    .unwrap_or_else(|_| OtelSignalShutdown::Failed("shutdown panicked".into()));
                let _ = complete.send((index, Instant::now(), outcome));
            });
        if let Err(error) = worker {
            outcomes[index] =
                OtelSignalShutdown::Failed(format!("could not start shutdown worker: {error}"));
        }
    }
    drop(complete);

    // Wait only until the common deadline. An SDK call may finish later, but
    // must not retroactively turn an incomplete capture into a successful one.
    while let Ok((index, finished, outcome)) =
        completed.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if finished <= deadline {
            outcomes[index] = outcome;
        }
    }
    OtelShutdownReport::from_signals(outcomes)
}

fn warn_incomplete(report: &OtelShutdownReport) {
    // Avoid sending a diagnostic through the exporters that just failed.
    warn!(target: "otel_shutdown", ?report, "OpenTelemetry shutdown incomplete");
}

fn sdk_shutdown_status(error: OTelSdkError) -> OtelSignalShutdown {
    match error {
        OTelSdkError::Timeout(_) => OtelSignalShutdown::TimedOut,
        error => OtelSignalShutdown::Failed(error.to_string()),
    }
}

// SDK 0.33's standard trace and log batch processors acknowledge shutdown
// without forwarding the final export result. Remember the first known export
// error reported by the exporter, including errors in earlier batches.
#[derive(Clone, Debug, Default)]
struct ExportFailure(Arc<OnceLock<OtelSignalShutdown>>);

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

    fn shutdown_status(&self, result: OTelSdkResult) -> OtelSignalShutdown {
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
struct TrackedExporter<E> {
    inner: E,
    failure: ExportFailure,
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

fn make_resource(settings: &OtelSettings, kind: ResourceKind) -> Resource {
    let host_name = (kind == ResourceKind::Logs).then(detected_host_name).flatten();
    Resource::builder()
        .with_service_name(settings.service_name.clone())
        .with_attributes(resource_attributes(
            settings,
            host_name.as_deref(),
            kind,
        ))
        .build()
}

fn resource_attributes(
    settings: &OtelSettings,
    host_name: Option<&str>,
    kind: ResourceKind,
) -> Vec<KeyValue> {
    let mut attributes = vec![
        KeyValue::new(
            semconv::attribute::SERVICE_VERSION,
            settings.service_version.clone(),
        ),
        KeyValue::new(ENV_ATTRIBUTE, settings.environment.clone()),
    ];
    if kind == ResourceKind::Logs
        && let Some(host_name) = host_name.and_then(normalize_host_name)
    {
        attributes.push(KeyValue::new(HOST_NAME_ATTRIBUTE, host_name));
    }
    attributes
}

fn detected_host_name() -> Option<String> {
    let host_name = gethostname();
    normalize_host_name(host_name.to_string_lossy().as_ref())
}

fn normalize_host_name(host_name: &str) -> Option<String> {
    let host_name = host_name.trim();
    (!host_name.is_empty()).then(|| host_name.to_owned())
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

/// Applies configured attributes when spans start.
///
/// Resource attributes describe the provider process. These attributes are
/// per-span metadata, so they need to be attached before each span is exported.
/// Wrap the exporter processor so the SDK can move completed span data into one
/// processor instead of cloning it for a separate attribute-only processor.
#[derive(Debug)]
struct SpanAttributesProcessor<P> {
    inner: P,
    attributes: Vec<KeyValue>,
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

fn build_logger(
    resource: &Resource,
    exporter: &OtelExporter,
    failure: &ExportFailure,
) -> Result<SdkLoggerProvider, Box<dyn Error>> {
    let builder = SdkLoggerProvider::builder().with_resource(resource.clone());

    let exporter = match crate::config::resolve_exporter(exporter) {
        OtelExporter::None => return Ok(builder.build()),
        OtelExporter::Statsig => unreachable!("statsig exporter should be resolved"),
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

            let protocol = match protocol {
                OtelHttpProtocol::Binary => Protocol::HttpBinary,
                OtelHttpProtocol::Json => Protocol::HttpJson,
            };

            let mut exporter_builder = LogExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_protocol(protocol)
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
        OtelExporter::Statsig => unreachable!("statsig exporter should be resolved"),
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

            if crate::otlp::current_tokio_runtime_is_multi_thread() {
                let protocol = match protocol {
                    OtelHttpProtocol::Binary => Protocol::HttpBinary,
                    OtelHttpProtocol::Json => Protocol::HttpJson,
                };

                let mut exporter_builder = SpanExporter::builder()
                    .with_http()
                    .with_endpoint(endpoint)
                    .with_protocol(protocol)
                    .with_headers(headers);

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

            let protocol = match protocol {
                OtelHttpProtocol::Binary => Protocol::HttpBinary,
                OtelHttpProtocol::Json => Protocol::HttpJson,
            };

            let mut exporter_builder = SpanExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_protocol(protocol)
                .with_headers(headers);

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

