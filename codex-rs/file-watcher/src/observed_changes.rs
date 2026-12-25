//! Owns what a batch of raw backend events says has changed or been lost.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use notify::Event;
use notify::EventKind;
use notify::event::ModifyKind;
use notify::event::RenameMode;
use tracing::warn;

pub(super) fn is_mutating_event(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

/// Returns whether the object previously at each event path may be gone. A
/// backend watch rooted at such a path can be dropped: notify's Windows backend
/// unwatches a watched directory once it reports that directory's removal.
fn event_may_drop_watch_root(event: &Event) -> bool {
    match event.kind {
        EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Name(mode)) => mode != RenameMode::To,
        _ => false,
    }
}

/// Backend observations reconciled in one pass.
#[derive(Default)]
pub(super) struct ObservedChanges {
    /// Changed paths reported by the backend.
    pub(crate) paths: Vec<PathBuf>,
    /// Windows directory metadata reports from a shared ancestor watch must
    /// not broaden a stable directory-rooted subscription to its own metadata.
    pub(crate) root_metadata_paths: HashSet<PathBuf>,
    pub(crate) structural_paths: HashSet<PathBuf>,
    /// Paths whose previous object was removed or renamed away, or that a
    /// backend error named; a backend watch rooted there may be gone.
    pub(crate) lost_watch_roots: Vec<PathBuf>,
    /// Whether changes were lost, so every watch is re-resolved and every
    /// subscriber must rescan instead of relying on `paths`.
    pub(crate) rescan_required: bool,
    /// Whether loss could have hidden a native registration failure.
    #[cfg(windows)]
    pub(crate) rearm_all: bool,
    /// Registration IDs that lost events, with true when the native watch
    /// also stopped delivering. A successful rearm still needs a refresh.
    #[cfg(windows)]
    pub(crate) native_loss: HashMap<u64, bool>,
}

impl ObservedChanges {
    pub(super) fn record(&mut self, raw_event: notify::Result<Event>) {
        match raw_event {
            Ok(event) => {
                #[cfg(windows)]
                if event.need_rescan() {
                    if let Some(id) = event.attrs.user_data() {
                        self.native_loss.entry(id).or_insert(false);
                    } else {
                        self.rescan_required = true;
                        self.rearm_all = true;
                    }
                    return;
                }
                if !is_mutating_event(&event) || event.paths.is_empty() {
                    return;
                }
                if event_may_drop_watch_root(&event) {
                    self.lost_watch_roots.extend(event.paths.iter().cloned());
                }
                if self.rescan_required {
                    return;
                }
                if cfg!(windows) && event.kind == EventKind::Modify(ModifyKind::Any) {
                    self.root_metadata_paths.extend(event.paths.iter().cloned());
                } else {
                    self.structural_paths.extend(event.paths.iter().cloned());
                }
                self.paths.extend(event.paths);
            }
            Err(err) => {
                warn!(target: super::TRACE_TARGET, "file watcher error requiring rescan: {err}");
                #[cfg(windows)]
                {
                    // A pathless decoder error reports incomplete details,
                    // not a stopped watch. A separate error with the same
                    // ID reports failed rearm, even in a later batch.
                    let failed = !err.paths.is_empty()
                        || !matches!(&err.kind, notify::ErrorKind::Io(error)
                            if error.kind() == std::io::ErrorKind::InvalidData);
                    if let Some(id) = err.user_data() {
                        *self.native_loss.entry(id).or_default() |= failed;
                        return;
                    }
                    if err.paths.is_empty() && failed {
                        self.rearm_all = true;
                    }
                }
                self.lost_watch_roots.extend(err.paths);
                self.rescan_required = true;
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        #[cfg(windows)]
        if !self.native_loss.is_empty() {
            return false;
        }
        self.paths.is_empty() && self.lost_watch_roots.is_empty() && !self.rescan_required
    }

    pub(super) fn normalize(&mut self) {
        self.root_metadata_paths
            .retain(|path| !self.structural_paths.contains(path));
        self.paths.sort_unstable();
        self.paths.dedup();
        self.lost_watch_roots.sort_unstable();
        self.lost_watch_roots.dedup();
    }
}
