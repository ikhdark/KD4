//! Proxy matchers
//!
//! This module contains different matchers to configure rules for when a proxy
//! should be used, and if so, with what arguments.
//!
//! A [`Matcher`] can be constructed either using environment variables, or
//! a [`Matcher::builder()`].
//!
//! Once constructed, the `Matcher` can be asked if it intercepts a `Uri` by
//! calling [`Matcher::intercept()`].
//!
//! An [`Intercept`] includes the destination for the proxy, and any parsed
//! authentication to be used.

use std::fmt;
use std::net::IpAddr;

use http::header::HeaderValue;
use ipnet::IpNet;
use percent_encoding::percent_decode_str;

#[cfg(docsrs)]
pub use self::builder::IntoValue;
#[cfg(not(docsrs))]
use self::builder::IntoValue;

/// A proxy matcher, usually built from environment variables.
pub struct Matcher {
    http: Option<Intercept>,
    https: Option<Intercept>,
    no: NoProxy,
}

/// A matched proxy,
///
/// This is returned by a matcher if a proxy should be used.
#[derive(Clone)]
pub struct Intercept {
    uri: http::Uri,
    auth: Auth,
}

/// A builder to create a [`Matcher`].
///
/// Construct with [`Matcher::builder()`].
#[derive(Default)]
pub struct Builder {
    all: String,
    http: String,
    https: String,
    no: String,
    #[cfg(all(feature = "client-proxy-system", windows))]
    system: win::Settings,
}

#[derive(Clone)]
enum Auth {
    Empty,
    Basic(http::header::HeaderValue),
    Raw(String, String),
}

/// A filter for proxy matchers.
///
/// This type is based off the `NO_PROXY` rules used by curl.
#[derive(Clone, Debug, Default)]
pub struct NoProxy {
    all: bool,
    #[cfg(all(feature = "client-proxy-system", windows))]
    windows: win::Bypass,
    ips: IpMatcher,
    domains: DomainMatcher,
}

#[derive(Clone, Debug, Default)]
struct DomainMatcher(Vec<String>);

#[derive(Clone, Debug, Default)]
struct IpMatcher(Vec<Ip>);

#[derive(Clone, Debug)]
enum Ip {
    Address(IpAddr),
    Network(IpNet),
}

// ===== impl Matcher =====

impl Matcher {
    /// Create a matcher reading the current environment variables.
    ///
    /// This checks for values in the following variables. The first present
    /// spelling listed is used, even if empty. When running under CGI, uppercase
    /// `HTTP_PROXY` is ignored. Windows environment names are case-insensitive,
    /// so both HTTP spellings are ignored under CGI on Windows.
    ///
    /// - `ALL_PROXY`/`all_proxy`
    /// - `HTTPS_PROXY`/`https_proxy`
    /// - `HTTP_PROXY`/`http_proxy`
    /// - `NO_PROXY`/`no_proxy`
    pub fn from_env() -> Self {
        Builder::from_env().build()
    }

    /// Create a matcher from the environment or system.
    ///
    /// This checks the same environment variables as `from_env()`. On Windows,
    /// a usable environment proxy (including `ALL_PROXY`) takes precedence over
    /// system proxy addresses. If no environment proxy applies to a scheme,
    /// the system configuration can provide one.
    ///
    /// This constructor is always available, but if the `client-proxy-system`
    /// feature is enabled, it will check more configuration. Use this
    /// constructor if you want to allow users to optionally enable more, or
    /// use `from_env` if you do not want the values to change based on an
    /// enabled feature.
    pub fn from_system() -> Self {
        Builder::from_system().build()
    }

    /// Start a builder to configure a matcher.
    pub fn builder() -> Builder {
        Builder::default()
    }

    /// Check if the destination should be intercepted by a proxy.
    ///
    /// If the proxy rules match the destination, a new `Uri` will be returned
    /// to connect to.
    pub fn intercept(&self, dst: &http::Uri) -> Option<Intercept> {
        let proxy = match dst.scheme_str() {
            Some("http") => self.http.as_ref(),
            Some("https") => self.https.as_ref(),
            _ => None,
        }?;
        (!self.no.contains(dst.host()?)).then(|| proxy.clone())
    }
}

