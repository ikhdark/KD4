//! Owns active request IDs with their cancellation tokens.

use std::collections::HashMap;

use anyhow::Result;
use codex_code_mode_protocol::host::RecentIds;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::RequestKind;
use tokio_util::sync::CancellationToken;

struct ActiveRequest {
    kind: RequestKind,
    cancellation: CancellationToken,
}

#[derive(Default)]
pub(super) struct RequestRegistry {
    active: HashMap<RequestId, ActiveRequest>,
    // Recent duplicate detection only; clients allocate fresh IDs for the
    // connection lifetime even after entries leave this bounded history.
    recent: RecentIds<RequestId>,
}

impl RequestRegistry {
    pub(super) fn start(
        &mut self,
        request_id: RequestId,
        kind: RequestKind,
    ) -> Result<CancellationToken, anyhow::Error> {
        if self.active.contains_key(&request_id) || self.recent.contains(&request_id) {
            anyhow::bail!("duplicate code-mode request ID {request_id:?}");
        }
        let cancellation = CancellationToken::new();
        self.active.insert(
            request_id,
            ActiveRequest {
                kind,
                cancellation: cancellation.clone(),
            },
        );
        Ok(cancellation)
    }

    pub(super) fn cancel(&self, request_id: RequestId) {
        if let Some(request) = self.active.get(&request_id)
            && request.kind.is_host_cancellable()
        {
            request.cancellation.cancel();
        }
    }

    pub(super) fn finish(&mut self, request_id: RequestId) {
        if self.active.remove(&request_id).is_none() {
            return;
        }
        self.recent.remember(request_id);
    }

    pub(super) fn cancel_all(&self) {
        for request in self.active.values() {
            request.cancellation.cancel();
        }
    }
}
