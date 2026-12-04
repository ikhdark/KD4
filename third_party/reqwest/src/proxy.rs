use std::error::Error;
use std::fmt;
use std::sync::Arc;

use http::uri::Scheme;
use http::{header::HeaderValue, HeaderMap, Uri};
use hyper_util::client::proxy::matcher;

use crate::into_url::{IntoUrl, IntoUrlSealed};
use crate::Url;

// # Internals
//
// This module is a couple pieces:
//
// - The public builder API
// - The internal built types that our Connector knows how to use.
//
// The user creates a builder (`reqwest::Proxy`), and configures any extras.
// Once that type is passed to the `ClientBuilder`, we convert it into the
// built matcher types, making use of `hyper-util`'s matchers.

/// Configuration of a proxy that a `Client` should pass requests to.
///
/// A `Proxy` has a couple pieces to it:
///
/// - a URL of how to talk to the proxy
/// - rules on what `Client` requests should be directed to the proxy
///
/// For instance, let's look at `Proxy::http`:
///
/// ```rust
/// # fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let proxy = reqwest::Proxy::http("https://secure.example")?;
/// # Ok(())
/// # }
/// ```
///
/// This proxy will intercept all HTTP requests, and make use of the proxy
/// at `https://secure.example`. A request to `http://hyper.rs` will talk
/// to your proxy. A request to `https://hyper.rs` will not.
///
/// Multiple `Proxy` rules can be configured for a `Client`. The `Client` will
/// check each `Proxy` in the order it was added. This could mean that a
/// `Proxy` added first with eager intercept rules, such as `Proxy::all`,
/// would prevent a `Proxy` later in the list from ever working, so take care.
///
/// Proxy endpoints can use HTTP, HTTPS (with a TLS backend), or a SOCKS scheme
/// (with the `"socks"` feature). For example:
/// ```rust
/// # fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let proxy = reqwest::Proxy::http("socks5://192.168.1.1:9000")?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Proxy {
    extra: Extra,
    intercept: Intercept,
    no_proxy: Option<NoProxy>,
}

/// A configuration for filtering out requests that shouldn't be proxied
#[derive(Clone, Debug, Default)]
pub struct NoProxy {
    inner: String,
}

#[derive(Clone)]
struct Extra {
    auth: Option<HeaderValue>,
    #[cfg(feature = "socks")]
    raw_auth: Option<(String, String)>,
    misc: Option<HeaderMap>,
}

// ===== Internal =====

pub(crate) struct Matcher {
    inner: Matcher_,
    extra: Arc<Extra>,
    maybe_has_http_auth: bool,
    maybe_has_http_custom_headers: bool,
}

enum Matcher_ {
    System(matcher::Matcher),
    Explicit(Intercept, matcher::NoProxy),
}

/// Our own type, wrapping an `Intercept`, since we may have a few additional
/// pieces attached thanks to `reqwest`s extra proxy configuration.
pub(crate) struct Intercepted {
    inner: matcher::Intercept,
    /// This is because of `reqwest::Proxy`'s design which allows configuring
    /// an explicit auth, besides what might have been in the URL (or Custom).
    extra: Arc<Extra>,
}

/*
impl ProxyScheme {
    fn maybe_http_auth(&self) -> Option<&HeaderValue> {
        match self {
            ProxyScheme::Http { auth, .. } | ProxyScheme::Https { auth, .. } => auth.as_ref(),
            #[cfg(feature = "socks")]
            _ => None,
        }
    }

    fn maybe_http_custom_headers(&self) -> Option<&HeaderMap> {
        match self {
            ProxyScheme::Http { misc, .. } | ProxyScheme::Https { misc, .. } => misc.as_ref(),
            #[cfg(feature = "socks")]
            _ => None,
        }
    }
}
*/

/// Trait used for converting into a proxy scheme. This trait supports
/// parsing from a URL-like type, whilst also supporting proxy schemes
/// built directly using the factory methods.
pub trait IntoProxy {
    fn into_proxy(self) -> crate::Result<Url>;
}

impl<S: IntoUrl> IntoProxy for S {
    fn into_proxy(self) -> crate::Result<Url> {
        // Explicit targets never need the missing-scheme fallback. In
        // particular, an owned Url can move through without being reparsed.
        let explicit = self
            .as_str()
            .trim_start_matches(|c: char| c <= ' ')
            .split_once("://")
            .is_some_and(|(scheme, _)| {
                scheme
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphabetic)
                    && scheme
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
            });
        if explicit {
            return self
                .into_url()
                .map(default_proxy_port)
                .map_err(crate::error::builder);
        }