impl fmt::Debug for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut b = f.debug_struct("Matcher");

        if let Some(ref http) = self.http {
            b.field("http", http);
        }

        if let Some(ref https) = self.https {
            b.field("https", https);
        }

        if !self.no.is_empty() {
            b.field("no", &self.no);
        }
        b.finish()
    }
}

// ===== impl Intercept =====

impl Intercept {
    /// Prepare an explicit proxy target, separating credentials from its endpoint.
    ///
    /// Only HTTP, HTTPS, and SOCKS proxy schemes are supported. An absent scheme
    /// is treated as HTTP. Invalid targets return `None`.
    pub fn from_uri(uri: http::Uri) -> Option<Self> {
        parse_proxy_uri(uri)
    }

    /// Get the `http::Uri` for the target proxy.
    pub fn uri(&self) -> &http::Uri {
        &self.uri
    }

    /// Get any configured basic authorization.
    ///
    /// This should usually be used with a `Proxy-Authorization` header, to
    /// send in Basic format.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use hyper_util::client::proxy::matcher::Matcher;
    /// # let uri = http::Uri::from_static("https://hyper.rs");
    /// let m = Matcher::builder()
    ///     .all("https://Aladdin:opensesame@localhost:8887")
    ///     .build();
    ///
    /// let proxy = m.intercept(&uri).expect("example");
    /// let auth = proxy.basic_auth().expect("example");
    /// assert_eq!(auth, "Basic QWxhZGRpbjpvcGVuc2VzYW1l");
    /// ```
    pub fn basic_auth(&self) -> Option<&HeaderValue> {
        if let Auth::Basic(ref val) = self.auth {
            Some(val)
        } else {
            None
        }
    }

    /// Get any configured raw authorization.
    ///
    /// If not detected as another scheme, this is the username and password
    /// that should be sent with whatever protocol the proxy handshake uses.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use hyper_util::client::proxy::matcher::Matcher;
    /// # let uri = http::Uri::from_static("https://hyper.rs");
    /// let m = Matcher::builder()
    ///     .all("socks5h://Aladdin:opensesame@localhost:8887")
    ///     .build();
    ///
    /// let proxy = m.intercept(&uri).expect("example");
    /// let auth = proxy.raw_auth().expect("example");
    /// assert_eq!(auth, ("Aladdin", "opensesame"));
    /// ```
    pub fn raw_auth(&self) -> Option<(&str, &str)> {
        if let Auth::Raw(ref u, ref p) = self.auth {
            Some((u.as_str(), p.as_str()))
        } else {
            None
        }
    }
}

impl fmt::Debug for Intercept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Intercept")
            .field("uri", &self.uri)
            // dont output auth, its sensitive
            .finish()
    }
}

// ===== impl Builder =====

impl Builder {
    fn from_env() -> Self {
        Self::read_env(
            std::env::var_os("REQUEST_METHOD").is_some(),
            |name| std::env::var(name).ok(),
        )
    }

    fn read_env(is_cgi: bool, mut get: impl FnMut(&str) -> Option<String>) -> Self {
        let mut first = |names: &[&str]| names.iter().find_map(|name| get(name)).unwrap_or_default();
        let http = if is_cgi {
            if cfg!(windows) {
                String::new()
            } else {
                first(&["http_proxy"])
            }
        } else {
            first(&["HTTP_PROXY", "http_proxy"])
        };
        Self {
            http,
            all: first(&["ALL_PROXY", "all_proxy"]),
            https: first(&["HTTPS_PROXY", "https_proxy"]),
            no: first(&["NO_PROXY", "no_proxy"]),
            ..Self::default()
        }
    }

