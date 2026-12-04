//! HTTP Cookies

use crate::header::{HeaderValue, SET_COOKIE};
use bytes::Bytes;
use std::convert::TryInto;
use std::fmt;
use std::sync::RwLock;
use std::time::SystemTime;

/// Actions for a persistent cookie store providing session support.
pub trait CookieStore: Send + Sync {
    /// Store a set of Set-Cookie header values received from `url`
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &url::Url);
    /// Get any Cookie values in the store for `url`
    fn cookies(&self, url: &url::Url) -> Option<HeaderValue>;
}

/// A single HTTP cookie.
pub struct Cookie<'a>(cookie_crate::Cookie<'a>);

/// A good default `CookieStore` implementation.
///
/// This is the implementation used when simply calling `cookie_store(true)`.
/// This type is exposed to allow creating one and filling it with some
/// existing cookies more easily, before creating a `Client`.
///
/// For more advanced scenarios, such as needing to serialize the store or
/// manipulate it between requests, you may refer to the
/// [reqwest_cookie_store crate](https://crates.io/crates/reqwest_cookie_store).
#[derive(Debug, Default)]
pub struct Jar(RwLock<cookie_store::CookieStore>);

// ===== impl Cookie =====

impl<'a> Cookie<'a> {
    fn parse(value: &'a HeaderValue) -> Result<Cookie<'a>, CookieParseError> {
        std::str::from_utf8(value.as_bytes())
            .map_err(cookie_crate::ParseError::from)
            .and_then(cookie_crate::Cookie::parse)
            .map_err(CookieParseError)
            .map(Cookie)
    }

    /// The name of the cookie.
    pub fn name(&self) -> &str {
        self.0.name()
    }

    /// The value of the cookie.
    pub fn value(&self) -> &str {
        self.0.value()
    }

    /// Returns true if the 'HttpOnly' directive is enabled.
    pub fn http_only(&self) -> bool {
        self.0.http_only().unwrap_or(false)
    }

    /// Returns true if the 'Secure' directive is enabled.
    pub fn secure(&self) -> bool {
        self.0.secure().unwrap_or(false)
    }

    /// Returns true if  'SameSite' directive is 'Lax'.
    pub fn same_site_lax(&self) -> bool {
        self.0.same_site() == Some(cookie_crate::SameSite::Lax)
    }

    /// Returns true if  'SameSite' directive is 'Strict'.
    pub fn same_site_strict(&self) -> bool {
        self.0.same_site() == Some(cookie_crate::SameSite::Strict)
    }

    /// Returns the path directive of the cookie, if set.
    pub fn path(&self) -> Option<&str> {
        self.0.path()
    }

    /// Returns the domain directive of the cookie, if set.
    pub fn domain(&self) -> Option<&str> {
        self.0.domain()
    }

    /// Get the Max-Age information.
    pub fn max_age(&self) -> Option<std::time::Duration> {
        self.0.max_age().map(|d| {
            d.try_into()
                .expect("time::Duration into std::time::Duration")
        })
    }

    /// The cookie expiration time.
    pub fn expires(&self) -> Option<SystemTime> {
        match self.0.expires() {
            Some(cookie_crate::Expiration::DateTime(offset)) => Some(SystemTime::from(offset)),
            None | Some(cookie_crate::Expiration::Session) => None,
        }
    }
}

impl<'a> fmt::Debug for Cookie<'a> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub(crate) fn extract_response_cookie_headers<'a>(
    headers: &'a hyper::HeaderMap,
) -> impl Iterator<Item = &'a HeaderValue> + 'a {
    headers.get_all(SET_COOKIE).iter()
}

pub(crate) fn extract_response_cookies<'a>(
    headers: &'a hyper::HeaderMap,
) -> impl Iterator<Item = Result<Cookie<'a>, CookieParseError>> + 'a {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .map(|value| Cookie::parse(value))
}

/// Error representing a parse failure of a 'Set-Cookie' header.
pub(crate) struct CookieParseError(cookie_crate::ParseError);

impl<'a> fmt::Debug for CookieParseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<'a> fmt::Display for CookieParseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for CookieParseError {}

// ===== impl Jar =====

impl Jar {
    /// Add a cookie to this jar.
    ///
    /// # Example
    ///
    /// ```
    /// use reqwest::{cookie::Jar, Url};
    ///
    /// let cookie = "foo=bar; Domain=yolo.local";
    /// let url = "https://yolo.local".parse::<Url>().unwrap();
    ///
    /// let jar = Jar::default();
    /// jar.add_cookie_str(cookie, &url);
    ///
    /// // and now add to a `ClientBuilder`?
    /// ```
    pub fn add_cookie_str(&self, cookie: &str, url: &url::Url) {
        let cookies = cookie_crate::Cookie::parse(cookie)
            .ok()
            .map(|c| c.into_owned())
            .into_iter();
        self.0.write().unwrap().store_response_cookies(cookies, url);
    }
}

impl CookieStore for Jar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &url::Url) {
        let cookies: Vec<_> = cookie_headers
            .filter_map(|value| {
                Cookie::parse(value)
                    .ok()
                    .map(|cookie| cookie.0.into_owned())
            })
            .collect();

