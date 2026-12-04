use crate::{
    body::{Body, HttpBody},
    response::Response,
    util::MapIntoResponse,
};
use axum_core::{extract::Request, response::IntoResponse};
use bytes::Bytes;
use http::{
    header::{self, CONTENT_LENGTH},
    HeaderMap, HeaderValue, Method, StatusCode,
};
use pin_project_lite::pin_project;
use std::{
    convert::Infallible,
    fmt,
    future::Future,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tower::{
    util::{BoxCloneSyncService, MapErrLayer, Oneshot},
    ServiceExt,
};
use tower_layer::Layer;
use tower_service::Service;

/// How routes are stored inside a [`Router`](super::Router).
///
/// You normally shouldn't need to care about this type. It's used in
/// [`Router::layer`](super::Router::layer).
pub struct Route<E = Infallible>(BoxCloneSyncService<Request, Response, E>);

impl<E> Route<E> {
    pub(crate) fn new<T>(svc: T) -> Self
    where
        T: Service<Request, Error = E> + Clone + Send + Sync + 'static,
        T::Response: IntoResponse + 'static,
        T::Future: Send + 'static,
    {
        Self(BoxCloneSyncService::new(MapIntoResponse::new(svc)))
    }

    /// Variant of [`Route::call`] that takes ownership of the route to avoid cloning.
    pub(crate) fn call_owned(self, req: Request<Body>) -> RouteFuture<E> {
        let req = req.map(Body::new);
        self.oneshot_inner_owned(req).not_top_level()
    }

    pub(crate) fn oneshot_inner(&mut self, req: Request) -> RouteFuture<E> {
        let method = req.method().clone();
        RouteFuture::new(method, self.0.clone().oneshot(req))
    }

    /// Variant of [`Route::oneshot_inner`] that takes ownership of the route to avoid cloning.
    pub(crate) fn oneshot_inner_owned(self, req: Request) -> RouteFuture<E> {
        let method = req.method().clone();
        RouteFuture::new(method, self.0.oneshot(req))
    }

    pub(crate) fn layer<L, NewError>(self, layer: L) -> Route<NewError>
    where
        L: Layer<Route<E>> + Clone + Send + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<NewError> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
        NewError: 'static,
    {
        let layer = (MapErrLayer::new(Into::into), layer);

        Route::new(layer.layer(self))
    }
}

impl<E> Clone for Route<E> {
    #[track_caller]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E> fmt::Debug for Route<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route").finish()
    }
}

impl<B, E> Service<Request<B>> for Route<E>
where
    B: HttpBody<Data = bytes::Bytes> + Send + 'static,
    B::Error: Into<axum_core::BoxError>,
{
    type Response = Response;
    type Error = E;
    type Future = RouteFuture<E>;

    #[inline]
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    #[inline]
    fn call(&mut self, req: Request<B>) -> Self::Future {
        self.oneshot_inner(req.map(Body::new)).not_top_level()
    }
}

pin_project! {
    /// Response future for [`Route`].
    pub struct RouteFuture<E> {
        #[pin]
        inner: Oneshot<BoxCloneSyncService<Request, Response, E>, Request>,
        method: Method,
        allow_header: Option<Bytes>,
        top_level: bool,
    }
}

impl<E> RouteFuture<E> {
    fn new(
        method: Method,
        inner: Oneshot<BoxCloneSyncService<Request, Response, E>, Request>,
    ) -> Self {
        Self {
            inner,
            method,
            allow_header: None,
            top_level: true,
        }
    }

    pub(crate) fn allow_header(mut self, allow_header: Bytes) -> Self {
        self.allow_header = Some(allow_header);
        self
    }

    pub(crate) fn not_top_level(mut self) -> Self {
        self.top_level = false;
        self
    }
}

impl<E> Future for RouteFuture<E> {
    type Output = Result<Response, E>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let mut res = ready!(this.inner.poll(cx))?;

        if *this.method == Method::CONNECT && res.status().is_success() {
            // From https://httpwg.org/specs/rfc9110.html#CONNECT:
            // > A server MUST NOT send any Transfer-Encoding or
            // > Content-Length header fields in a 2xx (Successful)
            // > response to CONNECT.
            let removed_length = res.headers_mut().remove(CONTENT_LENGTH).is_some();
            let removed_encoding = res.headers_mut().remove(header::TRANSFER_ENCODING).is_some();
            if removed_length || removed_encoding || !res.body().is_end_stream() {
                error!("response to CONNECT with message body or framing headers");
                // Tunnel traffic is carried by the upgraded connection, not
                // by the HTTP response body. An unknown-size body may yield data.
                *res.body_mut() = Body::empty();
            }
        } else if *this.top_level {
            set_allow_header(res.headers_mut(), this.allow_header);

            // make sure to set content-length before removing the body
            set_content_length(res.status(), res.size_hint(), res.headers_mut());

            if *this.method == Method::HEAD {
                *res.body_mut() = Body::empty();
            }
        }