        match self.as_str().into_url() {
            Ok(url) => Ok(default_proxy_port(url)),
            Err(e) => {
                let mut presumed_to_have_scheme = true;
                let mut source = e.source();
                while let Some(err) = source {
                    if let Some(parse_error) = err.downcast_ref::<url::ParseError>() {
                        if *parse_error == url::ParseError::RelativeUrlWithoutBase {
                            presumed_to_have_scheme = false;
                            break;
                        }
                    } else if err.downcast_ref::<crate::error::BadScheme>().is_some() {
                        presumed_to_have_scheme = false;
                        break;
                    }
                    source = err.source();
                }
                if presumed_to_have_scheme {
                    return Err(crate::error::builder(e));
                }
                // the issue could have been caused by a missing scheme, so we try adding http://
                let try_this = format!("http://{}", self.as_str());
                try_this.into_url().map(default_proxy_port).map_err(|_| {
                    // return the original error
                    crate::error::builder(e)
                })
            }
        }
    }
}

fn default_proxy_port(mut url: Url) -> Url {
    if url.port().is_none() && matches!(url.scheme(), "socks4" | "socks4a" | "socks5" | "socks5h") {
        let _ = url.set_port(Some(1080));
    }
    url
}

fn prepare_proxy_target(url: Url) -> crate::Result<matcher::Intercept> {
    match url.scheme() {
        "http" => (),
        #[cfg(feature = "__tls")]
        "https" => (),
        #[cfg(feature = "socks")]
        "socks4" | "socks4a" | "socks5" | "socks5h" => (),
        _ => return Err(crate::error::builder("unsupported proxy scheme")),
    }
    let uri = url[..url::Position::AfterPort]
        .parse()
        .map_err(|_| crate::error::builder("invalid proxy endpoint"))?;
    matcher::Intercept::from_uri(uri).ok_or_else(|| crate::error::builder("invalid proxy endpoint"))
}

// These bounds are accidentally leaked by the blanket impl of IntoProxy
// for all types that implement IntoUrl. So, this function exists to detect
// if we were to break those bounds for a user.
fn _implied_bounds() {
    fn prox<T: IntoProxy>(_t: T) {}

    fn url<T: IntoUrl>(t: T) {
        prox(t);
    }
}

