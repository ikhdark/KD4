//! The metrics client: validated instruments, tags and shutdown.

mod export_pipeline;
mod histogram_buckets;

use crate::metrics::MetricsError;
use crate::metrics::Result;
use crate::metrics::config::MetricsConfig;
use crate::metrics::names;
use crate::metrics::timer::Timer;
use crate::metrics::validation::validate_metric_name;
use crate::metrics::validation::validate_tag;
use crate::provider::resource_identity::ENV_ATTRIBUTE;
use opentelemetry::InstrumentationScope;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Gauge;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_semantic_conventions as semconv;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tracing::debug;
use export_pipeline::build_otlp_metric_exporter;
use export_pipeline::build_provider;
use export_pipeline::os_resource_attributes;
use histogram_buckets::WIRE_BYTE_BOUNDARIES;
use histogram_buckets::millisecond_duration_boundaries;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const MILLISECOND_DURATION_UNIT: &str = "ms";
const MILLISECOND_DURATION_DESCRIPTION: &str = "Duration in milliseconds.";

fn get_or_create<T: Clone>(
    cache: &Mutex<HashMap<String, T>>,
    name: &str,
    build: impl FnOnce() -> T,
) -> T {
    let cached = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
        .cloned();
    cached.unwrap_or_else(|| {
        // SDK resolution can call configured views. Build outside the cache
        // lock, then use the winner if another caller published first.
        let created = build();
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(name.to_string())
            .or_insert(created)
            .clone()
    })
}

/// Request tags layered over a prepared session base.
#[derive(Clone, Copy)]
pub(crate) struct MetricTags<'a> {
    pub(crate) base: &'a [KeyValue],
    pub(crate) overrides: &'a [(&'a str, &'a str)],
}

impl<'a> From<&'a [(&'a str, &'a str)]> for MetricTags<'a> {
    fn from(overrides: &'a [(&'a str, &'a str)]) -> Self {
        Self {
            base: &[],
            overrides,
        }
    }
}

impl<'a> MetricTags<'a> {
    fn attributes(self) -> Result<Cow<'a, [KeyValue]>> {
        let base = self.base;
        if self.overrides.is_empty() {
            return Ok(Cow::Borrowed(base));
        }

        // The base is already sorted and validated. Clone only the handles to
        // its shared strings, and validate/allocate for the event tags alone.
        let mut merged = Vec::with_capacity(base.len() + self.overrides.len());
        merged.extend_from_slice(base);
        for &(key, value) in self.overrides {
            validate_tag(key, value)?;
            let attribute = KeyValue::new(Arc::<str>::from(key), Arc::<str>::from(value));
            match merged.binary_search_by(|item| item.key.as_str().cmp(key)) {
                Ok(index) => merged[index] = attribute,
                Err(index) => merged.insert(index, attribute),
            }
        }
        Ok(Cow::Owned(merged))
    }
}

#[derive(Debug)]
struct MetricsClientInner {
    meter_provider: SdkMeterProvider,
    meter: Meter,
    counters: Mutex<HashMap<String, Counter<u64>>>,
    histograms: Mutex<HashMap<String, IntegerHistogram>>,
    duration_histograms: Mutex<HashMap<String, Histogram<f64>>>,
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
        let attributes = tags.attributes()?;

        self.record_counter(name, inc, &attributes);
        Ok(())
    }

    fn record_counter(&self, name: &str, inc: i64, attributes: &[KeyValue]) {
        let counter = get_or_create(&self.counters, name, || {
            self.meter.u64_counter(name.to_string()).build()
        });
        counter.add(inc as u64, attributes);
    }

    fn histogram(&self, name: &str, value: i64, tags: MetricTags<'_>) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = tags.attributes()?;

        let instruments = get_or_create(&self.histograms, name, || {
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
            IntegerHistogram {
                distribution: distribution.build(),
                exact_sample: exact_meter
                    .i64_gauge(names::EXACT_INTEGER_HISTOGRAM_SAMPLE_METRIC)
                    .with_description("Most recent signed integer sample of the scoped histogram")
                    .build(),
            }
        });
        instruments.distribution.record(value as f64, &attributes);
        instruments.exact_sample.record(value, &attributes);
        Ok(())
    }

    fn duration_histogram(&self, name: &str, duration: Duration, tags: MetricTags<'_>) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = tags.attributes()?;

        self.record_duration_histogram(name, duration, &attributes);
        Ok(())
    }

    fn record_duration_histogram(&self, name: &str, duration: Duration, attributes: &[KeyValue]) {
        let histogram = get_or_create(&self.duration_histograms, name, || {
            self.meter
                .f64_histogram(name.to_string())
                .with_unit(MILLISECOND_DURATION_UNIT)
                .with_description(MILLISECOND_DURATION_DESCRIPTION)
                .with_boundaries(millisecond_duration_boundaries(name).to_vec())
                .build()
        });
        histogram.record(
            (duration.as_secs_f64() * 1000.0).min(i64::MAX as f64),
            attributes,
        );
    }

    fn counter_and_duration(
        &self,
        count_name: &str,
        duration_name: &str,
        duration: Duration,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        validate_metric_name(count_name)?;
        validate_metric_name(duration_name)?;
        let attributes = tags.attributes()?;
        self.record_counter(count_name, 1, &attributes);
        self.record_duration_histogram(duration_name, duration, &attributes);
        Ok(())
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

    /// Build a metrics client from configuration.
    pub fn new(config: MetricsConfig) -> Result<Self> {
        let MetricsConfig {
            environment,
            service_name,
            service_version,
            exporter,
        } = config;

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

        let exporter = build_otlp_metric_exporter(exporter, Temporality::Delta)?;
        let (meter_provider, meter) = build_provider(resource, exporter);

        Ok(Self(std::sync::Arc::new(MetricsClientInner {
            meter_provider,
            meter,
            counters: Mutex::new(HashMap::new()),
            histograms: Mutex::new(HashMap::new()),
            duration_histograms: Mutex::new(HashMap::new()),
        })))
    }

    pub(crate) fn prepare_attributes(&self, tags: &[(&str, &str)]) -> Result<Arc<[KeyValue]>> {
        Ok(MetricTags::from(tags).attributes()?.into())
    }

    /// Send a single counter increment.
    pub fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.counter_with_tags(name, inc, tags.into())
    }

    pub(crate) fn counter_with_tags(&self, name: &str, inc: i64, tags: MetricTags<'_>) -> Result<()> {
        self.0.counter(name, inc, tags)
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
        self.0.duration_histogram(name, duration, tags)
    }

    pub(crate) fn record_count_and_duration_with_tags(
        &self,
        count_name: &str,
        duration_name: &str,
        duration: Duration,
        tags: MetricTags<'_>,
    ) -> Result<()> {
        self.0
            .counter_and_duration(count_name, duration_name, duration, tags)
    }

    pub fn start_timer(&self, name: &str) -> std::result::Result<Timer, MetricsError> {
        validate_metric_name(name)?;
        Ok(Timer::new(name, self))
    }

    /// Flush metrics and stop the underlying OTEL meter provider.
    pub fn shutdown(&self) -> Result<()> {
        self.0.shutdown()
    }
}
