use crate::metrics::MetricsClient;
use crate::metrics::error::Result;
use std::time::Instant;

#[derive(Debug)]
pub struct Timer {
    name: String,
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
    pub(crate) fn new(name: &str, client: &MetricsClient) -> Self {
        Self {
            name: name.to_string(),
            client: client.clone(),
            start_time: Instant::now(),
            completed: false,
        }
    }

    fn record(&self, tags: &[(&str, &str)]) -> Result<()> {
        self.client
            .record_duration(&self.name, self.start_time.elapsed(), tags)
    }

    /// Complete the timer without recording again on drop, even if recording fails.
    pub fn finish(mut self, tags: &[(&str, &str)]) -> Result<()> {
        self.completed = true;
        self.record(tags)
    }
}
