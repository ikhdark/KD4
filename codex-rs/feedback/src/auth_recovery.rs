#![deny(clippy::print_stdout, clippy::print_stderr)]
/// Emits structured metadata captured by the feedback tracing layer.
#[macro_export]
macro_rules! feedback_tags {
    ($( $key:ident = $value:expr ),+ $(,)?) => {
        ::tracing::info!(
            target: "feedback_tags",
            $( $key = ::tracing::field::debug($crate::bounded_feedback_tag_debug(&$value)) ),+
        );
    };
}

pub fn emit_feedback_auth_recovery_tags(
    auth_recovery_mode: &str,
    auth_recovery_phase: &str,
    auth_recovery_outcome: &str,
    auth_request_id: Option<&str>,
    auth_cf_ray: Option<&str>,
    auth_error: Option<&str>,
    auth_error_code: Option<&str>,
) {
    use crate::bounded_feedback_tag;
    use crate::optional_feedback_tag;

    tracing::info!(
        target: crate::FEEDBACK_TAGS_TARGET,
        auth_recovery_mode = bounded_feedback_tag(auth_recovery_mode),
        auth_recovery_phase = bounded_feedback_tag(auth_recovery_phase),
        auth_recovery_outcome = bounded_feedback_tag(auth_recovery_outcome),
        auth_401_request_id = optional_feedback_tag(auth_request_id),
        auth_401_cf_ray = optional_feedback_tag(auth_cf_ray),
        auth_401_error = optional_feedback_tag(auth_error),
        auth_401_error_code = optional_feedback_tag(auth_error_code)
    );
}
