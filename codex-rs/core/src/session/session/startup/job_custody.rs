//! Owns reporting Job Object custody phases of child processes.

pub(super) fn observe_job_custody() {
    // Job Object custody phases join the runtime observations journal.
    #[cfg(windows)]
    codex_utils_pty::set_job_custody_sink(|record| {
        let _ = codex_protocol::timing::observations::record(
            "job_custody", "", "", &record.job.to_string(),
            serde_json::json!({
                "phase": record.phase, "flags": record.flags, "query": record.queried,
                "active": record.active, "t_us": record.elapsed_us as u64,
                "dropped_before": record.dropped_before,
            }),
        );
    });
}
