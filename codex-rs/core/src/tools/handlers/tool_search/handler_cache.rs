use super::ToolSearchHandler;
use codex_tools::ToolSearchInfo;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use tracing::instrument;

const MAX_TOOL_SEARCH_HANDLER_CACHE: usize = 4;

pub(crate) struct ToolSearchHandlerCache {
    state: Mutex<ToolSearchHandlerCacheState>,
}

#[derive(Default)]
struct ToolSearchHandlerCacheState {
    cached: VecDeque<Arc<ToolSearchHandler>>,
    in_flight: HashMap<[u8; 32], Arc<ToolSearchBuildFlight>>,
}

#[derive(Default)]
struct ToolSearchBuildFlight {
    state: Mutex<ToolSearchBuildFlightState>,
    ready: Condvar,
}

#[derive(Default)]
enum ToolSearchBuildFlightState {
    #[default]
    Building,
    Ready(Arc<ToolSearchHandler>),
    Failed,
}

impl ToolSearchHandlerCache {
    #[instrument(target = "codex_core::tools::handlers::tool_search", level = "trace", skip_all, fields(search_info_count = search_infos.len()))]
    pub(crate) fn get_or_build(
        &self,
        search_infos: Vec<ToolSearchInfo>,
        cache_context: serde_json::Value,
    ) -> Arc<ToolSearchHandler> {
        let search_infos: Arc<[ToolSearchInfo]> = search_infos.into();

        // The small LRU stores the authoritative immutable inventory, so an
        // unchanged hit can be recognized without rebuilding its serialized
        // fingerprint. Fingerprinting is reserved for actual misses and the
        // per-key single-flight table.
        if let Some(handler) = self.cached_handler_for_inventory(&search_infos, &cache_context) {
            return handler;
        }

        let mut hasher = Sha256::new();
        hasher.update(tool_search_inventory_fingerprint(&search_infos));
        hasher.update(cache_context.to_string().as_bytes());
        let inventory_fingerprint: [u8; 32] = hasher.finalize().into();

        loop {
            let (flight, build_leader) = {
                let mut state = self.state();
                if let Some(handler) =
                    take_cached_handler(&mut state.cached, &search_infos, &cache_context)
                {
                    tracing::trace!(
                        target: "codex_core::tools::handlers::tool_search",
                        cache_hit = true,
                        cached_inventory_count = state.cached.len(),
                        "tool search handler cache resolved after fingerprinting"
                    );
                    return handler;
                }
                if let Some(flight) = state.in_flight.get(&inventory_fingerprint) {
                    (Arc::clone(flight), false)
                } else {
                    let flight = Arc::new(ToolSearchBuildFlight::default());
                    state
                        .in_flight
                        .insert(inventory_fingerprint, Arc::clone(&flight));
                    (flight, true)
                }
            };

            if !build_leader {
                match flight.wait() {
                    Some(handler)
                        if handler.search_infos.as_ref() == search_infos.as_ref()
                            && handler.cache_context == cache_context =>
                    {
                        return handler;
                    }
                    Some(_) | None => continue,
                }
            }

            let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Arc::new(ToolSearchHandler::new_with_fingerprint(
                    Arc::clone(&search_infos),
                    cache_context.clone(),
                    inventory_fingerprint,
                ))
            }));
            match built {
                Ok(handler) => {
                    let (cached_inventory_count, evicted_inventory_count) = {
                        let mut state = self.state();
                        state.in_flight.remove(&inventory_fingerprint);
                        state.cached.push_back(Arc::clone(&handler));
                        let mut evicted_inventory_count = 0usize;
                        while state.cached.len() > MAX_TOOL_SEARCH_HANDLER_CACHE {
                            state.cached.pop_front();
                            evicted_inventory_count += 1;
                        }
                        (state.cached.len(), evicted_inventory_count)
                    };
                    flight.complete(Arc::clone(&handler));
                    tracing::trace!(
                        target: "codex_core::tools::handlers::tool_search",
                        cache_hit = false,
                        cached_inventory_count,
                        evicted_inventory_count,
                        "tool search handler cache resolved"
                    );
                    return handler;
                }
                Err(payload) => {
                    self.state().in_flight.remove(&inventory_fingerprint);
                    flight.fail();
                    std::panic::resume_unwind(payload);
                }
            }
        }
    }

    fn cached_handler_for_inventory(
        &self,
        search_infos: &[ToolSearchInfo],
        cache_context: &serde_json::Value,
    ) -> Option<Arc<ToolSearchHandler>> {
        let mut state = self.state();
        let handler = take_cached_handler(&mut state.cached, search_infos, cache_context)?;
        tracing::trace!(
            target: "codex_core::tools::handlers::tool_search",
            cache_hit = true,
            cached_inventory_count = state.cached.len(),
            "tool search handler cache resolved"
        );
        Some(handler)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ToolSearchHandlerCacheState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Default for ToolSearchHandlerCache {
    fn default() -> Self {
        Self {
            state: Mutex::new(ToolSearchHandlerCacheState::default()),
        }
    }
}

impl ToolSearchBuildFlight {
    // This waits on an OS thread. Production router construction runs inside
    // spawn_blocking in session::turn; keep future callers off async workers.
    fn wait(&self) -> Option<Arc<ToolSearchHandler>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            match &*state {
                ToolSearchBuildFlightState::Building => {
                    state = self
                        .ready
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                ToolSearchBuildFlightState::Ready(handler) => {
                    return Some(Arc::clone(handler));
                }
                ToolSearchBuildFlightState::Failed => return None,
            }
        }
    }

    fn complete(&self, handler: Arc<ToolSearchHandler>) {
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            ToolSearchBuildFlightState::Ready(handler);
        self.ready.notify_all();
    }

    fn fail(&self) {
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            ToolSearchBuildFlightState::Failed;
        self.ready.notify_all();
    }
}

