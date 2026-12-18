use codex_core::config::Config;
use codex_login::AuthDotJson;
use codex_protocol::auth::AuthMode;

use super::CheckStatus;
use super::DoctorCheck;

pub(super) fn auth_check(
    config: &Config,
    stored_auth: &std::io::Result<Option<AuthDotJson>>,
) -> DoctorCheck {
    let mut details = Vec::new();
    let auth_path = config.codex_home.join("auth.json");
    details.push(format!("auth file: {}", auth_path.display()));

    match stored_auth {
        Ok(Some(auth)) => {
            details.push(format!("stored auth mode: {}", stored_auth_mode(auth)));
            details.push(format!("stored ChatGPT tokens: {}", auth.tokens.is_some()));
            let auth_issues = stored_auth_issues(auth);
            details.extend(
                auth_issues
                    .iter()
                    .map(|issue| format!("stored auth issue: {issue}")),
            );
            let status = if !auth_issues.is_empty() {
                CheckStatus::Fail
            } else {
                CheckStatus::Ok
            };
            let summary = match status {
                CheckStatus::Ok => "auth is configured",
                CheckStatus::Warning | CheckStatus::Fail => "stored credentials are incomplete",
            };
            let mut check =
                DoctorCheck::new("auth.credentials", "auth", status, summary).details(details);
            if status == CheckStatus::Fail {
                check = check.remediation("Run codex login again.");
            }
            check
        }
        Ok(None) => DoctorCheck::new(
            "auth.credentials",
            "auth",
            CheckStatus::Fail,
            "no Codex credentials were found",
        )
        .details(details)
        .remediation("Run codex login."),
        Err(err) => DoctorCheck::new(
            "auth.credentials",
            "auth",
            CheckStatus::Fail,
            "stored credentials could not be read",
        )
        .detail(err.to_string())
        .remediation("Fix auth storage access or run codex login again."),
    }
}

fn stored_auth_mode(auth: &codex_login::AuthDotJson) -> &'static str {
    match auth.auth_mode.unwrap_or(AuthMode::Chatgpt) {
        AuthMode::Chatgpt => "chatgpt",
    }
}

fn stored_auth_issues(auth: &AuthDotJson) -> Vec<&'static str> {
    let mut issues = Vec::new();
    match auth.tokens.as_ref() {
        Some(tokens) => {
            if tokens.access_token.trim().is_empty() {
                issues.push("ChatGPT auth is missing an access token");
            }
            if tokens.refresh_token.trim().is_empty() {
                issues.push("ChatGPT auth is missing a refresh token");
            }
        }
        None => issues.push("ChatGPT auth is missing token data"),
    }
    if auth.last_refresh.is_none() {
        issues.push("ChatGPT auth is missing refresh metadata");
    }
    issues
}
