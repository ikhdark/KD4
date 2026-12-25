//! Owns the resumable directory walk that finds rollouts for a pass.

use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use tracing::warn;

use crate::ARCHIVED_SESSIONS_SUBDIR;
use crate::SESSIONS_SUBDIR;
use crate::compression;
use crate::list::parse_timestamp_uuid_from_filename;

pub(in crate::metadata) struct BackfillDiscovery {
    pub(super) home: PathBuf,
    pending: Vec<(PathBuf, bool)>,
    current: Option<(tokio::fs::ReadDir, bool)>,
    entry: Option<(tokio::fs::DirEntry, bool)>,
    pub(super) paths: std::collections::BTreeMap<String, BackfillRolloutPath>,
    pub(super) failed: bool,
}

#[derive(Debug, Clone)]
pub(in crate::metadata) struct BackfillRolloutPath {
    pub(super) watermark: String,
    pub(super) path: PathBuf,
    pub(super) archived: bool,
    pub(super) filename_id: Option<ThreadId>,
}

fn backfill_watermark_for_path(codex_home: &Path, path: &Path) -> String {
    path.strip_prefix(codex_home)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

impl BackfillDiscovery {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            pending: vec![(home.join(SESSIONS_SUBDIR), false), (home.join(ARCHIVED_SESSIONS_SUBDIR), true)],
            current: None,
            entry: None,
            paths: std::collections::BTreeMap::new(),
            failed: false,
        }
    }

    pub(super) async fn advance(&mut self, should_stop: &mut impl FnMut() -> bool) -> bool {
        // Retain traversal and in-flight entry ownership at every await so a
        // cancelled pass cannot silently omit a directory or consumed entry.
        for _ in 0..4096 {
            if should_stop() { return false; }
            if self.entry.is_none() {
                if self.current.is_none() {
                    let Some((dir, archived)) = self.pending.last().cloned() else { return true; };
                    let opened = tokio::fs::read_dir(&dir).await;
                    self.pending.pop();
                    match opened {
                        Ok(reader) => self.current = Some((reader, archived)),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            self.failed = true;
                            warn!(target: crate::metadata::LOG_TARGET, path = %dir.display(), %error, "rollout discovery remains incomplete");
                            continue;
                        }
                    }
                }
                let Some((reader, archived)) = self.current.as_mut() else { continue; };
                let archived = *archived;
                match reader.next_entry().await {
                    Ok(Some(entry)) => self.entry = Some((entry, archived)),
                    Ok(None) => { self.current = None; continue; }
                    Err(error) => {
                        self.failed = true;
                        self.current = None;
                        warn!(target: crate::metadata::LOG_TARGET, %error, "rollout directory enumeration remains incomplete");
                        continue;
                    }
                }
            }
            let Some((entry, archived)) = self.entry.as_ref() else { continue; };
            let archived = *archived;
            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(error) => {
                    self.failed = true;
                    warn!(target: crate::metadata::LOG_TARGET, path = %path.display(), %error, "rollout entry inspection remains incomplete");
                    self.entry.take();
                    continue;
                }
            };
            if file_type.is_dir() {
                self.pending.push((path, archived));
            } else if file_type.is_file()
                && let Some(rollout_file) = compression::RolloutFile::from_path_async(path).await
            {
                let filename_id = parse_timestamp_uuid_from_filename(rollout_file.plain_file_name())
                    .and_then(|(_, id)| ThreadId::from_string(&id.to_string()).ok());
                let path = rollout_file.into_path();
                let watermark = backfill_watermark_for_path(&self.home, &path);
                self.paths.insert(watermark.clone(), BackfillRolloutPath { watermark, path, archived, filename_id });
            }
            self.entry.take();
        }
        false
    }
}
