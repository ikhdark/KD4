use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use codex_core::config::Config;
use codex_core::config::find_codex_home;
use codex_install_context::InstallContext;
use codex_install_context::InstallMethod;

use super::CheckHighlight;
use super::CheckStatus;
use super::DoctorCheck;

// Labels of this check's details; the human report finds them by these.
pub(super) const CODEX_HOME_LABEL: &str = "CODEX_HOME";
pub(super) const LOG_DIR_LABEL: &str = "log dir";
pub(super) const SQLITE_HOME_LABEL: &str = "sqlite home";
pub(super) const ACTIVE_ROLLOUTS_LABEL: &str = "active rollout files";
pub(super) const ARCHIVED_ROLLOUTS_LABEL: &str = "archived rollout files";
// Units of the rollout statistics line; the human report splits the line at them.
pub(super) const ROLLOUT_FILES_UNIT: &str = " files, ";
pub(super) const ROLLOUT_TOTAL_UNIT: &str = " total bytes, ";
pub(super) const ROLLOUT_AVERAGE_UNIT: &str = " average bytes";

const QUEUE_REMEDY: &str = "Keep this file and its SQLite sidecars: unsent queued prompts are stored only there, and KD4 never rebuilds or replaces it. Until it is usable again conversations open, but no prompt can be queued; deleting the file does not help. Restore it from a verified backup made together with the state DB, then restart KD4. Prompts sent since that backup can show up as unsent again.";
const QUEUE_NOT_MOVED_REMEDY: &str = "Unsent queued prompts are still in the state DB; KD4 could not move them into this file. Move the file to another folder, then restart KD4.";

pub(super) async fn state_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    let mut failures = Vec::new();
    for (label, path) in [
        (CODEX_HOME_LABEL, config.codex_home.as_path()),
        (LOG_DIR_LABEL, config.log_dir().as_path()),
        (SQLITE_HOME_LABEL, config.sqlite_home.as_path()),
    ] {
        if !path_readiness(&mut details, label, path).await {
            failures.push(format!(
                "{label}: path is inaccessible or is not a directory"
            ));
        }
    }
    let mut database_remedies = Vec::new();
    let databases = codex_state::runtime_db_paths(&config.sqlite_home);
    let mut databases_healthy = !databases.is_empty();
    for db in databases {
        let integrity = sqlite_integrity_detail(&mut details, &mut failures, db.label, &db.path).await;
        databases_healthy &= integrity == DbIntegrity::Healthy;
        if integrity == DbIntegrity::Corrupt {
            let recovery = match db.label {
                codex_state::STATE_DB_LABEL => {
                    "Restart can reconstruct some rollout metadata, but reconstruction may be incomplete and does not restore unrelated database contents."
                }
                _ => {
                    "Restart can create a fresh database, but historical logs are not reconstructed. Restore required history from a verified backup."
                }
            };
            database_remedies.push(format!("{} ({}): preserve a backup of the damaged database and its SQLite sidecars before recovery. {recovery} Keep the backup.", db.label, db.path.display()));
        }
    }
    let (queues_healthy, queue_remedy) =
        queue_db_details(&mut details, &mut failures, &config.sqlite_home).await;
    databases_healthy &= queues_healthy;
    database_remedies.extend(queue_remedy);
    let codex_home = config.codex_home.clone();
    match tokio::task::spawn_blocking(move || {
        let mut details = Vec::new();
        rollout_stats_details(&mut details, &codex_home);
        standalone_release_cache_details(&mut details);
        details
    })
    .await
    {
        Ok(scan_details) => details.extend(scan_details),
        Err(err) => details.push(format!("state scan failed: {err}")),
    }
    let status = if failures.is_empty() {
        CheckStatus::Ok
    } else {
        CheckStatus::Fail
    };
    let summary = if failures.is_empty() {
        "state paths and databases are inspectable"
    } else {
        "state paths or databases could not be inspected"
    };
    let locked = failures
        .iter()
        .any(|detail| codex_state::sqlite_error_detail_is_lock(detail));
    details.extend(failures);
    let mut check = DoctorCheck::new("state.paths", "state", status, summary).details(details);
    if status == CheckStatus::Ok && databases_healthy {
        check.highlight = Some(CheckHighlight::DatabasesHealthy);
    }
    if !database_remedies.is_empty() {
        check = check.remediation(database_remedies.join(" "));
    } else if locked {
        check = check.remediation(
            "Close other Codex processes using the database, then rerun codex doctor.",
        );
    } else if status == CheckStatus::Fail {
        check = check
            .remediation("Fix the reported path type or access problem, then rerun codex doctor.");
    }
    check
}

