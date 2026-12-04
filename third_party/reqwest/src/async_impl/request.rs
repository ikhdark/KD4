use std::convert::TryFrom;
use std::fmt;
use std::future::Future;
use std::time::Duration;

#[cfg(any(feature = "query", feature = "form", feature = "json"))]
use serde::Serialize;
#[cfg(feature = "json")]
use serde_json;

use super::body::Body;
use super::client::{Client, Pending};
#[cfg(feature = "multipart")]
use super::multipart;
use super::response::Response;
use crate::config::{RequestConfig, TotalTimeout};
#[cfg(feature = "multipart")]
use crate::header::CONTENT_LENGTH;
#[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
use crate::header::CONTENT_TYPE;
use crate::header::{HeaderMap, HeaderName, HeaderValue};
use crate::{Method, Url};
use http::{request::Parts, Extensions, Request as HttpRequest, Version};

#[derive(Clone, Copy)]
pub(super) struct RequestDeadline(pub(super) tokio::time::Instant);

/// A request which can be executed with `Client::execute()`.
pub struct Request {
    method: Method,
    url: Url,
    headers: HeaderMap,
    body: Option<Body>,
    version: Version,
    extensions: Extensions,
    #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
    body_headers: BodyHeaders,
}

/// A builder to construct the properties of a `Request`.
///
/// To construct a `RequestBuilder`, refer to the `Client` documentation.
#[must_use = "RequestBuilder does nothing until you 'send' it"]
pub struct RequestBuilder {
    client: Client,
    request: crate::Result<Request>,
}

#[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
#[derive(Clone, Default)]
struct BodyHeaders {
    content_type: Option<AutoHeader>,
    #[cfg(feature = "multipart")]
    content_length: Option<AutoHeader>,
}

#[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
#[derive(Clone)]
struct AutoHeader {
    generated: HeaderValue,
    previous: Vec<HeaderValue>,
}

#[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
impl AutoHeader {
    fn insert(headers: &mut HeaderMap, key: HeaderName, generated: HeaderValue) -> Self {
        let previous = headers.get_all(&key).iter().cloned().collect();
        headers.insert(key, generated.clone());
        Self {
            generated,
            previous,
        }
    }

    fn remove(self, headers: &mut HeaderMap, key: HeaderName) {
        let mut values = headers.get_all(&key).iter();
        // A caller may have replaced the header through Request::headers_mut.
        if !values.next().is_some_and(|value| {
            *value == self.generated && value.is_sensitive() == self.generated.is_sensitive()
        }) {
            return;
        }

        let additional: Vec<_> = values.cloned().collect();
        headers.remove(&key);
        for value in self.previous.into_iter().chain(additional) {
            headers.append(&key, value);
        }
    }
}

impl Request {
    /// Constructs a new request.
    #[inline]
    pub fn new(method: Method, url: Url) -> Self {
        Request {
            method,
            url,
            headers: HeaderMap::new(),
            body: None,
            version: Version::default(),
            extensions: Extensions::new(),
            #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
            body_headers: BodyHeaders::default(),
        }
    }

    /// Get the method.
    #[inline]
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Get a mutable reference to the method.
    #[inline]
    pub fn method_mut(&mut self) -> &mut Method {
        &mut self.method
    }

    /// Get the url.
    #[inline]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Get a mutable reference to the url.
    #[inline]
    pub fn url_mut(&mut self) -> &mut Url {
        &mut self.url
    }

    /// Get the headers.
    #[inline]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Get a mutable reference to the headers.
    #[inline]
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// Get the body.
    #[inline]
    pub fn body(&self) -> Option<&Body> {
        self.body.as_ref()
    }

    /// Get a mutable reference to the body.
    #[inline]
    pub fn body_mut(&mut self) -> &mut Option<Body> {
        &mut self.body
    }

