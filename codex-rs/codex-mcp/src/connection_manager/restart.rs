//! Owns when a server that ended, fell silent or did not start is started again.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::time::Instant;

use super::McpConnectionManager;

/// Time from one start to the next, by the number of restarts so far. After the last one only
/// the user reloads the server.
const PAUSES: [Duration; 3] =
    [Duration::from_secs(30), Duration::from_secs(120), Duration::from_secs(600)];

/// A server that worked this long gets all of its tries again.
const STEADY_RUN: Duration = Duration::from_secs(600);

struct LastStart {
    at: Instant,
    restarts: usize,
}

/// Carried from manager to manager of one session, so that a replacement does not forget the tries.
#[derive(Clone, Default)]
pub(super) struct RestartPacing(Arc<StdMutex<HashMap<String, LastStart>>>);

impl RestartPacing {
    fn servers(&self) -> std::sync::MutexGuard<'_, HashMap<String, LastStart>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The user or a new configuration asked for this start: all tries are open again.
    pub(super) fn note_start(&self, server: &str) {
        self.servers().insert(server.to_owned(), LastStart { at: Instant::now(), restarts: 0 });
    }

    /// This start brings back a server that had been lost.
    pub(super) fn note_restart(&self, server: &str, had_started: bool) {
        let mut servers = self.servers();
        let last = servers
            .entry(server.to_owned())
            .or_insert_with(|| LastStart { at: Instant::now(), restarts: 0 });
        if had_started && last.at.elapsed() >= STEADY_RUN {
            last.restarts = 0;
        }
        last.restarts += 1;
        last.at = Instant::now();
    }

    /// A server that had worked starts at once the first time, any other after a pause.
    fn is_due(&self, server: &str, had_started: bool) -> bool {
        let servers = self.servers();
        let Some(last) = servers.get(server) else {
            return true;
        };
        let age = last.at.elapsed();
        (had_started && (last.restarts == 0 || age >= STEADY_RUN))
            || PAUSES.get(last.restarts).is_some_and(|pause| age >= *pause)
    }
}

impl McpConnectionManager {
    /// Whether a new manager should replace this one to bring a lost server back. This only
    /// looks at outcomes that are already there, and a call that was sent is never repeated.
    pub async fn has_server_to_restart(&self) -> bool {
        if self.shutdown_started() {
            return false;
        }
        for (name, client) in self.admitted_clients() {
            if client.is_lost().await && self.restarts.is_due(name, client.has_started()) {
                return true;
            }
        }
        false
    }
}
