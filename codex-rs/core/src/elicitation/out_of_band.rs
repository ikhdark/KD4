//! Owns elicitation leases held by a client outside a turn.

use std::collections::HashMap;
use std::sync::Mutex;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;

use super::ElicitationRegistration;
use super::ElicitationService;

pub const OUT_OF_BAND_LEASE_EXISTS: &str = "out-of-band elicitation lease already exists";

/// Exact identity of one app-server-owned out-of-band elicitation lease.
///
/// The owner is the stable transport connection id and `lease_id` is the server-issued token for
/// the lease. The target thread is implicit in the owning [`OutOfBandElicitationLeases`] instance.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OutOfBandElicitationLeaseId {
    owner_id: u64,
    lease_id: String,
}

impl OutOfBandElicitationLeaseId {
    pub fn new(owner_id: u64, lease_id: String) -> Self {
        Self { owner_id, lease_id }
    }
}

pub(crate) struct OutOfBandElicitationLeases {
    service: ElicitationService,
    state: Mutex<OutOfBandLeaseState>,
}

struct OutOfBandLeaseState {
    accepting: bool,
    registrations: HashMap<OutOfBandElicitationLeaseId, ElicitationRegistration>,
}

impl Default for OutOfBandLeaseState {
    fn default() -> Self {
        Self {
            accepting: true,
            registrations: HashMap::new(),
        }
    }
}

impl OutOfBandElicitationLeases {
    pub(crate) fn new(service: ElicitationService) -> Self {
        Self {
            service,
            state: Mutex::new(OutOfBandLeaseState::default()),
        }
    }

    pub(crate) fn acquire(&self, lease_id: OutOfBandElicitationLeaseId, hold_dispatch: bool) -> CodexResult<i64> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.accepting {
            return Err(CodexErr::InvalidRequest(
                "thread is shutting down and cannot accept an elicitation lease".to_string(),
            ));
        }
        if state.registrations.contains_key(&lease_id) {
            return Err(CodexErr::InvalidRequest(
                OUT_OF_BAND_LEASE_EXISTS.to_string(),
            ));
        }

        state
            .registrations
            .insert(lease_id, self.service.register_with_dispatch_hold(hold_dispatch));
        Ok(lease_count(state.registrations.len()))
    }

    pub(crate) fn release(&self, lease_id: &OutOfBandElicitationLeaseId) -> i64 {
        let (registration, count) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let registration = state.registrations.remove(lease_id);
            let count = lease_count(state.registrations.len());
            (registration, count)
        };
        drop(registration);
        count
    }

    pub(crate) fn active_count(&self) -> i64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lease_count(state.registrations.len())
    }

    pub(crate) fn contains(&self, lease_id: &OutOfBandElicitationLeaseId) -> bool {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .registrations.contains_key(lease_id)
    }

    pub(crate) fn release_token(&self, lease_id: &OutOfBandElicitationLeaseId) -> Option<tokio_util::sync::CancellationToken> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .registrations.get(lease_id).map(|registration| registration.released.clone())
    }

    pub(crate) fn close(&self) {
        let registrations = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.accepting = false;
            std::mem::take(&mut state.registrations)
        };
        drop(registrations);
    }
}

fn lease_count(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}
