use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;

const CLOUD_CONFIG_BUNDLE_FETCH_ATTEMPT_METRIC: &str = "codex.cloud_config_bundle.fetch_attempt";
const CLOUD_CONFIG_BUNDLE_FETCH_FINAL_METRIC: &str = "codex.cloud_config_bundle.fetch_final";
const CLOUD_CONFIG_BUNDLE_LOAD_METRIC: &str = "codex.cloud_config_bundle.load";

#[derive(Default)]
pub(crate) struct FetchProgress {
    attempt: usize,
    request_count: usize,
    pub(crate) last_status_code: Option<u16>,
    pub(crate) phase: &'static str,
    pub(crate) failure_reason: &'static str,
}

impl FetchProgress {
    pub(crate) fn request_started(&mut self, attempt: usize) {
        self.attempt = attempt;
        self.request_count += 1;
        self.phase = "request";
    }
}

pub(crate) fn emit_fetch_attempt_metric(
    trigger: &str,
    attempt: usize,
    outcome: &str,
    status_code: Option<u16>,
) {
    emit_metric(
        CLOUD_CONFIG_BUNDLE_FETCH_ATTEMPT_METRIC,
        || vec![
            ("trigger", trigger.to_string()),
            ("attempt", attempt.to_string()),
            ("outcome", outcome.to_string()),
            ("status_code", status_code_tag(status_code)),
        ],
    );
}

pub(crate) fn emit_fetch_final_metric(
    trigger: &str,
    progress: &FetchProgress,
    load_result: &Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError>,
) {
    if progress.request_count == 0 {
        return;
    }
    let (outcome, reason, bundle) = match load_result {
        Ok(bundle) => ("success", "none", bundle.as_ref()),
        Err(err) => (
            "error",
            if err.code() == CloudConfigBundleLoadErrorCode::Timeout {
                "timeout"
            } else {
                progress.failure_reason
            },
            None,
        ),
    };
    emit_metric(
        CLOUD_CONFIG_BUNDLE_FETCH_FINAL_METRIC,
        || vec![
            ("trigger", trigger.to_string()),
            ("outcome", outcome.to_string()),
            ("reason", reason.to_string()),
            // Preserve the legacy budget ordinal; recovery can replay it.
            ("attempt_count", progress.attempt.to_string()),
            ("request_count", progress.request_count.to_string()),
            ("phase", progress.phase.to_string()),
            ("status_code", status_code_tag(progress.last_status_code)),
            ("bundle_shape", bundle_shape_tag(bundle)),
        ],
    );
}

pub(crate) fn emit_load_metric(trigger: &str, outcome: &str, bundle: Option<&CloudConfigBundle>) {
    emit_metric(
        CLOUD_CONFIG_BUNDLE_LOAD_METRIC,
        || vec![
            ("trigger", trigger.to_string()),
            ("outcome", outcome.to_string()),
            ("bundle_shape", bundle_shape_tag(bundle)),
        ],
    );
}

pub(crate) fn bundle_shape_tag(bundle: Option<&CloudConfigBundle>) -> String {
    let Some(bundle) = bundle else {
        return "none".to_string();
    };

    let mut sources = Vec::new();
    if !bundle.config_toml.baseline.is_empty() {
        sources.push("baseline_config");
    }
    if !bundle.requirements_toml.baseline.is_empty() {
        sources.push("baseline_requirements");
    }
    if !bundle.config_toml.system_overlay.is_empty() {
        sources.push("system_overlay_config");
    }
    if !bundle.requirements_toml.system_overlay.is_empty() {
        sources.push("system_overlay_requirements");
    }
    if !bundle.config_toml.enterprise_managed.is_empty() {
        sources.push("enterprise_config");
    }
    if !bundle.requirements_toml.enterprise_managed.is_empty() {
        sources.push("enterprise_requirements");
    }

    if sources.is_empty() {
        "empty".to_string()
    } else {
        sources.sort_unstable();
        sources.join(",")
    }
}

fn status_code_tag(status_code: Option<u16>) -> String {
    status_code
        .map(|status_code| status_code.to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn emit_metric(metric_name: &str, tags: impl FnOnce() -> Vec<(&'static str, String)>) {
    if let Some(metrics) = codex_otel::global() {
        let tags = tags();
        let tag_refs = tags
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        let _ = metrics.counter(metric_name, /*inc*/ 1, &tag_refs);
    }
}
