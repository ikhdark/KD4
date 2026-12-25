//! Owns session access to its background terminals.

use crate::codex_thread::BackgroundTerminalInfo;
use crate::session::session::Session;

impl Session {
    pub(crate) async fn close_unified_exec_processes(&self) -> Result<(), String> {
        self.services.unified_exec_manager.terminate_all_processes().await
    }

    pub(crate) async fn list_background_terminals(&self) -> Vec<BackgroundTerminalInfo> {
        self.services.unified_exec_manager.list_processes().await
    }

    pub(crate) async fn terminate_background_terminal(&self, process_id: u32) -> bool {
        self.services
            .unified_exec_manager
            .terminate_process(process_id)
            .await
    }
}