impl Proxy {
    /// Proxy all HTTP traffic to the passed URL.
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = reqwest::Client::builder()
    ///     .proxy(reqwest::Proxy::http("https://my.prox")?)
    ///     .build()?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn http<U: IntoProxy>(proxy_scheme: U) -> crate::Result<Proxy> {
        let target = prepare_proxy_target(proxy_scheme.into_proxy()?)?;
        Ok(Proxy::new(Intercept::Static(Rule::Http, target)))
    }

    /// Proxy all HTTPS traffic to the passed URL.
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = reqwest::Client::builder()
    ///     .proxy(reqwest::Proxy::https("https://example.prox:4545")?)
    ///     .build()?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn https<U: IntoProxy>(proxy_scheme: U) -> crate::Result<Proxy> {
        let target = prepare_proxy_target(proxy_scheme.into_proxy()?)?;
        Ok(Proxy::new(Intercept::Static(Rule::Https, target)))
    }

    /// Proxy **all** traffic to the passed URL.
    ///
    /// "All" refers to `https` and `http` URLs. Other schemes are not
    /// recognized by reqwest.
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = reqwest::Client::builder()
    ///     .proxy(reqwest::Proxy::all("http://pro.xy")?)
    ///     .build()?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn all<U: IntoProxy>(proxy_scheme: U) -> crate::Result<Proxy> {
        let target = prepare_proxy_target(proxy_scheme.into_proxy()?)?;
        Ok(Proxy::new(Intercept::Static(Rule::All, target)))
    }

    /// Provide a custom function to select the proxy for an origin.
    ///
    /// The callback receives only the scheme, host and port, never the request
    /// path, query, or user information. It is not called for destinations
    /// excluded by this proxy's [`NoProxy`]. Return `None` to let the client
    /// try later proxy rules; returning an invalid proxy target fails the request.
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let target = reqwest::Url::parse("https://my.prox")?;
    /// let client = reqwest::Client::builder()
    ///     .proxy(reqwest::Proxy::custom(move |url| {
    ///         if url.host_str() == Some("hyper.rs") {
    ///             Some(target.clone())
    ///         } else {
    ///             None
    ///         }
    ///     }))
    ///     .build()?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn custom<F, U: IntoProxy>(fun: F) -> Proxy
    where
        F: Fn(&Url) -> Option<U> + Send + Sync + 'static,
    {
        Proxy::new(Intercept::Custom(Custom {
            func: Arc::new(move |url| {
                fun(url).map(|target| {
                    target
                        .into_proxy()
                        .map_err(|_| crate::error::builder("invalid custom proxy target"))
                        .and_then(prepare_proxy_target)
                })
            }),
        }))
    }

    fn new(intercept: Intercept) -> Proxy {
        Proxy {
            extra: Extra {
                auth: None,
                #[cfg(feature = "socks")]
                raw_auth: None,
                misc: None,
            },
            intercept,
            no_proxy: None,
        }
    }

    /// Set the `Proxy-Authorization` header using Basic auth.
    ///
    /// For HTTP(S) proxies this overrides credentials in the proxy URL or an
    /// earlier call to [`Proxy::custom_http_auth`]. With the `socks` feature,
    /// this also sets SOCKS5 handshake credentials for SOCKS5 targets.
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let proxy = reqwest::Proxy::https("http://localhost:1234")?
    ///     .basic_auth("Aladdin", "open sesame");
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn basic_auth(mut self, username: &str, password: &str) -> Proxy {
        if self.intercept.maybe_http() {
            self.extra.auth = Some(encode_basic_auth(username, password));
        }
        #[cfg(feature = "socks")]
        if self.intercept.maybe_socks5() {
            self.extra.raw_auth = Some((username.to_owned(), password.to_owned()));
        }
        self
    }

    /// Set the `Proxy-Authorization` header to a specified value.
    ///
    /// This overrides earlier HTTP proxy authentication settings, but does not
    /// change SOCKS5 handshake credentials.
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # use reqwest::header::*;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let proxy = reqwest::Proxy::https("http://localhost:1234")?
    ///     .custom_http_auth(HeaderValue::from_static("justletmeinalreadyplease"));
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn custom_http_auth(mut self, mut header_value: HeaderValue) -> Proxy {
        header_value.set_sensitive(true);
        self.extra.auth = Some(header_value);
        self
    }

    /// Set the custom headers for this proxy, replacing any previous map.
    ///
    /// # Example
    /// ```
    /// # extern crate reqwest;
    /// # use reqwest::header::*;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut headers = HeaderMap::new();
    /// headers.insert(USER_AGENT, "reqwest".parse().unwrap());
    /// let proxy = reqwest::Proxy::https("http://localhost:1234")?
    ///     .headers(headers);
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn headers(mut self, headers: HeaderMap) -> Proxy {
        self.extra.misc = Some(headers);

        self
    }

    /// Adds a `No Proxy` exclusion list to this Proxy
    ///
    /// # Example
    ///
    /// ```
    /// # extern crate reqwest;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let proxy = reqwest::Proxy::https("http://localhost:1234")?
    ///     .no_proxy(reqwest::NoProxy::from_string("direct.tld, sub.direct2.tld"));
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn no_proxy(mut self, no_proxy: Option<NoProxy>) -> Proxy {
        self.no_proxy = no_proxy;
        self
    }

    pub(crate) fn into_matcher(self) -> Matcher {
        let Proxy {
            intercept,
            extra,
            no_proxy,
        } = self;

        let maybe_has_http_auth = match &intercept {
            Intercept::Static(_, target) => {
                is_http(target.uri()) && (target.basic_auth().is_some() || extra.auth.is_some())
            }
            Intercept::Custom(_) => true, // The callback can supply URL credentials.
        };
        let maybe_has_http_custom_headers = intercept.maybe_http() && extra.misc.is_some();
        let no_proxy = no_proxy.map_or_else(matcher::NoProxy::default, |no| {
            matcher::NoProxy::from_string(&no.inner)
        });
        Matcher {
            inner: Matcher_::Explicit(intercept, no_proxy),
            extra: Arc::new(extra),
            maybe_has_http_auth,
            maybe_has_http_custom_headers,
        }
    }
}

fn is_http(uri: &Uri) -> bool {
    matches!(uri.scheme_str(), Some("http" | "https"))
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("Proxy")
            .field(&self.intercept)
            .field(&self.no_proxy)
            .finish()
    }
}

impl NoProxy {
    /// Read `NO_PROXY`, falling back to `no_proxy` if it cannot be read.
    ///
    /// Returns `None` if neither variable can be read. See [`NoProxy::from_string`]
    /// for the list format.
    pub fn from_env() -> Option<NoProxy> {
        let raw = std::env::var("NO_PROXY")
            .or_else(|_| std::env::var("no_proxy"))
            .ok()?;

        Self::from_string(&raw)
    }

