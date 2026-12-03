use crate::metrics::MetricsClient;
use crate::metrics::client::MetricTags;
use opentelemetry::KeyValue;
use std::sync::Arc;
use crate::metrics::error::Result;
use std::time::Instant;

#[derive(Debug)]
pub struct Timer {
    name: String,
    tags: Arc<[KeyValue]>,
    client: MetricsClient,
    start_time: Instant,
    completed: bool,
}

impl Drop for Timer {
    fn drop(&mut self) {
        if !self.completed
            && let Err(e) = self.record(&[])
        {
            tracing::error!("metrics client error: {}", e);
        }
    }
}

impl Timer {
    pub(crate) fn new(name: &str, tags: Arc<[KeyValue]>, client: &MetricsClient) -> Self {
        Self {
            name: name.to_string(),
            tags,
            client: client.clone(),
            start_time: Instant::now(),
            completed: false,
        }
    }

    /// Record a checkpoint; dropping the timer still records its full lifetime.
    /// Additional tags override the tags supplied at construction.
    pub fn record(&self, additional_tags: &[(&str, &str)]) -> Result<()> {
        self.client.record_duration_with_tags(
            &self.name,
            self.start_time.elapsed(),
            MetricTags {
                base: Some(&self.tags),
                overrides: additional_tags,
            },
        )
    }

    /// Complete the timer without recording again on drop, even if recording fails.
    pub fn finish(mut self, additional_tags: &[(&str, &str)]) -> Result<()> {
        self.completed = true;
        self.record(additional_tags)
    }
}
