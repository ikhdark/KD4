mod client;
mod config;
mod error;
pub(crate) mod names;
mod process;
pub(crate) mod runtime_metrics;
pub(crate) mod tags;
pub(crate) mod timer;
pub(crate) mod validation;

pub(crate) use crate::metrics::client::MetricTags;
pub use crate::metrics::client::MetricsClient;
pub use crate::metrics::config::MetricsConfig;
pub use crate::metrics::error::MetricsError;
pub use crate::metrics::error::Result;
pub use crate::metrics::process::record_process_start_once;
pub use names::*;
use std::sync::RwLock;
pub use tags::ORIGINATOR_TAG;
pub use tags::SessionMetricTagValues;
pub use tags::bounded_originator_tag_value;

static GLOBAL_METRICS: RwLock<Option<MetricsClient>> = RwLock::new(None);

pub(crate) fn replace_global(next: Option<MetricsClient>) -> Option<MetricsClient> {
    let mut current = GLOBAL_METRICS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::replace(&mut *current, next)
}

pub fn global() -> Option<MetricsClient> {
    GLOBAL_METRICS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub(crate) fn uninstall_global(metrics: &MetricsClient) {
    let removed = {
        let mut state = GLOBAL_METRICS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.as_ref().is_some_and(|current| current.same_client(metrics)) {
            state.take()
        } else {
            None
        }
    };
    drop(removed);
}
