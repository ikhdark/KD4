//! Owns the temporary file that holds a spilled terminal event.

use std::io::BufReader;
use std::io::BufWriter;
use std::io::Write;
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::CachedCellEvent;
use super::NO_REPLAY;
use super::cell_event_fixed_bytes;
use super::super::CellEvent;
use super::super::Error;
use super::super::TerminalState;
use super::terminal_completion;

pub(in crate::session_runtime) struct TerminalSpill {
    pub(super) owned: Option<OwnedTerminalSpill>,
    runtime: tokio::runtime::Handle,
}

pub(super) struct OwnedTerminalSpill {
    // Drop the file before releasing the tracker token.
    file: tempfile::NamedTempFile,
    _storage_owner: TaskTrackerToken,
}

impl TerminalSpill {
    fn file(&self) -> &tempfile::NamedTempFile {
        &self.owned.as_ref().unwrap_or_else(|| unreachable!("live spill owns its file")).file
    }

    pub(super) fn runtime_handle(&self) -> tokio::runtime::Handle {
        tokio::runtime::Handle::try_current().unwrap_or_else(|_| self.runtime.clone())
    }
}

impl Drop for TerminalSpill {
    fn drop(&mut self) {
        // An observation cancelled before blocking admission can hold the last
        // alias. Keep the storage token until the private file has been dropped.
        if let Some(owned) = self.owned.take() {
            drop(self.runtime_handle().spawn_blocking(move || drop(owned)));
        }
    }
}

// serde_json emits many small writes. Flush explicitly so an I/O error cannot
// be hidden by BufWriter::drop before a receipt or snapshot is published.
fn write_buffered_json(writer: impl Write, value: &impl serde::Serialize) -> Result<(), String> {
    let mut writer = BufWriter::new(writer);
    serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
    writer.flush().map_err(|error| error.to_string())
}

impl CachedCellEvent {
    // Called only after admission, off the async runtime and outside lifecycle locks.
    pub(in crate::session_runtime) fn spill(
        &self,
        storage_tasks: &TaskTracker,
        byte_budget: &Arc<Semaphore>,
    ) -> Result<Option<Arc<Self>>, String> {
        let Self::Inline(event, resident_bytes) = self else {
            unreachable!("only inline events can spill");
        };
        // The caller already covers the resident source. Admit any additional
        // encoded bytes before writing the file, without making a payload copy.
        let mut counter = crate::runtime::JsonByteCounter::default();
        serde_json::to_writer(&mut counter, event.as_ref()).map_err(|error| error.to_string())?;
        let spill_weight = counter.bytes.saturating_add(cell_event_fixed_bytes(event));
        let additional = spill_weight.saturating_sub(*resident_bytes);
        let Ok(additional) = u32::try_from(additional) else { return Ok(None) };
        let Ok(_encoded_budget) = Arc::clone(byte_budget).try_acquire_many_owned(additional) else {
            return Ok(None);
        };
        let mut file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        write_buffered_json(file.as_file_mut(), event.as_ref())?;
        let spill = TerminalSpill {
            owned: Some(OwnedTerminalSpill {
                file,
                _storage_owner: storage_tasks.token(),
            }),
            runtime: tokio::runtime::Handle::current(),
        };
        Ok(Some(Arc::new(Self::Spilled(
            Some(spill),
            (*resident_bytes).max(spill_weight),
            terminal_completion(event),
        ))))
    }

    pub(super) fn read(&self) -> Result<CellEvent, Error> {
        match self {
            Self::Inline(event, _) => Ok(event.as_ref().clone()),
            Self::Durable(event) => Ok(event.read()),
            Self::Spilled(Some(spill), _, terminal_state) => spill.file().reopen()
                .map_err(|error| {
                    let state = match terminal_state {
                        TerminalState::Completed => "completed",
                        TerminalState::Interrupted => "was interrupted",
                        TerminalState::Unknown => "ended",
                    };
                    Error::Runtime(format!(
                        "terminal cell result is unavailable: {error}; the cell {state}; {NO_REPLAY}"
                    ))
                })
                .and_then(|file| serde_json::from_reader(BufReader::new(file)).map_err(|error| Error::Runtime(
                    format!("terminal cell result cannot be decoded: {error}; {NO_REPLAY}")
                ))),
            Self::Spilled(None, ..) => Err(Error::ShuttingDown),
        }
    }
}
