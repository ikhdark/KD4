use super::super::files::check_cancel;
use super::ExternalAgentSessionMigration;
use super::ledger::load_import_ledger;
use super::now_unix_seconds;
use super::records::session_content_sha256;
use super::records::summarize_session;
use super::records::validate_session_source;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const SESSION_IMPORT_MAX_COUNT: usize = 50;
const SESSION_IMPORT_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub fn detect_recent_sessions(
    external_agent_home: &Path,
    codex_home: &Path,
    cancellation: &CancellationToken,
) -> io::Result<Vec<ExternalAgentSessionMigration>> {
    check_cancel(cancellation)?;
    let projects_root = external_agent_home.join("projects");
    if !projects_root.is_dir() {
        return Ok(Vec::new());
    }
    let projects_root = fs::canonicalize(projects_root)?;

    let now = now_unix_seconds();
    let ledger = load_import_ledger(codex_home, cancellation)?;
    let mut file_candidates = Vec::new();
    for project_entry in fs::read_dir(&projects_root)? {
        check_cancel(cancellation)?;
        let Ok(project_entry) = project_entry else {
            continue;
        };
        let project_path = project_entry.path();
        if !project_path.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(project_path) else {
            continue;
        };
        for entry in entries {
            check_cancel(cancellation)?;
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            // Follow aliases here; canonical confinement and the opened file
            // type are checked again before reading.
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(modified_at) = metadata.modified() else {
                continue;
            };
            let Ok(modified_at) = modified_at.duration_since(std::time::UNIX_EPOCH) else {
                continue;
            };
            if (modified_at.as_secs() as i64)
                < now.saturating_sub(SESSION_IMPORT_MAX_AGE.as_secs() as i64)
            {
                continue;
            }
            let Ok(modified_at_nanos) = i64::try_from(modified_at.as_nanos()) else {
                continue;
            };
            file_candidates.push((modified_at_nanos, path));
        }
    }

    file_candidates.sort_unstable_by(
        |(left_modified_at, left_path), (right_modified_at, right_path)| {
            right_modified_at
                .cmp(left_modified_at)
                .then_with(|| left_path.cmp(right_path))
        },
    );
    let mut migrations = Vec::new();
    let mut seen_sources = std::collections::HashSet::new();
    for (_modified_at, path) in file_candidates {
        check_cancel(cancellation)?;
        // Resolve only candidates reached before the result limit, but still use
        // canonical identities for every ledger lookup.
        let Ok(source_path) = fs::canonicalize(&path) else {
            continue;
        };
        if validate_session_source(&projects_root, &source_path).is_err()
            || !seen_sources.insert(source_path.clone())
        {
            continue;
        }
        // Content identity, not modification time, decides whether this version was imported.
        if ledger.contains_source(&source_path) {
            match session_content_sha256(&projects_root, &source_path, cancellation) {
                Ok(content_sha256)
                    if ledger.contains_fingerprint(&source_path, &content_sha256) =>
                {
                    continue;
                }
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        let Ok(Some(summary)) = summarize_session(&projects_root, &source_path, cancellation)
        else {
            continue;
        };
        let migration = summary.migration;
        if !migration.cwd.is_dir() {
            continue;
        }
        migrations.push(migration);
        if migrations.len() == SESSION_IMPORT_MAX_COUNT {
            break;
        }
    }

    check_cancel(cancellation)?;
    Ok(migrations)
}
