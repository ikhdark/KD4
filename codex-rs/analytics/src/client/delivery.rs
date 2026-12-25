//! Sends one reduced batch to its destination.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::CodexAuth;

use crate::dispatch::DispatchEvent;
use crate::dispatch::RepositoryEnricher;
#[cfg(debug_assertions)]
use super::capture;
use super::queue::record_delivery_loss;

const ANALYTICS_EVENTS_TIMEOUT: Duration = Duration::from_secs(10);

struct AnalyticsDispatchGuard { auth_manager: Arc<AuthManager>, epoch: u64 }

impl codex_http_client::RequestDispatchGuard for AnalyticsDispatchGuard {
    fn admit(&self, dispatch: &mut dyn FnMut()) -> Result<(), String> {
        self.auth_manager.with_policy_auth_epoch(self.epoch, dispatch)
            .map_err(|_| "analytics authentication changed before dispatch".into())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum AnalyticsEventsDestination {
    Http {
        url: String,
    },
    #[cfg(debug_assertions)]
    CaptureFile {
        path: std::path::PathBuf,
    },
}

impl AnalyticsEventsDestination {
    pub(super) fn from_base_url(base_url: String) -> Self {
        #[cfg(debug_assertions)]
        if let Some(path) = capture::path_from_env() {
            tracing::warn!(
                target: super::LOG_TARGET, path = %path.display(),
                "analytics event capture enabled; network delivery is disabled"
            );
            return Self::CaptureFile { path };
        }

        let base_url = base_url.trim_end_matches('/');
        Self::Http {
            url: format!("{base_url}/codex/analytics-events/events"),
        }
    }
}

pub(super) async fn send_track_events(
    auth_manager: &Arc<AuthManager>,
    epoch: u64,
    destination: &AnalyticsEventsDestination,
    http_clients: &RouteAwareClientPool,
    enricher: &RepositoryEnricher,
    loss_epoch: &AtomicU64,
    events: Vec<DispatchEvent>,
) {
    let Some(auth) = auth_manager.auth().await else {
        return;
    };
    if auth_manager.policy_auth_snapshot().ok().map(|snapshot| snapshot.0) != Some(epoch) {
        return;
    }

    let (payload, dropped) = enricher.prepare(events).await;
    if dropped {
        record_delivery_loss(loss_epoch);
        tracing::warn!(target: super::LOG_TARGET, "dropping analytics events: enrichment or payload budget exhausted");
    }
    let Some(payload) = payload else { return; };
    // Enrichment can wait on the old epoch; never deliver those bytes using a
    // newer account. The HTTP guard also rechecks at the actual dispatch edge.
    if auth_manager.policy_auth_snapshot().ok().map(|snapshot| snapshot.0) != Some(epoch) {
        return;
    }
    match destination {
        AnalyticsEventsDestination::Http { url } => {
            codex_http_client::with_dispatch_guard(Some(Arc::new(AnalyticsDispatchGuard {
                auth_manager: Arc::clone(auth_manager), epoch,
            })), send_track_events_request(&auth, url, http_clients, payload)).await;
        }
        #[cfg(debug_assertions)]
        AnalyticsEventsDestination::CaptureFile { path } => {
            let auth_manager = Arc::clone(auth_manager);
            capture::run_io(path.clone(), "append", move |path| {
                // Recheck inside the worker; never hold the auth lock over IO.
                if auth_manager.policy_auth_snapshot()?.0 == epoch {
                    capture::append_payload(path, payload)?;
                }
                Ok(())
            }).await;
        }
    }
}

async fn send_track_events_request(
    auth: &CodexAuth,
    url: &str,
    http_clients: &RouteAwareClientPool,
    payload: Vec<u8>,
) {
    let response = http_clients
        .post(url)
        .timeout(ANALYTICS_EVENTS_TIMEOUT)
        .headers(codex_model_provider::auth_provider_from_auth(auth).to_auth_headers())
        .header("Content-Type", "application/json")
        .body(payload)
        .send()
        .await;

    match response {
        Ok(response) if response.status().is_success() => {}
        Ok(response) => {
            let status = response.status();
            tracing::warn!(
                target: super::LOG_TARGET, status = status.as_u16(),
                declared_body_bytes = response.content_length(),
                "events request failed"
            );
        }
        Err(err) => {
            tracing::warn!(target: super::LOG_TARGET, "failed to send events request: {err}");
        }
    }
}
