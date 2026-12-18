//! Compression, materialization and cleanup measurements shared by the worker and append path.

use std::time::Duration;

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

pub(super) fn file(outcome: &'static str) {
    counter(FILE_COUNTER, &[("outcome", outcome)]);
}

pub(super) fn file_duration(outcome: &'static str, duration: Duration) {
    duration_histogram(FILE_DURATION_HISTOGRAM, duration, &[("outcome", outcome)]);
}

pub(super) fn source_bytes(outcome: &'static str, bytes: u64) {
    histogram(
        FILE_SOURCE_BYTES_HISTOGRAM,
        saturating_i64(bytes),
        &[("outcome", outcome)],
    );
}

pub(super) fn compressed_bytes(outcome: &'static str, bytes: u64) {
    histogram(
        FILE_COMPRESSED_BYTES_HISTOGRAM,
        saturating_i64(bytes),
        &[("outcome", outcome)],
    );
}

pub(super) fn compression_ratio(
    outcome: &'static str,
    source_bytes: u64,
    compressed_bytes: u64,
) {
    if source_bytes == 0 {
        return;
    }
    // Keep the ratio histogram integer-valued while preserving sub-percent precision.
    let ratio = (u128::from(compressed_bytes) * RATIO_BASIS_POINTS) / u128::from(source_bytes);
    histogram(
        FILE_COMPRESSION_RATIO_HISTOGRAM,
        saturating_i64(ratio),
        &[("outcome", outcome)],
    );
}

pub(super) fn materialize(outcome: &'static str) {
    counter(MATERIALIZE_COUNTER, &[("outcome", outcome)]);
}

pub(super) fn run(status: &'static str) {
    counter(RUN_COUNTER, &[("status", status)]);
}

pub(super) fn run_duration(status: &'static str, duration: Duration) {
    duration_histogram(RUN_DURATION_HISTOGRAM, duration, &[("status", status)]);
}

pub(super) fn temp_cleanup(outcome: &'static str) {
    counter(TEMP_CLEANUP_COUNTER, &[("outcome", outcome)]);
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

fn saturating_i64(value: impl TryInto<i64>) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}
