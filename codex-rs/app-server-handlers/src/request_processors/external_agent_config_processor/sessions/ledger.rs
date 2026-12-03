use super::now_unix_seconds;
use codex_file_system::resolve_symlink_write_paths;
use codex_file_system::write_credential_bytes_durably;
use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

const SESSION_IMPORT_LEDGER_FILE: &str = "external_agent_session_imports.json";
const SESSION_IMPORT_LEDGER_LOCK_FILE: &str = "external_agent_session_imports.lock";
const SESSION_IMPORT_LEDGER_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
// The journal occupies the old ledger path and is deliberately not JSON. Old
// binaries must fail to load it, not mistake it for an empty or frozen ledger.
const JOURNAL_MAGIC: &[u8] = b"codex-external-session-import-journal-v1\n";
const JOURNAL_HEADER_LEN: u64 = JOURNAL_MAGIC.len() as u64 + 16 + 8;
const EMPTY_LEGACY_LEDGER: &[u8] = br#"{"records":[]}"#;

#[derive(Deserialize)]
struct LegacyLedger {
    records: Vec<ImportedExternalAgentSessionRecord>,
    #[serde(default)]
    reservations: Vec<ImportedExternalAgentSessionReservation>,
}

#[derive(Serialize, Deserialize)]
struct ImportedExternalAgentSessionReservation {
    source_path: PathBuf,
    content_sha256: String,
    imported_thread_id: ThreadId,
}

#[derive(Serialize, Deserialize)]
struct ImportedExternalAgentSessionRecord {
    source_path: PathBuf,
    content_sha256: String,
    imported_thread_id: ThreadId,
    imported_at: i64,
}

type FingerprintIndex = HashMap<PathBuf, HashMap<String, ThreadId>>;

#[derive(Default)]
pub(super) struct ImportedExternalAgentSessionLedger {
    records: FingerprintIndex,
    reservations: FingerprintIndex,
}

pub(super) type SessionFingerprint<'a> = (&'a Path, &'a str);
pub(super) type ReservedThread = (ThreadId, bool);

fn lookup(index: &FingerprintIndex, (path, hash): SessionFingerprint<'_>) -> Option<ThreadId> {
    index.get(path)?.get(hash).copied()
}

impl ImportedExternalAgentSessionLedger {
    pub(super) fn contains_source(&self, source_path: &Path) -> bool {
        self.records.contains_key(source_path)
    }

    pub(super) fn contains_fingerprint(&self, source_path: &Path, content_sha256: &str) -> bool {
        lookup(&self.records, (source_path, content_sha256)).is_some()
    }

    fn from_legacy(raw: &[u8]) -> io::Result<Self> {
        let legacy: LegacyLedger = serde_json::from_slice(raw).map_err(invalid_ledger)?;
        let mut ledger = Self::default();
        // Keep the legacy bytes verbatim in the journal base. Index the first
        // matching identity, just as the legacy lookups did.
        for record in legacy.records {
            ledger
                .records
                .entry(record.source_path)
                .or_default()
                .entry(record.content_sha256)
                .or_insert(record.imported_thread_id);
        }
        for reservation in legacy.reservations {
            ledger
                .reservations
                .entry(reservation.source_path)
                .or_default()
                .entry(reservation.content_sha256)
                .or_insert(reservation.imported_thread_id);
        }
        Ok(ledger)
    }

