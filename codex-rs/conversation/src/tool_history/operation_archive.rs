//! Store and authenticate per-thread operation attempts independently of ledger replay.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use sha2::Digest;
use sha2::Sha256;

use crate::digest_writer::DigestWriter;
use crate::operation_history::{ArchivedOperationAttempt, OperationAttempt};

use super::ToolHistoryState;
use super::sha256;

fn operation_archive_path(codex_home: &Path, thread_id: &str) -> Result<std::path::PathBuf, String> {
    let id = codex_protocol::ThreadId::try_from(thread_id)
        .map_err(|_| "invalid operation archive thread id")?;
    Ok(codex_home.join("tool-history").join(format!("{id}.attempts")))
}

fn open_operation_archive_for_append(path: &Path, read: bool) -> Result<Option<std::fs::File>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err("indirect operation archive".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(read).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: never follow a replaced leaf.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path).map_err(|error| error.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if file.metadata().map_err(|error| error.to_string())?.file_attributes()
            & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err("indirect operation archive".into());
        }
    }
    Ok(Some(file))
}

fn publish_operation_archive_file(
    staged: tempfile::NamedTempFile,
    path: &Path,
    directory: &Path,
) -> Result<(), String> {
    staged.as_file().sync_all().map_err(|error| error.to_string())?;
    codex_file_system::persist_synced_file(staged, path, directory)
        .map_err(|error| error.to_string())
}

/// Original records are private ranges in the per-thread archive. Write and
/// sync the exact bytes before returning a locator eligible for the journal.
fn archive_operation_attempt_blocking(
    path: &Path,
    attempt: &OperationAttempt,
) -> Result<Option<ArchivedOperationAttempt>, String> {
    if attempt.archived_original().is_some() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(attempt).map_err(|error| error.to_string())?;
    let directory = path.parent().ok_or("operation archive has no parent directory")?;
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let _transaction = codex_file_system::acquire_atomic_write_lock(path).map_err(|error| error.to_string())?;
    let offset = if let Some(mut file) = open_operation_archive_for_append(path, /*read*/ false)? {
        let offset = file.metadata().map_err(|error| error.to_string())?.len();
        file.write_all(&bytes).and_then(|()| file.sync_all()).map_err(|error| error.to_string())?;
        offset
    } else {
        let mut staged = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
        staged.as_file_mut().write_all(&bytes).map_err(|error| error.to_string())?;
        publish_operation_archive_file(staged, path, directory)?;
        0
    };
    Ok(Some(ArchivedOperationAttempt {
        offset,
        bytes: bytes.len() as u64,
        sha256: sha256(&bytes),
    }))
}

pub async fn archive_operation_attempt(
    codex_home: &Path,
    thread_id: &str,
    attempt: OperationAttempt,
    session_owner: Option<Arc<dyn Send + Sync>>,
) -> OperationAttempt {
    if !attempt.needs_archive() || session_owner.is_none() {
        return attempt;
    }
    let path = match operation_archive_path(codex_home, thread_id) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(target: "codex_conversation::tool_history::persistence", %error, "retaining inline operation attempt");
            return attempt;
        }
    };
    let attempt = Arc::new(attempt);
    let writing = Arc::clone(&attempt);
    let result = tokio::task::spawn_blocking(move || {
        let _session_owner = session_owner;
        archive_operation_attempt_blocking(&path, &writing)
    }).await;
    let mut attempt = Arc::unwrap_or_clone(attempt);
    // Disk or worker failure must not erase uncertain owner recovery.
    match result {
        Ok(Ok(Some(original))) => attempt.archive(original),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => tracing::warn!(target: "codex_conversation::tool_history::persistence", %error, "retaining inline operation attempt"),
        Err(error) => tracing::warn!(target: "codex_conversation::tool_history::persistence", %error, "operation archive worker interrupted; retaining inline attempt"),
    }
    attempt
}