    /// Parse a no-proxy configuration from a string, without reading the environment.
    ///
    /// This always returns `Some`. An empty list excludes no destinations.
    ///
    /// The rules are as follows:
    /// * Entries are expected to be comma-separated (whitespace between entries is ignored)
    /// * IP addresses (both IPv4 and IPv6) are allowed, as are optional subnet masks (by adding /size,
    ///   for example "`192.168.1.0/24`").
    /// * An entry "`*`" matches all hostnames and IP addresses (the only wildcard allowed)
    /// * Any other entry is considered a domain name (and may contain a leading dot, for example `google.com`
    ///   and `.google.com` are equivalent) and would match both that domain AND all subdomains.
    ///
    /// For example, if `"NO_PROXY=google.com, 192.168.1.0/24"` was set, all the following would match
    /// (and therefore would bypass the proxy):
    /// * `http://google.com/`
    /// * `http://www.google.com/`
    /// * `http://192.168.1.42/`
    ///
    /// The URL `http://notgoogle.com/` would not match.
    pub fn from_string(no_proxy_list: &str) -> Option<Self> {
        // Compile the list when the proxy is built.
        Some(NoProxy {
            inner: no_proxy_list.into(),
        })
    }
}

impl Matcher {
    pub(crate) fn system() -> Self {
        Self {
            inner: Matcher_::System(matcher::Matcher::from_system()),
            extra: Arc::new(Extra {
                auth: None,
                #[cfg(feature = "socks")]
                raw_auth: None,
                misc: None,
            }),
            // Environment variables can provide auth but not a header map.
            maybe_has_http_auth: true,
            maybe_has_http_custom_headers: false,
        }
    }

    pub(crate) fn intercept(&self, dst: &Uri) -> crate::Result<Option<Intercepted>> {
        let inner = match self.inner {
            Matcher_::System(ref m) => m.intercept(dst),
            Matcher_::Explicit(ref intercept, ref no_proxy) => {
                let Some(host) = dst.host() else {
                    return Ok(None);
                };
                if !intercept.applies_to(dst) || no_proxy.contains(host) {
                    return Ok(None);
                }
                match intercept {
                    Intercept::Static(_, target) => Some(target.clone()),
                    Intercept::Custom(custom) => custom.call(dst, host)?,
                }
            }
        };
        Ok(inner.map(|inner| Intercepted {
            inner,
            extra: self.extra.clone(),
        }))
    }

    /// Return whether this matcher might provide HTTP (not s) auth.
    ///
    /// This is very specific. If this proxy needs auth to be part of a Forward
    /// request (instead of a tunnel), this should return true.
    ///
    /// If it's not sure, this should return true.
    ///
    /// This is meant as a hint to allow skipping a more expensive check
    /// (calling `intercept()`) if it will never need auth when Forwarding.
    pub(crate) fn maybe_has_http_auth(&self) -> bool {
        self.maybe_has_http_auth
    }

    pub(crate) fn maybe_has_http_custom_headers(&self) -> bool {
        self.maybe_has_http_custom_headers
    }
}

impl fmt::Debug for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.inner {
            Matcher_::System(ref m) => m.fmt(f),
            Matcher_::Explicit(ref intercept, _) => intercept.fmt(f),
        }
    }
}

impl Intercepted {
    pub(crate) fn http_non_tunnel_basic_auth(&self) -> Option<HeaderValue> {
        if is_http(self.uri()) {
            self.basic_auth().cloned()
        } else {
            None
        }
    }

    pub(crate) fn http_non_tunnel_custom_headers(&self) -> Option<&HeaderMap> {
        if is_http(self.uri()) {
            self.custom_headers()
        } else {
            None
        }
    }

    pub(crate) fn uri(&self) -> &http::Uri {
        self.inner.uri()
    }

    pub(crate) fn basic_auth(&self) -> Option<&HeaderValue> {
        if let Some(ref val) = self.extra.auth {
            return Some(val);
        }
        self.inner.basic_auth()
    }

    pub(crate) fn custom_headers(&self) -> Option<&HeaderMap> {
        self.extra.misc.as_ref()
    }

    #[cfg(feature = "socks")]
    pub(crate) fn raw_auth(&self) -> Option<(&str, &str)> {
        self.extra
            .raw_auth
            .as_ref()
            .map(|(username, password)| (username.as_str(), password.as_str()))
            .or_else(|| self.inner.raw_auth())
    }
}

impl fmt::Debug for Intercepted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.uri().fmt(f)
    }
}

