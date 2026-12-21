use std::collections::HashMap;
use std::sync::Arc;

use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireCellId;

use super::ClientToolCatalog;
use super::cell_ids::public_cell_id;
use super::cleanup::SessionCleanup;
use super::messages::RemoteSession;

pub(super) struct CellOwner {
    pub(super) session_id: SessionId,
    pub(super) cell_id: CellId,
    pub(super) delegate: Arc<dyn CodeModeSessionDelegate>,
}

pub(super) struct DelegateTarget {
    pub(super) session_id: SessionId,
    pub(super) cell_id: CellId,
    pub(super) delegate: Arc<dyn CodeModeSessionDelegate>,
}

pub(super) struct RetiredSession {
    pub(super) cleanup: SessionCleanup,
    pub(super) cells: Vec<CellOwner>,
}

pub(super) enum CellAdmissionError {
    MissingSession,
    DuplicateCell,
}

struct SessionRecord {
    remote: RemoteSession,
    delegate: Arc<dyn CodeModeSessionDelegate>,
    cleanup: SessionCleanup,
    phase: SessionPhase,
    cells: HashMap<WireCellId, CellId>,
}

impl SessionRecord {
    fn retire(self) -> RetiredSession {
        let cells = self
            .cells
            .into_values()
            .map(|cell_id| CellOwner {
                session_id: self.remote.id.clone(),
                cell_id,
                delegate: Arc::clone(&self.delegate),
            })
            .collect();
        RetiredSession {
            cleanup: self.cleanup,
            cells,
        }
    }
}

enum SessionPhase {
    // The first close revokes the catalog, even if the host reports pending.
    Ready(Option<ClientToolCatalog>),
    Closing,
}

pub(super) struct SessionRegistry {
    records: HashMap<SessionId, SessionRecord>,
}

impl SessionRegistry {
    pub(super) fn new() -> Self {
        Self {
            records: HashMap::new(),
        }
    }

    pub(super) fn contains(&self, session_id: &SessionId) -> bool {
        self.records.contains_key(session_id)
    }

    pub(super) fn insert_ready(
        &mut self,
        session: RemoteSession,
        delegate: Arc<dyn CodeModeSessionDelegate>,
        cleanup: SessionCleanup,
    ) {
        self.records.insert(
            session.id.clone(),
            SessionRecord {
                remote: session,
                delegate,
                cleanup,
                phase: SessionPhase::Ready(None),
                cells: HashMap::new(),
            },
        );
    }

    fn current(&mut self, session: &RemoteSession) -> Result<&mut SessionRecord, String> {
        let record = self
            .records
            .get_mut(&session.id)
            .ok_or_else(|| format!("unknown code-mode session {}", session.id))?;
        if record.remote != *session {
            return Err("stale code-mode session generation".to_string());
        }
        Ok(record)
    }

    pub(super) fn require_ready(
        &mut self,
        session: &RemoteSession,
    ) -> Result<&mut Option<ClientToolCatalog>, String> {
        match &mut self.current(session)?.phase {
            SessionPhase::Ready(catalog) => Ok(catalog),
            SessionPhase::Closing => Err("code-mode session is shutting down".to_string()),
        }
    }

    /// Returns whether this is the first close. The caller may re-observe a
    /// pending close, but an abandoned open schedules cleanup only once.
    pub(super) fn begin_shutdown(&mut self, session: &RemoteSession) -> Result<bool, String> {
        let record = self.current(session)?;
        let first = matches!(record.phase, SessionPhase::Ready(_));
        record.phase = SessionPhase::Closing;
        Ok(first)
    }

    pub(super) fn is_closing(&self, session_id: &SessionId) -> Option<bool> {
        self.records
            .get(session_id)
            .map(|record| matches!(record.phase, SessionPhase::Closing))
    }

    pub(super) fn admit_cell(
        &mut self,
        session: &RemoteSession,
        cell_id: WireCellId,
        catalog_registration: Option<u64>,
    ) -> Result<CellId, CellAdmissionError> {
        let Some(record) = self.records.get_mut(&session.id) else {
            return Err(CellAdmissionError::MissingSession);
        };
        // An earlier registration can be acknowledged after replacement or
        // close. Admit the started cell, but never revive its old catalog.
        if let SessionPhase::Ready(Some(catalog)) = &mut record.phase
            && catalog_registration == Some(catalog.revision)
        {
            catalog.confirmed = true;
        }
        if record.cells.contains_key(&cell_id) {
            return Err(CellAdmissionError::DuplicateCell);
        }
        let public_id = public_cell_id(session.generation, &cell_id);
        record.cells.insert(cell_id, public_id.clone());
        Ok(public_id)
    }

    pub(super) fn delegate_target(
        &self,
        session_id: &SessionId,
        cell_id: &WireCellId,
    ) -> Result<DelegateTarget, String> {
        let session = self
            .records
            .get(session_id)
            .ok_or_else(|| format!("code-mode host delegated for unknown session {session_id}"))?;
        let public_id = session.cells.get(cell_id).cloned().ok_or_else(|| {
            format!(
                "code-mode host delegated for unknown cell {} in session {session_id}",
                cell_id.as_str()
            )
        })?;
        Ok(DelegateTarget {
            session_id: session_id.clone(),
            cell_id: public_id,
            delegate: Arc::clone(&session.delegate),
        })
    }

    pub(super) fn remove_cell(
        &mut self,
        session_id: &SessionId,
        cell_id: &WireCellId,
    ) -> Result<CellOwner, String> {
        let session = self.records.get_mut(session_id).ok_or_else(|| {
            format!(
                "code-mode host closed cell {} in unknown session {session_id}",
                cell_id.as_str()
            )
        })?;
        let public_id = session
            .cells
            .remove(cell_id)
            .ok_or_else(|| format!("code-mode host closed unknown cell in session {session_id}"))?;
        Ok(CellOwner {
            session_id: session_id.clone(),
            cell_id: public_id,
            delegate: Arc::clone(&session.delegate),
        })
    }

    pub(super) fn remove_session(&mut self, session_id: &SessionId) -> Option<RetiredSession> {
        self.records.remove(session_id).map(SessionRecord::retire)
    }

    pub(super) fn drain(&mut self) -> Vec<RetiredSession> {
        std::mem::take(&mut self.records)
            .into_values()
            .map(SessionRecord::retire)
            .collect()
    }
}
