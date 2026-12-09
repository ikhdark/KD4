use crate::config::OtelExporter;
use crate::config::OtelHttpProtocol;
use crate::metrics::MetricsError;
use crate::metrics::Result;
use crate::metrics::config::MetricsConfig;
use crate::metrics::config::MetricsExporter;
use crate::metrics::names;
use crate::metrics::timer::Timer;
use crate::metrics::validation::validate_metric_name;
use crate::metrics::validation::validate_tag;
use crate::metrics::validation::validate_tags;
use codex_utils_string::sanitize_metric_tag_value;
use opentelemetry::InstrumentationScope;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Gauge;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_TIMEOUT;
use opentelemetry_otlp::Protocol;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::InstrumentKind;
use opentelemetry_sdk::metrics::ManualReader;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::Pipeline;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::reader::MetricReader;
use opentelemetry_semantic_conventions as semconv;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use tracing::debug;

const ENV_ATTRIBUTE: &str = "env";
const METER_NAME: &str = "codex";
const MILLISECOND_DURATION_UNIT: &str = "ms";
const MILLISECOND_DURATION_DESCRIPTION: &str = "Duration in milliseconds.";
const MILLISECOND_DURATION_BOUNDARIES: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];
// Preserve the existing boundaries for comparable buckets; extend each family
// in the range where the previous histogram lost resolution.
const PHASE_DURATION_BOUNDARIES_MS: &[f64] = &[
    0.0, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0,
    500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0, 10000.0,
];
const OPERATION_DURATION_BOUNDARIES_MS: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0, 15000.0, 30000.0, 60000.0, 120000.0, 300000.0, 600000.0,
];
const WIRE_BYTE_BOUNDARIES: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0, 16384.0, 32768.0, 65536.0, 131072.0, 262144.0, 524288.0, 1048576.0, 4194304.0, 16777216.0,
    67108864.0,
];
const SECOND_DURATION_UNIT: &str = "s";
const SECOND_DURATION_BOUNDARIES: &[f64] = &[
    0.0, 0.00001, 0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.075,
    0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0,
];

fn millisecond_duration_boundaries(name: &str) -> &'static [f64] {
    match name {
        names::SSE_PHASE_DURATION_METRIC
        | names::STARTUP_PHASE_DURATION_METRIC
        | names::TOOL_LIFECYCLE_PHASE_DURATION_METRIC => PHASE_DURATION_BOUNDARIES_MS,
        names::API_CALL_DURATION_METRIC
        | names::WEBSOCKET_REQUEST_DURATION_METRIC
        | names::TOOL_CALL_DURATION_METRIC
        | names::TURN_E2E_DURATION_METRIC
        | names::TURN_TTFT_DURATION_METRIC
        | names::TURN_TTFM_DURATION_METRIC
        | names::RESPONSES_API_OVERHEAD_DURATION_METRIC
        | names::RESPONSES_API_INFERENCE_TIME_DURATION_METRIC
        | names::SSE_EVENT_DURATION_METRIC
        | names::WEBSOCKET_EVENT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC => OPERATION_DURATION_BOUNDARIES_MS,
        _ => MILLISECOND_DURATION_BOUNDARIES,
    }
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct InstrumentKey<'a> {
    name: Cow<'a, str>,
    unit: Option<&'static str>,
    description: Option<Cow<'a, str>>,
}

impl InstrumentKey<'_> {
    fn into_owned(self) -> InstrumentKey<'static> {
        InstrumentKey {
            name: Cow::Owned(self.name.into_owned()),
            unit: self.unit,
            description: self.description.map(|value| Cow::Owned(value.into_owned())),
        }
    }
}

#[derive(Clone, Debug)]
struct SharedManualReader {
    inner: Arc<ManualReader>,
}

impl SharedManualReader {
    fn new(inner: Arc<ManualReader>) -> Self {
        Self { inner }
    }
}

impl MetricReader for SharedManualReader {
    fn register_pipeline(&self, pipeline: Weak<Pipeline>) {
        self.inner.register_pipeline(pipeline);
    }

    fn collect(&self, rm: &mut ResourceMetrics) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.collect(rm)
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self, kind: InstrumentKind) -> Temporality {
        self.inner.temporality(kind)
    }
}

