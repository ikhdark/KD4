//! Shared live catalog registry for deferred optional stdio clients.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::rmcp_client::NegotiatedCatalog;
use crate::runtime::McpRuntimeContext;
use arc_swap::ArcSwap;
use codex_config::McpServerConfig;
use codex_rmcp_client::RmcpClient;
use rmcp::model::ElicitationCapability;
use tokio_util::sync::CancellationToken;

/// Configuration identity for optional local stdio deferral. An explicit cwd
/// is already in the transport config; only a missing cwd uses the fallback.
#[derive(PartialEq)]
pub(super) struct DeferredCatalogKey {
    server_name: String,
    config: McpServerConfig,
    fallback_cwd: Option<PathBuf>,
    elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
}

pub(crate) struct DeferredCatalogRegistration {
    pub(super) key: DeferredCatalogKey,
    pub(super) invalidation: AtomicU64,
}

impl DeferredCatalogRegistration {
    pub(crate) fn invalidate(&self) {
        self.invalidation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn revision(&self) -> u64 {
        self.invalidation.load(Ordering::Acquire)
    }
}

/// A registry entry indexes the live negotiated catalog; it never owns a
/// transport, a catalog payload, or even the config key after the owner exits.
pub(crate) struct LiveDeferredCatalog {
    pub(crate) registration: Arc<DeferredCatalogRegistration>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) client: Weak<RmcpClient>,
    pub(crate) catalog: Arc<ArcSwap<NegotiatedCatalog>>,
    pub(crate) refreshed_revision: AtomicU64,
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

    fn snapshot(&self) -> Option<Arc<NegotiatedCatalog>> {
        let revision = self.registration.revision();
        if self.cancel_token.is_cancelled()
            || self.transport_closed.get().is_some()
            || self.refreshed_revision.load(Ordering::Acquire) != revision
        {
            return None;
        }
        let _client = self.client.upgrade()?;
        let catalog = self.catalog.load_full();
        (self.registration.revision() == revision
            && !self.cancel_token.is_cancelled()
            && self.transport_closed.get().is_none())
            .then_some(catalog)
    }

    pub(crate) fn register(self: &Arc<Self>) {
        let mut catalogs = deferred_catalogs();
        if self.cancel_token.is_cancelled() {
            return;
        }
        catalogs.retain(|entry| {
            entry.upgrade().is_some_and(|entry| {
                !entry.cancel_token.is_cancelled()
                    && entry.registration.key != self.registration.key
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

    pub(crate) fn current(&self) -> Option<&NegotiatedCatalog> {
        let current = self.donor.upgrade()?.snapshot()?;
        Arc::ptr_eq(&self.snapshot, &current).then_some(self.snapshot.as_ref())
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
            if &entry.registration.key == key {
                matched = Some(entry);
            }
            true
        });
        matched
    }?;
    if !entry.is_healthy().await {
        return None;
    }
    Some(Arc::new(BorrowedDeferredCatalog {
        snapshot: entry.snapshot()?,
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
