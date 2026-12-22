//! Extend the existing turn clock/ledger; never hold its lock while polling.

use std::future::Future;
use std::task::Poll;

use codex_protocol::timing::TurnTimingBlockingCategory;
use codex_protocol::timing::TurnTimingBlockingEvidence;
use codex_protocol::timing::TurnTimingBlockingInterval;
use codex_protocol::timing::TurnTimingDependencyEdge;

use super::TurnTimingState;
use super::detail_archive::{ArchiveEvent, ArchiveProducer};
use super::labels::DependencyRelation;

const MAX_BLOCKING_INTERVALS: usize = 2_048;
const MAX_DEPENDENCIES: usize = 8_192;

pub(super) fn record_dependency(
    evidence: &mut TurnTimingBlockingEvidence,
    dependent: String,
    prerequisite: String,
    relation: DependencyRelation,
) -> Option<TurnTimingDependencyEdge> {
    let edge = TurnTimingDependencyEdge { dependent, prerequisite, relation: relation.as_str().to_owned() };
    if evidence.dependencies.len() < MAX_DEPENDENCIES {
        evidence.dependencies.push(edge);
        None
    } else {
        evidence.dropped_dependencies = evidence.dropped_dependencies.saturating_add(1);
        Some(edge)
    }
}

struct BlockingGuard<'a> {
    timing: &'a TurnTimingState,
    index: Option<usize>,
    overflow: Option<TurnTimingBlockingInterval>,
}

impl BlockingGuard<'_> {
    fn finish(&mut self, cancelled: bool) {
        let index = self.index.take();
        let overflow = self.overflow.take();
        if index.is_none() && overflow.is_none() { return; }
        let mut archive = ArchiveProducer::default();
        let mut state = self.timing.state();
        // A terminal snapshot already froze this open interval as censored.
        if state.completed_snapshot.is_some() {
            return;
        }
        let now = self.timing.clock.sample().time.monotonic_ns;
        state.advance(now);
        let Some(end) = state.elapsed_since_start(now) else {
            return;
        };
        if let Some(interval) = index.and_then(|index| state
            .activity_timeline
            .blocking
            .as_mut()
            .and_then(|evidence| evidence.intervals.get_mut(index)))
        {
            interval.end_ns = Some(
                u64::try_from(end)
                    .unwrap_or(u64::MAX)
                    .max(interval.start_ns),
            );
            interval.cancelled = cancelled;
        }
        if let Some(mut interval) = overflow {
            interval.end_ns = Some(u64::try_from(end).unwrap_or(u64::MAX).max(interval.start_ns));
            interval.cancelled = cancelled;
            state.archive_record(&mut archive, true, || ArchiveEvent::BlockingInterval { interval });
        }
    }
}

impl Drop for BlockingGuard<'_> {
    fn drop(&mut self) {
        self.finish(true);
    }
}

impl TurnTimingState {
    /// Observes only a future that actually suspends. Resource intervals run
    /// from a Pending result to the next poll (or cancellation). They include
    /// scheduler wake-to-poll latency, but never run through resumed polling.
    /// Dependency waits retain their single pending-to-completion envelope.
    pub async fn observe_wait<F: Future>(
        &self,
        dependent: &str,
        prerequisite: &str,
        category: TurnTimingBlockingCategory,
        future: F,
    ) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut guard = BlockingGuard {
            timing: self,
            index: None,
            overflow: None,
        };
        let segment_resource_wait = matches!(category, TurnTimingBlockingCategory::ResourceContention);
        let mut observed = false;
        std::future::poll_fn(|cx| {
            if segment_resource_wait {
                guard.finish(false);
            }
            match future.as_mut().poll(cx) {
                Poll::Ready(value) => {
                    if !segment_resource_wait {
                        guard.finish(false);
                    }
                    Poll::Ready(value)
                }
                Poll::Pending => {
                    if !observed || segment_resource_wait {
                        let first_segment = !observed;
                        observed = true;
                        let mut archive = ArchiveProducer::default();
                        let mut state = self.state();
                        let now = self.clock.sample().time.monotonic_ns;
                        state.advance(now);
                        let mut dropped_edge = None;
                        let mut dropped_interval = None;
                        if state.completed_snapshot.is_none()
                            && let Some(start) = state.elapsed_since_start(now)
                            && let Some(evidence) = state.activity_timeline.blocking.as_mut()
                        {
                            if evidence.intervals.len() < MAX_BLOCKING_INTERVALS {
                                let index = evidence.intervals.len();
                                evidence.intervals.push(TurnTimingBlockingInterval {
                                    id: index as u64,
                                    dependent: dependent.to_string(),
                                    prerequisite: prerequisite.to_string(),
                                    category,
                                    start_ns: u64::try_from(start).unwrap_or(u64::MAX),
                                    end_ns: None,
                                    cancelled: false,
                                });
                                if first_segment {
                                    dropped_edge = record_dependency(
                                        evidence,
                                        dependent.to_string(),
                                        prerequisite.to_string(),
                                        DependencyRelation::Awaits,
                                    );
                                }
                                guard.index = Some(index);
                            } else {
                                evidence.dropped_intervals =
                                    evidence.dropped_intervals.saturating_add(1);
                                if first_segment {
                                    // Its awaits edge was not retained with the first segment.
                                    evidence.dropped_dependencies =
                                        evidence.dropped_dependencies.saturating_add(1);
                                    dropped_edge = Some(TurnTimingDependencyEdge {
                                        dependent: dependent.into(),
                                        prerequisite: prerequisite.into(),
                                        relation: DependencyRelation::Awaits.as_str().into(),
                                    });
                                }
                                let interval = TurnTimingBlockingInterval {
                                    id: MAX_BLOCKING_INTERVALS as u64 + evidence.dropped_intervals - 1,
                                    dependent: dependent.into(), prerequisite: prerequisite.into(), category,
                                    start_ns: u64::try_from(start).unwrap_or(u64::MAX), end_ns: None, cancelled: false,
                                };
                                guard.overflow = Some(interval.clone());
                                dropped_interval = Some(interval);
                            }
                        }
                        if let Some(edge) = dropped_edge {
                            state.archive_record(&mut archive, true, || ArchiveEvent::Dependency { edge });
                        }
                        if let Some(interval) = dropped_interval {
                            state.archive_record(&mut archive, true, || ArchiveEvent::BlockingInterval { interval });
                        }
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }
}
