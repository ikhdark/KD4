//! Nonblocking, request-scoped WebSocket hints. Discovery and publication still
//! belong to the manager's ordinary refresh transaction.

use super::CatalogScope;
use super::ModelState;
use super::OpenAiModelsManager;
use codex_http_client::HttpClientFactory;
use codex_protocol::openai_models::ModelCatalogHint;
use codex_protocol::openai_models::ModelInfo;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum RefreshReason<'a> {
    Deadline(Duration),
    Hint(&'a HintBatch),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Hint {
    pub(super) slug: Option<String>,
    pub(super) etag: String,
}

impl Hint {
    pub(super) fn needs_refresh(&self, state: &ModelState) -> bool {
        let cached = match &self.slug {
            None => state.etag.as_ref(),
            Some(slug) => {
                let Some(row) = state.remote_models.iter().find(|row| row.slug == *slug) else {
                    return false;
                };
                row.model_etag.as_ref()
            }
        };
        cached != Some(&self.etag) && state.checked_hints.get(&self.slug) != Some(&self.etag)
    }
}

/// A single catalog request covers all validators seen before it starts.
/// Keep distinct values until the gate can compare them to the current
/// cache: a duplicate of an in-flight hint must not displace a newer one.
#[derive(Debug)]
pub(super) struct HintBatch {
    pub(super) scope: CatalogScope,
    pub(super) hints: Vec<Hint>,
}

pub struct CatalogHintTarget {
    manager: Arc<OpenAiModelsManager>,
    scope: CatalogScope,
    slug: String,
    http: HttpClientFactory,
}

#[derive(Debug, Default)]
pub(super) struct HintQueue {
    worker: Option<tokio::task::JoinHandle<()>>,
    pending: Option<(HintBatch, HttpClientFactory)>,
}

impl OpenAiModelsManager {
    pub fn hint_target(
        self: &Arc<Self>,
        model: &ModelInfo,
        http: HttpClientFactory,
    ) -> Option<CatalogHintTarget> {
        Some(CatalogHintTarget {
            manager: Arc::clone(self),
            scope: CatalogScope {
                identity: model.catalog_identity.clone()?,
                generation: model.catalog_generation,
            },
            slug: model.slug.clone(),
            http,
        })
    }

    // One worker and one coalesced follow-up per manager.
    async fn drain_hints(self: Arc<Self>) {
        loop {
            let (hint, http) = {
                let mut queue = self
                    .hints
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(next) = queue.pending.take() else {
                    queue.worker = None;
                    return;
                };
                next
            };
            if let Err(error) = self
                .refresh_catalog(&http, RefreshReason::Hint(&hint))
                .await
            {
                tracing::warn!(%error, "model catalog hint revalidation failed");
            }
        }
    }
}

impl CatalogHintTarget {
    pub fn observe(&self, hint: ModelCatalogHint) {
        let (catalog, model) = match hint {
            ModelCatalogHint::Catalog(tag) => (Some(tag), None),
            ModelCatalogHint::Model(tag) => (None, Some(tag)),
            ModelCatalogHint::Both { catalog, model } => (Some(catalog), Some(model)),
        };
        let state = self.manager.state.try_read().ok();
        if state.as_ref().is_some_and(|s| !s.is_in_scope(&self.scope)) {
            return;
        }
        let mut hints = [catalog.map(|etag| (None, etag)), model.map(|etag| (Some(self.slug.clone()), etag))]
            .into_iter().flatten()
            .map(|(slug, etag)| Hint { slug, etag })
            .filter(|hint| state.as_ref().is_none_or(|s| hint.needs_refresh(s)))
            .peekable();
        if hints.peek().is_none() {
            return;
        }
        let mut queue = self
            .manager
            .hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((pending, _)) = &queue.pending {
            if pending.scope.generation > self.scope.generation {
                return;
            }
            if pending.scope != self.scope {
                queue.pending = None;
            }
        }
        let (batch, _) = queue.pending.get_or_insert_with(|| (
            HintBatch { scope: self.scope.clone(), hints: Vec::new() },
            self.http.clone(),
        ));
        for hint in hints {
            // Only two values can suppress a refresh: the cached tag and
            // the last checked mismatch. Three distinct observations prove
            // at least one mismatch even if both change under the gate.
            if batch.hints.contains(&hint) {
                continue;
            }
            let mut same_key = batch.hints.iter().enumerate()
                .filter(|(_, other)| other.slug == hint.slug);
            if let Some((oldest, _)) = same_key.next()
                && same_key.nth(1).is_some()
            {
                batch.hints.remove(oldest);
            }
            batch.hints.push(hint);
        }
        // A cancelled or unwound task must not permanently suppress future hints.
        if queue.worker.as_ref().is_none_or(|task| task.is_finished()) {
            queue.worker = Some(tokio::spawn(Arc::clone(&self.manager).drain_hints()));
        }
    }
}
