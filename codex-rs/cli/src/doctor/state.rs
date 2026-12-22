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

pub(super) async fn state_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    let mut failures = Vec::new();
    for (label, path) in [
        ("CODEX_HOME", config.codex_home.as_path()),
        ("log dir", config.log_dir.as_path()),
        ("sqlite home", config.sqlite_home.as_path()),
    ] {
        if !path_readiness(&mut details, label, path).await {
            failures.push(format!(
                "{label}: path is inaccessible or is not a directory"
            ));
        }
    }
    let mut corrupt_remedies = Vec::new();
    let databases = codex_state::runtime_db_paths(&config.sqlite_home);
    let mut databases_healthy = !databases.is_empty();
    for db in databases {
        let integrity = sqlite_integrity_detail(&mut details, &mut failures, db.label, &db.path).await;
        databases_healthy &= integrity == DbIntegrity::Healthy;
        if integrity == DbIntegrity::Corrupt {
            let recovery = match db.label {
                "state DB" => {
                    "Restart can reconstruct some rollout metadata, but reconstruction may be incomplete and does not restore unrelated database contents."
                }
                _ => {
                    "Restart can create a fresh database, but historical logs are not reconstructed. Restore required history from a verified backup."
                }
            };
            corrupt_remedies.push(format!("{} ({}): preserve a backup of the damaged database and its SQLite sidecars before recovery. {recovery} Keep the backup.", db.label, db.path.display()));
        }
    }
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
    if !corrupt_remedies.is_empty() {
        check = check.remediation(corrupt_remedies.join(" "));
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
    Unverified,
}

async fn sqlite_integrity_detail(
    details: &mut Vec<String>,
    failures: &mut Vec<String>,
    label: &str,
    path: &Path,
) -> DbIntegrity {
    details.push(format!("{label}: {}", path.display()));
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            failures.push(format!(
                "{label} integrity: {} is not a regular database file",
                path.display()
            ));
            return DbIntegrity::Unverified;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push(format!("{label} integrity: skipped (missing)"));
            return DbIntegrity::Unverified;
        }
        Err(err) => {
            failures.push(format!("{label} integrity: {} ({err})", path.display()));
            return DbIntegrity::Unverified;
        }
    }
    match codex_state::sqlite_integrity_check(path).await {
        Ok(rows) if !rows.is_empty() && rows.iter().all(|row| row == "ok") => {
            details.push(format!("{label} integrity: ok"));
            DbIntegrity::Healthy
        }
        Ok(rows) => {
            failures.push(format!("{label} integrity: {}", rows.join("; ")));
            DbIntegrity::Corrupt
        }
        Err(err) => {
            let detail = err.to_string();
            let corrupt = !codex_state::sqlite_error_detail_is_lock(&detail)
                && codex_state::sqlite_error_detail_is_corruption(&detail);
            failures.push(format!("{label} integrity: {detail}"));
            if corrupt { DbIntegrity::Corrupt } else { DbIntegrity::Unverified }
        }
    }
}

fn rollout_stats_details(details: &mut Vec<String>, codex_home: &Path) {
    let active = collect_rollout_stats(&codex_home.join(codex_rollout::SESSIONS_SUBDIR));
    let archived = collect_rollout_stats(&codex_home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR));
    push_rollout_stats_detail(details, "active rollout files", active);
    push_rollout_stats_detail(details, "archived rollout files", archived);
}

fn push_rollout_stats_detail(details: &mut Vec<String>, label: &str, stats: RolloutStats) {
    match stats.error {
        Some(error) => details.push(format!(
            "{label}: incomplete scan ({} files, {} total bytes counted; {error})",
            stats.files, stats.total_bytes
        )),
        None => details.push(format!(
            "{label}: {} files, {} total bytes, {} average bytes",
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
        .detail(format!("CODEX_HOME: {}", path.display())),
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
    let InstallMethod::Standalone { release_dir, .. } = &context.method else {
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
