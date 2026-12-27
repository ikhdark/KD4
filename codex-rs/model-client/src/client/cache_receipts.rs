//! Owns the prompt-cache receipts used to compare one request with its predecessor.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Instant;

use tokio::sync::oneshot;
use tracing::trace;

use super::request_measurements::ModelRequestMeasurements;
use super::request_measurements::PromptContextBaseline;

#[derive(Debug, Default)]
pub(super) struct PromptContextMeasurements {
    baseline: Option<PromptContextBaseline>,
    /// Last admitted comparison-eligible completion and its request-time authority.
    pub(super) latest_cache_comparison: Option<([u8; 32], String)>,
    pub(super) last_cache_receipt: Option<CacheReceipt>,
    latest_attempt: Option<String>,
    predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
}

#[derive(Debug)]
pub(super) struct CacheReceipt {
    pub(super) completed: Instant,
    pub(super) connection: String,
    pub(super) responses: u64,
    pub(super) input: Option<i64>,
    pub(super) cached: Option<i64>,
    pub(super) incremental: bool,
}

#[derive(Clone, Copy)]
pub(super) enum CacheForecast {
    Cold,
    Replay,
    Warm,
    Unknown,
}

impl CacheForecast {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Replay => "replay",
            Self::Warm => "warm",
            Self::Unknown => "unknown",
        }
    }
}

/// Recorded prompts were cold after this much idleness.
pub const CACHE_COLD_AFTER_SECS: u64 = 65 * 60;

impl CacheReceipt {
    // Observational bands, not a provider TTL or proof of a hit.
    pub(super) fn forecast(&self, incremental: bool) -> CacheForecast {
        let idle = self.completed.elapsed().as_secs();
        if idle > CACHE_COLD_AFTER_SECS {
            CacheForecast::Cold
        } else if !incremental {
            CacheForecast::Replay
        } else if idle < 30 * 60 && self.input.is_some_and(|n| n > 0) {
            CacheForecast::Warm
        } else {
            CacheForecast::Unknown
        }
    }
}

pub(super) struct CacheComparisonCompletion {
    pub(super) scope: [u8; 32],
    pub(super) owner: Arc<StdMutex<PromptContextMeasurements>>,
    pub(super) connection: String,
    pub(super) incremental: bool,
}

impl CacheComparisonCompletion {
    /// Bind the comparison to the connection and replay mode this request uses,
    /// and log what the predecessor's receipt forecasts for it.
    pub(super) fn bind_dispatch(&mut self, connection: String, incremental: bool) {
        self.connection = connection;
        self.incremental = incremental;
        let state = self.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last) = &state.last_cache_receipt {
            let idle = last.completed.elapsed();
            let forecast = last.forecast(self.incremental && self.connection == last.connection);
            trace!(target: "codex_core::client", forecast = forecast.as_str(), ?idle, prior_input = ?last.input,
                prior_cached = ?last.cached, prior_incremental = last.incremental,
                responses = last.responses, idle_cache_risk = idle.as_secs() >= 240
                    && last.input.is_some_and(|n| n >= 96_000), "cache forecast");
        }
    }
}

impl PromptContextMeasurements {
    pub(super) fn begin(&mut self, physical_attempt_id: String) -> PromptContextMeasurementDispatch {
        let (sender, receiver) = oneshot::channel();
        let predecessor = self.predecessor.replace(receiver);
        self.latest_attempt = Some(physical_attempt_id.clone());
        PromptContextMeasurementDispatch {
            physical_attempt_id,
            predecessor,
            initial_baseline: self.baseline.clone(),
            sender,
        }
    }
}

pub(super) struct PromptContextMeasurementDispatch {
    physical_attempt_id: String,
    predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
    initial_baseline: Option<PromptContextBaseline>,
    sender: oneshot::Sender<Option<PromptContextBaseline>>,
}

impl PromptContextMeasurementDispatch {
    pub(super) async fn compare_and_publish(
        self,
        owner: &StdMutex<PromptContextMeasurements>,
        measurements: &mut ModelRequestMeasurements,
        prompt_cache_key: Option<&str>,
    ) {
        let baseline = measurements
            .compare_after_predecessor(
                self.predecessor,
                self.initial_baseline,
                prompt_cache_key,
            )
            .await;
        {
            let mut owner = owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if owner.latest_attempt.as_deref() == Some(self.physical_attempt_id.as_str()) {
                owner.baseline = baseline.clone();
            }
        }
        // Cancellation or skipped diagnostics drop this sender, making the next
        // comparison unavailable rather than reusing an unrelated older baseline.
        let _ = self.sender.send(baseline);
    }
}