fn take_cached_handler(
    cached: &mut VecDeque<Arc<ToolSearchHandler>>,
    search_infos: &[ToolSearchInfo],
    cache_context: &serde_json::Value,
) -> Option<Arc<ToolSearchHandler>> {
    let index = cached
        .iter()
        .position(|handler| {
            handler.search_infos.as_ref() == search_infos
                && &handler.cache_context == cache_context
        })?;
    let handler = cached.remove(index)?;
    cached.push_back(Arc::clone(&handler));
    Some(handler)
}

fn tool_search_inventory_fingerprint(search_infos: &[ToolSearchInfo]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for search_info in search_infos {
        update_fingerprint_field(&mut hasher, search_info.entry.search_text.as_bytes());
        if let Some(title) = &search_info.entry.callable_title {
            hasher.update([1]);
            update_fingerprint_field(&mut hasher, title.as_bytes());
        } else {
            hasher.update([0]);
        }
        if let Some(description) = &search_info.entry.operation_description {
            hasher.update([1]);
            update_fingerprint_field(&mut hasher, description.as_bytes());
        } else {
            hasher.update([0]);
        }
        hasher.update(search_info.entry.source_labels.len().to_le_bytes());
        for label in &search_info.entry.source_labels {
            update_fingerprint_field(&mut hasher, label.as_bytes());
        }
        for tool_name in &search_info.entry.tool_names {
            update_fingerprint_field(&mut hasher, tool_name.as_bytes());
        }
        if let Some(source_info) = &search_info.source_info {
            hasher.update([1]);
            update_fingerprint_field(&mut hasher, source_info.name.as_bytes());
            if let Some(description) = &source_info.description {
                hasher.update([1]);
                update_fingerprint_field(&mut hasher, description.as_bytes());
            } else {
                hasher.update([0]);
            }
        } else {
            hasher.update([0]);
        }
        if let Ok(encoded) = serde_json::to_vec(&search_info.entry.output) {
            update_fingerprint_field(&mut hasher, &encoded);
        }
        hasher.update([0xff]);
    }
    hasher.finalize().into()
}

fn update_fingerprint_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}