/// Request tags layered over the client's defaults or a prepared session base.
#[derive(Clone, Copy)]
pub(crate) struct MetricTags<'a> {
    pub(crate) base: Option<&'a [KeyValue]>,
    pub(crate) overrides: &'a [(&'a str, &'a str)],
}

impl<'a> From<&'a [(&'a str, &'a str)]> for MetricTags<'a> {
    fn from(overrides: &'a [(&'a str, &'a str)]) -> Self {
        Self {
            base: None,
            overrides,
        }
    }
}

#[derive(Debug)]
struct MetricsClientInner {
    meter_provider: SdkMeterProvider,
    meter: Meter,
    counters: Mutex<HashMap<InstrumentKey<'static>, Counter<u64>>>,
    gauges: Mutex<HashMap<InstrumentKey<'static>, Gauge<i64>>>,
    histograms: Mutex<HashMap<String, IntegerHistogram>>,
    duration_histograms: Mutex<HashMap<InstrumentKey<'static>, Histogram<f64>>>,
    runtime_reader: Option<Arc<ManualReader>>,
    default_attributes: Vec<KeyValue>,
}

#[derive(Clone, Debug)]
struct IntegerHistogram {
    distribution: Histogram<f64>,
    exact_sample: Gauge<i64>,
}

impl MetricsClientInner {
    fn counter(
        &self,
        name: &str,
        description: Option<&str>,
        inc: i64,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        validate_metric_name(name)?;
        if inc < 0 {
            return Err(MetricsError::NegativeCounterIncrement {
                name: name.to_string(),
                inc,
            });
        }
        let attributes = self.attributes(tags)?;

        self.record_counter(name, description, inc, &attributes);
        Ok(())
    }

    fn record_counter(
        &self,
        name: &str,
        description: Option<&str>,
        inc: i64,
        attributes: &[KeyValue],
    ) {
        let key = InstrumentKey {
            name: Cow::Borrowed(name),
            unit: None,
            description: description.map(Cow::Borrowed),
        };
        let cached = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let counter = cached.unwrap_or_else(|| {
            // SDK instrument resolution can call configured views. Keep that work
            // outside the shared cache so existing counters remain independent.
            let builder = self.meter.u64_counter(name.to_string());
            let created = match description {
                Some(description) => builder.with_description(description.to_string()).build(),
                None => builder.build(),
            };
            self.counters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(key.into_owned())
                .or_insert(created)
                .clone()
        });
        counter.add(inc as u64, attributes);
    }

    fn histogram(&self, name: &str, value: i64, tags: MetricTags<'_>) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags)?;

        let cached = self
            .histograms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned();
        let instruments = cached.unwrap_or_else(|| {
            // Isolate each source histogram in its own scope so that the
            // exact gauge needs neither a new tag nor shared cardinality
            // across unrelated histograms. SDK callbacks stay outside locks.
            let scope = InstrumentationScope::builder(format!(
                "{}{name}",
                names::EXACT_INTEGER_HISTOGRAM_SCOPE_PREFIX,
            ))
            .build();
            let exact_meter = self.meter_provider.meter_with_scope(scope);
            let distribution = self.meter.f64_histogram(name.to_string());
            let distribution = if name == "codex.transport_phase.wire_bytes" {
                distribution.with_boundaries(WIRE_BYTE_BOUNDARIES.to_vec())
            } else {
                distribution
            };
            let created = IntegerHistogram {
                distribution: distribution.build(),
                exact_sample: exact_meter
                    .i64_gauge(names::EXACT_INTEGER_HISTOGRAM_SAMPLE_METRIC)
                    .with_description("Most recent signed integer sample of the scoped histogram")
                    .build(),
            };
            self.histograms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(name.to_string())
                .or_insert(created)
                .clone()
        });
        instruments.distribution.record(value as f64, &attributes);
        instruments.exact_sample.record(value, &attributes);
        Ok(())
    }

    fn gauge(
        &self,
        name: &str,
        description: Option<&str>,
        value: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags.into())?;