/*
impl ProxyScheme {
    /// Use a username and password when connecting to the proxy server
    fn with_basic_auth<T: Into<String>, U: Into<String>>(
        mut self,
        username: T,
        password: U,
    ) -> Self {
        self.set_basic_auth(username, password);
        self
    }

    fn set_basic_auth<T: Into<String>, U: Into<String>>(&mut self, username: T, password: U) {
        match *self {
            ProxyScheme::Http { ref mut auth, .. } => {
                let header = encode_basic_auth(&username.into(), &password.into());
                *auth = Some(header);
            }
            ProxyScheme::Https { ref mut auth, .. } => {
                let header = encode_basic_auth(&username.into(), &password.into());
                *auth = Some(header);
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks4 { .. } => {
                panic!("Socks4 is not supported for this method")
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks5 { ref mut auth, .. } => {
                *auth = Some((username.into(), password.into()));
            }
        }
    }

    fn set_custom_http_auth(&mut self, header_value: HeaderValue) {
        match *self {
            ProxyScheme::Http { ref mut auth, .. } => {
                *auth = Some(header_value);
            }
            ProxyScheme::Https { ref mut auth, .. } => {
                *auth = Some(header_value);
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks4 { .. } => {
                panic!("Socks4 is not supported for this method")
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks5 { .. } => {
                panic!("Socks5 is not supported for this method")
            }
        }
    }

    fn set_custom_headers(&mut self, headers: HeaderMap) {
        match *self {
            ProxyScheme::Http { ref mut misc, .. } => {
                misc.get_or_insert_with(HeaderMap::new).extend(headers)
            }
            ProxyScheme::Https { ref mut misc, .. } => {
                misc.get_or_insert_with(HeaderMap::new).extend(headers)
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks4 { .. } => {
                panic!("Socks4 is not supported for this method")
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks5 { .. } => {
                panic!("Socks5 is not supported for this method")
            }
        }
    }

    fn if_no_auth(mut self, update: &Option<HeaderValue>) -> Self {
        match self {
            ProxyScheme::Http { ref mut auth, .. } => {
                if auth.is_none() {
                    *auth = update.clone();
                }
            }
            ProxyScheme::Https { ref mut auth, .. } => {
                if auth.is_none() {
                    *auth = update.clone();
                }
            }
            #[cfg(feature = "socks")]
            ProxyScheme::Socks4 { .. } => {}
            #[cfg(feature = "socks")]
            ProxyScheme::Socks5 { .. } => {}
        }

        self
    }

    /// Convert a URL into a proxy scheme
    ///
    /// Supported schemes: HTTP, HTTPS, (SOCKS4, SOCKS5, SOCKS5H if `socks` feature is enabled).
    // Private for now...
    fn parse(url: Url) -> crate::Result<Self> {
        use url::Position;

        // Resolve URL to a host and port
        #[cfg(feature = "socks")]
        let to_addr = || {
            let addrs = url
                .socket_addrs(|| match url.scheme() {
                    "socks4" | "socks4a" | "socks5" | "socks5h" => Some(1080),
                    _ => None,
                })
                .map_err(crate::error::builder)?;
            addrs
                .into_iter()
                .next()
                .ok_or_else(|| crate::error::builder("unknown proxy scheme"))
        };

        let mut scheme = match url.scheme() {
            "http" => Self::http(&url[Position::BeforeHost..Position::AfterPort])?,
            "https" => Self::https(&url[Position::BeforeHost..Position::AfterPort])?,
            #[cfg(feature = "socks")]
            "socks4" => Self::socks4(to_addr()?)?,
            #[cfg(feature = "socks")]
            "socks4a" => Self::socks4a(to_addr()?)?,
            #[cfg(feature = "socks")]
            "socks5" => Self::socks5(to_addr()?)?,
            #[cfg(feature = "socks")]
            "socks5h" => Self::socks5h(to_addr()?)?,
            _ => return Err(crate::error::builder("unknown proxy scheme")),
        };

        if let Some(pwd) = url.password() {
            let decoded_username = percent_decode(url.username().as_bytes()).decode_utf8_lossy();
            let decoded_password = percent_decode(pwd.as_bytes()).decode_utf8_lossy();
            scheme = scheme.with_basic_auth(decoded_username, decoded_password);
        }

        Ok(scheme)
    }
}
*/

#[derive(Clone, Copy, Debug)]
enum Rule {
    All,
    Http,
    Https,
}

#[derive(Clone, Debug)]
enum Intercept {
    Static(Rule, matcher::Intercept),
    Custom(Custom),
}