    fn from_system() -> Self {
        #[allow(unused_mut)]
        let mut builder = Self::from_env();

        #[cfg(all(feature = "client-proxy-system", target_os = "macos"))]
        mac::with_system(&mut builder);

        #[cfg(all(feature = "client-proxy-system", windows))]
        win::with_system(&mut builder);

        builder
    }

    /// Set the target proxy for all destinations.
    pub fn all<S>(mut self, val: S) -> Self
    where
        S: IntoValue,
    {
        self.all = val.into_value();
        self
    }

    /// Set the target proxy for HTTP destinations.
    pub fn http<S>(mut self, val: S) -> Self
    where
        S: IntoValue,
    {
        self.http = val.into_value();
        self
    }

    /// Set the target proxy for HTTPS destinations.
    pub fn https<S>(mut self, val: S) -> Self
    where
        S: IntoValue,
    {
        self.https = val.into_value();
        self
    }

    /// Set the "no" proxy filter.
    ///
    /// The rules are as follows:
    /// * Entries are expected to be comma-separated (whitespace between entries is ignored)
    /// * IP addresses (both IPv4 and IPv6) are allowed, as are optional subnet masks (by adding /size,
    ///   for example "`192.168.1.0/24`").
    /// * An entry "`*`" matches all hostnames and IP addresses (this is the only wildcard allowed)
    /// * Any other entry is considered a domain name (and may contain a leading dot, for example `google.com`
    ///   and `.google.com` are equivalent) and would match both that domain AND all subdomains.
    ///
    /// For example, if `"NO_PROXY=google.com, 192.168.1.0/24"` was set, all of the following would match
    /// (and therefore would bypass the proxy):
    /// * `http://google.com/`
    /// * `http://www.google.com/`
    /// * `http://192.168.1.42/`
    ///
    /// The URL `http://notgoogle.com/` would not match.
    pub fn no<S>(mut self, val: S) -> Self
    where
        S: IntoValue,
    {
        self.no = val.into_value();
        self
    }

    /// Construct a [`Matcher`] using the configured values.
    pub fn build(self) -> Matcher {
        let all = parse_env_uri(&self.all);
        #[allow(unused_mut)]
        let mut matcher = Matcher {
            http: parse_env_uri(&self.http).or_else(|| all.clone()),
            https: parse_env_uri(&self.https).or(all),
            no: NoProxy::from_string(&self.no),
        };
        #[cfg(all(feature = "client-proxy-system", windows))]
        {
            matcher.http = matcher.http.or(self.system.http);
            matcher.https = matcher.https.or(self.system.https);
            if self.no.is_empty() {
                matcher.no.windows = self.system.bypass;
            }
        }
        matcher
    }
}

fn parse_env_uri(val: &str) -> Option<Intercept> {
    Intercept::from_uri(val.parse().ok()?)
}

fn parse_proxy_uri(uri: http::Uri) -> Option<Intercept> {
    use std::borrow::Cow;
    let mut builder = http::Uri::builder();
    let mut is_httpish = false;
    let mut auth = Auth::Empty;

    builder = builder.scheme(match uri.scheme() {
        Some(s) => {
            if s == &http::uri::Scheme::HTTP || s == &http::uri::Scheme::HTTPS {
                is_httpish = true;
                s.clone()
            } else {
                // Lowercase custom schemes for downstream scheme dispatch.
                ["socks4", "socks4a", "socks5", "socks5h"]
                    .into_iter()
                    .find(|name| s.as_str().eq_ignore_ascii_case(name))?
                    .parse::<http::uri::Scheme>()
                    .ok()?
            }
        }
        // if no scheme provided, assume they meant 'http'
        None => {
            is_httpish = true;
            http::uri::Scheme::HTTP
        }
    });

    let authority = uri.authority()?;

    if let Some((userinfo, host_port)) = authority.as_str().split_once('@') {
        if host_port.contains('@') {
            return None;
        }
        let (user, pass) = match userinfo.split_once(':') {
            Some((user, pass)) => (user, Some(pass)),
            None => (userinfo, None),
        };
        let user = percent_decode_str(user).decode_utf8_lossy();
        let pass = pass.map(|pass| percent_decode_str(pass).decode_utf8_lossy());
        if is_httpish {
            auth = Auth::Basic(encode_basic_auth(&user, pass.as_deref()));
        } else {
            auth = Auth::Raw(
                user.into_owned(),
                pass.map_or_else(String::new, Cow::into_owned),
            );
        }
        builder = builder.authority(host_port);
    } else {
        builder = builder.authority(authority.clone());
    }

    // removing any path, but we MUST specify one or the builder errors
    builder = builder.path_and_query("/");

    let dst = builder.build().ok()?;

    Some(Intercept { uri: dst, auth })
}

