//! Owns whether a cell's dispatch stays open after an observation.

use std::sync::Arc;

use codex_code_mode::CellId;
use codex_code_mode::WaitOutcome;

#[derive(Clone)]
pub(in crate::tools::code_mode) struct CellDispatchLease {
    state: Arc<CellDispatchLeaseState>,
}

struct CellDispatchLeaseState {
    session: Arc<crate::session::session::Session>,
    cell_id: CellId,
    keep_open: std::sync::atomic::AtomicBool,
}

impl CellDispatchLease {
    pub(in crate::tools::code_mode) fn new(
        session: Arc<crate::session::session::Session>,
        cell_id: CellId,
    ) -> Self {
        Self {
            state: Arc::new(CellDispatchLeaseState {
                session,
                cell_id,
                keep_open: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Decide custody before fallible presentation. Missing cells have no
    /// live dispatch, but neither a miss nor an observation error proves that
    /// the script never ran. A transport error leaves the cell recoverable.
    pub(in crate::tools::code_mode) fn observe(&self, result: Result<WaitOutcome, String>) -> (WaitOutcome, bool) {
        let (outcome, observation_failed) = match result {
            Ok(outcome @ WaitOutcome::LiveCell(_)) => (outcome, false),
            Ok(outcome @ WaitOutcome::MissingCell(_)) => (outcome, true),
            Err(error) => {
                let response = crate::tools::code_mode::runtime_response::observation_error_response(
                    &self.state.cell_id,
                    error,
                );
                (WaitOutcome::LiveCell(response), true)
            }
        };
        if let WaitOutcome::LiveCell(response) = &outcome
            && (observation_failed || !response.is_terminal())
        {
            self.state.keep_open.store(true, std::sync::atomic::Ordering::Release);
        }
        (outcome, observation_failed)
    }
}

impl Drop for CellDispatchLeaseState {
    fn drop(&mut self) {
        if !self.keep_open.load(std::sync::atomic::Ordering::Acquire) {
            self.session
                .services
                .code_mode_service
                .finish_cell_dispatch(&self.cell_id);
        }
    }
}
