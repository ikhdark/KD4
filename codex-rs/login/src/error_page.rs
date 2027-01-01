//! User-facing OAuth callback failures and their escaped HTML representation.

use crate::auth::error::OAuthErrorCode;

const ERROR_PAGE: &str = include_str!("assets/error.html");

/// Returns true when the OAuth callback represents a missing Codex entitlement.
fn is_missing_codex_entitlement_error(error_code: &str, error_description: Option<&str>) -> bool {
    OAuthErrorCode::parse(error_code) == OAuthErrorCode::AccessDenied
        && error_description.is_some_and(|description| {
            description
                .to_ascii_lowercase()
                .contains("missing_codex_entitlement")
        })
}

/// Converts OAuth callback errors into a user-facing message.
pub(crate) fn oauth_callback_error_message(
    error_code: &str,
    error_description: Option<&str>,
) -> String {
    if is_missing_codex_entitlement_error(error_code, error_description) {
        return "Codex is not enabled for your workspace. Contact your workspace administrator to request access to Codex.".to_string();
    }

    if let Some(description) = error_description
        && !description.trim().is_empty()
    {
        return sign_in_failed(description);
    }

    sign_in_failed(error_code)
}

fn sign_in_failed(detail: &str) -> String {
    format!("Sign-in failed: {detail}")
}

/// Renders the branded error page used by callback failures.
pub(crate) fn render_login_error_page(
    message: &str,
    error_code: Option<&str>,
    error_description: Option<&str>,
) -> Vec<u8> {
    let code = error_code.unwrap_or("unknown_error");
    let (title, display_message, display_description, help_text) =
        if is_missing_codex_entitlement_error(code, error_description) {
            (
                "You do not have access to Codex".to_string(),
                "This account is not currently authorized to use Codex in this workspace."
                    .to_string(),
                "Contact your workspace administrator to request access to Codex.".to_string(),
                "Contact your workspace administrator to get access to Codex, then return to Codex and try again."
                    .to_string(),
            )
        } else {
            (
                "Sign-in could not be completed".to_string(),
                message.to_string(),
                error_description.unwrap_or(message).to_string(),
                "Return to Codex to retry, switch accounts, or contact your workspace admin if access is restricted."
                    .to_string(),
            )
        };
    fill_error_page([
        ("{{error_title}}", &title),
        ("{{error_message}}", &display_message),
        ("{{error_code}}", code),
        ("{{error_description}}", &display_description),
        ("{{error_help}}", &help_text),
    ])
    .into_bytes()
}

/// Takes the markers in page order and passes over the page once, so a marker inside a
/// provider's message stays text.
fn fill_error_page(values: [(&str, &str); 5]) -> String {
    let mut page = String::with_capacity(ERROR_PAGE.len());
    let mut rest = ERROR_PAGE;
    for (marker, value) in values {
        let Some((before, after)) = rest.split_once(marker) else {
            unreachable!("the embedded login error page has no {marker}");
        };
        page.push_str(before);
        page.push_str(&html_escape(value));
        rest = after;
    }
    page.push_str(rest);
    page
}

/// Escapes error strings before inserting them into HTML.
fn html_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}