impl Intercept {
    fn applies_to(&self, dst: &Uri) -> bool {
        match self {
            Self::Static(Rule::Http, _) => dst.scheme() == Some(&Scheme::HTTP),
            Self::Static(Rule::Https, _) => dst.scheme() == Some(&Scheme::HTTPS),
            Self::Static(Rule::All, _) | Self::Custom(_) => is_http(dst),
        }
    }

    fn maybe_http(&self) -> bool {
        match self {
            Self::Static(_, target) => is_http(target.uri()),
            Self::Custom(_) => true,
        }
    }

    #[cfg(feature = "socks")]
    fn maybe_socks5(&self) -> bool {
        match self {
            Self::Static(_, target) => {
                matches!(target.uri().scheme_str(), Some("socks5" | "socks5h"))
            }
            Self::Custom(_) => true,
        }
    }
}

type CustomFn = dyn Fn(&Url) -> Option<crate::Result<matcher::Intercept>> + Send + Sync + 'static;

#[derive(Clone)]
struct Custom {
    func: Arc<CustomFn>,
}

impl Custom {
    fn call(&self, uri: &Uri, host: &str) -> crate::Result<Option<matcher::Intercept>> {
        let scheme = uri
            .scheme_str()
            .ok_or_else(|| crate::error::builder("missing destination scheme"))?;
        let origin = match uri.port_u16() {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        };
        let origin = Url::parse(&origin).map_err(crate::error::builder)?;
        (self.func)(&origin).transpose()
    }
}

impl fmt::Debug for Custom {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("_")
    }
}