        let key = InstrumentKey {
            name: Cow::Borrowed(name),
            unit: None,
            description: description.map(Cow::Borrowed),
        };
        let cached = self
            .gauges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let gauge = cached.unwrap_or_else(|| {
            let builder = self.meter.i64_gauge(name.to_string());
            let created = match description {
                Some(description) => builder.with_description(description.to_string()).build(),
                None => builder.build(),
            };
            self.gauges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(key.into_owned())
                .or_insert(created)
                .clone()
        });
        gauge.record(value, &attributes);
        Ok(())
    }

    fn register_observable_gauge(
        &self,
        name: &str,
        description: &str,
        observe: impl Fn() -> i64 + Send + Sync + 'static,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags.into())?.into_owned();
        let _gauge = self
            .meter
            .i64_observable_gauge(name.to_string())
            .with_description(description.to_string())
            .with_callback(move |observer| observer.observe(observe(), &attributes))
            .build();
        Ok(())
    }

    fn duration_histogram(
        &self,
        name: &str,
        value: f64,
        unit: &'static str,
        description: &str,
        boundaries: &'static [f64],
        tags: MetricTags<'_>,
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags)?;

        self.record_duration_histogram(name, value, unit, description, boundaries, &attributes);
        Ok(())
    }

    fn record_duration_histogram(
        &self,
        name: &str,
        value: f64,
        unit: &'static str,
        description: &str,
        boundaries: &'static [f64],
        attributes: &[KeyValue],
    ) {
        let key = InstrumentKey {
            name: Cow::Borrowed(name),
            unit: Some(unit),
            description: Some(Cow::Borrowed(description)),
        };
        let cached = self
            .duration_histograms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let histogram = cached.unwrap_or_else(|| {
            let created = self
                .meter
                .f64_histogram(name.to_string())
                .with_unit(unit)
                .with_description(description.to_string())
                .with_boundaries(boundaries.to_vec())
                .build();
            self.duration_histograms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(key.into_owned())
                .or_insert(created)
                .clone()
        });
        histogram.record(value, attributes);
    }

    fn counter_and_duration(
        &self,
        count_name: &str,
        duration_name: &str,
        inc: i64,
        duration: Duration,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        validate_metric_name(count_name)?;
        validate_metric_name(duration_name)?;
        if inc < 0 {
            return Err(MetricsError::NegativeCounterIncrement {
                name: count_name.to_string(),
                inc,
            });
        }
        let attributes = self.attributes(tags)?;
        self.record_counter(count_name, /*description*/ None, inc, &attributes);
        self.record_duration_histogram(
            duration_name,
            (duration.as_secs_f64() * 1000.0).min(i64::MAX as f64),
            MILLISECOND_DURATION_UNIT,
            MILLISECOND_DURATION_DESCRIPTION,
            millisecond_duration_boundaries(duration_name),
            &attributes,
        );
        Ok(())
    }

    fn attributes<'a>(&'a self, tags: MetricTags<'a>) -> Result<Cow<'a, [KeyValue]>> {
        let base = tags.base.unwrap_or(&self.default_attributes);
        if tags.overrides.is_empty() {
            return Ok(Cow::Borrowed(base));
        }

        // The base is already sorted and validated. Clone only the handles to
        // its shared strings, and validate/allocate for the event tags alone.
        let mut merged = Vec::with_capacity(base.len() + tags.overrides.len());
        merged.extend_from_slice(base);
        for &(key, value) in tags.overrides {
            validate_tag(key, value)?;
            let attribute = KeyValue::new(Arc::<str>::from(key), Arc::<str>::from(value));
            match merged.binary_search_by(|item| item.key.as_str().cmp(key)) {
                Ok(index) => merged[index] = attribute,
                Err(index) => merged.insert(index, attribute),
            }
        }
        Ok(Cow::Owned(merged))
    }

    fn shutdown(&self) -> Result<()> {
        debug!("shutting down OTEL metrics");
        // PeriodicReader collects and exports the final interval on shutdown.
        self.meter_provider
            .shutdown()
            .map_err(|source| MetricsError::ProviderShutdown { source })
    }
}

/// OpenTelemetry metrics client used by Codex.
#[derive(Clone, Debug)]
pub struct MetricsClient(std::sync::Arc<MetricsClientInner>);