#[derive(PartialEq, Eq)]
enum DbIntegrity {
    Healthy,
    Corrupt,
    Missing,
    Unverified,
}

/// A queue database that is damaged, missing or not the catalog's own switches queued prompts off.
/// Returns whether it is usable, and what to do if its contents or presence are the problem.
async fn queue_db_details(
    details: &mut Vec<String>,
    failures: &mut Vec<String>,
    sqlite_home: &Path,
) -> (bool, Option<String>) {
    let db = codex_state::queue_db_path(sqlite_home);
    let queued_prompts = format!("{} queued prompts", db.label);
    let integrity = sqlite_integrity_detail(details, failures, db.label, &db.path).await;
    let problem = match (integrity, codex_state::queue_db_is_required(sqlite_home).await) {
        (DbIntegrity::Corrupt, _) => true,
        (DbIntegrity::Unverified, _) => return (false, None),
        (DbIntegrity::Missing | DbIntegrity::Healthy, Ok(false)) => false,
        (DbIntegrity::Missing, Ok(true)) => {
            failures.push(format!("{queued_prompts}: off; the state DB is bound to this missing file"));
            true
        }
        (DbIntegrity::Healthy, Ok(true)) => match codex_state::check_queue_db_authority(sqlite_home).await {
            Ok(()) => false,
            Err(err) => {
                failures.push(format!("{queued_prompts}: off; {err}"));
                if codex_state::queue_db_fault(&err) == codex_state::QueueDbFault::Access {
                    return (false, None);
                }
                true
            }
        },
        // The state DB's own check reports why it cannot be read.
        (_, Err(err)) => {
            details.push(format!("{queued_prompts}: unknown, the state DB cannot be read ({err})"));
            return (false, None);
        }
    };
    if !problem {
        return (true, None);
    }
    let remedy = match codex_state::queued_prompts_in_state_db(sqlite_home).await {
        Ok(true) => QUEUE_NOT_MOVED_REMEDY,
        Ok(false) | Err(_) => QUEUE_REMEDY,
    };
    (false, Some(format!("{} ({}): {remedy}", db.label, db.path.display())))
}

pub(super) fn integrity_label(database: &str) -> String {
    format!("{database} integrity")
}

async fn sqlite_integrity_detail(
    details: &mut Vec<String>,
    failures: &mut Vec<String>,
    label: &str,
    path: &Path,
) -> DbIntegrity {
    let integrity = integrity_label(label);
    details.push(format!("{label}: {}", path.display()));
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            failures.push(format!(
                "{integrity}: {} is not a regular database file",
                path.display()
            ));
            return DbIntegrity::Unverified;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push(format!("{integrity}: skipped (missing)"));
            return DbIntegrity::Missing;
        }
        Err(err) => {
            failures.push(format!("{integrity}: {} ({err})", path.display()));
            return DbIntegrity::Unverified;
        }
    }
    match codex_state::sqlite_integrity_check(path).await {
        Ok(rows) if !rows.is_empty() && rows.iter().all(|row| row == "ok") => {
            details.push(format!("{integrity}: ok"));
            DbIntegrity::Healthy
        }
        Ok(rows) => {
            failures.push(format!("{integrity}: {}", rows.join("; ")));
            DbIntegrity::Corrupt
        }
        Err(err) => {
            let detail = err.to_string();
            let corrupt = !codex_state::sqlite_error_detail_is_lock(&detail)
                && codex_state::sqlite_error_detail_is_corruption(&detail);
            failures.push(format!("{integrity}: {detail}"));
            if corrupt { DbIntegrity::Corrupt } else { DbIntegrity::Unverified }
        }
    }
}

fn rollout_stats_details(details: &mut Vec<String>, codex_home: &Path) {
    let active = collect_rollout_stats(&codex_home.join(codex_rollout::SESSIONS_SUBDIR));
    let archived = collect_rollout_stats(&codex_home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR));
    push_rollout_stats_detail(details, ACTIVE_ROLLOUTS_LABEL, active);
    push_rollout_stats_detail(details, ARCHIVED_ROLLOUTS_LABEL, archived);
}

