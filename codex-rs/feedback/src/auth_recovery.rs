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

struct Auth401FeedbackSnapshot<'a> {
    request_id: &'a str,
    cf_ray: &'a str,
    error: &'a str,
    error_code: &'a str,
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

    let auth_401 = Auth401FeedbackSnapshot {
        request_id: bounded_feedback_tag(auth_request_id.unwrap_or("")),
        cf_ray: bounded_feedback_tag(auth_cf_ray.unwrap_or("")),
        error: bounded_feedback_tag(auth_error.unwrap_or("")),
        error_code: bounded_feedback_tag(auth_error_code.unwrap_or("")),
    };
    tracing::info!(
        target: "feedback_tags",
        auth_recovery_mode = bounded_feedback_tag(auth_recovery_mode),
        auth_recovery_phase = bounded_feedback_tag(auth_recovery_phase),
        auth_recovery_outcome = bounded_feedback_tag(auth_recovery_outcome),
        auth_401_request_id = auth_401.request_id,
        auth_401_cf_ray = auth_401.cf_ray,
        auth_401_error = auth_401.error,
        auth_401_error_code = auth_401.error_code
    );
}