impl MetricsClient {
    pub(crate) fn same_client(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Build a metrics client from configuration and validate defaults.
    pub fn new(config: MetricsConfig) -> Result<Self> {
        let MetricsConfig {
            environment,
            service_name,
            service_version,
            exporter,
            export_interval,
            runtime_reader,
            default_tags,
        } = config;

        validate_tags(&default_tags)?;

        let mut resource_attributes = Vec::with_capacity(4);
        resource_attributes.push(KeyValue::new(
            semconv::attribute::SERVICE_VERSION,
            service_version,
        ));
        resource_attributes.push(KeyValue::new(ENV_ATTRIBUTE, environment));
        resource_attributes.extend(os_resource_attributes());

        let resource = Resource::builder()
            .with_service_name(service_name)
            .with_attributes(resource_attributes)
            .build();

        let runtime_reader = runtime_reader.then(|| {
            Arc::new(
                ManualReader::builder()
                    .with_temporality(Temporality::Delta)
                    .build(),
            )
        });

        let (meter_provider, meter) = match exporter {
            MetricsExporter::Otlp(exporter) => {
                let exporter = build_otlp_metric_exporter(exporter, Temporality::Delta)?;
                build_provider(resource, exporter, export_interval, runtime_reader.clone())
            }
        };

        Ok(Self(std::sync::Arc::new(MetricsClientInner {
            meter_provider,
            meter,
            counters: Mutex::new(HashMap::new()),
            gauges: Mutex::new(HashMap::new()),
            histograms: Mutex::new(HashMap::new()),
            duration_histograms: Mutex::new(HashMap::new()),
            runtime_reader,
            default_attributes: default_tags
                .into_iter()
                .map(|(key, value)| KeyValue::new(Arc::<str>::from(key), Arc::<str>::from(value)))
                .collect(),
        })))
    }

    pub(crate) fn prepare_attributes(&self, tags: &[(&str, &str)]) -> Result<Arc<[KeyValue]>> {
        Ok(self.0.attributes(tags.into())?.into())
    }

    /// Send a single counter increment.
    pub fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.counter_with_tags(name, inc, tags.into())
    }

    pub(crate) fn counter_with_tags(&self, name: &str, inc: i64, tags: MetricTags<'_>) -> Result<()> {
        self.0.counter(name, /*description*/ None, inc, tags)
    }

    /// Send a single counter increment with an instrument description.
    pub fn counter_with_description(
        &self,
        name: &str,
        description: &str,
        inc: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.0.counter(name, Some(description), inc, tags.into())
    }

    /// Record an integer sample in the existing floating-point distribution
    /// and its signed 64-bit last-sample companion.
    ///
    /// The distribution may round outside `[-2^53, 2^53]`. To read the
    /// exact latest value per attribute set, select the companion metric
    /// in the instrumentation scope formed from the prefix and this name.
    /// The companion is a gauge, not a history of individual observations.
    pub fn histogram(&self, name: &str, value: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.histogram_with_tags(name, value, tags.into())
    }

    pub(crate) fn histogram_with_tags(
        &self,
        name: &str,
        value: i64,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        self.0.histogram(name, value, tags)
    }

    /// Send a single gauge measurement.
    pub fn gauge(&self, name: &str, value: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.0.gauge(name, /*description*/ None, value, tags)
    }

    /// Send a single gauge measurement with an instrument description.
    pub fn gauge_with_description(
        &self,
        name: &str,
        description: &str,
        value: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.0.gauge(name, Some(description), value, tags)
    }

    /// Register a gauge callback that reports the current value on every collection.
    pub fn register_observable_gauge_with_description(
        &self,
        name: &str,
        description: &str,
        observe: impl Fn() -> i64 + Send + Sync + 'static,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.0
            .register_observable_gauge(name, description, observe, tags)
    }

    /// Record a duration in milliseconds using a histogram.
    pub fn record_duration(
        &self,
        name: &str,
        duration: Duration,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_duration_with_tags(name, duration, tags.into())
    }

    pub(crate) fn record_duration_with_tags(
        &self,
        name: &str,
        duration: Duration,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        self.0.duration_histogram(
            name,
            (duration.as_secs_f64() * 1000.0).min(i64::MAX as f64),
            MILLISECOND_DURATION_UNIT,
            MILLISECOND_DURATION_DESCRIPTION,
            millisecond_duration_boundaries(name),
            tags,
        )
    }