fn push_rollout_stats_detail(details: &mut Vec<String>, label: &str, stats: RolloutStats) {
    match stats.error {
        Some(error) => details.push(format!(
            "{label}: incomplete scan ({} files, {} total bytes counted; {error})",
            stats.files, stats.total_bytes
        )),
        None => details.push(format!(
            "{label}: {}{ROLLOUT_FILES_UNIT}{}{ROLLOUT_TOTAL_UNIT}{}{ROLLOUT_AVERAGE_UNIT}",
            stats.files,
            stats.total_bytes,
            stats.average_bytes()
        )),
    }
}

#[derive(Default)]
struct RolloutStats {
    files: u64,
    total_bytes: u64,
    error: Option<String>,
}

impl RolloutStats {
    fn average_bytes(&self) -> u64 {
        self.total_bytes.checked_div(self.files).unwrap_or(0)
    }
}

fn collect_rollout_stats(root: &Path) -> RolloutStats {
    let mut stats = RolloutStats::default();
    collect_rollout_stats_inner(
        root,
        &mut stats,
        &mut 10_000,
        Instant::now() + Duration::from_secs(2),
        0,
    );
    stats
}

fn collect_rollout_stats_inner(
    path: &Path,
    stats: &mut RolloutStats,
    remaining: &mut usize,
    deadline: Instant,
    depth: usize,
) {
    if stats.error.is_some() {
        return;
    }
    if *remaining == 0 || Instant::now() >= deadline || depth >= 64 {
        stats.error = Some("scan budget exhausted".to_string());
        return;
    }
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            stats.error = Some(err.to_string());
            return;
        }
    };

    for entry in entries {
        if stats.error.is_some() {
            return;
        }
        if *remaining == 0 || Instant::now() >= deadline {
            stats.error = Some("scan budget exhausted".to_string());
            return;
        }
        *remaining -= 1;
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                stats.error = Some(err.to_string());
                return;
            }
        };
        let path = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                stats.error = Some(err.to_string());
                return;
            }
        };
        if metadata.is_dir() {
            collect_rollout_stats_inner(&path, stats, remaining, deadline, depth + 1);
        } else if metadata.is_file() && rollout_file_plain_path(&path).is_some() {
            stats.files += 1;
            stats.total_bytes = stats.total_bytes.saturating_add(metadata.len());
        }
    }
}

/// Count `.jsonl` and `.jsonl.zst` rollouts, not temporary files with other extensions.
/// Only the inventory check suppresses a compressed sibling while the plain file exists.
pub(super) fn rollout_file_plain_path(path: &Path) -> Option<PathBuf> {
    let plain = codex_rollout::plain_rollout_path(path);
    (plain.extension() == Some(OsStr::new("jsonl"))
        && plain
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("rollout-")))
    .then_some(plain)
}

pub(super) fn fallback_state_check() -> DoctorCheck {
    let codex_home = find_codex_home();
    match codex_home {
        Ok(path) => DoctorCheck::new(
            "state.paths",
            "state",
            CheckStatus::Ok,
            "CODEX_HOME was resolved without config",
        )
        .detail(format!("{CODEX_HOME_LABEL}: {}", path.display())),
        Err(err) => DoctorCheck::new(
            "state.paths",
            "state",
            CheckStatus::Warning,
            "CODEX_HOME could not be resolved",
        )
        .detail(err.to_string()),
    }
}

async fn path_readiness(details: &mut Vec<String>, label: &str, path: &Path) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => {
            let kind = if metadata.is_dir() {
                "dir"
            } else if metadata.is_file() {
                "file"
            } else {
                "other"
            };
            details.push(format!("{label}: {} ({kind})", path.display()));
            metadata.is_dir()
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push(format!("{label}: {} (missing)", path.display()));
            true
        }
        Err(err) => {
            details.push(format!("{label}: {} ({err})", path.display()));
            false
        }
    }
}

fn standalone_release_cache_details(details: &mut Vec<String>) {
    let context = InstallContext::current();
    let InstallMethod::Standalone { release_dir } = &context.method else {
        return;
    };
    let Some(releases_dir) = release_dir.parent() else {
        return;
    };
    let count = match std::fs::read_dir(&releases_dir) {
        Ok(mut entries) => entries.try_fold(0usize, |count, entry| entry.map(|_| count + 1)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => Err(err),
    };
    match count {
        Ok(count) => details.push(format!(
            "standalone release cache: {count} entries in {}",
            releases_dir.display()
        )),
        Err(err) => details.push(format!(
            "standalone release cache: incomplete scan of {} ({err})",
            releases_dir.display()
        )),
    }
}