    /// Get the extensions.
    #[inline]
    pub(crate) fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Get a mutable reference to the extensions.
    #[inline]
    pub(crate) fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }

    /// Get the timeout.
    #[inline]
    pub fn timeout(&self) -> Option<&Duration> {
        RequestConfig::<TotalTimeout>::get(&self.extensions)
    }

    /// Get a mutable reference to the timeout.
    #[inline]
    pub fn timeout_mut(&mut self) -> &mut Option<Duration> {
        RequestConfig::<TotalTimeout>::get_mut(&mut self.extensions)
    }

    /// Caps this request and its response body at an absolute deadline.
    #[doc(hidden)]
    pub fn set_deadline(&mut self, deadline: tokio::time::Instant) {
        self.extensions.insert(RequestDeadline(deadline));
    }

    /// Get the http version.
    #[inline]
    pub fn version(&self) -> Version {
        self.version
    }

    /// Get a mutable reference to the http version.
    #[inline]
    pub fn version_mut(&mut self) -> &mut Version {
        &mut self.version
    }

    /// Attempt to clone the request.
    ///
    /// `None` is returned if the request can not be cloned, i.e. if the body is a stream.
    pub fn try_clone(&self) -> Option<Request> {
        let body = match self.body.as_ref() {
            Some(body) => Some(body.try_clone()?),
            None => None,
        };
        let mut req = Request::new(self.method().clone(), self.url().clone());
        *req.headers_mut() = self.headers().clone();
        *req.version_mut() = self.version();
        *req.extensions_mut() = self.extensions().clone();
        #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
        {
            req.body_headers = self.body_headers.clone();
        }
        req.body = body;
        Some(req)
    }

    pub(crate) fn append_header(&mut self, key: HeaderName, value: HeaderValue) {
        #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
        self.clear_auto_body_header(&key);
        self.headers.append(key, value);
    }

    pub(crate) fn replace_headers(&mut self, headers: HeaderMap) {
        #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
        if headers.contains_key(CONTENT_TYPE) {
            self.body_headers.content_type = None;
        }
        #[cfg(feature = "multipart")]
        if headers.contains_key(CONTENT_LENGTH) {
            self.body_headers.content_length = None;
        }
        crate::util::replace_headers(&mut self.headers, headers);
    }

    #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
    fn clear_auto_body_header(&mut self, key: &HeaderName) {
        if *key == CONTENT_TYPE {
            if let Some(header) = self.body_headers.content_type.take() {
                header.remove(&mut self.headers, CONTENT_TYPE);
            }
        }
        #[cfg(feature = "multipart")]
        if *key == CONTENT_LENGTH {
            if let Some(header) = self.body_headers.content_length.take() {
                header.remove(&mut self.headers, CONTENT_LENGTH);
            }
        }
    }

    pub(crate) fn clear_auto_body_headers(&mut self) {
        #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
        self.clear_auto_body_header(&CONTENT_TYPE);
        #[cfg(feature = "multipart")]
        self.clear_auto_body_header(&CONTENT_LENGTH);
    }

    #[cfg(any(feature = "form", feature = "json"))]
    pub(crate) fn set_default_content_type(&mut self, value: HeaderValue) {
        if !self.headers.contains_key(CONTENT_TYPE) {
            self.body_headers.content_type =
                Some(AutoHeader::insert(&mut self.headers, CONTENT_TYPE, value));
        }
    }

    #[cfg(feature = "multipart")]
    pub(crate) fn set_multipart_headers(&mut self, boundary: &str, length: Option<u64>) {
        self.clear_auto_body_headers();
        // Multipart controls its boundary while this body is active. Restore
        // displaced caller metadata if a builder later replaces the body.
        let value = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
            .expect("multipart boundary is header-safe");
        self.body_headers.content_type =
            Some(AutoHeader::insert(&mut self.headers, CONTENT_TYPE, value));

        if let Some(length) = length {
            if !self.headers.contains_key(CONTENT_LENGTH) {
                self.body_headers.content_length = Some(AutoHeader::insert(
                    &mut self.headers,
                    CONTENT_LENGTH,
                    length.into(),
                ));
            }
        }
    }

    pub(super) fn pieces(self) -> (Method, Url, HeaderMap, Option<Body>, Version, Extensions) {
        (
            self.method,
            self.url,
            self.headers,
            self.body,
            self.version,
            self.extensions,
        )
    }
}