fn encode_basic_auth(user: &str, pass: Option<&str>) -> HeaderValue {
    use base64::prelude::BASE64_STANDARD;
    use base64::write::EncoderWriter;
    use std::io::Write;

    let mut buf = b"Basic ".to_vec();
    {
        let mut encoder = EncoderWriter::new(&mut buf, &BASE64_STANDARD);
        let _ = write!(encoder, "{user}:");
        if let Some(password) = pass {
            let _ = write!(encoder, "{password}");
        }
    }
    let mut header = HeaderValue::from_bytes(&buf).expect("base64 is always valid HeaderValue");
    header.set_sensitive(true);
    header
}

impl NoProxy {
    /// Parse a no-proxy configuration from the supplied string. Empty input excludes nothing.
    ///
    /// The rules are as follows:
    /// * Entries are expected to be comma-separated (whitespace between entries is ignored)
    /// * IP addresses (both IPv4 and IPv6) are allowed, as are optional subnet masks (by adding /size,
    ///   for example "`192.168.1.0/24`").
    /// * An entry "`*`" matches all hostnames and IP addresses (this is the only wildcard allowed)
    /// * Any other entry is considered a domain name (and may contain a leading dot, for example `google.com`
    ///   and `.google.com` are equivalent) and would match both that domain AND all subdomains.
    ///
    /// For example, if `"NO_PROXY=google.com, 192.168.1.0/24"` was set, all of the following would match
    /// (and therefore would bypass the proxy):
    /// * `http://google.com/`
    /// * `http://www.google.com/`
    /// * `http://192.168.1.42/`
    ///
    /// The URL `http://notgoogle.com/` would not match.
    pub fn from_string(no_proxy_list: &str) -> Self {
        let mut all = false;
        let mut ips = Vec::new();
        let mut domains = Vec::new();
        let parts = no_proxy_list.split(',').map(str::trim);
        for part in parts {
            if part == "*" {
                all = true;
                continue;
            }
            match part.parse::<IpNet>() {
                // If we can parse an IP net or address, then use it, otherwise, assume it is a domain
                Ok(ip) => ips.push(Ip::Network(ip)),
                Err(_) => match part.parse::<IpAddr>() {
                    Ok(addr) => ips.push(Ip::Address(addr)),
                    Err(_) => {
                        let domain = strip_root_dot(part);
                        if !domain.is_empty() {
                            domains.push(domain.to_owned());
                        }
                    }
                },
            }
        }
        NoProxy {
            all,
            ips: IpMatcher(ips),
            domains: DomainMatcher(domains),
            ..NoProxy::default()
        }
    }

    /// Return true if this matches the host (domain or IP).
    pub fn contains(&self, host: &str) -> bool {
        #[cfg(test)]
        NO_PROXY_CHECKS.with(|count| count.set(count.get() + 1));
        if self.all {
            return true;
        }
        #[cfg(all(feature = "client-proxy-system", windows))]
        if self.windows.contains(host) {
            return true;
        }
        // According to RFC3986, raw IPv6 hosts will be wrapped in []. So we need to strip those off
        // the end in order to parse correctly
        let host = crate::client::strip_ipv6_brackets(host);
        match host.parse::<IpAddr>() {
            // If we can parse an IP addr, then use it, otherwise, assume it is a domain
            Ok(ip) => self.ips.contains(ip),
            Err(_) => self.domains.contains(strip_root_dot(host)),
        }
    }

