//! Per-pool route reuse, eviction, and coordination of concurrent client builds.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use tokio::time::Instant;

use super::RouteAwareClientPoolError;
use super::RouteAwareRequestError;
use super::before_deadline;
use super::check_deadline;
use super::trace_client_selection;
use crate::BuildRouteAwareHttpClientError;
use crate::ClientRouteClass;
use crate::HttpClientBuilder;
use crate::HttpClientFactory;
use crate::OutboundProxyRoute;
use crate::client::ResolvedHttpClient;
use crate::transport::TransportPreparationPhase;

const MAX_CACHED_ROUTES: usize = 16;

/// Concrete transports are cached only within their effective client settings.
#[derive(Clone)]
pub(crate) struct RouteClientCache {
    settings: Arc<RouteClientSettings>,
    state: Arc<Mutex<CachedRouteClients>>,
}

struct RouteClientSettings {
    factory: HttpClientFactory,
    route_class: ClientRouteClass,
    builder: HttpClientBuilder,
}

#[derive(Debug, Default)]
struct CachedRouteClients {
    clients: HashMap<OutboundProxyRoute, ResolvedHttpClient>,
    recency: VecDeque<OutboundProxyRoute>,
    builds: HashMap<OutboundProxyRoute, Weak<tokio::sync::Mutex<()>>>,
}

impl CachedRouteClients {
    fn get(&mut self, route: &OutboundProxyRoute) -> Option<ResolvedHttpClient> {
        let client = self.clients.get(route)?.clone();
        self.touch(route);
        Some(client)
    }

    fn insert(&mut self, route: OutboundProxyRoute, client: ResolvedHttpClient) {
        if self.clients.contains_key(&route) {
            self.clients.insert(route.clone(), client);
            self.touch(&route);
            return;
        }
        if self.clients.len() >= MAX_CACHED_ROUTES
            && let Some(route_to_evict) = self.recency.pop_front()
        {
            self.clients.remove(&route_to_evict);
        }
        self.clients.insert(route.clone(), client);
        self.recency.push_back(route);
    }

    fn touch(&mut self, route: &OutboundProxyRoute) {
        if let Some(index) = self.recency.iter().position(|cached| cached == route) {
            self.recency.remove(index);
        }
        self.recency.push_back(route.clone());
    }
}

impl RouteClientCache {
    pub(crate) fn new(
        factory: HttpClientFactory,
        route_class: ClientRouteClass,
        builder: HttpClientBuilder,
    ) -> Self {
        Self {
            settings: Arc::new(RouteClientSettings { factory, route_class, builder }),
            state: Arc::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, CachedRouteClients> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn build_concrete(
        &self,
        route: &OutboundProxyRoute,
    ) -> Result<ResolvedHttpClient, BuildRouteAwareHttpClientError> {
        let settings = &self.settings;
        let client = settings.builder.clone().build_for_resolved_route(
            &settings.factory,
            settings.route_class,
            route,
        )?;
        self.state().insert(route.clone(), client.clone());
        Ok(client)
    }

    pub(crate) async fn select(
        &self,
        route: &OutboundProxyRoute,
        deadline: Option<Instant>,
    ) -> Result<ResolvedHttpClient, RouteAwareRequestError> {
        TransportPreparationPhase::ClientPoolSelection
            .start()
            .observe(self.select_inner(route, deadline))
            .await
    }

    async fn select_inner(
        &self,
        route: &OutboundProxyRoute,
        deadline: Option<Instant>,
    ) -> Result<ResolvedHttpClient, RouteAwareRequestError> {
        let started = std::time::Instant::now();
        check_deadline(deadline)?;
        let build_lock = {
            let mut state = self.state();
            if let Some(client) = state.get(route) {
                trace_client_selection(started.elapsed(), true);
                return Ok(client);
            }
            state.builds.retain(|_, lock| lock.strong_count() != 0);
            if let Some(lock) = state.builds.get(route).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                state.builds.insert(route.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let build_guard = before_deadline(deadline, build_lock.lock_owned()).await?;
        check_deadline(deadline)?;
        if let Some(client) = self.state().get(route) {
            trace_client_selection(started.elapsed(), true);
            return Ok(client);
        }

        let cache = self.clone();
        let route = route.clone();
        check_deadline(deadline)?;
        let worker = tokio::task::spawn_blocking(move || -> Result<_, RouteAwareRequestError> {
            // A cancelled waiter must not allow another build before this
            // worker finishes or publishes. A queued worker can skip stale work.
            let _guard = build_guard;
            check_deadline(deadline)?;
            cache.build_concrete(&route).map_err(|error| RouteAwareClientPoolError::Build(error).into())
        });
        let client = before_deadline(deadline, worker)
            .await?
            .map_err(RouteAwareClientPoolError::BuildTask)??;
        trace_client_selection(started.elapsed(), false);
        Ok(client)
    }
}
