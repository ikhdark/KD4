//! Keep the incoming request generation and work permits until a terminal response,
//! an error, or disconnect cleanup retires them. Server-initiated calls use `server_requests`.

use super::ConnectionRequestId;
use super::LOCAL_OPERATION_PREFIX;
use super::OutgoingMessageSender;
use super::RequestContext;
use super::RequestWorkLease;
use codex_app_server_transport::MAX_CONTROL_REQUEST_BYTES;
use codex_protocol::ThreadId;
use codex_protocol::protocol::W3cTraceContext;
use std::sync::Arc;

impl OutgoingMessageSender {
    pub async fn admit_request_work(
        &self,
        context: &mut RequestContext,
        bytes: usize,
        control: bool,
    ) -> bool {
        // Controls have an independent finite envelope: at most 64 global / 8
        // connection owners, each no larger than 64 KiB (4 MiB / 512 KiB).
        // They must never depend on the saturated ordinary byte semaphores.
        if control && bytes > MAX_CONTROL_REQUEST_BYTES {
            return false;
        }
        let bytes = if control { 0 } else { bytes };
        let Ok(bytes) = u32::try_from(bytes) else {
            return false;
        };
        let connections = self.active_connections.lock().await;
        let Some(connection) = connections.get(&context.request_id.connection_id) else {
            return false;
        };
        let (global, local) = if control {
            (&self.outstanding_control, &connection.outstanding_control)
        } else {
            (&self.outstanding, &connection.outstanding)
        };
        let Ok(global) = Arc::clone(global).try_acquire_owned() else {
            return false;
        };
        let Ok(local) = Arc::clone(local).try_acquire_owned() else {
            return false;
        };
        let Ok(global_bytes) = Arc::clone(&self.outstanding_bytes).try_acquire_many_owned(bytes)
        else {
            return false;
        };
        let Ok(local_bytes) =
            Arc::clone(&connection.outstanding_bytes).try_acquire_many_owned(bytes)
        else {
            return false;
        };
        let mut contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request_contexts = contexts.entry(context.request_id.connection_id).or_default();
        if request_contexts.get(&context.request_id.request_id)
            .is_some_and(|current| !Arc::ptr_eq(&current.generation, &context.generation))
        {
            return false;
        }
        context.delivery_route = Some(connection.delivery_route());
        context.work_lease = Some(Arc::new(RequestWorkLease {
            _global: global,
            _connection: local,
            _global_bytes: global_bytes,
            _connection_bytes: local_bytes,
        }));
        request_contexts.insert(context.request_id.request_id.clone(), context.clone());
        true
    }

    pub async fn register_request_context(&self, mut request_context: RequestContext) -> bool {
        let active = self.active_connections.lock().await;
        if let Some(connection) = active.get(&request_context.request_id.connection_id) {
            if connection.delivery_failure.is_cancelled() {
                return false;
            }
            request_context.delivery_route = Some(connection.delivery_route());
        }
        let mut contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request_contexts = contexts.entry(request_context.request_id.connection_id).or_default();
        match request_contexts.entry(request_context.request_id.request_id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(request_context);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }

    pub async fn request_trace_context(
        &self,
        request_id: &ConnectionRequestId,
    ) -> Option<W3cTraceContext> {
        self.request_context(request_id).and_then(|context| context.request_trace())
    }

    pub async fn record_request_turn_id(
        &self,
        request_id: &ConnectionRequestId,
        turn_id: &str,
    ) {
        if let Some(request_context) = self.request_context(request_id) {
            request_context.record_turn_id(turn_id);
        }
    }

    /// Bind the admitted turn to the exact RPC occurrence. A trace span's turn
    /// attribute is not retained in the diagnostic journal.
    pub async fn record_turn_start_scope(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        turn_id: &str,
    ) {
        if let Some(context) = self.request_context(request_id) {
            context.record_turn_id(turn_id);
            if let Some(operation) = context.mobile_observation_id() {
                let kind = if operation.starts_with(LOCAL_OPERATION_PREFIX) {
                    "local_rpc_turn_scope"
                } else {
                    "mobile_rpc_turn_scope"
                };
                let _ = codex_protocol::timing::observations::record(
                    kind, &thread_id.to_string(), turn_id, operation,
                    serde_json::json!({"connection_id": request_id.connection_id.0}),
                );
            }
        }
    }

    pub(super) fn request_context(&self, request_id: &ConnectionRequestId) -> Option<RequestContext> {
        self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&request_id.connection_id)?
            .get(&request_id.request_id)
            .cloned()
    }

    pub(super) fn finish_request_context(&self, context: Option<&RequestContext>) {
        if let Some(context) = context {
            self.remove_request_context(context, || {});
        }
    }

    pub(super) fn remove_request_context(&self, context: &RequestContext, before_remove: impl FnOnce()) {
        let mut contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let std::collections::hash_map::Entry::Occupied(mut connection) =
            contexts.entry(context.request_id.connection_id) else {
                return;
            };
        let requests = connection.get_mut();
        if let std::collections::hash_map::Entry::Occupied(request) =
            requests.entry(context.request_id.request_id.clone())
            && Arc::ptr_eq(&request.get().generation, &context.generation)
        {
            before_remove();
            let removed = request.remove();
            if requests.is_empty() {
                connection.remove();
            }
            drop(contexts);
            drop(removed);
        }
    }
}