impl RequestBuilder {
    pub(super) fn new(client: Client, request: crate::Result<Request>) -> RequestBuilder {
        let mut builder = RequestBuilder { client, request };

        if let Ok(ref mut req) = builder.request {
            match extract_authority(&mut req.url) {
                Ok(Some((username, password))) => return builder.basic_auth(username, password),
                Ok(None) => {}
                Err(err) => builder.request = Err(err),
            }
        }
        builder
    }

    /// Assemble a builder starting from an existing `Client` and a `Request`.
    pub fn from_parts(client: Client, request: Request) -> RequestBuilder {
        RequestBuilder {
            client,
            request: crate::Result::Ok(request),
        }
    }

    /// Add a `Header` to this Request.
    pub fn header<K, V>(self, key: K, value: V) -> RequestBuilder
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.header_with_mode(key, value, false)
    }

    /// Add a `Header` to this Request with ability to define if `header_value` is sensitive.
    fn header_with_mode<K, V>(mut self, key: K, value: V, replace_sensitive: bool) -> RequestBuilder
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match <HeaderName as TryFrom<K>>::try_from(key) {
                Ok(key) => match <HeaderValue as TryFrom<V>>::try_from(value) {
                    Ok(mut value) => {
                        if replace_sensitive {
                            value.set_sensitive(true);
                            req.headers_mut().insert(key, value);
                        } else {
                            req.append_header(key, value);
                        }
                    }
                    Err(e) => error = Some(crate::error::builder(e.into())),
                },
                Err(e) => error = Some(crate::error::builder(e.into())),
            };
        }
        if let Some(err) = error {
            self.request = Err(err);
        }
        self
    }

    /// Add a set of Headers to the existing ones on this Request.
    ///
    /// The headers will be merged in to any already set.
    pub fn headers(mut self, headers: crate::header::HeaderMap) -> RequestBuilder {
        if let Ok(ref mut req) = self.request {
            req.replace_headers(headers);
        }
        self
    }

    /// Enable HTTP basic authentication.
    ///
    /// ```rust
    /// # use reqwest::Error;
    ///
    /// # async fn run() -> Result<(), Error> {
    /// let client = reqwest::Client::new();
    /// let resp = client.delete("http://httpbin.org/delete")
    ///     .basic_auth("admin", Some("good password"))
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn basic_auth<U, P>(self, username: U, password: Option<P>) -> RequestBuilder
    where
        U: fmt::Display,
        P: fmt::Display,
    {
        let header_value = crate::util::basic_auth(username, password);
        self.header_with_mode(crate::header::AUTHORIZATION, header_value, true)
    }

    /// Enable HTTP bearer authentication.
    pub fn bearer_auth<T>(self, token: T) -> RequestBuilder
    where
        T: fmt::Display,
    {
        let header_value = format!("Bearer {token}");
        self.header_with_mode(crate::header::AUTHORIZATION, header_value, true)
    }

    /// Set the request body.
    pub fn body<T: Into<Body>>(mut self, body: T) -> RequestBuilder {
        if let Ok(ref mut req) = self.request {
            req.clear_auto_body_headers();
            *req.body_mut() = Some(body.into());
        }
        self
    }

    /// Enables a request timeout.
    ///
    /// The timeout is applied from when the request starts connecting until the
    /// response body has finished. It affects only this request and overrides
    /// the timeout configured using `ClientBuilder::timeout()`.
    pub fn timeout(mut self, timeout: Duration) -> RequestBuilder {
        if let Ok(ref mut req) = self.request {
            *req.timeout_mut() = Some(timeout);
        }
        self
    }

    /// Sends a multipart/form-data body.
    ///
    /// ```
    /// # use reqwest::Error;
    ///
    /// # async fn run() -> Result<(), Error> {
    /// let client = reqwest::Client::new();
    /// let form = reqwest::multipart::Form::new()
    ///     .text("key3", "value3")
    ///     .text("key4", "value4");
    ///
    ///
    /// let response = client.post("your url")
    ///     .multipart(form)
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Sets the Content-Type for this form's boundary and, if known and not
    /// explicitly provided, the Content-Length.
    #[cfg(feature = "multipart")]
    #[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
    pub fn multipart(mut self, mut multipart: multipart::Form) -> RequestBuilder {
        if let Ok(ref mut req) = self.request {
            let length = multipart.compute_length();
            req.set_multipart_headers(multipart.boundary(), length);
            *req.body_mut() = Some(multipart.stream());
        }
        self
    }

    /// Modify the query string of the URL.
    ///
    /// Modifies the URL of this request, adding the parameters provided.
    /// This method appends and does not overwrite. This means that it can
    /// be called multiple times and that existing query parameters are not
    /// overwritten if the same key is used. The key will simply show up
    /// twice in the query string.
    /// Calling `.query(&[("foo", "a"), ("foo", "b")])` gives `"foo=a&foo=b"`.
    ///
    /// # Note
    /// This method does not support serializing a single key-value
    /// pair. Instead of using `.query(("key", "val"))`, use a sequence, such
    /// as `.query(&[("key", "val")])`. It's also possible to serialize structs
    /// and maps into a key-value pair.
    ///
    /// # Optional
    ///
    /// This requires the optional `query` feature to be enabled.
    ///
    /// # Errors
    /// This method will fail if the object you provide cannot be serialized
    /// into a query string.
    #[cfg(feature = "query")]
    #[cfg_attr(docsrs, doc(cfg(feature = "query")))]
    pub fn query<T: Serialize + ?Sized>(mut self, query: &T) -> RequestBuilder {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            let url = req.url_mut();
            let mut pairs = url.query_pairs_mut();
            let serializer = serde_urlencoded::Serializer::new(&mut pairs);

            if let Err(err) = query.serialize(serializer) {
                error = Some(crate::error::builder(err));
            }
        }
        if let Ok(ref mut req) = self.request {
            if let Some("") = req.url().query() {
                req.url_mut().set_query(None);
            }
        }
        if let Some(err) = error {
            self.request = Err(err);
        }
        self
    }

    /// Set HTTP version
    pub fn version(mut self, version: Version) -> RequestBuilder {
        if let Ok(ref mut req) = self.request {
            req.version = version;
        }
        self
    }

    /// Send a form body.
    ///
    /// Sets the body to the url encoded serialization of the passed value,
    /// and also sets the `Content-Type: application/x-www-form-urlencoded`
    /// header.
    ///
    /// ```rust
    /// # use reqwest::Error;
    /// # use std::collections::HashMap;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// let mut params = HashMap::new();
    /// params.insert("lang", "rust");
    ///
    /// let client = reqwest::Client::new();
    /// let res = client.post("http://httpbin.org")
    ///     .form(&params)
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Optional
    ///
    /// This requires the optional `form` feature to be enabled.
    ///
    /// # Errors
    ///
    /// This method fails if the passed value cannot be serialized into
    /// url encoded format
    #[cfg(feature = "form")]
    #[cfg_attr(docsrs, doc(cfg(feature = "form")))]
    pub fn form<T: Serialize + ?Sized>(mut self, form: &T) -> RequestBuilder {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match serde_urlencoded::to_string(form) {
                Ok(body) => {
                    req.clear_auto_body_headers();
                    req.set_default_content_type(HeaderValue::from_static(
                        "application/x-www-form-urlencoded",
                    ));
                    *req.body_mut() = Some(body.into());
                }
                Err(err) => error = Some(crate::error::builder(err)),
            }
        }
        if let Some(err) = error {
            self.request = Err(err);
        }
        self
    }

    /// Send a JSON body.
    ///
    /// Serializes the value to JSON and sets resulting bytes as the body.
    ///
    /// Sets Content-Type header to application/json unless the header is already set.
    ///
    /// # Optional
    ///
    /// This requires the optional `json` feature enabled.
    ///
    /// # Errors
    ///
    /// Serialization can fail if `T`'s implementation of `Serialize` decides to
    /// fail, or if `T` contains a map with non-string keys.
    #[cfg(feature = "json")]
    #[cfg_attr(docsrs, doc(cfg(feature = "json")))]
    pub fn json<T: Serialize + ?Sized>(mut self, json: &T) -> RequestBuilder {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match serde_json::to_vec(json) {
                Ok(body) => {
                    req.clear_auto_body_headers();
                    req.set_default_content_type(HeaderValue::from_static("application/json"));
                    *req.body_mut() = Some(body.into());
                }
                Err(err) => error = Some(crate::error::builder(err)),
            }
        }
        if let Some(err) = error {
            self.request = Err(err);
        }
        self
    }

    /// Build a `Request`, which can be inspected, modified and executed with
    /// `Client::execute()`.
    pub fn build(self) -> crate::Result<Request> {
        self.request
    }

    /// Build a `Request`, which can be inspected, modified and executed with
    /// `Client::execute()`.
    ///
    /// This is similar to [`RequestBuilder::build()`], but also returns the
    /// embedded `Client`.
    pub fn build_split(self) -> (Client, crate::Result<Request>) {
        (self.client, self.request)
    }

    /// Constructs the Request and sends it to the target URL, returning a
    /// future Response.
    ///
    /// # Errors
    ///
    /// This method fails if there was an error while sending request,
    /// redirect loop was detected or redirect limit was exhausted.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use reqwest::Error;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// let response = reqwest::Client::new()
    ///     .get("https://hyper.rs")
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn send(self) -> impl Future<Output = Result<Response, crate::Error>> {
        match self.request {
            Ok(req) => self.client.execute_request(req),
            Err(err) => Pending::new_err(err),
        }
    }

    /// Attempt to clone the RequestBuilder.
    ///
    /// `None` is returned if the RequestBuilder can not be cloned,
    /// i.e. if the request body is a stream.
    ///
    /// # Examples
    ///
    /// ```
    /// # use reqwest::Error;
    /// #
    /// # fn run() -> Result<(), Error> {
    /// let client = reqwest::Client::new();
    /// let builder = client.post("http://httpbin.org/post")
    ///     .body("from a &str!");
    /// let clone = builder.try_clone();
    /// assert!(clone.is_some());
    /// # Ok(())
    /// # }
    /// ```
    pub fn try_clone(&self) -> Option<RequestBuilder> {
        self.request
            .as_ref()
            .ok()
            .and_then(|req| req.try_clone())
            .map(|req| RequestBuilder {
                client: self.client.clone(),
                request: Ok(req),
            })
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt_request_fields(&mut f.debug_struct("Request"), self).finish()
    }
}

