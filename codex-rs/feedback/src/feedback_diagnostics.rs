use std::collections::HashSet;
use std::fmt;
use std::fmt::Write as _;

use crate::BoundedText;

pub const FEEDBACK_DIAGNOSTICS_ATTACHMENT_FILENAME: &str = "codex-connectivity-diagnostics.txt";
const PROXY_ENV_VARS: &[&str] = &[
    "HTTP_PROXY",
    #[cfg(not(windows))]
    "http_proxy",
    "HTTPS_PROXY",
    #[cfg(not(windows))]
    "https_proxy",
    "ALL_PROXY",
    #[cfg(not(windows))]
    "all_proxy",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedbackDiagnostics {
    diagnostics: Vec<FeedbackDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackDiagnostic {
    pub headline: String,
    pub details: Vec<String>,
}

impl FeedbackDiagnostics {
    pub fn new(diagnostics: Vec<FeedbackDiagnostic>) -> Self {
        Self { diagnostics }
    }

    pub fn collect_from_env() -> Self {
        let env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .map(|key| {
                if cfg!(windows) {
                    key.to_ascii_uppercase()
                } else {
                    key
                }
            })
            .collect::<HashSet<_>>();
        let mut diagnostics = Vec::new();

        let proxy_details = PROXY_ENV_VARS
            .iter()
            .filter(|key| env.contains(**key))
            .map(|key| format!("{key} is set; value redacted"))
            .collect::<Vec<_>>();
        if !proxy_details.is_empty() {
            diagnostics.push(FeedbackDiagnostic {
                headline: "Proxy environment variables are set but do not configure Codex system routing."
                    .to_string(),
                details: proxy_details,
            });
        }

        Self { diagnostics }
    }

    pub fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }

    pub fn diagnostics(&self) -> &[FeedbackDiagnostic] {
        &self.diagnostics
    }

    pub fn attachment_text(&self) -> Option<String> {
        self.attachment_text_bounded(usize::MAX).ok().flatten()
    }

    pub(crate) fn attachment_text_bounded(&self, limit: usize) -> Result<Option<String>, fmt::Error> {
        if self.diagnostics.is_empty() {
            return Ok(None);
        }

        let mut text = BoundedText::new(limit);
        text.write_str("Connectivity diagnostics\n")?;
        for diagnostic in &self.diagnostics {
            write!(text, "\n- {}", diagnostic.headline)?;
            for detail in &diagnostic.details {
                write!(text, "\n  - {detail}")?;
            }
        }
        Ok(Some(text.into_string()))
    }
}