pub(crate) fn encode_basic_auth(username: &str, password: &str) -> HeaderValue {
    crate::util::basic_auth(username, Some(password))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const TARGET: &str = "http://proxy.example:8080";

    #[test]
    fn explicit_and_custom_share_exclusion_rules() {
        for (list, dest, excluded) in [
            (".internal.example", "http://internal.example/", true),
            ("internal.example", "http://sub.INTERNAL.example./", true),
            ("internal.example", "http://notinternal.example/", false),
            ("192.0.2.4", "http://192.0.2.4/", true),
            ("192.0.2.0/24", "https://192.0.2.4/", true),
            ("2001:db8::/32", "https://[2001:db8::4]/", true),
            ("*", "http://192.0.2.4/", true),
            ("", "http://internal.example/", false),
        ] {
            let dest = dest.parse().unwrap();
            let explicit = Proxy::all(TARGET)
                .unwrap()
                .no_proxy(NoProxy::from_string(list))
                .into_matcher();
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let custom = Proxy::custom(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Some(TARGET)
            })
            .no_proxy(NoProxy::from_string(list))
            .into_matcher();
            for matcher in [explicit, custom] {
                assert_eq!(matcher.intercept(&dest).unwrap().is_none(), excluded);
            }
            assert_eq!(calls.load(Ordering::Relaxed), usize::from(!excluded));
        }
    }

    #[test]
    fn invalid_targets_are_not_no_match() {
        let dest = Uri::from_static("http://origin.example/");
        for target in [
            "http://[",
            "ftp://proxy.example:8080",
            "file://proxy.example/a",
        ] {
            assert!(Proxy::all(target).is_err());
            assert!(Proxy::http(target).is_err());
            assert!(Proxy::https(target).is_err());
            let matcher = Proxy::custom(move |_| Some(target)).into_matcher();
            assert!(matcher.intercept(&dest).is_err());
        }
        let intentional = Proxy::custom(|_| None::<&str>).into_matcher();
        assert!(intentional.intercept(&dest).unwrap().is_none());

        #[cfg(not(feature = "__tls"))]
        assert!(Proxy::all("https://proxy.example/").is_err());
        #[cfg(not(feature = "socks"))]
        assert!(Proxy::all("socks5://proxy.example/").is_err());
    }

    #[test]
    fn custom_observes_only_origin_and_keeps_dynamic_selection() {
        let calls = AtomicUsize::new(0);
        let matcher = Proxy::custom(move |origin| {
            assert_eq!(origin.as_str(), "http://[2001:db8::1]:8080/");
            let endpoint = match calls.fetch_add(1, Ordering::Relaxed) {
                0 => "http://first.example:8080/",
                _ => "http://second.example:8080/",
            };
            Some(Url::parse(endpoint).unwrap())
        })
        .into_matcher();
        let dest = Uri::from_static("http://test:test@[2001:db8::1]:8080/path?q=1");
        for host in ["first.example", "second.example"] {
            let target = matcher.intercept(&dest).unwrap().unwrap();
            assert_eq!(target.uri().host(), Some(host));
        }
    }

    #[test]
    fn static_scheme_rules_and_bare_proxy_authority_are_preserved() {
        let http = Uri::from_static("http://origin.example/");
        let https = Uri::from_static("https://origin.example/");
        let matcher = Proxy::http("proxy.example:8080").unwrap().into_matcher();
        assert_eq!(
            matcher.intercept(&http).unwrap().unwrap().uri(),
            &Uri::from_static("http://proxy.example:8080/")
        );
        assert!(matcher.intercept(&https).unwrap().is_none());
        let matcher = Proxy::https(TARGET).unwrap().into_matcher();
        assert!(matcher.intercept(&http).unwrap().is_none());
        assert!(matcher.intercept(&https).unwrap().is_some());
    }

    #[test]
    fn basic_credentials_preserve_bytes_and_http_last_setter_wins() {
        use base64::{prelude::BASE64_STANDARD, Engine as _};

        let dest = Uri::from_static("http://origin.example/");
        for proxy in [
            Proxy::all("http://url%41:url%25@proxy.example:8080/").unwrap(),
            Proxy::custom(|_| Some("http://url%41:url%25@proxy.example:8080/")),
        ] {
            let auth = |proxy: Proxy| {
                proxy
                    .into_matcher()
                    .intercept(&dest)
                    .unwrap()
                    .unwrap()
                    .http_non_tunnel_basic_auth()
                    .unwrap()
            };
            assert_eq!(auth(proxy.clone()), "Basic dXJsQTp1cmwl");
            for (user, pass) in [("u%41", "p%25%FFé"), ("", ""), ("😃", "密码")] {
                let expected =
                    format!("Basic {}", BASE64_STANDARD.encode(format!("{user}:{pass}")));
                let literal = auth(proxy.clone().basic_auth(user, pass));
                assert_eq!(literal, expected.as_str());
                assert!(literal.is_sensitive());
                let overwritten = auth(
                    proxy
                        .clone()
                        .custom_http_auth(HeaderValue::from_static("old"))
                        .basic_auth(user, pass),
                );
                assert_eq!(overwritten, literal);
                let custom = auth(
                    proxy
                        .clone()
                        .basic_auth(user, pass)
                        .custom_http_auth(HeaderValue::from_static("custom")),
                );
                assert_eq!(custom, "custom");
                assert!(custom.is_sensitive());
            }
        }
    }

    #[test]
    fn debug_has_endpoint_but_never_proxy_credentials() {
        let proxy = Proxy::all(
            "http://url-secret-user:url-secret-pass@proxy.example:8080/private?secret=1",
        )
        .unwrap()
        .basic_auth("setter-secret-user", "setter-secret-pass");
        let debug = format!("{proxy:?}");
        assert!(debug.contains("proxy.example:8080"), "{debug}");
        assert!(debug.contains("All"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");
    }

    #[test]
    fn custom_headers_replace_and_are_shared_across_matches() {
        let bare = Proxy::custom(|_| Some(TARGET));
        assert!(!bare.clone().into_matcher().maybe_has_http_custom_headers());
        let mut old = HeaderMap::new();
        old.insert("x-old", HeaderValue::from_static("old"));
        let mut new = HeaderMap::new();
        new.append("x-new", HeaderValue::from_static("first"));
        new.append("x-new", HeaderValue::from_static("second"));
        let matcher = bare.headers(old).headers(new.clone()).into_matcher();
        assert!(matcher.maybe_has_http_custom_headers());
        let dest = Uri::from_static("http://origin.example/");
        let a = matcher.intercept(&dest).unwrap().unwrap();
        let b = matcher.intercept(&dest).unwrap().unwrap();
        let a = a.http_non_tunnel_custom_headers().unwrap();
        let b = b.http_non_tunnel_custom_headers().unwrap();
        assert!(std::ptr::eq(a, b));
        assert_eq!(a, &new);
    }

    #[cfg(feature = "socks")]
    #[test]
    fn socks5_basic_auth_preserves_raw_str_and_url_defaults() {
        let dest = Uri::from_static("http://origin.example/");
        for proxy in [
            Proxy::all("socks5://url%41:p%25@proxy.example/").unwrap(),
            Proxy::custom(|_| Some("socks5://url%41:p%25@proxy.example/")),
        ] {
            let incoming = proxy
                .clone()
                .into_matcher()
                .intercept(&dest)
                .unwrap()
                .unwrap();
            assert_eq!(incoming.uri().port_u16(), Some(1080));
            assert_eq!(incoming.raw_auth(), Some(("urlA", "p%")));
            let supplied = proxy
                .basic_auth("u%41", "pä%FF")
                .custom_http_auth(HeaderValue::from_static("http only"))
                .into_matcher()
                .intercept(&dest)
                .unwrap()
                .unwrap();
            assert_eq!(supplied.raw_auth(), Some(("u%41", "pä%FF")));
            assert!(supplied.http_non_tunnel_basic_auth().is_none());
        }
    }

    #[tokio::test]
    async fn normal_direct_and_proxy_requests_use_the_selected_endpoint() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        async fn respond(listener: TcpListener, body: &str) -> String {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                assert!(head.len() < 4_096);
                head.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            String::from_utf8(head).unwrap()
        }

        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct = origin.local_addr().unwrap();
        let direct_url = format!("http://{direct}/direct");
        // Reserve a disposable endpoint so an incorrect direct connection
        // cannot reach another service.
        let proxied_origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_destination = format!(
            "http://{}/through-proxy",
            proxied_origin.local_addr().unwrap()
        );
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = Url::parse(&format!("http://{}", proxy.local_addr().unwrap())).unwrap();
        let mut proxy_headers = HeaderMap::new();
        proxy_headers.insert("x-proxy-only", HeaderValue::from_static("yes"));
        let client = crate::Client::builder()
            .no_proxy()
            .proxy(
                Proxy::custom(move |origin| {
                    (origin.port() != Some(direct.port())).then(|| proxy_url.clone())
                })
                .basic_auth("", "")
                .headers(proxy_headers),
            )
            .build()
            .unwrap();
        let requests = async {
            assert_eq!(
                client
                    .get(direct_url)
                    .send()
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap()
                    .as_ref(),
                b"direct"
            );
            assert_eq!(
                client
                    .get(&proxy_destination)
                    .send()
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap()
                    .as_ref(),
                b"proxy"
            );
        };

        let (direct_head, proxy_head, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(respond(origin, "direct"), respond(proxy, "proxy"), requests)
        })
        .await
        .unwrap();
        drop(proxied_origin);
        let direct_head = direct_head.to_ascii_lowercase();
        assert!(direct_head.starts_with("get /direct http/1.1\r\n"));
        assert!(!direct_head.contains("proxy-authorization"));
        assert!(!direct_head.contains("x-proxy-only"));
        assert!(proxy_head.starts_with(&format!("GET {proxy_destination} HTTP/1.1\r\n")));
        assert!(proxy_head.contains("proxy-authorization: Basic Og==\r\n"));
        assert!(proxy_head.contains("x-proxy-only: yes\r\n"));
    }

    #[cfg(feature = "socks")]
    #[tokio::test]
    async fn custom_socks5_handshake_uses_configured_raw_credentials() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst = origin.local_addr().unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("socks5h://{}", proxy.local_addr().unwrap());
        let client = crate::Client::builder()
            .no_proxy()
            .proxy(Proxy::custom(move |_| Some(target.clone())).basic_auth("u%41", "pä%FF"))
            .build()
            .unwrap();
        let server = async {
            let (mut stream, _) = proxy.accept().await.unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 5);
            let n = stream.read_u8().await.unwrap() as usize;
            let mut methods = vec![0; n];
            stream.read_exact(&mut methods).await.unwrap();
            assert!(methods.contains(&2));
            stream.write_all(b"\x05\x02").await.unwrap();

            assert_eq!(stream.read_u8().await.unwrap(), 1);
            let user_len = stream.read_u8().await.unwrap() as usize;
            let mut user = vec![0; user_len];
            stream.read_exact(&mut user).await.unwrap();
            let pass_len = stream.read_u8().await.unwrap() as usize;
            let mut pass = vec![0; pass_len];
            stream.read_exact(&mut pass).await.unwrap();
            assert_eq!(user, b"u%41");
            assert_eq!(pass, "pä%FF".as_bytes());
            stream.write_all(b"\x01\x00").await.unwrap();

            let mut connect = [0; 10];
            stream.read_exact(&mut connect).await.unwrap();
            assert_eq!(&connect[..8], b"\x05\x01\x00\x01\x7f\x00\x00\x01");
            assert_eq!(connect[8..], dst.port().to_be_bytes());
            stream
                .write_all(b"\x05\x00\x00\x01\x7f\x00\x00\x01\x00\x00")
                .await
                .unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                assert!(head.len() < 4_096);
                head.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            assert!(!head.contains("proxy-authorization"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };
        let request = async {
            let res = client.get(format!("http://{dst}/")).send().await.unwrap();
            assert_eq!(res.status(), crate::StatusCode::OK);
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, request)
        })
        .await
        .unwrap();
        drop(origin);
    }
}