impl fmt::Debug for RequestBuilder {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut builder = f.debug_struct("RequestBuilder");
        match self.request {
            Ok(ref req) => fmt_request_fields(&mut builder, req).finish(),
            Err(ref err) => builder.field("error", err).finish(),
        }
    }
}

fn fmt_request_fields<'a, 'b>(
    f: &'a mut fmt::DebugStruct<'a, 'b>,
    req: &Request,
) -> &'a mut fmt::DebugStruct<'a, 'b> {
    f.field("method", &req.method)
        .field("url", &req.url)
        .field("headers", &req.headers)
}

/// Check the request URL for a "username:password" type authority, and if
/// found, remove it from the URL and return it.
pub(crate) fn extract_authority(url: &mut Url) -> crate::Result<Option<(String, Option<String>)>> {
    use percent_encoding::percent_decode;

    if !url.has_authority() || (url.username().is_empty() && url.password().is_none()) {
        return Ok(None);
    }

    let decode = |value: &str| {
        percent_decode(value.as_bytes())
            .decode_utf8()
            .map(String::from)
            .map_err(crate::error::builder)
    };
    let username = decode(url.username())?;
    let password = url.password().map(decode).transpose()?;
    url.set_username("")
        .expect("has_authority means set_username shouldn't fail");
    url.set_password(None)
        .expect("has_authority means set_password shouldn't fail");
    Ok(Some((username, password)))
}