pub(super) fn migrate_operation_attempts(
    codex_home: &Path,
    thread_id: &str,
    state: ToolHistoryState,
) -> Result<ToolHistoryState, String> {
    if state.operation_attempts.is_empty() {
        return Ok(state);
    }
    let path = operation_archive_path(codex_home, thread_id)?;
    migrate_operation_attempts_at(&path, state, |staged, archive| {
        std::io::copy(staged, archive)
    })
}

fn migrate_operation_attempts_at(
    path: &Path,
    mut state: ToolHistoryState,
    append: impl FnOnce(&mut std::fs::File, &mut std::fs::File) -> std::io::Result<u64>,
) -> Result<ToolHistoryState, String> {
    let mut batch = None;
    for (operation, attempts) in &mut state.operation_attempts {
        attempts.try_archive(operation, |attempt| {
            let batch = match &mut batch {
                Some(batch) => batch,
                batch @ None => batch.insert(OperationMigrationBatch::open(path)?),
            };
            attempt.archive(batch.stage(attempt)?);
            Ok(())
        })?;
    }
    if let Some(batch) = batch {
        batch.commit(append)?;
    }
    Ok(state)
}

/// Migration alone needs to re-find durable bytes after losing its checkpoint
/// publication race or being interrupted. Persist planned locators before any
/// append. The plan is never a read authority: reuse checks the exact digest
/// against the archive and commit flushes even an all-reused batch.
struct OperationMigrationBatch<'a> {
    path: &'a Path,
    directory: &'a Path,
    _transaction: codex_file_system::AtomicWriteLock,
    archive: Option<std::fs::File>,
    // Find duplicates in both the existing archive and the staged suffix.
    plan: BTreeMap<String, u64>,
    staged_digests: BTreeSet<String>,
    staged: Option<tempfile::NamedTempFile>,
    start: u64,
    end: u64,
}

