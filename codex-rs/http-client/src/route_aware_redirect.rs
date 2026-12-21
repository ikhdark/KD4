//! Redirect semantics for requests whose proxy route is selected from the complete URL.
//!
//! A concrete transport cannot follow redirects itself: every redirect destination needs its
//! own system/PAC decision before dispatch.
//!
//! The pool disables reqwest redirects on every route. When following is enabled it observes each
//! redirect response and uses these helpers to construct the next request before resolving its route. The
//! helpers preserve the relevant reqwest method/body behavior while applying stricter
//! origin-sensitive credential and `Referer` rules at the boundary between requests.

use std::time::Duration;

use http::HeaderMap;
use http::Method;
use http::StatusCode;
use http::header::AUTHORIZATION;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_LENGTH;
use http::header::CONTENT_TYPE;
use http::header::COOKIE;
use http::header::HOST;
use http::header::LOCATION;
use http::header::PROXY_AUTHORIZATION;
use http::header::REFERER;
use http::header::TRANSFER_ENCODING;
use http::header::WWW_AUTHENTICATE;

pub(super) const MAX_REDIRECTS: usize = 10;

pub(super) struct Redirect {
    pub(super) url: reqwest::Url,
    /// A replacement method discards the body, even for HEAD on a 303.
    pub(super) bodyless_method: Option<Method>,
}

impl Redirect {
    pub(super) fn from_response(
        status: StatusCode,
        headers: &HeaderMap,
        current: &reqwest::Url,
        method: &Method,
    ) -> Option<Self> {
        let bodyless_method = match status {
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND if *method == Method::POST => {
                Some(Method::GET)
            }
            StatusCode::SEE_OTHER if *method == Method::HEAD => Some(Method::HEAD),
            StatusCode::SEE_OTHER => Some(Method::GET),
            StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT => None,
            _ => return None,
        };
        let location = headers.get(LOCATION)?.to_str().ok()?;
        Some(Self {
            url: current.join(location).ok()?,
            bodyless_method,
        })
    }
}

/// One request-local replay snapshot. Non-replayable streaming bodies retain
/// metadata only, so redirects that drop the body remain possible.
pub(super) enum PreparedRedirect {
    Replay(reqwest::Request),
    Streaming {
        method: Method,
        headers: HeaderMap,
        version: http::Version,
        timeout: Option<Duration>,
    },
}

impl PreparedRedirect {
    pub(super) fn capture(request: &reqwest::Request) -> Self {
        match request.try_clone() {
            Some(replay) => Self::Replay(replay),
            None => Self::Streaming {
                method: request.method().clone(),
                headers: request.headers().clone(),
                version: request.version(),
                timeout: request.timeout().copied(),
            },
        }
    }

    pub(super) fn into_request(self, response: &reqwest::Response) -> Option<reqwest::Request> {
        let method = match &self {
            Self::Replay(replay) => replay.method(),
            Self::Streaming { method, .. } => method,
        };
        let redirect = Redirect::from_response(
            response.status(),
            response.headers(),
            response.url(),
            method,
        )?;
        let Some(method) = redirect.bodyless_method else {
            // A streaming body cannot be replayed on a method-preserving hop.
            let Self::Replay(mut replay) = self else {
                return None;
            };
            *replay.url_mut() = redirect.url;
            return Some(replay);
        };
        let (mut headers, version, timeout) = match self {
            Self::Replay(mut replay) => (
                std::mem::take(replay.headers_mut()),
                replay.version(),
                replay.timeout().copied(),
            ),
            Self::Streaming { headers, version, timeout, .. } => (headers, version, timeout),
        };
        remove_body_headers(&mut headers);
        let mut request = reqwest::Request::new(method, redirect.url);
        *request.headers_mut() = headers;
        *request.version_mut() = version;
        *request.timeout_mut() = timeout;
        Some(request)
    }
}

pub(super) fn remove_body_headers(headers: &mut HeaderMap) {
    for header in [
        CONTENT_TYPE,
        CONTENT_LENGTH,
        CONTENT_ENCODING,
        TRANSFER_ENCODING,
    ] {
        headers.remove(header);
    }
}

pub(super) fn apply_redirect_headers(
    headers: &mut HeaderMap,
    previous: &reqwest::Url,
    next: &reqwest::Url,
) {
    let cross_origin = !same_origin(previous, next);
    if cross_origin {
        // Let the transport derive the authority from the redirect destination.
        headers.remove(HOST);
        for header in [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION, WWW_AUTHENTICATE] {
            headers.remove(header);
        }
        headers.remove("cookie2");
        // Authentication is not limited to standard header names. Drop every
        // value marked by provider configuration or external auth, including
        // repeated values of the same header. Same-origin redirects retain it.
        let sensitive_names = headers
            .iter()
            .filter(|(_, value)| value.is_sensitive())
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in sensitive_names {
            headers.remove(name);
        }
    }

    headers.remove(REFERER);
    if next.scheme() == "http" && previous.scheme() == "https" {
        return;
    }

    let mut referer = previous.clone();
    let _ = referer.set_username("");
    let _ = referer.set_password(None);
    referer.set_fragment(None);
    if cross_origin {
        referer.set_path("/");
        referer.set_query(None);
    }
    if let Ok(value) = referer.as_str().parse() {
        headers.insert(REFERER, value);
    }
}

fn same_origin(previous: &reqwest::Url, next: &reqwest::Url) -> bool {
    previous.scheme() == next.scheme()
        && previous.host_str() == next.host_str()
        && previous.port_or_known_default() == next.port_or_known_default()
}