impl<T> TryFrom<HttpRequest<T>> for Request
where
    T: Into<Body>,
{
    type Error = crate::Error;

    fn try_from(req: HttpRequest<T>) -> crate::Result<Self> {
        let (parts, body) = req.into_parts();
        let Parts {
            method,
            uri,
            headers,
            version,
            extensions,
            ..
        } = parts;
        let url = Url::parse(&uri.to_string()).map_err(crate::error::builder)?;
        Ok(Request {
            method,
            url,
            headers,
            body: Some(body.into()),
            version,
            extensions,
            #[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
            body_headers: BodyHeaders::default(),
        })
    }
}

impl TryFrom<Request> for HttpRequest<Body> {
    type Error = crate::Error;

    fn try_from(req: Request) -> crate::Result<Self> {
        let Request {
            method,
            url,
            headers,
            body,
            version,
            extensions,
            ..
        } = req;

        let mut req = HttpRequest::builder()
            .version(version)
            .method(method)
            .uri(url.as_str())
            .body(body.unwrap_or_else(Body::empty))
            .map_err(crate::error::builder)?;

        *req.headers_mut() = headers;
        *req.extensions_mut() = extensions;
        Ok(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::AUTHORIZATION;

    #[test]
    fn audited_request_auth_replaces_credentials_and_validates_utf8() {
        let client = Client::builder().no_proxy().build().unwrap();
        let request = client
            .get("http://user:pass@localhost/")
            .basic_auth("another", Some("password"))
            .bearer_auth("last")
            .build()
            .unwrap();
        assert_eq!(request.url().username(), "");
        assert!(request.url().password().is_none());
        assert_eq!(request.headers().get_all(AUTHORIZATION).iter().count(), 1);
        assert_eq!(request.headers()[AUTHORIZATION], "Bearer last");
        assert!(request.headers()[AUTHORIZATION].is_sensitive());

        for url in ["http://%FF:pass@localhost/", "http://user:%FF@localhost/"] {
            assert!(client.get(url).build().unwrap_err().is_builder());
        }
        let request = client.get("http://user:p%40ss@localhost/").build().unwrap();
        assert_eq!(request.headers()[AUTHORIZATION], "Basic dXNlcjpwQHNz");
    }

    #[test]
    fn audited_request_clone_keeps_timeout() {
        let client = Client::builder().no_proxy().build().unwrap();
        let timeout = Duration::from_secs(5);
        let original = client
            .get("http://localhost/")
            .timeout(timeout)
            .build()
            .unwrap();
        assert_eq!(original.try_clone().unwrap().timeout(), Some(&timeout));
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn audited_request_replaces_only_generated_multipart_headers() {
        let client = Client::builder().no_proxy().build().unwrap();
        let form = || multipart::Form::new().text("field", "value");
        let second = form();
        let expected = format!("multipart/form-data; boundary={}", second.boundary());
        let request = client
            .post("http://localhost/")
            .multipart(form())
            .multipart(second)
            .build()
            .unwrap();
        assert_eq!(request.headers().get_all(CONTENT_TYPE).iter().count(), 1);
        assert_eq!(request.headers()[CONTENT_TYPE], expected.as_str());
        assert_eq!(request.headers().get_all(CONTENT_LENGTH).iter().count(), 1);

        let unknown = Body::stream(futures_util::stream::empty::<crate::Result<bytes::Bytes>>());
        let request = RequestBuilder::from_parts(client.clone(), request)
            .multipart(multipart::Form::new().part("stream", multipart::Part::stream(unknown)))
            .build()
            .unwrap();
        assert!(!request.headers().contains_key(CONTENT_LENGTH));

        let request = client
            .post("http://localhost/")
            .header(CONTENT_TYPE, "application/custom")
            .multipart(form())
            .header(CONTENT_LENGTH, 3u64)
            .body("new")
            .build()
            .unwrap();
        assert_eq!(request.headers()[CONTENT_TYPE], "application/custom");
        assert_eq!(request.headers()[CONTENT_LENGTH], "3");

        let request = client
            .post("http://localhost/")
            .multipart(form())
            .body("new")
            .build()
            .unwrap();
        assert!(!request.headers().contains_key(CONTENT_TYPE));
        assert!(!request.headers().contains_key(CONTENT_LENGTH));

        let err = client
            .post("not a URL")
            .multipart(form())
            .build()
            .unwrap_err();
        assert!(err.is_builder());
    }
}
