//! Publishes the process-global tracer that Codex owns.

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Mutex;

use opentelemetry::global;
use opentelemetry::trace::noop::NoopTracerProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;

use crate::metrics::MetricsClient;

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

pub(super) fn publish_globals(
    tracestate: BTreeMap<String, BTreeMap<String, String>>,
    tracer: Option<SdkTracerProvider>,
    metrics: Option<MetricsClient>,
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