    fn needs_completion(
        &self,
        fingerprint: SessionFingerprint<'_>,
        id: ThreadId,
    ) -> io::Result<bool> {
        if let Some(existing) = lookup(&self.records, fingerprint) {
            return if existing == id {
                Ok(false)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "session fingerprint already belongs to a different imported thread",
                ))
            };
        }
        if lookup(&self.reservations, fingerprint) != Some(id) {
            return Err(invalid_ledger(
                "session completion does not own its durable reservation",
            ));
        }
        Ok(true)
    }

    fn apply(&mut self, transaction: LedgerTransaction) {
        if let Some(record) = transaction.completion {
            if let Some(hashes) = self.reservations.get_mut(&record.source_path) {
                hashes.remove(&record.content_sha256);
                if hashes.is_empty() {
                    self.reservations.remove(&record.source_path);
                }
            }
            self.records
                .entry(record.source_path)
                .or_default()
                .insert(record.content_sha256, record.imported_thread_id);
        }
        if let Some(reservation) = transaction.reservation {
            self.reservations
                .entry(reservation.source_path)
                .or_default()
                .insert(reservation.content_sha256, reservation.imported_thread_id);
        }
    }

    fn replay(&mut self, transaction: LedgerTransaction) -> io::Result<()> {
        if transaction.completion.is_none() && transaction.reservation.is_none() {
            return Err(invalid_ledger("empty journal transaction"));
        }
        if let Some(record) = &transaction.completion
            && !self.needs_completion(
                (&record.source_path, &record.content_sha256),
                record.imported_thread_id,
            )?
        {
            return Err(invalid_ledger("duplicate journal completion"));
        }
        if let Some(reservation) = &transaction.reservation {
            let fingerprint = (
                reservation.source_path.as_path(),
                reservation.content_sha256.as_str(),
            );
            if lookup(&self.records, fingerprint).is_some()
                || lookup(&self.reservations, fingerprint).is_some()
            {
                return Err(invalid_ledger("duplicate journal reservation"));
            }
        }
        self.apply(transaction);
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct LedgerTransaction {
    completion: Option<ImportedExternalAgentSessionRecord>,
    reservation: Option<ImportedExternalAgentSessionReservation>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct CommitManifest {
    journal_id: Uuid,
    committed_end: u64,
    // An initial manifest exposes only the legacy base. An active manifest
    // proves a writer finished the durable journal cutover before appending.
    active: bool,
}

struct LoadedLedger {
    index: ImportedExternalAgentSessionLedger,
    storage: LedgerStorage,
}

enum LedgerStorage {
    Legacy(Vec<u8>),
    Journal {
        manifest: CommitManifest,
        // Set only on opening an unsealed migration. Before the first append,
        // re-publish its unchanged base to confirm the durable name cutover.
        unsealed_base: Option<Vec<u8>>,
        commit_confirmed: bool,
    },
}

/// The file descriptor owns the cross-process lock until persistence and ledger
/// publication have both settled. A process crash releases it, not its reservation.
pub(super) struct SessionImportLedgerGuard {
    _lock_file: File,
    path: PathBuf,
    snapshot: Option<LoadedLedger>,
}

impl SessionImportLedgerGuard {
    fn index(&self) -> io::Result<&ImportedExternalAgentSessionLedger> {
        Ok(&self.snapshot.as_ref().ok_or_else(ledger_unavailable)?.index)
    }

    pub(super) fn contains_fingerprint(
        &self,
        source_path: &Path,
        content_sha256: &str,
    ) -> io::Result<bool> {
        Ok(self
            .index()?
            .contains_fingerprint(source_path, content_sha256))
    }

    pub(super) fn contains_source(&self, source_path: &Path) -> io::Result<bool> {
        Ok(self.index()?.contains_source(source_path))
    }

    /// Co-publish an already-durable thread's completion and the next reservation.
    /// The next thread cannot persist until its reservation is durable.
    pub(super) fn publish(
        &mut self,
        completion: Option<(SessionFingerprint<'_>, ThreadId)>,
        next: Option<SessionFingerprint<'_>>,
    ) -> (io::Result<()>, io::Result<Option<ReservedThread>>) {
        let mut transaction = LedgerTransaction::default();
        let mut completed = completion.map_or(Ok(()), |(fingerprint, id)| {
            self.stage_completion(fingerprint, id, &mut transaction)
        });
        let mut reserved = next.map_or(Ok(None), |(path, hash)| {
            let index = self.index()?;
            if lookup(&index.records, (path, hash)).is_some()
                || completion.is_some_and(|(fingerprint, _)| {
                    fingerprint == (path, hash) && transaction.completion.is_some()
                })
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "session fingerprint is already imported",
                ));
            }
            if let Some(id) = lookup(&index.reservations, (path, hash)) {
                return Ok(Some((id, true)));
            }
            let id = ThreadId::new();
            transaction.reservation = Some(ImportedExternalAgentSessionReservation {
                source_path: path.to_path_buf(),
                content_sha256: hash.to_string(),
                imported_thread_id: id,
            });
            Ok(Some((id, false)))
        });

        let new_completion = transaction.completion.is_some();
        let new_reservation = transaction.reservation.is_some();
        if new_completion || new_reservation {
            if let Err(error) = self.commit_or_reload(transaction) {
                if new_completion {
                    // The next reservation must not prevent recording the
                    // already-durable thread. An uncertain combined commit
                    // may already be installed; confirm it instead of adding
                    // a duplicate completion.
                    completed = if new_reservation {
                        self.finish_completion(completion)
                    } else {
                        Err(io::Error::new(error.kind(), error.to_string()))
                    };
                } else if completed.is_ok() && completion.is_some() {
                    completed = self.finish_completion(completion);
                }
                if new_reservation {
                    reserved = Err(error);
                } else if let (Ok(Some((id, true))), Some(fingerprint)) = (&reserved, next) {
                    // A formerly durable reservation is still usable if
                    // reconciliation found the same owner and confirmed it.
                    let id = *id;
                    reserved = self
                        .confirm_reservation(fingerprint, id)
                        .map(|()| Some((id, true)));
                }
            }
        } else if (completed.is_ok() && completion.is_some() || matches!(reserved, Ok(Some(_))))
            && let Err(error) = self.confirm_or_reload()
        {
            if completed.is_ok() && completion.is_some() {
                completed = Err(io::Error::new(error.kind(), error.to_string()));
            }
            if matches!(reserved, Ok(Some(_))) {
                reserved = Err(error);
            }
        }
        (completed, reserved)
    }

    fn stage_completion(
        &self,
        (path, hash): SessionFingerprint<'_>,
        id: ThreadId,
        transaction: &mut LedgerTransaction,
    ) -> io::Result<()> {
        if self.index()?.needs_completion((path, hash), id)? {
            transaction.completion = Some(ImportedExternalAgentSessionRecord {
                source_path: path.to_path_buf(),
                content_sha256: hash.to_string(),
                imported_thread_id: id,
                imported_at: now_unix_seconds(),
            });
        }
        Ok(())
    }

    fn finish_completion(
        &mut self,
        completion: Option<(SessionFingerprint<'_>, ThreadId)>,
    ) -> io::Result<()> {
        let Some((fingerprint, id)) = completion else {
            return Ok(());
        };
        let mut transaction = LedgerTransaction::default();
        self.stage_completion(fingerprint, id, &mut transaction)?;
        if transaction.completion.is_some() {
            self.commit_or_reload(transaction)
        } else {
            self.confirm_or_reload()
        }
    }

    fn confirm_reservation(
        &mut self,
        fingerprint: SessionFingerprint<'_>,
        id: ThreadId,
    ) -> io::Result<()> {
        if lookup(&self.index()?.reservations, fingerprint) != Some(id) {
            return Err(invalid_ledger(
                "the reserved thread changed after a publication failure",
            ));
        }
        self.confirm_or_reload()
    }

    fn commit_or_reload(&mut self, transaction: LedgerTransaction) -> io::Result<()> {
        let result = self
            .snapshot
            .as_mut()
            .ok_or_else(ledger_unavailable)?
            .commit(&self.path, transaction);
        result.map_err(|error| self.reload_after_error(error))
    }

    fn confirm_or_reload(&mut self) -> io::Result<()> {
        let result = self
            .snapshot
            .as_mut()
            .ok_or_else(ledger_unavailable)?
            .confirm_commit(&self.path);
        result.map_err(|error| self.reload_after_error(error))
    }

    fn reload_after_error(&mut self, error: io::Error) -> io::Error {
        // Replacement can report an error after becoming visible. Consult
        // the authoritative pair and never append from an unconfirmed offset.
        match load_snapshot(&self.path, &|| Ok(())) {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                error
            }
            Err(reload_error) => {
                self.snapshot = None;
                io::Error::new(
                    error.kind(),
                    format!("{error}; failed to reload the import ledger: {reload_error}"),
                )
            }
        }
    }
}