        if !cookies.is_empty() {
            self.0
                .write()
                .unwrap()
                .store_response_cookies(cookies.into_iter(), url);
        }
    }

    fn cookies(&self, url: &url::Url) -> Option<HeaderValue> {
        let mut header = String::new();
        for (name, value) in self.0.read().unwrap().get_request_values(url) {
            if !header.is_empty() {
                header.push_str("; ");
            }
            header.push_str(name);
            header.push('=');
            header.push_str(value);
        }

        if header.is_empty() {
            return None;
        }

        let mut header = HeaderValue::from_maybe_shared(Bytes::from(header)).ok()?;
        header.set_sensitive(true);
        Some(header)
    }
}

pub(crate) mod service {
    use crate::cookie;
    use http::{Request, Response};
    use pin_project_lite::pin_project;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::ready;
    use std::task::Context;
    use std::task::Poll;
    use tower::Service;
    use url::Url;

    /// A [`Service`] that adds cookie support to a lower-level [`Service`].
    #[derive(Clone)]
    pub struct CookieService<S> {
        inner: S,
        cookie_store: Option<Arc<dyn cookie::CookieStore>>,
    }

    impl<S> CookieService<S> {
        /// Create a new [`CookieService`].
        pub fn new(inner: S, cookie_store: Option<Arc<dyn cookie::CookieStore>>) -> Self {
            Self {
                inner,
                cookie_store,
            }
        }
    }

    impl<ReqBody, ResBody, S> Service<Request<ReqBody>> for CookieService<S>
    where
        S: Service<Request<ReqBody>, Response = Response<ResBody>>,
    {
        type Response = Response<ResBody>;
        type Error = S::Error;
        type Future = ResponseFuture<S, ReqBody>;

        #[inline]
        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, mut req: Request<ReqBody>) -> Self::Future {
            let cookies = self.cookie_store.as_ref().map(|store| {
                let url = Url::parse(&req.uri().to_string()).expect("invalid URL");
                if !req.headers().contains_key(crate::header::COOKIE) {
                    crate::util::add_cookie_header(req.headers_mut(), &**store, &url);
                }
                (Arc::clone(store), url)
            });

            ResponseFuture {
                future: self.inner.call(req),
                cookies,
            }
        }
    }

    pin_project! {
        #[allow(missing_debug_implementations)]
        #[derive(Clone)]
        /// A [`Future`] that adds cookie support to a lower-level [`Future`].
        pub struct ResponseFuture<S, B>
        where
            S: Service<Request<B>>,
        {
            #[pin]
            future: S::Future,
            cookies: Option<(Arc<dyn cookie::CookieStore>, Url)>,
        }
    }

    impl<S, ReqBody, ResBody> Future for ResponseFuture<S, ReqBody>
    where
        S: Service<Request<ReqBody>, Response = Response<ResBody>>,
    {
        type Output = Result<Response<ResBody>, S::Error>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.project();
            let res = ready!(this.future.poll(cx)?);

            if let Some((cookie_store, url)) = this.cookies.as_ref() {
                let mut cookies = cookie::extract_response_cookie_headers(res.headers()).peekable();
                if cookies.peek().is_some() {
                    cookie_store.set_cookies(&mut cookies, url);
                }
            }
            Poll::Ready(Ok(res))
        }
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use http::{header, Request, Response};
    use std::future::{ready, Ready};
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use tower::{service_fn, Service, ServiceExt};

    #[test]
    fn audit_cookie_wire_values_and_lock_boundary() {
        let jar = Jar::default();
        let url = "https://example.test/".parse().unwrap();
        assert!(jar.cookies(&url).is_none());
        let input = [
            HeaderValue::from_static("fixture=example-cookie"),
            HeaderValue::from_static("empty="),
            HeaderValue::from_static("not-a-cookie"),
        ];
        jar.set_cookies(
            &mut input.iter().inspect(|_| {
                assert!(
                    jar.0.try_read().is_ok(),
                    "input polled under the write lock"
                );
            }),
            &url,
        );
        let store = jar.0.read().unwrap();
        let expected = store
            .get_request_values(&url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        drop(store);
        let header = jar.cookies(&url).unwrap();
        assert_eq!(header.as_bytes(), expected.as_bytes());
        assert_eq!(expected.split("; ").count(), 2);
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("example-cookie"));
    }

    #[tokio::test]
    async fn audit_disabled_cookie_middleware_preserves_readied_nonclone_service() {
        struct Stateful(u8);

        impl Service<Request<()>> for Stateful {
            type Response = Response<u8>;
            type Error = std::convert::Infallible;
            type Future = Ready<Result<Self::Response, Self::Error>>;

            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                self.0 += 1;
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _: Request<()>) -> Self::Future {
                self.0 += 1;
                ready(Ok(Response::new(self.0)))
            }
        }

        let mut service = service::CookieService::new(Stateful(0), None);
        for value in [2, 4] {
            let res = service
                .ready()
                .await
                .unwrap()
                .call(Request::new(()))
                .await
                .unwrap();
            assert_eq!(*res.body(), value);
        }
    }

    #[tokio::test]
    async fn audit_explicit_cookie_does_not_disable_response_store() {
        let jar = Arc::new(Jar::default());
        let inner = service_fn(|req: Request<()>| {
            assert_eq!(req.headers()[header::COOKIE], "manual=1");
            ready(Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .header(header::SET_COOKIE, "response=2")
                    .body(())
                    .unwrap(),
            ))
        });
        service::CookieService::new(inner, Some(jar.clone()))
            .oneshot(
                Request::builder()
                    .uri("https://example.test/")
                    .header(header::COOKIE, "manual=1")
                    .body(())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            jar.cookies(&"https://example.test/".parse().unwrap())
                .unwrap(),
            "response=2"
        );
    }
}
