//! Drains every telemetry signal within one shutdown budget.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use opentelemetry_sdk::error::OTelSdkError;
use tokio::sync::watch;
use tracing::warn;

use crate::metrics::MetricsError;
use super::OtelProvider;

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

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

impl OtelProvider {
    /// Stop the enabled signals concurrently, allowing their Tokio exporters to
    /// make progress. The single deadline covers all three signals.
    ///
    /// Dropping this future after polling does not cancel shutdown. Calling it
    /// again awaits the same report; a timeout does not restart any SDK work.
    pub async fn shutdown(&self) -> OtelShutdownReport {
        let mut report = self.start_shutdown(/*best_effort*/ false).clone();
        let ready = report.wait_for(Option::is_some).await;
        ready.ok().and_then(|report| report.clone()).unwrap_or_else(|| {
            self.failed_shutdown_report("telemetry shutdown coordinator stopped")
        })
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

pub(super) fn sdk_shutdown_status(error: OTelSdkError) -> OtelSignalShutdown {
    match error {
        OTelSdkError::Timeout(_) => OtelSignalShutdown::TimedOut,
        error => OtelSignalShutdown::Failed(error.to_string()),
    }
}
