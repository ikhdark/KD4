//! Owns the mapping from a base URL to a backend route.

use anyhow::Result;

const INVALID_BASE_URL: &str = "Invalid backend base URL";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PathStyle {
    /// /api/codex/…
    CodexApi,
    /// /wham/…
    ChatGptApi,
}

impl PathStyle {
    pub(super) fn from_url(url: &url::Url) -> Self {
        if has_backend_api_path(url) {
            Self::ChatGptApi
        } else {
            Self::CodexApi
        }
    }

    pub(super) fn segments(self) -> &'static [&'static str] {
        match self {
            Self::CodexApi => &["api", "codex"],
            Self::ChatGptApi => &["wham"],
        }
    }
}

fn has_backend_api_path(url: &url::Url) -> bool {
    url.path_segments()
        .is_some_and(|mut segments| segments.any(|segment| segment == "backend-api"))
}

pub(super) fn backend_request_base(base_url: &str) -> std::result::Result<url::Url, &'static str> {
    let mut url =
        url::Url::parse(base_url.trim_end_matches('/')).map_err(|_| INVALID_BASE_URL)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("Backend base URL must have an HTTP(S) origin");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Backend base URL must not contain a query or fragment");
    }
    if url.scheme() == "https"
        && matches!(url.host_str(), Some("chatgpt.com" | "chat.openai.com"))
        && url.username().is_empty()
        && url.password().is_none()
        && !has_backend_api_path(&url)
    {
        let path = format!("{}/backend-api", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }
    Ok(url)
}

/// Resolve an existing backend-relative route against the shared base URL.
pub fn backend_request_url(base_url: &str, path: &str) -> Result<String> {
    let base_url = backend_request_base(base_url).map_err(|message| anyhow::anyhow!(message))?;
    // The existing route can contain pre-encoded segments and a query.
    Ok(format!(
        "{}/{}",
        base_url.as_str().trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
}

pub(super) fn backend_route_url<'route>(
    base_url: &url::Url,
    style: PathStyle,
    route: impl IntoIterator<Item = &'route str>,
) -> Result<url::Url> {
    let mut url = base_url.clone();
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!(INVALID_BASE_URL))?
        .pop_if_empty()
        .extend(style.segments().iter().copied())
        .extend(route);
    Ok(url)
}
