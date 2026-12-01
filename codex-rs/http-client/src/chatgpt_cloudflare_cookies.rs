use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::RwLock;
use std::sync::Weak;

use reqwest::cookie::CookieStore;
use reqwest::cookie::Jar;
use reqwest::header::HeaderValue;

use crate::chatgpt_hosts::is_allowed_chatgpt_host;

// WARNING: this HTTP cookie store is process-global and may be shared across auth contexts.
// It must only ever contain Cloudflare infrastructure cookies. Never extend this
// store to persist ChatGPT account, session, auth, or other user-specific cookie
// data.
static SHARED_CHATGPT_CLOUDFLARE_COOKIE_STORE: LazyLock<Arc<ChatGptCloudflareCookieStore>> =
    LazyLock::new(|| Arc::new(ChatGptCloudflareCookieStore::default()));

#[derive(Default)]
struct ChatGptCloudflareCookieStore {
    state: RwLock<CloudflareCookieState>,
}

#[derive(Default)]
struct CloudflareCookieState {
    jar: Jar,
    configured_shadows: Vec<Weak<ConfiguredCloudflareShadows>>,
}

struct ConfiguredCloudflareShadows {
    names: HashSet<String>,
    // A value-free record of scopes where the server has replaced or deleted
    // a configured fallback. The marker survives expiration of the live value.
    scopes: Jar,
}

pub(crate) struct ChatGptCookieStore {
    cloudflare: Arc<ChatGptCloudflareCookieStore>,
    cookies: Vec<HeaderValue>,
    shadows: Option<Arc<ConfiguredCloudflareShadows>>,
}

impl ChatGptCookieStore {
    pub(crate) fn new(cookies: Vec<HeaderValue>) -> Self {
        let cloudflare = Arc::clone(&SHARED_CHATGPT_CLOUDFLARE_COOKIE_STORE);
        let names = cookies
            .iter()
            .flat_map(|header| cookie_names(header.as_bytes()))
            .filter_map(|name| std::str::from_utf8(name).ok())
            .filter(|name| is_allowed_cloudflare_cookie_name(name))
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        // A newly configured store supplies new fallbacks. Do not carry another
        // configuration's shadow markers into it; matching live cookies still win.
        let shadows = (!names.is_empty()).then(|| {
            let shadows = Arc::new(ConfiguredCloudflareShadows {
                names,
                scopes: Jar::default(),
            });
            let mut state = cloudflare
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .configured_shadows
                .retain(|shadows| shadows.strong_count() != 0);
            state.configured_shadows.push(Arc::downgrade(&shadows));
            shadows
        });
        Self {
            cloudflare,
            cookies,
            shadows,
        }
    }

    pub(crate) fn configured_cookies(&self) -> &[HeaderValue] {
        &self.cookies
    }
}

impl CookieStore for ChatGptCloudflareCookieStore {
    fn set_cookies(
        &self,
        cookie_headers: &mut dyn Iterator<Item = &HeaderValue>,
        url: &reqwest::Url,
    ) {
        if !is_chatgpt_cookie_url(url) {
            return;
        }

        let headers: Vec<_> = cookie_headers
            .filter(|header| is_allowed_cloudflare_set_cookie_header(header))
            .collect();
        if headers.is_empty() {
            return;
        }

        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.jar.set_cookies(&mut headers.iter().copied(), url);
        state.configured_shadows.retain(|shadows| {
            let Some(shadows) = shadows.upgrade() else {
                return false;
            };
            for header in &headers {
                let Some(header) = header.to_str().ok() else {
                    continue;
                };
                let Some(name) = set_cookie_name(header) else {
                    continue;
                };
                if shadows.names.contains(name) {
                    shadows.scopes.add_cookie_str(&cookie_scope_marker(name, header), url);
                }
            }
            true
        });
    }

    fn cookies(&self, url: &reqwest::Url) -> Option<HeaderValue> {
        self.cookies_and_shadows(url, None).0
    }
}

impl ChatGptCloudflareCookieStore {
    fn cookies_and_shadows(
        &self,
        url: &reqwest::Url,
        shadows: Option<&ConfiguredCloudflareShadows>,
    ) -> (Option<HeaderValue>, Option<HeaderValue>) {
        if !is_chatgpt_cookie_url(url) {
            return (None, None);
        }

        // Read values and their fallback-shadowing scopes under the same lock
        // so a concurrent deletion cannot expose the configured value.
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cookies = state
            .jar
            .cookies(url)
            .and_then(only_cloudflare_cookies)
            .map(|mut header| {
                header.set_sensitive(true);
                header
            });
        let shadowed = shadows.and_then(|shadows| shadows.scopes.cookies(url));
        (cookies, shadowed)
    }
}

impl CookieStore for ChatGptCookieStore {
    fn set_cookies(
        &self,
        cookie_headers: &mut dyn Iterator<Item = &HeaderValue>,
        url: &reqwest::Url,
    ) {
        self.cloudflare.set_cookies(cookie_headers, url);
    }

