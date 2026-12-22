use crate::backend::BundleRequestError;
use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;

const CLOUD_CONFIG_BUNDLE_FETCH_ATTEMPT_METRIC: &str = "codex.cloud_config_bundle.fetch_attempt";
const CLOUD_CONFIG_BUNDLE_FETCH_FINAL_METRIC: &str = "codex.cloud_config_bundle.fetch_final";
const CLOUD_CONFIG_BUNDLE_LOAD_METRIC: &str = "codex.cloud_config_bundle.load";
const STARTUP_TRIGGER: &str = "startup";

#[derive(Clone, Copy, Default)]
pub(crate) enum FetchPhase {
    #[default]
    AuthCheck,
    Request,
    RetryBackoff,
    AuthRecovery,
    AuthRecoveryBackoff,
    Validation,
    Publication,
}

impl FetchPhase {
    fn tag(self) -> &'static str {
        match self {
            Self::AuthCheck => "auth_check",
            Self::Request => "request",
            Self::RetryBackoff => "retry_backoff",
            Self::AuthRecovery => "auth_recovery",
            Self::AuthRecoveryBackoff => "auth_recovery_backoff",
            Self::Validation => "validation",
            Self::Publication => "publication",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum FetchFailure {
    #[default]
    AuthEpochChanged,
    TerminalRequest,
    AuthRecoveryFailed,
    RequestRetryExhausted,
    ValidationWorkerFailed,
    InvalidBundle,
    AuthRecoveryMissingAuth,
    AuthRecoveryIneligible,
    AuthRecoveryUnrecoverable,
    AuthRecoveryUnavailable,
}

impl FetchFailure {
    fn tag(self) -> &'static str {
        match self {
            Self::AuthEpochChanged => "auth_epoch_changed",
            Self::TerminalRequest => "terminal_request",
            Self::AuthRecoveryFailed => "auth_recovery_failed",
            Self::RequestRetryExhausted => "request_retry_exhausted",
            Self::ValidationWorkerFailed => "validation_worker_failed",
            Self::InvalidBundle => "invalid_bundle",
            Self::AuthRecoveryMissingAuth => "auth_recovery_missing_auth",
            Self::AuthRecoveryIneligible => "auth_recovery_ineligible",
            Self::AuthRecoveryUnrecoverable => "auth_recovery_unrecoverable",
            Self::AuthRecoveryUnavailable => "auth_recovery_unavailable",
        }
    }
}

#[derive(Default)]
pub(crate) struct FetchProgress {
    attempt: usize,
    request_count: usize,
    pub(crate) last_status_code: Option<u16>,
    pub(crate) phase: FetchPhase,
    pub(crate) failure_reason: FetchFailure,
}

impl FetchProgress {
    pub(crate) fn request_started(&mut self, attempt: usize) {
        self.attempt = attempt;
        self.request_count += 1;
        self.phase = FetchPhase::Request;
    }

    pub(crate) fn record_response(
        &mut self,
        response: &Result<CloudConfigBundle, BundleRequestError>,
    ) {
        let (outcome, status_code) = match response {
            Ok(_) => ("success", None),
            Err(BundleRequestError::Retryable(status)) => ("error", status.status_code()),
            Err(BundleRequestError::Terminal(error)) => ("error", error.status_code()),
            Err(BundleRequestError::Unauthorized { status_code, .. }) => ("unauthorized", *status_code),
        };
        self.last_status_code = status_code;
        emit_metric(
            CLOUD_CONFIG_BUNDLE_FETCH_ATTEMPT_METRIC,
            || vec![
                ("trigger", STARTUP_TRIGGER.to_string()),
                ("attempt", self.attempt.to_string()),
                ("outcome", outcome.to_string()),
                ("status_code", status_code_tag(status_code)),
            ],
        );
    }
}

pub(crate) fn emit_fetch_final_metric(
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
                progress.failure_reason.tag()
            },
            None,
        ),
    };
    emit_metric(
        CLOUD_CONFIG_BUNDLE_FETCH_FINAL_METRIC,
        || vec![
            ("trigger", STARTUP_TRIGGER.to_string()),
            ("outcome", outcome.to_string()),
            ("reason", reason.to_string()),
            // Preserve the legacy budget ordinal; recovery can replay it.
            ("attempt_count", progress.attempt.to_string()),
            ("request_count", progress.request_count.to_string()),
            ("phase", progress.phase.tag().to_string()),
            ("status_code", status_code_tag(progress.last_status_code)),
            ("bundle_shape", bundle_shape_tag(bundle)),
        ],
    );
}

pub(crate) fn emit_load_metric(
    result: &Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError>,
) {
    let (outcome, bundle) = match result {
        Ok(bundle) => ("candidate", bundle.as_ref()),
        Err(_) => ("error", None),
    };
    emit_metric(
        CLOUD_CONFIG_BUNDLE_LOAD_METRIC,
        || vec![
            ("trigger", STARTUP_TRIGGER.to_string()),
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