impl LoadedLedger {
    fn commit(&mut self, path: &Path, transaction: LedgerTransaction) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&transaction).map_err(io::Error::other)?;
        bytes.push(b'\n');
        if let LedgerStorage::Legacy(base) = &self.storage {
            match read_manifest(path) {
                Ok(manifest) if !manifest.active => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => return Err(invalid_ledger("active manifest has no matching journal")),
                Err(error) => return Err(error),
            }
            // An append must be allowed by the ledger's existing permissions.
            // Fail before disabling the old format if the legacy file cannot
            // be written without replacing it via the parent directory.
            match OpenOptions::new().write(true).open(path) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let manifest = CommitManifest {
                journal_id: Uuid::now_v7(),
                committed_end: JOURNAL_HEADER_LEN + base.len() as u64,
                active: false,
            };
            // The prepared manifest is dormant while the old file is still
            // JSON. Replace that file only after both it and the new journal
            // base's staging bytes satisfy the durable writer's barriers.
            write_manifest(path, manifest)?;
            write_journal_base(path, manifest.journal_id, base)?;
            self.storage = LedgerStorage::Journal {
                manifest,
                unsealed_base: None,
                commit_confirmed: false,
            };
        }
        let LedgerStorage::Journal {
            manifest,
            unsealed_base,
            commit_confirmed,
        } = &mut self.storage
        else {
            return Err(invalid_ledger(
                "journal initialization did not install a journal",
            ));
        };
        if let Some(base) = unsealed_base {
            // A prior cutover may have returned an error after replacement,
            // or stopped immediately after it. No events are committed yet.
            write_journal_base(path, manifest.journal_id, base)?;
            *unsealed_base = None;
        }

        let end = manifest.committed_end;
        let new_end = end
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid_ledger("journal offset overflow"))?;
        let mut journal = OpenOptions::new().read(true).write(true).open(path)?;
        let len = journal.metadata()?.len();
        if len < end {
            return Err(invalid_ledger(
                "journal is shorter than its committed offset",
            ));
        }
        // Only the locked writer can discard a tail, and only beyond the last
        // published offset. A lock-free reader may still hold any older offset.
        if len > end {
            journal.set_len(end)?;
        }
        journal.seek(SeekFrom::Start(end))?;
        journal.write_all(&bytes)?;
        journal.sync_all()?;
        let next = CommitManifest {
            committed_end: new_end,
            active: true,
            ..*manifest
        };
        write_manifest(path, next)?;
        *manifest = next;
        *commit_confirmed = true;
        self.index.apply(transaction);
        Ok(())
    }

    fn confirm_commit(&mut self, path: &Path) -> io::Result<()> {
        if let LedgerStorage::Journal {
            manifest,
            commit_confirmed,
            ..
        } = &mut self.storage
            && manifest.active
            && !*commit_confirmed
        {
            // A reused reservation or completion might come from a manifest
            // replacement that was visible before its parent sync settled.
            write_manifest(path, *manifest)?;
            *commit_confirmed = true;
        }
        Ok(())
    }
}