    fn cookies(&self, url: &reqwest::Url) -> Option<HeaderValue> {
        if !is_chatgpt_cookie_url(url) {
            return None;
        }
        let (live, shadowed) = self.cloudflare.cookies_and_shadows(url, self.shadows.as_deref());
        let suppressed: HashSet<_> = if self.shadows.is_some() {
            live.iter()
                .chain(shadowed.iter())
                .flat_map(|header| cookie_names(header.as_bytes()))
                .collect()
        } else {
            HashSet::new()
        };
        let mut cookies = live
            .as_ref()
            .map(|header| header.as_bytes().to_vec())
            .unwrap_or_default();
        for cookie in &self.cookies {
            let bytes = cookie.as_bytes();
            if suppressed.is_empty() || !cookie_names(bytes).any(|name| suppressed.contains(name)) {
                append_cookie_header(&mut cookies, bytes);
                continue;
            }

            // A configured header may contain more than one pair. Preserve
            // unrelated pairs and keep opaque HeaderValue bytes intact.
            for pair in bytes.split(|byte| *byte == b';').map(<[u8]>::trim_ascii) {
                if !pair.is_empty()
                    && !cookie_pair_name(pair).is_some_and(|name| suppressed.contains(name))
                {
                    append_cookie_header(&mut cookies, pair);
                }
            }
        }
        if cookies.is_empty() {
            None
        } else {
            let mut header = HeaderValue::from_bytes(&cookies).ok()?;
            header.set_sensitive(true);
            Some(header)
        }
    }
}

/// Adds the process-local ChatGPT Cloudflare cookie jar used by Codex HTTP clients.
///
/// WARNING: this jar is global within the process. It is only acceptable because it hardcodes a
/// small allowlist of Cloudflare cookie names and refuses all other ChatGPT cookies. Do not store
/// ChatGPT account, session, auth, or other user-specific cookies here. If a future caller needs
/// those cookies, the store must be scoped to the auth/session owner instead of shared globally.
pub fn with_chatgpt_cloudflare_cookie_store(
    builder: reqwest::ClientBuilder,
) -> reqwest::ClientBuilder {
    builder.cookie_provider(Arc::clone(&SHARED_CHATGPT_CLOUDFLARE_COOKIE_STORE))
}

fn is_chatgpt_cookie_url(url: &reqwest::Url) -> bool {
    match url.scheme() {
        "https" => {}
        _ => return false,
    }

    let Some(host) = url.host_str() else {
        return false;
    };

    is_allowed_chatgpt_host(host)
}

fn append_cookie_header(cookies: &mut Vec<u8>, bytes: &[u8]) {
    if !cookies.is_empty() {
        cookies.extend_from_slice(b"; ");
    }
    cookies.extend_from_slice(bytes);
}

fn cookie_names(header: &[u8]) -> impl Iterator<Item = &[u8]> {
    header
        .split(|byte| *byte == b';')
        .filter_map(cookie_pair_name)
}

fn cookie_pair_name(pair: &[u8]) -> Option<&[u8]> {
    let equals = pair.iter().position(|byte| *byte == b'=')?;
    let name = pair[..equals].trim_ascii();
    (!name.is_empty()).then_some(name)
}

// Use the jar's domain/path and default-scope rules for both live cookies and
// shadow markers. Strip both expiry attributes so an explicit deletion leaves
// a marker even when the jar has no previous live value for this scope.
fn cookie_scope_marker(name: &str, header: &str) -> String {
    let mut marker = format!("{name}=1");
    for attribute in header.split(';').skip(1) {
        let attribute_name = attribute.split('=').next().unwrap_or_default().trim();
        if !attribute_name.eq_ignore_ascii_case("Expires")
            && !attribute_name.eq_ignore_ascii_case("Max-Age")
        {
            marker.push(';');
            marker.push_str(attribute);
        }
    }
    marker
}

fn is_allowed_cloudflare_set_cookie_header(header: &HeaderValue) -> bool {
    header
        .to_str()
        .ok()
        .and_then(set_cookie_name)
        .is_some_and(is_allowed_cloudflare_cookie_name)
}

fn set_cookie_name(header: &str) -> Option<&str> {
    let (name, _) = header.split_once('=')?;
    let name = name.trim();
    (!name.is_empty()).then_some(name)
}

fn only_cloudflare_cookies(header: HeaderValue) -> Option<HeaderValue> {
    let sensitive = header.is_sensitive();
    let header = header.to_str().ok()?;
    let cookies = header
        .split(';')
        .filter_map(|cookie| {
            let cookie = cookie.trim();
            let name = cookie.split_once('=')?.0.trim();
            is_allowed_cloudflare_cookie_name(name).then_some(cookie)
        })
        .collect::<Vec<_>>()
        .join("; ");

    if cookies.is_empty() {
        None
    } else {
        let mut header = HeaderValue::from_str(&cookies).ok()?;
        header.set_sensitive(sensitive);
        Some(header)
    }
}

fn is_allowed_cloudflare_cookie_name(name: &str) -> bool {
    // Keep this allowlist aligned with Cloudflare's documented service cookies:
    // https://developers.cloudflare.com/fundamentals/reference/policies-compliances/cloudflare-cookies/
    matches!(
        name,
        "__cf_bm"
            | "__cflb"
            | "__cfruid"
            | "__cfseq"
            | "__cfwaitingroom"
            | "_cfuvid"
            | "cf_clearance"
            | "cf_ob_info"
            | "cf_use_ob"
    ) || name.starts_with("cf_chl_")
}