    /// Record a counter increment and its duration with one validated attribute set.
    pub fn record_count_and_duration(
        &self,
        count_name: &str,
        duration_name: &str,
        inc: i64,
        duration: Duration,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_count_and_duration_with_tags(count_name, duration_name, inc, duration, tags.into())
    }

    pub(crate) fn record_count_and_duration_with_tags(
        &self,
        count_name: &str,
        duration_name: &str,
        inc: i64,
        duration: Duration,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        self.0
            .counter_and_duration(count_name, duration_name, inc, duration, tags)
    }

    /// Increment a counter by one and record a duration in seconds using shared attributes.
    ///
    /// Each instrument is provided as a (name, description) pair. A validation error
    /// records neither sample.
    pub fn record_count_and_duration_seconds_with_descriptions(
        &self,
        (count_name, count_description): (&str, &str),
        (duration_name, duration_description): (&str, &str),
        duration: Duration,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(count_name)?;
        validate_metric_name(duration_name)?;
        let attributes = self.0.attributes(tags.into())?;
        self.0.record_counter(
            count_name,
            Some(count_description),
            /*inc*/ 1,
            &attributes,
        );
        self.0.record_duration_histogram(
            duration_name,
            duration.as_secs_f64(),
            SECOND_DURATION_UNIT,
            duration_description,
            SECOND_DURATION_BOUNDARIES,
            &attributes,
        );
        Ok(())
    }

    /// Record a duration in seconds using a histogram with an instrument description.
    pub fn record_duration_seconds_with_description(
        &self,
        name: &str,
        description: &str,
        duration: Duration,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.0.duration_histogram(
            name,
            duration.as_secs_f64(),
            SECOND_DURATION_UNIT,
            description,
            SECOND_DURATION_BOUNDARIES,
            tags.into(),
        )
    }

    pub fn start_timer(
        &self,
        name: &str,
        tags: &[(&str, &str)],
    ) -> std::result::Result<Timer, MetricsError> {
        validate_metric_name(name)?;
        Ok(Timer::new(name, self.prepare_attributes(tags)?, self))
    }

    /// Collect a runtime metrics snapshot without shutting down the provider.
    /// Clones share the delta reader: each collection drains the preceding interval.
    pub fn snapshot(&self) -> Result<ResourceMetrics> {
        let Some(reader) = &self.0.runtime_reader else {
            return Err(MetricsError::RuntimeSnapshotUnavailable);
        };
        let mut snapshot = ResourceMetrics::default();
        reader
            .collect(&mut snapshot)
            .map_err(|source| MetricsError::RuntimeSnapshotCollect { source })?;
        Ok(snapshot)
    }

    /// Flush metrics and stop the underlying OTEL meter provider.
    pub fn shutdown(&self) -> Result<()> {
        self.0.shutdown()
    }
}

fn os_resource_attributes() -> Vec<KeyValue> {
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

fn build_provider<E>(
    resource: Resource,
    exporter: E,
    interval: Option<Duration>,
    runtime_reader: Option<Arc<ManualReader>>,
) -> (SdkMeterProvider, Meter)
where
    E: opentelemetry_sdk::metrics::exporter::PushMetricExporter + 'static,
{
    let mut reader_builder = PeriodicReader::builder(exporter);
    if let Some(interval) = interval {
        reader_builder = reader_builder.with_interval(interval);
    }
    let reader = reader_builder.build();
    let mut provider_builder = SdkMeterProvider::builder().with_resource(resource);
    if let Some(reader) = runtime_reader {
        provider_builder = provider_builder.with_reader(SharedManualReader::new(reader));
    }
    let provider = provider_builder.with_reader(reader).build();
    let meter = provider.meter(METER_NAME);
    (provider, meter)
}

fn build_otlp_metric_exporter(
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
            debug!("Using OTLP Grpc exporter for metrics: {endpoint}");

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
            debug!("Using OTLP Http exporter for metrics: {endpoint}");
            crate::otlp::build_header_map(&headers).map_err(|err| MetricsError::InvalidConfig {
                message: err.to_string(),
            })?;

            let protocol = match protocol {
                OtelHttpProtocol::Binary => Protocol::HttpBinary,
                OtelHttpProtocol::Json => Protocol::HttpJson,
            };

            let mut exporter_builder = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_temporality(temporality)
                .with_protocol(protocol)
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