    fn is_empty(&self) -> bool {
        #[cfg(all(feature = "client-proxy-system", windows))]
        if !self.windows.is_empty() {
            return false;
        }
        !self.all && self.ips.0.is_empty() && self.domains.0.is_empty()
    }
}

#[cfg(test)]
std::thread_local! {
    static NO_PROXY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn strip_root_dot(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

impl IpMatcher {
    fn contains(&self, addr: IpAddr) -> bool {
        for ip in &self.0 {
            match ip {
                Ip::Address(address) => {
                    if &addr == address {
                        return true;
                    }
                }
                Ip::Network(net) => {
                    if net.contains(&addr) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

impl DomainMatcher {
    // The following links may be useful to understand the origin of these rules:
    // * https://curl.se/libcurl/c/CURLOPT_NOPROXY.html
    // * https://github.com/curl/curl/issues/1208
    fn contains(&self, domain: &str) -> bool {
        let domain_len = domain.len();
        for d in &self.0 {
            if d.eq_ignore_ascii_case(domain)
                || d.strip_prefix('.')
                    .map_or(false, |s| s.eq_ignore_ascii_case(domain))
            {
                return true;
            } else if domain
                .get(domain_len.saturating_sub(d.len())..)
                .map_or(false, |s| s.eq_ignore_ascii_case(d))
            {
                if d.starts_with('.') {
                    // If the first character of d is a dot, that means the first character of domain
                    // must also be a dot, so we are looking at a subdomain of d and that matches
                    return true;
                } else if domain.as_bytes().get(domain_len - d.len() - 1) == Some(&b'.') {
                    // Given that d is a prefix of domain, if the prior character in domain is a dot
                    // then that means we must be matching a subdomain of d, and that matches
                    return true;
                }
            }
        }
        false
    }
}

mod builder {
    /// A type that can used as a `Builder` value.
    ///
    /// Private and sealed, only visible in docs.
    pub trait IntoValue {
        #[doc(hidden)]
        fn into_value(self) -> String;
    }

    impl IntoValue for String {
        #[doc(hidden)]
        fn into_value(self) -> String {
            self
        }
    }

    impl IntoValue for &String {
        #[doc(hidden)]
        fn into_value(self) -> String {
            self.into()
        }
    }

    impl IntoValue for &str {
        #[doc(hidden)]
        fn into_value(self) -> String {
            self.into()
        }
    }
}

#[cfg(feature = "client-proxy-system")]
#[cfg(target_os = "macos")]
mod mac {
    use system_configuration::core_foundation::base::CFType;
    use system_configuration::core_foundation::dictionary::CFDictionary;
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::{CFString, CFStringRef};
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;
    use system_configuration::sys::schema_definitions::{
        kSCPropNetProxiesHTTPEnable, kSCPropNetProxiesHTTPPort, kSCPropNetProxiesHTTPProxy,
        kSCPropNetProxiesHTTPSEnable, kSCPropNetProxiesHTTPSPort, kSCPropNetProxiesHTTPSProxy,
    };

    pub(super) fn with_system(builder: &mut super::Builder) {
        let store = if let Some(store) = SCDynamicStoreBuilder::new("hyper-util").build() {
            store
        } else {
            return;
        };

        let proxies_map = if let Some(proxies_map) = store.get_proxies() {
            proxies_map
        } else {
            return;
        };

        if builder.http.is_empty() {
            let http_proxy_config = parse_setting_from_dynamic_store(
                &proxies_map,
                unsafe { kSCPropNetProxiesHTTPEnable },
                unsafe { kSCPropNetProxiesHTTPProxy },
                unsafe { kSCPropNetProxiesHTTPPort },
            );
            if let Some(http) = http_proxy_config {
                builder.http = http;
            }
        }

        if builder.https.is_empty() {
            let https_proxy_config = parse_setting_from_dynamic_store(
                &proxies_map,
                unsafe { kSCPropNetProxiesHTTPSEnable },
                unsafe { kSCPropNetProxiesHTTPSProxy },
                unsafe { kSCPropNetProxiesHTTPSPort },
            );

            if let Some(https) = https_proxy_config {
                builder.https = https;
            }
        }
    }

    fn parse_setting_from_dynamic_store(
        proxies_map: &CFDictionary<CFString, CFType>,
        enabled_key: CFStringRef,
        host_key: CFStringRef,
        port_key: CFStringRef,
    ) -> Option<String> {
        let proxy_enabled = proxies_map
            .find(enabled_key)
            .and_then(|flag| flag.downcast::<CFNumber>())
            .and_then(|flag| flag.to_i32())
            .unwrap_or(0)
            == 1;

        if proxy_enabled {
            let proxy_host = proxies_map
                .find(host_key)
                .and_then(|host| host.downcast::<CFString>())
                .map(|host| host.to_string());
            let proxy_port = proxies_map
                .find(port_key)
                .and_then(|port| port.downcast::<CFNumber>())
                .and_then(|port| port.to_i32());

            return match (proxy_host, proxy_port) {
                (Some(proxy_host), Some(proxy_port)) => Some(format!("{proxy_host}:{proxy_port}")),
                (Some(proxy_host), None) => Some(proxy_host),
                (None, Some(_)) => None,
                (None, None) => None,
            };
        }

        None
    }
}

#[cfg(feature = "client-proxy-system")]
#[cfg(windows)]
mod win {
    use super::{Builder, Intercept, parse_env_uri, strip_root_dot};

    #[derive(Default)]
    pub(super) struct Settings {
        pub(super) http: Option<Intercept>,
        pub(super) https: Option<Intercept>,
        pub(super) bypass: Bypass,
    }

    impl Settings {
        pub(super) fn parse(server: &str, bypass: &str) -> Self {
            let mut settings = Self {
                bypass: Bypass::parse(bypass),
                ..Self::default()
            };
            let mut default = None;
            let mut socks = None;
            for entry in server.split(|c: char| c == ';' || c.is_ascii_whitespace()) {
                if let Some((protocol, endpoint)) = entry.split_once('=') {
                    if protocol.eq_ignore_ascii_case("http") {
                        settings.http = parse_env_uri(endpoint);
                    } else if protocol.eq_ignore_ascii_case("https") {
                        settings.https = parse_env_uri(endpoint);
                    } else if protocol.eq_ignore_ascii_case("socks") {
                        socks = if endpoint.contains("://") {
                            parse_env_uri(endpoint)
                        } else {
                            parse_env_uri(&format!("socks4://{endpoint}"))
                        };
                    }
                } else if !entry.is_empty() {
                    default = parse_env_uri(entry);
                }
            }
            let fallback = default.or(socks);
            settings.http = settings.http.or_else(|| fallback.clone());
            settings.https = settings.https.or(fallback);
            settings
        }
    }

    #[derive(Clone, Debug, Default)]
    pub(super) struct Bypass {
        local: bool,
        hosts: Vec<String>,
    }

    impl Bypass {
        fn parse(value: &str) -> Self {
            let mut bypass = Self::default();
            for entry in value.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if entry.eq_ignore_ascii_case("<local>") {
                    bypass.local = true;
                } else {
                    bypass.hosts.push(strip_root_dot(entry).to_owned());
                }
            }
            bypass
        }

        pub(super) fn is_empty(&self) -> bool {
            !self.local && self.hosts.is_empty()
        }

        pub(super) fn contains(&self, host: &str) -> bool {
            let host = strip_root_dot(host);
            (self.local && !host.contains(['.', ':']))
                || self.hosts.iter().any(|pattern| {
                    wildcard(pattern.as_bytes(), host.as_bytes())
                        || wildcard(
                            pattern.as_bytes(),
                            crate::client::strip_ipv6_brackets(host).as_bytes(),
                        )
                })
        }
    }

    fn wildcard(mut pattern: &[u8], mut host: &[u8]) -> bool {
        let mut retry = None;
        while let Some((&byte, tail)) = host.split_first() {
            match pattern.split_first() {
                Some((&b'*', rest)) => {
                    pattern = rest;
                    retry = Some((rest, host));
                }
                Some((&expected, rest)) if expected.eq_ignore_ascii_case(&byte) => {
                    pattern = rest;
                    host = tail;
                }
                _ => {
                    let Some((rest, (_, remaining))) =
                        retry.and_then(|(p, h): (&[u8], &[u8])| h.split_first().map(|h| (p, h)))
                    else {
                        return false;
                    };
                    pattern = rest;
                    host = remaining;
                    retry = Some((rest, remaining));
                }
            }
        }
        pattern.iter().all(|&byte| byte == b'*')
    }

    pub(super) fn with_system(builder: &mut Builder) {
        let settings = if let Ok(settings) = windows_registry::CURRENT_USER
            .open("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
        {
            settings
        } else {
            return;
        };

        if settings.get_u32("ProxyEnable").unwrap_or(0) == 0 {
            return;
        }

        builder.system = Settings::parse(
            &settings.get_string("ProxyServer").unwrap_or_default(),
            &settings.get_string("ProxyOverride").unwrap_or_default(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intercept(m: &Matcher, uri: &str) -> Option<Intercept> {
        m.intercept(&uri.parse().unwrap())
    }

    #[test]
    fn wildcard_and_trailing_dot_bypass_ip_dns_and_subdomains_only_as_configured() {
        let all = Matcher::builder().all("http://localhost:8080").no("example.test, *").build();
        for uri in ["http://example.test/", "http://127.0.0.1/", "http://[::1]/"] {
            assert!(intercept(&all, uri).is_none());
        }
        for rule in ["example.test", ".example.test", "EXAMPLE.test."] {
            let matcher = Matcher::builder().all("http://localhost:8080").no(rule).build();
            for uri in ["http://example.test/", "http://example.test./", "https://sub.example.test./"] {
                assert!(intercept(&matcher, uri).is_none());
            }
            assert!(intercept(&matcher, "http://notexample.test./").is_some());
        }
    }

    #[test]
    fn canonical_socks_schemes_and_sanitized_proxy_authority() {
        for (input, canonical) in [
            ("SOCKS4", "socks4"),
            ("Socks4A", "socks4a"),
            ("SoCkS5", "socks5"),
            ("SOCKS5H", "socks5h"),
        ] {
            let value = format!("{input}://fixture:local%40test@localhost:1080");
            let proxy = parse_env_uri(&value).unwrap();
            assert_eq!(proxy.uri().scheme_str(), Some(canonical));
            assert_eq!(proxy.uri().authority().unwrap(), "localhost:1080");
            assert_eq!(proxy.raw_auth(), Some(("fixture", "local@test")));
        }
        assert!(parse_env_uri("socks5://fixture:local@bad@localhost:1080").is_none());
    }

    #[test]
    fn cgi_keeps_https_and_all_but_ignores_the_ambiguous_http_name_on_windows() {
        let build = |vars: &[(&str, &str)]| {
            Builder::read_env(true, |key| {
                vars.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.to_string())
            }).build()
        };
        if cfg!(windows) {
            let matcher = build(&[("HTTP_PROXY", "localhost:8080")]);
            assert!(intercept(&matcher, "http://example.test/").is_none());
        }
        let matcher = build(&[
            ("HTTP_PROXY", "localhost:8080"),
            ("HTTPS_PROXY", "localhost:8081"),
            ("ALL_PROXY", "localhost:8082"),
        ]);
        if cfg!(windows) {
            assert_eq!(intercept(&matcher, "http://example.test/").unwrap().uri().port_u16(), Some(8082));
        }
        assert_eq!(intercept(&matcher, "https://example.test/").unwrap().uri().port_u16(), Some(8081));
        let explicit_empty = Builder::read_env(false, |key| {
            [("NO_PROXY", ""), ("no_proxy", "*"), ("ALL_PROXY", "localhost:8080")]
                .into_iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
        }).build();
        assert!(intercept(&explicit_empty, "https://example.test/").is_some());
    }

    #[test]
    fn no_proxy_rules_are_not_scanned_without_a_proxy_for_the_scheme() {
        let matcher = Matcher::builder()
            .https("localhost:8080")
            .no((0..128).map(|i| format!("host{i}.test")).collect::<Vec<_>>().join(","))
            .build();
        let dst = http::Uri::from_static("http://example.test/");
        NO_PROXY_CHECKS.set(0);
        // Baseline: the previous matcher evaluated the exclusion before scheme dispatch.
        assert!(!matcher.no.contains(dst.host().unwrap()));
        assert_eq!(NO_PROXY_CHECKS.get(), 1);
        NO_PROXY_CHECKS.set(0);
        assert!(matcher.intercept(&dst).is_none());
        assert_eq!(NO_PROXY_CHECKS.get(), 0);
        assert!(intercept(&matcher, "https://example.test/").is_some());
        assert_eq!(NO_PROXY_CHECKS.get(), 1);
    }

    #[cfg(all(feature = "client-proxy-system", windows))]
    #[test]
    fn windows_proxy_map_and_bypass_patterns_use_platform_rules() {
        let matcher = Builder {
            system: win::Settings::parse(
                "http=localhost:8080 https=https://localhost:8443;socks=localhost:1080",
                "<local>;ms*;*int*;*.sub.test;10.11.*.*",
            ),
            ..Builder::default()
        }.build();
        for uri in [
            "http://printer/", "http://MS-example.test/", "http://a-internal.test/",
            "http://abc.sub.test/", "http://10.11.12.13/",
        ] {
            assert!(intercept(&matcher, uri).is_none(), "expected bypass: {uri}");
        }
        let http = intercept(&matcher, "http://sub.test/").unwrap();
        assert_eq!(http.uri().scheme_str(), Some("http"));
        assert_eq!(http.uri().port_u16(), Some(8080));
        let https = intercept(&matcher, "https://external.test/").unwrap();
        assert_eq!(https.uri().scheme_str(), Some("https"));
        assert_eq!(https.uri().port_u16(), Some(8443));

        let common = win::Settings::parse("localhost:8080", "");
        assert_eq!(common.http.unwrap().uri().port_u16(), Some(8080));
        assert_eq!(common.https.unwrap().uri().port_u16(), Some(8080));
        let socks = win::Settings::parse("https=localhost:8443;socks=localhost:1080", "");
        assert_eq!(socks.http.unwrap().uri().scheme_str(), Some("socks4"));
        assert_eq!(socks.https.unwrap().uri().port_u16(), Some(8443));
        let default = win::Settings::parse("localhost:8080;https=localhost:8443", "");
        assert_eq!(default.http.unwrap().uri().port_u16(), Some(8080));
    }

    #[cfg(all(feature = "client-proxy-system", windows))]
    #[test]
    fn windows_environment_precedence_uses_scheme_then_all_then_usable_system_settings() {
        let settings = || win::Settings::parse("localhost:8081", "<local>");
        let builder = Builder { system: settings(), ..Builder::default() };
        let matcher = builder.all("localhost:8082").http("localhost:8083").no("other.test").build();
        assert_eq!(intercept(&matcher, "http://printer/").unwrap().uri().port_u16(), Some(8083));
        assert_eq!(intercept(&matcher, "https://example.test/").unwrap().uri().port_u16(), Some(8082));
        let builder = Builder { system: settings(), ..Builder::default() };
        let matcher = builder.all("invalid://localhost:8083").build();
        assert!(intercept(&matcher, "http://printer/").is_none());
        assert_eq!(intercept(&matcher, "https://example.test/").unwrap().uri().port_u16(), Some(8081));
    }
}