fn ledger_unavailable() -> io::Error {
    io::Error::other(
        "external agent session import ledger could not be read after a publication failure",
    )
}

fn invalid_ledger(detail: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid external agent session import ledger: {detail}"),
    )
}

fn manifest_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".commit");
    path.with_file_name(name)
}

fn read_manifest(path: &Path) -> io::Result<CommitManifest> {
    let raw = fs::read(manifest_path(path))?;
    serde_json::from_slice(&raw).map_err(invalid_ledger)
}

fn write_manifest(path: &Path, manifest: CommitManifest) -> io::Result<()> {
    let bytes = serde_json::to_vec(&manifest).map_err(io::Error::other)?;
    // This atomic writer uses a Unix parent sync or a Windows write-through
    // rename, and preserves the existing destination security.
    write_credential_bytes_durably(&manifest_path(path), &bytes)
}

fn write_journal_base(path: &Path, id: Uuid, base: &[u8]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(JOURNAL_HEADER_LEN as usize + base.len());
    bytes.extend_from_slice(JOURNAL_MAGIC);
    bytes.extend_from_slice(id.as_bytes());
    bytes.extend_from_slice(&(base.len() as u64).to_le_bytes());
    bytes.extend_from_slice(base);
    write_credential_bytes_durably(path, &bytes)
}

pub(super) fn load_import_ledger(
    codex_home: &Path,
    cancellation: &tokio_util::sync::CancellationToken,
) -> io::Result<ImportedExternalAgentSessionLedger> {
    let check_cancel = || super::super::files::check_cancel(cancellation);
    check_cancel()?;
    let path = resolve_symlink_write_paths(&import_ledger_path(codex_home))?.write_path;
    // Detection opens a snapshot and reads only its manifest's immutable
    // prefix. It never acquires the writer lock, truncates, or migrates.
    let snapshot = load_snapshot(&path, &check_cancel)?;
    check_cancel()?;
    Ok(snapshot.index)
}