impl<'a> OperationMigrationBatch<'a> {
    fn open(path: &'a Path) -> Result<Self, String> {
        let directory = path.parent().ok_or("operation archive has no parent directory")?;
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        let transaction = codex_file_system::acquire_atomic_write_lock(path)
            .map_err(|error| error.to_string())?;
        let archive = open_operation_archive_for_append(path, /*read*/ true)?;
        let start = archive.as_ref().map(std::fs::File::metadata).transpose()
            .map_err(|error| error.to_string())?.map_or(0, |metadata| metadata.len());
        let plan = match codex_file_system::open_regular_file_no_follow(&path.with_extension("attempts-migration")) {
            Ok(file) => match serde_json::from_reader(BufReader::new(file)) {
                Ok(plan) => plan,
                Err(error) if !error.is_io() => {
                    // This is only a deduplication hint. Retain the archive and
                    // rebuild the plan from inline records without trusting any
                    // malformed offsets or overwriting existing archive bytes.
                    tracing::warn!(target: "codex_conversation::tool_history::persistence", "rebuilding malformed operation archive migration plan");
                    BTreeMap::new()
                }
                Err(error) => return Err(error.to_string()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.to_string()),
        };
        Ok(Self {
            path,
            directory,
            _transaction: transaction,
            archive,
            plan,
            staged_digests: BTreeSet::new(),
            staged: None,
            start,
            end: start,
        })
    }

    fn stage(&mut self, attempt: &OperationAttempt) -> Result<ArchivedOperationAttempt, String> {
        let bytes = serde_json::to_vec(attempt).map_err(|error| error.to_string())?;
        let mut record = ArchivedOperationAttempt {
            offset: self.end,
            bytes: bytes.len() as u64,
            sha256: sha256(&bytes),
        };
        if let Some(&offset) = self.plan.get(&record.sha256) {
            record.offset = offset;
            if self.staged_digests.contains(&record.sha256)
                || (record.end().is_some_and(|end| end <= self.start)
                    && self.archive.as_mut().is_some_and(|file| {
                        verify_operation_attempt_range(file, &record).is_ok()
                    }))
            {
                return Ok(record);
            }
            // An interrupted partial write or replaced archive is not proof of
            // these bytes. Preserve existing offsets and append a new copy.
            record.offset = self.end;
        }
        let staged = match &mut self.staged {
            Some(staged) => staged,
            staged @ None => staged.insert(
                tempfile::NamedTempFile::new_in(self.directory)
                    .map_err(|error| error.to_string())?,
            ),
        };
        self.end = record.end().ok_or("operation archive range overflow")?;
        staged.as_file_mut().write_all(&bytes).map_err(|error| error.to_string())?;
        self.staged_digests.insert(record.sha256.clone());
        self.plan.insert(record.sha256.clone(), record.offset);
        Ok(record)
    }

    fn commit(
        mut self,
        append: impl FnOnce(&mut std::fs::File, &mut std::fs::File) -> std::io::Result<u64>,
    ) -> Result<(), String> {
        if let Some(mut staged) = self.staged.take() {
            let mut plan = tempfile::NamedTempFile::new_in(self.directory)
                .map_err(|error| error.to_string())?;
            let mut buffer = BufWriter::new(plan.as_file_mut());
            serde_json::to_writer(&mut buffer, &self.plan).map_err(|error| error.to_string())?;
            buffer.flush().map_err(|error| error.to_string())?;
            drop(buffer);
            publish_operation_archive_file(plan, &self.path.with_extension("attempts-migration"), self.directory)?;
            if let Some(archive) = &mut self.archive {
                staged.as_file_mut().rewind().map_err(|error| error.to_string())?;
                let written = append(staged.as_file_mut(), archive).map_err(|error| error.to_string())?;
                if written != self.end - self.start {
                    return Err("incomplete operation archive migration".into());
                }
            } else {
                return publish_operation_archive_file(staged, self.path, self.directory);
            }
        }
        let archive = self.archive.ok_or("missing operation archive")?;
        archive.sync_all().map_err(|error| error.to_string())
    }
}

/// Check existence and extent before publishing references. Exact range
/// authentication belongs to the retrieval and fork consumers, so a normal
/// checkpoint never rereads all historical payload bytes.
pub(super) async fn validate_operation_archive_extent(
    home: &Path,
    thread_id: &str,
    state: &ToolHistoryState,
) -> Result<(), String> {
    let mut required = 0_u64;
    for record in state.operation_attempts.values().flat_map(crate::operation_history::OperationAttempts::iter)
        .filter_map(|attempt| attempt.archived_original())
    {
        required = required.max(record.end().ok_or("operation archive range overflow")?);
    }
    if required == 0 {
        return Ok(());
    }
    let path = operation_archive_path(home, thread_id)?;
    tokio::task::spawn_blocking(move || {
        let file = codex_file_system::open_regular_file_no_follow(&path)
            .map_err(|error| format!("operation attempt archive unavailable: {error}"))?;
        if file.metadata().map_err(|error| error.to_string())?.len() < required {
            return Err("incomplete operation attempt archive".into());
        }
        Ok(())
    }).await.map_err(|error| error.to_string())?
}

/// The new thread owns its archive independently, even if the source is
/// later retired. Copy only the referenced prefix and authenticate its rows
/// before any new checkpoint can name their ranges.
pub(super) async fn copy_operation_attempt_archive(
    codex_home: &Path,
    source_thread_id: &str,
    target_thread_id: &str,
    state: ToolHistoryState,
) -> Result<ToolHistoryState, String> {
    let source = operation_archive_path(codex_home, source_thread_id)?;
    let target = operation_archive_path(codex_home, target_thread_id)?;
    let home = codex_home.to_path_buf();
    let target_id = target_thread_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<_> = state.operation_attempts.values()
            .flat_map(crate::operation_history::OperationAttempts::iter)
            .filter_map(|attempt| attempt.archived_original())
            .collect();
        if !refs.is_empty() {
            let end = refs.iter().map(|record| record.end().ok_or("operation archive range overflow"))
                .collect::<Result<Vec<_>, _>>()?.into_iter().max().unwrap_or(0);
            let directory = target.parent().ok_or("operation archive has no parent directory")?;
            std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
            let _transaction = codex_file_system::acquire_atomic_write_lock(&target).map_err(|error| error.to_string())?;
            if target.try_exists().map_err(|error| error.to_string())? {
                // The archive may have committed before an interrupted fork
                // returned its checkpoint. Reuse only authenticated rows.
                let mut file = codex_file_system::open_regular_file_no_follow(&target)
                    .map_err(|error| error.to_string())?;
                for record in &refs {
                    verify_operation_attempt_range(&mut file, record)?;
                }
                drop(_transaction);
                return migrate_operation_attempts(&home, &target_id, state);
            }
            let mut reader = codex_file_system::open_regular_file_no_follow(&source)
                .map_err(|error| error.to_string())?;
            let mut staged = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
            if std::io::copy(&mut (&mut reader).take(end), staged.as_file_mut())
                .map_err(|error| error.to_string())? != end {
                return Err("incomplete source operation attempt archive".into());
            }
            for record in refs {
                verify_operation_attempt_range(staged.as_file_mut(), record)?;
            }
            staged.as_file().sync_all().map_err(|error| error.to_string())?;
            if target.try_exists().map_err(|error| error.to_string())? {
                return Err("target operation attempt archive already exists".into());
            }
            codex_file_system::persist_synced_file(staged, &target, directory).map_err(|error| error.to_string())?;
        }
        migrate_operation_attempts(&home, &target_id, state)
    }).await.map_err(|error| error.to_string())?
}

