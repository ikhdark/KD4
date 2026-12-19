//! Structural selection telemetry follows the originating dispatch, not a
//! process-global journal. No selectors, source text, paths or error messages.
use std::future::Future;
use std::sync::Arc;

use serde::Serialize;

/// One structural request. Unmeasured and inapplicable fields stay absent.
/// String labels are bounded producer codes; identities are SHA-256 hex.
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StructuralObservation {
    pub operation: Option<String>,
    pub language: Option<String>,
    pub grammar: Option<String>,
    pub parser: Option<String>,
    pub path_sha256: Option<String>,
    pub source_sha256: Option<String>,
    pub source_bytes: Option<u64>,
    pub resource_id: Option<String>,
    pub canonical_uri_sha256: Option<String>,
    pub environment_sha256: Option<String>,
    pub mode: Option<String>,
    pub init_ns: Option<u64>,
    pub parse_ns: Option<u64>,
    pub index_ns: Option<u64>,
    pub traversal_ns: Option<u64>,
    pub query_ns: Option<u64>,
    pub nodes: Option<u64>,
    pub depth: Option<u64>,
    pub changed_ranges: Option<u64>,
    pub selector_count: Option<u64>,
    pub result_count: Option<u64>,
    pub failed_count: Option<u64>,
    pub ambiguous_count: Option<u64>,
    pub cache_eligible: Option<bool>,
    pub cache_hit: Option<bool>,
    pub cache_rejection: Option<String>,
    pub cache_evictions: Option<u64>,
    pub reused: Option<bool>,
    pub deadline: Option<bool>,
    pub cancelled: Option<bool>,
    pub limit: Option<String>,
    pub errors: Option<u64>,
    pub missing: Option<u64>,
    pub ambiguous: Option<bool>,
    pub unsupported: Option<bool>,
    pub fallback: Option<String>,
    pub truncated: Option<bool>,
    pub complete: Option<bool>,
}

tokio::task_local! {
    static ACTIVE: StructuralObserver;
}

/// Capture before spawning. Scope the future, or enter synchronously in a
/// blocking worker; either form restores any prior observer on exit.
#[derive(Clone, Default)]
pub struct StructuralObserver(Option<Arc<dyn Fn(StructuralObservation) + Send + Sync>>);

impl StructuralObserver {
    pub fn new(observe: impl Fn(StructuralObservation) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(observe)))
    }

    pub fn current() -> Self {
        ACTIVE.try_with(Clone::clone).unwrap_or_default()
    }

    pub fn enter<T>(self, work: impl FnOnce() -> T) -> T {
        ACTIVE.sync_scope(self, work)
    }

    pub fn scope<F: Future>(self, work: F) -> impl Future<Output = F::Output> {
        ACTIVE.scope(self, work)
    }

    pub fn record(&self, observation: StructuralObservation) {
        if let Some(observe) = &self.0 {
            observe(observation);
        }
    }
}

pub fn record(observation: StructuralObservation) {
    let _ = ACTIVE.try_with(|observer| observer.record(observation));
}
