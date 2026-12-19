#![cfg(feature = "http3")]

pub(crate) mod connect;
pub(crate) mod dns;
mod pool;

pub(crate) use pool::RequestRejected;

use crate::async_impl::body::ResponseBody;
use crate::async_impl::h3_client::pool::{Acquire, Key, Pool, PoolClient};
use crate::error::{BoxError, Error};
use crate::proxy::Matcher as ProxyMatcher;
use crate::{error, Body};
use connect::H3Connector;
use http::{Request, Response};
use http_body::Body as _;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use sync_wrapper::SyncWrapper;
use tower::Service;

#[derive(Clone)]
pub(crate) struct H3Client {
    pool: Pool,
    connector: H3Connector,
    proxies: Arc<Vec<ProxyMatcher>>,
    connect_budget: Option<Arc<tokio::sync::Semaphore>>,
}

#[derive(Clone, Copy)]
pub(crate) struct H3PeerAddr(pub(crate) SocketAddr);

impl H3Client {
    pub fn new(
        connector: H3Connector,
        pool_timeout: Option<Duration>,
        reuse: bool,
        proxies: Arc<Vec<ProxyMatcher>>,
        max_idle_origins: usize,
        connect_budget: Option<Arc<tokio::sync::Semaphore>>,
    ) -> Self {
        H3Client {
            pool: Pool::new(pool_timeout, reuse, max_idle_origins),
            connector,
            proxies,
            connect_budget,
        }
    }

    async fn get_pooled_client(
        &mut self,
        key: &Key,
        dest: &http::Uri,
    ) -> Result<PoolClient, BoxError> {
        if let Some(timeout) = self.connector.connect_timeout().filter(|_| self.connect_budget.is_some()) {
            return tokio::time::timeout(timeout, self.acquire_client(key, dest))
                .await
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::TimedOut, err))?;
        }
        self.acquire_client(key, dest).await
    }

    async fn acquire_client(
        &mut self,
        key: &Key,
        dest: &http::Uri,
    ) -> Result<PoolClient, BoxError> {
        loop {
            match self.pool.acquire(key) {
                Acquire::Ready(client) => return Ok(client),
                Acquire::Wait(mut waiter) => {
                    if let Ok(status) = waiter.wait_for(Option::is_some).await {
                        if let Some(Err(err)) = &*status {
                            return Err(err.clone().into());
                        }
                    }
                    // Success means a pool entry was inserted. If the leader
                    // disappeared, re-enter acquisition instead of failing.
                }
                Acquire::Connect(lock) => {
                    let _permit = match &self.connect_budget {
                        Some(budget) => Some(budget.acquire().await?),
                        None => None,
                    };
                    match self.connector.connect(dest.clone(), self.connect_budget.as_deref()).await {
                        Ok(connection) => return Ok(self.pool.connected(lock, connection)),
                        Err(err) => {
                            return Err(match lock {
                                Some(lock) => {
                                    let err = pool::SharedConnectError::from(err);
                                    lock.fail(err.clone());
                                    err.into()
                                }
                                None => err,
                            });
                        }
                    }
                }
            }
        }
    }

    async fn send_request(mut self, req: Request<Body>) -> Result<Response<ResponseBody>, Error> {
        let key = pool::extract_domain(req.uri())?;
        let dest = pool::domain_as_uri(key.clone());
        // Apply the same proxy origin matching as the TCP path, before even
        // consulting the pool. Currently no configured proxy can carry H3.
        let proxy_dest = if key.0.as_str() == "h3" {
            pool::domain_as_uri((http::uri::Scheme::HTTPS, key.1.clone()))
        } else {
            dest.clone()
        };
        for proxy in self.proxies.iter() {
            if proxy.intercept(&proxy_dest)?.is_some() {
                return Err(error::request(
                    "HTTP/3 through a configured proxy is not supported",
                ));
            }
        }

        let (head, body) = req.into_parts();
        let method = head.method.clone();
        let mut headers = Request::from_parts(head, ());
        if let Some(size) = body.size_hint().exact().filter(|&size| size > 0) {
            headers
                .headers_mut()
                .insert(http::header::CONTENT_LENGTH, size.into());
        }

        let mut connection = self
            .get_pooled_client(&key, &dest)
            .await
            .map_err(error::request)?;
        let stream = match connection.open(headers.clone()).await {
            Ok(stream) => stream,
            Err(h3::error::StreamError::RemoteClosing) => {
                // h3 0.0.8 checks RemoteClosing before it opens a stream.
                // Never repeat an attempt if headers might have reached a peer.
                self.pool.discard(&key, &connection);
                connection = self
                    .get_pooled_client(&key, &dest)
                    .await
                    .map_err(error::request)?;
                connection
                    .open(headers)
                    .await
                    .map_err(pool::request_stream_error)
                    .map_err(error::request)?
            }
            Err(err) => return Err(error::request(pool::request_stream_error(err))),
        };
        connection
            .exchange(stream, method, body)
            .await
            .map_err(error::request)
    }

    pub fn request(&self, req: Request<Body>) -> H3ResponseFuture {
        H3ResponseFuture {
            inner: SyncWrapper::new(Box::pin(self.clone().send_request(req))),
        }
    }
}

impl Service<Request<Body>> for H3Client {
    type Response = Response<ResponseBody>;
    type Error = Error;
    type Future = H3ResponseFuture;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        self.request(req)
    }
}

pub(crate) struct H3ResponseFuture {
    inner: SyncWrapper<Pin<Box<dyn Future<Output = Result<Response<ResponseBody>, Error>> + Send>>>,
}

impl Future for H3ResponseFuture {
    type Output = Result<Response<ResponseBody>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.get_mut().as_mut().poll(cx)
    }
}