pub(super) async fn read_operation_attempt_original(
    codex_home: &Path,
    storage_thread_id: &str,
    attempt: Arc<OperationAttempt>,
) -> Result<OperationAttempt, String> {
    if attempt.archived_original().is_none() {
        return Ok(Arc::unwrap_or_clone(attempt));
    }
    let path = operation_archive_path(codex_home, storage_thread_id)?;
    tokio::task::spawn_blocking(move || {
        let mut file = codex_file_system::open_regular_file_no_follow(&path)
            .map_err(|error| error.to_string())?;
        let record = attempt.archived_original().ok_or("missing operation archive locator")?;
        let end = record.end().ok_or("operation archive range overflow")?;
        if file.metadata().map_err(|error| error.to_string())?.len() < end {
            return Err("incomplete operation attempt archive".into());
        }
        file.seek(SeekFrom::Start(record.offset)).map_err(|error| error.to_string())?;
        let mut buffer = Vec::new();
        file.take(record.bytes).read_to_end(&mut buffer).map_err(|error| error.to_string())?;
        if buffer.len() as u64 != record.bytes || sha256(&buffer) != record.sha256 {
            return Err("operation attempt archive range failed authentication".into());
        }
        let original: OperationAttempt = serde_json::from_slice(&buffer).map_err(|error| error.to_string())?;
        if original.thread_id != attempt.thread_id || original.turn_id != attempt.turn_id
            || original.call_id != attempt.call_id || original.operation != attempt.operation
            || original.archived_original().is_some()
        {
            return Err("operation attempt archive origin mismatch".into());
        }
        Ok(original)
    }).await.map_err(|error| error.to_string())?
}

fn verify_operation_attempt_range(
    file: &mut std::fs::File,
    record: &ArchivedOperationAttempt,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(record.offset)).map_err(|error| error.to_string())?;
    let mut digest = Sha256::new();
    let copied = std::io::copy(&mut file.take(record.bytes), &mut DigestWriter(&mut digest))
        .map_err(|error| error.to_string())?;
    if copied != record.bytes || hex::encode(digest.finalize()) != record.sha256 {
        return Err("operation attempt archive range failed authentication".into());
    }
    Ok(())
}
