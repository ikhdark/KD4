//! Compression, materialization and cleanup measurements shared by the worker and append path.

use std::time::Duration;
use std::time::Instant;

use super::worker::CompressionOutcome;
use crate::persistence_metrics::saturating_i64;

const FILE_COMPRESSED_BYTES_HISTOGRAM: &str = "codex.rollout_compression.file.compressed_bytes";
const FILE_COUNTER: &str = "codex.rollout_compression.file";
const FILE_DURATION_HISTOGRAM: &str = "codex.rollout_compression.file.duration_ms";
const FILE_SOURCE_BYTES_HISTOGRAM: &str = "codex.rollout_compression.file.source_bytes";
const FILE_COMPRESSION_RATIO_HISTOGRAM: &str =
    "codex.rollout_compression.file.compression_ratio";
const MATERIALIZE_COUNTER: &str = "codex.rollout_compression.materialize";
const RUN_COUNTER: &str = "codex.rollout_compression.run";
const RUN_DURATION_HISTOGRAM: &str = "codex.rollout_compression.run.duration_ms";
const RATIO_BASIS_POINTS: u128 = 10_000;
const TEMP_CLEANUP_COUNTER: &str = "codex.rollout_compression.temp_cleanup";

pub(super) enum FileEvent {
    Scanned,
    Measured(CompressionOutcome, Duration, Option<u64>, Option<u64>),
    Failed(Option<Duration>),
}

pub(super) fn file(event: FileEvent) {
    let (tag, duration, source_bytes, compressed_bytes) = match event {
        FileEvent::Scanned => ("scanned", None, None, None),
        FileEvent::Failed(duration) => ("failed", duration, None, None),
        FileEvent::Measured(outcome, elapsed, source, compressed) => {
            (outcome.tag(), Some(elapsed), source, compressed)
        }
    };
    let tags = [("outcome", tag)];
    counter(FILE_COUNTER, &tags);
    if let Some(duration) = duration {
        duration_histogram(FILE_DURATION_HISTOGRAM, duration, &tags);
    }
    if let Some(source) = source_bytes {
        histogram(FILE_SOURCE_BYTES_HISTOGRAM, saturating_i64(source), &tags);
    }
    if let Some(compressed) = compressed_bytes {
        histogram(FILE_COMPRESSED_BYTES_HISTOGRAM, saturating_i64(compressed), &tags);
        if let Some(source) = source_bytes.filter(|bytes| *bytes != 0) {
            // Keep the ratio histogram integer-valued while preserving sub-percent precision.
            let ratio = (u128::from(compressed) * RATIO_BASIS_POINTS) / u128::from(source);
            histogram(FILE_COMPRESSION_RATIO_HISTOGRAM, saturating_i64(ratio), &tags);
        }
    }
}

pub(super) enum Materialization {
    PlainExists,
    Missing,
    MaterializedConcurrently,
    Failed,
    Decompressed,
}

pub(super) fn materialize(outcome: Materialization) {
    let tag = match outcome {
        Materialization::PlainExists => "plain_exists",
        Materialization::Missing => "missing",
        Materialization::MaterializedConcurrently => "materialized_concurrently",
        Materialization::Failed => "failed",
        Materialization::Decompressed => "decompressed",
    };
    counter(MATERIALIZE_COUNTER, &[("outcome", tag)]);
}

pub(super) enum RunStatus {
    SkippedAlreadyRunning,
    Started,
    Failed(Option<Instant>),
    Stopped(Instant),
    Completed(Instant),
}

pub(super) fn run(status: RunStatus) {
    let (status, started) = match status {
        RunStatus::SkippedAlreadyRunning => ("skipped_already_running", None),
        RunStatus::Started => ("started", None),
        RunStatus::Failed(started) => ("failed", started),
        RunStatus::Stopped(started) => ("stopped", Some(started)),
        RunStatus::Completed(started) => ("completed", Some(started)),
    };
    let tags = [("status", status)];
    counter(RUN_COUNTER, &tags);
    if let Some(started) = started {
        duration_histogram(RUN_DURATION_HISTOGRAM, started.elapsed(), &tags);
    }
}

pub(super) enum TempCleanup {
    Removed,
    Failed,
}

pub(super) fn temp_cleanup(outcome: TempCleanup) {
    let tag = match outcome {
        TempCleanup::Removed => "removed",
        TempCleanup::Failed => "failed",
    };
    counter(TEMP_CLEANUP_COUNTER, &[("outcome", tag)]);
}

fn counter(name: &str, tags: &[(&str, &str)]) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };
    let _ = metrics.counter(name, /*inc*/ 1, tags);
}

fn histogram(name: &str, value: i64, tags: &[(&str, &str)]) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };
    let _ = metrics.histogram(name, value, tags);
}

fn duration_histogram(name: &str, duration: Duration, tags: &[(&str, &str)]) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };
    let _ = metrics.record_duration(name, duration, tags);
}
