//! Owns the bounded scan that finds rollout files on disk.

use std::path::Path;
use std::path::PathBuf;

use codex_rollout::RolloutRecorder;
use codex_utils_absolute_path::normalize_for_path_comparison;

use super::super::CheckStatus;
use super::super::DoctorIssue;
use super::super::state::rollout_file_plain_path;

const MAX_PARITY_SCAN_FILES: usize = 10_000;

const MAX_PARITY_SCAN_ENTRIES: usize = 50_000;

pub(super) const SCAN_ISSUE: &str = "rollout scan was incomplete or found bad files";

#[derive(Clone, Debug)]
pub(super) struct RolloutAuditFile {
    pub(super) path: PathBuf,
    pub(super) key: PathBuf,
    pub(super) archived: bool,
    pub(super) thread_id: String,
}

#[derive(Default)]
pub(super) struct RolloutScan {
    pub(super) files: Vec<RolloutAuditFile>,
    visited_entries: usize,
    pub(super) scan_errors: Vec<String>,
    pub(super) malformed_names: Vec<PathBuf>,
    pub(super) reached_scan_cap: bool,
}

enum RolloutThreadId {
    Id(String),
    MalformedName,
    Unusable(String),
}

impl RolloutScan {
    fn candidate_count(&self) -> usize {
        self.files.len() + self.malformed_names.len() + self.scan_errors.len()
    }

    fn reached_candidate_cap(&self) -> bool {
        self.candidate_count() >= MAX_PARITY_SCAN_FILES
    }

    fn record_malformed_name(&mut self, path: PathBuf) {
        if self.reached_candidate_cap() {
            self.reached_scan_cap = true;
            return;
        }
        self.malformed_names.push(path);
    }

    fn record_scan_error(&mut self, message: String) {
        if self.reached_candidate_cap() {
            self.reached_scan_cap = true;
            return;
        }
        self.scan_errors.push(message);
    }

    pub(super) fn traversal_complete(&self) -> bool {
        !self.reached_scan_cap && self.scan_errors.is_empty()
    }

    pub(super) fn scan_issue(&self) -> Option<DoctorIssue> {
        if self.traversal_complete() && self.malformed_names.is_empty() {
            return None;
        }
        Some(
            DoctorIssue::new(CheckStatus::Warning, SCAN_ISSUE)
                .measured(format!(
                    "{} scan errors, {} malformed names, scan cap reached: {}",
                    self.scan_errors.len(),
                    self.malformed_names.len(),
                    self.reached_scan_cap
                ))
                .expected("rollout directories are fully scannable")
                .remedy("Check file permissions and unexpected files under CODEX_HOME sessions."),
        )
    }

    pub(super) fn observed_suffix(&self) -> &'static str {
        if self.traversal_complete() {
            ""
        } else {
            " (observed; scan incomplete)"
        }
    }

    pub(super) fn active_count(&self) -> usize {
        self.files.iter().filter(|file| !file.archived).count()
    }

    pub(super) fn archived_count(&self) -> usize {
        self.files.iter().filter(|file| file.archived).count()
    }
}

pub(super) async fn scan_rollout_files(codex_home: &Path) -> RolloutScan {
    let mut scan = RolloutScan::default();
    scan_rollout_root(
        &codex_home.join(codex_rollout::SESSIONS_SUBDIR),
        /*archived*/ false,
        &mut scan,
    )
    .await;
    scan_rollout_root(
        &codex_home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR),
        /*archived*/ true,
        &mut scan,
    )
    .await;
    scan
}

async fn scan_rollout_root(root: &Path, archived: bool, scan: &mut RolloutScan) {
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if scan.reached_scan_cap {
            return;
        }
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                scan.record_scan_error(format!("{} ({err})", dir.display()));
                continue;
            }
        };
        loop {
            if scan.reached_scan_cap {
                return;
            }
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    scan.record_scan_error(format!("{} ({err})", dir.display()));
                    continue;
                }
            };
            if scan.visited_entries >= MAX_PARITY_SCAN_ENTRIES {
                scan.reached_scan_cap = true;
                return;
            }
            scan.visited_entries += 1;
            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(err) => {
                    scan.record_scan_error(format!("{} ({err})", path.display()));
                    continue;
                }
            };
            if file_type.is_dir() {
                dirs.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(plain) = rollout_file_plain_path(&path) else {
                continue;
            };
            // Readers ignore a compressed sibling while its plain `.jsonl` exists.
            if path != plain && plain.exists() {
                continue;
            }
            if scan.reached_candidate_cap() {
                scan.reached_scan_cap = true;
                return;
            }
            let thread_id = match thread_id_from_rollout(&path).await {
                RolloutThreadId::Id(thread_id) => thread_id,
                RolloutThreadId::MalformedName => {
                    scan.record_malformed_name(path.clone());
                    continue;
                }
                RolloutThreadId::Unusable(reason) => {
                    scan.record_scan_error(format!("{} ({reason})", path.display()));
                    continue;
                }
            };
            scan.files.push(RolloutAuditFile {
                key: path_key(&path),
                path,
                archived,
                thread_id,
            });
        }
    }
}

async fn thread_id_from_rollout(path: &Path) -> RolloutThreadId {
    // Identity comes from the first session metadata line, so avoid parsing the rest of the
    // rollout. Legacy rollouts without metadata, and unreadable heads, use the full scan below.
    if let Ok(meta) = codex_rollout::read_session_meta_line(path).await
        && let Some(builder) = codex_rollout::builder_from_items(
            &[codex_protocol::protocol::RolloutItem::SessionMeta(meta)],
            path,
        )
    {
        return RolloutThreadId::Id(builder.id.to_string());
    }

    let mut saw_item = false;
    let mut first_meta = Vec::new();
    let result = RolloutRecorder::for_each_rollout_item(path, |item| {
        saw_item = true;
        if first_meta.is_empty()
            && matches!(item, codex_protocol::protocol::RolloutItem::SessionMeta(_))
        {
            first_meta.push(item);
        }
    })
    .await;
    if let Err(err) = result {
        return RolloutThreadId::Unusable(err.to_string());
    }
    if !saw_item {
        return RolloutThreadId::Unusable("no parseable rollout items".to_string());
    }
    codex_rollout::builder_from_items(&first_meta, path)
        .map(|builder| RolloutThreadId::Id(builder.id.to_string()))
        .unwrap_or(RolloutThreadId::MalformedName)
}

/// Keys a rollout by its plain `.jsonl` path: the state DB keeps that path after
/// the compression worker replaces the file with its `.jsonl.zst` form.
pub(super) fn path_key(path: &Path) -> PathBuf {
    let plain = codex_rollout::plain_rollout_path(path);
    let mut compressed = plain.clone().into_os_string();
    compressed.push(".zst");
    normalize_for_path_comparison(&plain)
        .or_else(|_| normalize_for_path_comparison(PathBuf::from(compressed)))
        .map(|normalized| codex_rollout::plain_rollout_path(&normalized))
        .unwrap_or(plain)
}
