//! Shared live catalog registry for deferred optional stdio clients.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;

use crate::rmcp_client::CatalogRefresh;
use crate::rmcp_client::CatalogUse;
use crate::rmcp_client::McpCatalogGap;
use crate::rmcp_client::NegotiatedCatalog;
use crate::runtime::McpRuntimeContext;
use codex_async_utils::CurrentValue;
use codex_config::McpServerConfig;
use codex_rmcp_client::RmcpClient;
use rmcp::model::ElicitationCapability;
use tokio_util::sync::CancellationToken;

/// Configuration identity for optional local stdio deferral. An explicit cwd
/// is already in the transport config; only a missing cwd uses the fallback.
#[derive(PartialEq)]
pub(crate) struct DeferredCatalogKey {
    server_name: String,
    config: McpServerConfig,
    fallback_cwd: Option<PathBuf>,
    elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
}

/// A registry entry indexes the live negotiated catalog; it never owns a
/// transport, a catalog payload, or even the config key after the owner exits.
pub(crate) struct LiveDeferredCatalog {
    pub(crate) key: DeferredCatalogKey,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) client: Weak<RmcpClient>,
    pub(crate) catalog: Arc<CurrentValue<Arc<NegotiatedCatalog>>>,
    pub(crate) refresh: Arc<CatalogRefresh>,
    pub(crate) transport_closed: OnceLock<()>,
}

impl LiveDeferredCatalog {
    async fn is_healthy(&self) -> bool {
        if self.cancel_token.is_cancelled() || self.transport_closed.get().is_some() {
            return false;
        }
        let Some(client) = self.client.upgrade() else {
            return false;
        };
        if !client.is_healthy().await {
            self.transport_closed.get_or_init(|| ());
            return false;
        }
        !self.cancel_token.is_cancelled() && self.transport_closed.get().is_none()
    }

    fn state(&self) -> Result<Arc<NegotiatedCatalog>, McpCatalogGap> {
        let Some(_client) = self.client.upgrade() else {
            return Err(McpCatalogGap::Unavailable);
        };
        let catalog = self.refresh.observe(CatalogUse::Listing, &self.catalog);
        if self.cancel_token.is_cancelled() || self.transport_closed.get().is_some() {
            return Err(McpCatalogGap::Unavailable);
        }
        catalog
    }

    async fn settle(&self, purpose: CatalogUse) {
        self.refresh.settled(purpose, purpose.borrowed_limit(), &self.cancel_token).await;
    }

    pub(crate) fn register(self: &Arc<Self>) {
        let mut catalogs = deferred_catalogs();
        if self.cancel_token.is_cancelled() {
            return;
        }
        catalogs.retain(|entry| {
            entry.upgrade().is_some_and(|entry| {
                !entry.cancel_token.is_cancelled()
                    && entry.key != self.key
            })
        });
        if catalogs.len() == MAX_DEFERRED_CATALOG_ENTRIES {
            catalogs.pop_front();
        }
        catalogs.push_back(Arc::downgrade(self));
    }
}

const MAX_DEFERRED_CATALOG_ENTRIES: usize = 128;
static DEFERRED_CATALOGS: std::sync::LazyLock<StdMutex<VecDeque<Weak<LiveDeferredCatalog>>>> =
    std::sync::LazyLock::new(Default::default);

fn deferred_catalogs() -> std::sync::MutexGuard<'static, VecDeque<Weak<LiveDeferredCatalog>>> {
    DEFERRED_CATALOGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a deferred client may still advertise in place of its own discovery.
#[derive(Clone, Copy)]
pub(crate) enum DeferredCatalogState<'a> {
    Current(&'a NegotiatedCatalog),
    /// The donor is reading its list again. Only its initialize-time metadata holds.
    Refreshing(&'a NegotiatedCatalog),
    /// Nothing to borrow any more: the client needs its own connection.
    Retired,
}

pub(crate) struct BorrowedDeferredCatalog {
    snapshot: Arc<NegotiatedCatalog>,
    donor: Weak<LiveDeferredCatalog>,
}

impl BorrowedDeferredCatalog {
    pub(crate) async fn donor_is_healthy(&self) -> bool {
        match self.donor.upgrade() {
            Some(donor) => donor.is_healthy().await,
            None => false,
        }
    }

    pub(crate) async fn settle(&self, purpose: CatalogUse) {
        if let Some(donor) = self.donor.upgrade() {
            donor.settle(purpose).await;
        }
    }

    pub(crate) fn state(&self) -> DeferredCatalogState<'_> {
        match self.donor.upgrade().map(|donor| donor.state()) {
            Some(Ok(current)) if Arc::ptr_eq(&self.snapshot, &current) => {
                DeferredCatalogState::Current(&self.snapshot)
            }
            Some(Err(McpCatalogGap::Refreshing)) => DeferredCatalogState::Refreshing(&self.snapshot),
            _ => DeferredCatalogState::Retired,
        }
    }
}

pub(super) async fn find_deferred_catalog(
    key: &DeferredCatalogKey,
) -> Option<Arc<BorrowedDeferredCatalog>> {
    let entry = {
        let mut catalogs = deferred_catalogs();
        let mut matched = None;
        catalogs.retain(|entry| {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            if entry.cancel_token.is_cancelled() {
                return false;
            }
            if &entry.key == key {
                matched = Some(entry);
            }
            true
        });
        matched
    }?;
    if !entry.is_healthy().await {
        return None;
    }
    entry.settle(CatalogUse::Listing).await;
    Some(Arc::new(BorrowedDeferredCatalog {
        snapshot: entry.state().ok()?,
        donor: Arc::downgrade(&entry),
    }))
}

pub(super) fn deferred_catalog_key(
    server_name: &str,
    server: &McpServerConfig,
    runtime_context: &McpRuntimeContext,
    elicitation_capability: &ElicitationCapability,
    supports_openai_form_elicitation: bool,
) -> DeferredCatalogKey {
    DeferredCatalogKey {
        server_name: server_name.to_owned(),
        config: server.clone(),
        fallback_cwd: server
            .cwd
            .is_none()
            .then(|| runtime_context.local_fallback_cwd()),
        elicitation_capability: elicitation_capability.clone(),
        supports_openai_form_elicitation,
    }
}