        Poll::Ready(Ok(res))
    }
}

fn set_allow_header(headers: &mut HeaderMap, allow_header: &mut Option<Bytes>) {
    match allow_header.take() {
        Some(allow_header) if !headers.contains_key(header::ALLOW) => {
            headers.insert(
                header::ALLOW,
                HeaderValue::from_maybe_shared(allow_header).expect("invalid `Allow` header"),
            );
        }
        _ => {}
    }
}

fn set_content_length(
    status: StatusCode,
    size_hint: http_body::SizeHint,
    headers: &mut HeaderMap,
) {
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        // A 304 Content-Length describes the selected representation, not this body.
        || status == StatusCode::NOT_MODIFIED
        || headers.contains_key(CONTENT_LENGTH)
        || headers.contains_key(header::TRANSFER_ENCODING)
    {
        return;
    }

    if let Some(size) = size_hint.exact() {
        let header_value = if size == 0 {
            #[allow(clippy::declare_interior_mutable_const)]
            const ZERO: HeaderValue = HeaderValue::from_static("0");

            ZERO
        } else {
            let mut buffer = itoa::Buffer::new();
            HeaderValue::from_str(buffer.format(size)).unwrap()
        };

        headers.insert(CONTENT_LENGTH, header_value);
    }
}

pin_project! {
    /// A [`RouteFuture`] that always yields a [`Response`].
    pub struct InfallibleRouteFuture {
        #[pin]
        future: RouteFuture<Infallible>,
    }
}

impl InfallibleRouteFuture {
    pub(crate) fn new(future: RouteFuture<Infallible>) -> Self {
        Self { future }
    }
}

impl Future for InfallibleRouteFuture {
    type Output = Response;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match ready!(self.project().future.poll(cx)) {
            Ok(response) => Poll::Ready(response),
            Err(err) => match err {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audit_normalizes_response_framing_at_route_boundary() {
        use crate::routing::any;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        for status in [StatusCode::SWITCHING_PROTOCOLS, StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED] {
            let res = any(move || async move { status })
                .oneshot(Request::new(Body::empty()))
                .await
                .unwrap();
            assert_eq!(res.status(), status);
            assert!(!res.headers().contains_key(CONTENT_LENGTH));
        }
        let res = any(|| async { ([(CONTENT_LENGTH, "13")], StatusCode::NOT_MODIFIED) })
            .oneshot(Request::new(Body::empty()))
            .await
            .unwrap();
        assert_eq!(res.headers()[CONTENT_LENGTH], "13");

        for method in [Method::GET, Method::HEAD] {
            let res = any(|| async { "abc" })
                .oneshot(Request::builder().method(&method).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.headers()[CONTENT_LENGTH], "3");
            assert_eq!(res.into_body().collect().await.unwrap().to_bytes().len(),
                if method == Method::HEAD { 0 } else { 3 });
        }
        let res = any(|| async { ([(header::TRANSFER_ENCODING, "chunked")], "abc") })
            .oneshot(Request::new(Body::empty()))
            .await
            .unwrap();
        assert!(!res.headers().contains_key(CONTENT_LENGTH));
        assert_eq!(res.headers()[header::TRANSFER_ENCODING], "chunked");

        for status in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            let res = any(move || async move {
                let body = Body::from_stream(futures_util::stream::once(async {
                    Ok::<_, Infallible>(Bytes::from_static(b"abc"))
                }));
                (status, [(CONTENT_LENGTH, "3"), (header::TRANSFER_ENCODING, "chunked")], body)
            })
            .oneshot(Request::builder().method(Method::CONNECT).body(Body::empty()).unwrap())
            .await
            .unwrap();
            assert_eq!(res.headers().contains_key(CONTENT_LENGTH), !status.is_success());
            assert_eq!(res.headers().contains_key(header::TRANSFER_ENCODING), !status.is_success());
            assert_eq!(res.into_body().collect().await.unwrap().to_bytes().len(),
                if status.is_success() { 0 } else { 3 });
        }

        let res = any(|| async {
            Body::from_stream(futures_util::stream::once(async {
                Ok::<_, Infallible>(Bytes::from_static(b"abc"))
            }))
        })
        .oneshot(Request::builder().method(Method::CONNECT).body(Body::empty()).unwrap())
        .await
        .unwrap();
        assert!(res.into_body().collect().await.unwrap().to_bytes().is_empty());
    }

    #[test]
    fn traits() {
        use crate::test_helpers::*;
        assert_send::<Route<()>>();
    }
}