fn load_snapshot(
    path: &Path,
    check_cancel: &impl Fn() -> io::Result<()>,
) -> io::Result<LoadedLedger> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // If the manifest is active, a concurrent first cutover may have
            // just installed the file. Otherwise its absence is corruption.
            match read_manifest(path) {
                Ok(manifest) if manifest.active => File::open(path)?,
                Ok(_) => return empty_snapshot(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return empty_snapshot(),
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    let mut file = file;
    let mut prefix = Vec::new();
    (&mut file)
        .take(JOURNAL_MAGIC.len() as u64)
        .read_to_end(&mut prefix)?;
    if prefix.as_slice() != JOURNAL_MAGIC {
        file.read_to_end(&mut prefix)?;
        drop(file);
        let index = ImportedExternalAgentSessionLedger::from_legacy(&prefix)?;
        return Ok(LoadedLedger {
            index,
            storage: LedgerStorage::Legacy(prefix),
        });
    }

    // Choose the offset *before* opening the journal we will consume. An
    // interrupted cutover can re-publish the same base over the probe's file
    // while a reader is paused. That older handle cannot serve a newer offset.
    drop(file);
    let manifest = read_manifest(path)?;
    let file = File::open(path)?;
    if file.metadata()?.len() < manifest.committed_end {
        return Err(invalid_ledger(
            "journal is shorter than its committed offset",
        ));
    }
    let mut reader = BufReader::new(file.take(manifest.committed_end));
    let mut magic = [0; JOURNAL_MAGIC.len()];
    let mut id = [0; 16];
    let mut base_len = [0; 8];
    reader.read_exact(&mut magic)?;
    reader.read_exact(&mut id)?;
    reader.read_exact(&mut base_len)?;
    let base_len = u64::from_le_bytes(base_len);
    let base_end = JOURNAL_HEADER_LEN
        .checked_add(base_len)
        .ok_or_else(|| invalid_ledger("journal base offset overflow"))?;
    if magic.as_slice() != JOURNAL_MAGIC
        || manifest.journal_id != Uuid::from_bytes(id)
        || manifest.committed_end < base_end
        || manifest.active != (manifest.committed_end > base_end)
    {
        return Err(invalid_ledger("journal does not match its commit manifest"));
    }

    let mut base = Vec::new();
    (&mut reader).take(base_len).read_to_end(&mut base)?;
    if base.len() as u64 != base_len {
        return Err(invalid_ledger("journal base is truncated"));
    }
    let mut index = ImportedExternalAgentSessionLedger::from_legacy(&base)?;
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        check_cancel()?;
        if line.last() != Some(&b'\n') {
            return Err(invalid_ledger("committed journal transaction is truncated"));
        }
        let transaction = serde_json::from_slice(&line).map_err(invalid_ledger)?;
        index.replay(transaction)?;
        line.clear();
    }
    if reader.get_ref().limit() != 0 {
        return Err(invalid_ledger("committed journal prefix is truncated"));
    }
    Ok(LoadedLedger {
        index,
        storage: LedgerStorage::Journal {
            manifest,
            unsealed_base: (!manifest.active).then_some(base),
            commit_confirmed: false,
        },
    })
}

fn empty_snapshot() -> io::Result<LoadedLedger> {
    Ok(LoadedLedger {
        index: ImportedExternalAgentSessionLedger::default(),
        storage: LedgerStorage::Legacy(EMPTY_LEGACY_LEDGER.to_vec()),
    })
}

pub(super) fn lock_import_ledger(
    codex_home: &Path,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> io::Result<SessionImportLedgerGuard> {
    let check_cancel = || cancellation.map_or(Ok(()), super::super::files::check_cancel);
    let lock_file = lock_import_ledger_file(codex_home, &check_cancel)?;
    check_cancel()?;
    let path = resolve_symlink_write_paths(&import_ledger_path(codex_home))?.write_path;
    let snapshot = load_snapshot(&path, &check_cancel)?;
    check_cancel()?;
    Ok(SessionImportLedgerGuard {
        _lock_file: lock_file,
        path,
        snapshot: Some(snapshot),
    })
}

fn lock_import_ledger_file(
    codex_home: &Path,
    mut check_before_attempt: impl FnMut() -> io::Result<()>,
) -> io::Result<File> {
    fs::create_dir_all(codex_home)?;
    let lock_path = codex_home.join(SESSION_IMPORT_LEDGER_LOCK_FILE);
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    loop {
        check_before_attempt()?;
        match fs2::FileExt::try_lock_exclusive(&lock_file) {
            Ok(()) => return Ok(lock_file),
            Err(err) if err.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                std::thread::sleep(SESSION_IMPORT_LEDGER_LOCK_RETRY_INTERVAL);
            }
            Err(err) => return Err(err),
        }
    }
}

fn import_ledger_path(codex_home: &Path) -> PathBuf {
    codex_home.join(SESSION_IMPORT_LEDGER_FILE)
}
