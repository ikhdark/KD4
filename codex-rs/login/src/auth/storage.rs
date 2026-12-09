use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use crate::token_data::TokenData;
use codex_protocol::auth::AuthMode;

/// Expected structure for $CODEX_HOME/auth.json.
#[derive(Deserialize, Serialize, Clone, PartialEq)]
pub struct AuthDotJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_context: Option<OAuthContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for AuthDotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthDotJson")
            .field("auth_mode", &self.auth_mode)
            .field("has_oauth_context", &self.oauth_context.is_some())
            .field("last_refresh", &self.last_refresh)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

/// Explicit non-default OAuth provenance. Legacy records retain the default
/// issuer/client interpretation and the existing test endpoint overrides.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct OAuthContext {
    pub issuer: String,
    pub client_id: String,
}

impl OAuthContext {
    pub fn endpoint(&self, path: &str) -> std::io::Result<String> {
        let issuer = url::Url::parse(&self.issuer).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid stored OAuth issuer",
            )
        })?;
        if !matches!(issuer.scheme(), "https" | "http")
            || issuer.host_str().is_none()
            || !issuer.username().is_empty()
            || issuer.password().is_some()
            || issuer.query().is_some()
            || issuer.fragment().is_some()
            || self.client_id.trim().is_empty()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid stored OAuth context",
            ));
        }
        Ok(format!("{}{path}", self.issuer.trim_end_matches('/')))
    }
}

fn credential_json_error(context: &str, error: &serde_json::Error) -> std::io::Error {
    // Parser messages and their source chains can contain rejected credentials.
    // Retain only the category and location, never the original error payload.
    let kind = error.io_error_kind().unwrap_or(if error.is_eof() {
        std::io::ErrorKind::UnexpectedEof
    } else {
        std::io::ErrorKind::InvalidData
    });
    std::io::Error::new(
        kind,
        format!(
            "{context}: invalid credential JSON ({:?} at line {} column {})",
            error.classify(),
            error.line(),
            error.column(),
        ),
    )
}

pub(super) fn get_auth_file(codex_home: &Path) -> PathBuf {
    codex_home.join("auth.json")
}

const AUTH_FILE_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthFileSizeError {
    #[error("auth.json exceeds the 16 MiB limit; move it to a secure backup outside CODEX_HOME, then log in again")]
    Existing,
    #[error("new auth.json would exceed the 16 MiB limit; use smaller credentials")]
    Proposed,
}

impl AuthFileSizeError {
    pub(super) fn into_io(self) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, self)
    }

    pub fn from_io(error: &std::io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().copied()
    }
}

fn validate_existing_auth_file(path: &Path) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() > AUTH_FILE_MAX_BYTES as u64 => {
            Err(AuthFileSizeError::Existing.into_io())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("authentication changed before credential commit")]
struct AuthCommitChanged;

pub(super) fn same_managed_oauth_predecessor(a: &AuthDotJson, b: &AuthDotJson) -> bool {
    a.oauth_context == b.oauth_context && a.tokens == b.tokens
}

fn updated_managed_tokens(
    current: &AuthDotJson,
    expected: &AuthDotJson,
    update: &dyn Fn(&mut AuthDotJson),
) -> std::io::Result<AuthDotJson> {
    if current.tokens.is_none() || !same_managed_oauth_predecessor(current, expected) {
        return Err(auth_changed());
    }
    let mut next = current.clone();
    update(&mut next);
    Ok(next)
}

fn auth_changed() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, AuthCommitChanged)
}

pub(super) fn is_auth_changed(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<AuthCommitChanged>)
}

// The sole credential owner: `CODEX_HOME/auth.json`, fenced by the home's
// `auth-lifecycle` revision file and its `.auth-lifecycle.lock`.
//
// Lock order: home lifecycle -> linked file's lifecycle -> file writer. A
// physical auth.json can be a home lifecycle owner, but has no outgoing leaf
// alias of its own. If paths are being changed concurrently, bounded lock
// acquisition still cannot deadlock.
#[derive(Debug)]
pub(super) struct AuthStorage {
    home: PathBuf,
    observed: Mutex<Option<ObservedLifecycle>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObservedFile {
    target: PathBuf,
    revision: String,
    shared: bool,
}

#[derive(Clone, Debug)]
struct ObservedLifecycle {
    lifecycle: PathBuf,
    revision: String,
    file: Option<ObservedFile>,
}

impl ObservedLifecycle {
    fn public_id(&self) -> String {
        let Some(file) = &self.file else {
            return self.revision.clone();
        };
        if !file.shared {
            return self.revision.clone();
        }

        // A linked file contributes both its identity and its independent
        // revision; do not expose its filesystem path to callers.
        let mut digest = Sha256::new();
        digest.update(b"codex-auth-linked-file-v1\0");
        digest.update(self.revision.as_bytes());
        digest.update(b"\0");
        digest.update(file.revision.as_bytes());
        digest.update(b"\0");
        digest.update(file.target.as_os_str().as_encoded_bytes());
        hex::encode(digest.finalize())
    }
}

// Only wait for short overlap; a stuck writer remains visible as WouldBlock.
const AUTH_TRANSACTION_READ_WAIT: Duration = Duration::from_millis(250);
const AUTH_LIFECYCLE_BYTES: usize = 32;

#[derive(Debug, thiserror::Error)]
#[error("invalid auth lifecycle file")]
struct InvalidAuthLifecycle;

fn read_auth_lifecycle(path: &Path) -> std::io::Result<String> {
    let file = match File::open(path) {
        Ok(file) => file,
        // Stores predating lifecycle tracking start without a revision.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error),
    };
    let mut revision = String::new();
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, InvalidAuthLifecycle);
    file.take((AUTH_LIFECYCLE_BYTES + 1) as u64)
        .read_to_string(&mut revision)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidData {
                invalid()
            } else {
                error
            }
        })?;
    if revision.len() != AUTH_LIFECYCLE_BYTES
        || !revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(invalid());
    }
    Ok(revision)
}

fn new_revision() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn lock_lifecycle(
    path: &Path,
    started: Instant,
    wait: Duration,
) -> std::io::Result<codex_file_system::AtomicWriteLock> {
    loop {
        if let Some(lock) = codex_file_system::try_acquire_atomic_write_lock(path)? {
            return Ok(lock);
        }
        let remaining = wait.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "credential transaction is busy",
            ));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

struct LockedAuthFile {
    local: PathBuf,
    target: PathBuf,
    target_parents: Vec<File>,
    // None when the home lock already owns the physical target.
    shared_lifecycle: Option<(PathBuf, String, codex_file_system::AtomicWriteLock)>,
}

fn resolve_auth_file(local: &Path) -> std::io::Result<PathBuf> {
    match local.canonicalize() {
        Ok(target) => return Ok(target),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // Keep supporting dangling links. Resolve each link relative to its
    // physical parent (which can itself have been reached through an alias).
    let mut current = local.to_path_buf();
    let mut visited = std::collections::HashSet::new();
    loop {
        let name = current
            .file_name()
            .ok_or_else(|| std::io::Error::other("auth file target has no name"))?;
        let parent = current
            .parent()
            .ok_or_else(|| std::io::Error::other("auth file target has no parent"))?;
        let parent = canonicalize_with_missing_ancestors(parent)?;
        current = parent.join(name);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if !visited.insert(current.clone()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "symlink cycle while resolving auth file",
                    ));
                }
                current = parent.join(std::fs::read_link(&current)?);
            }
            Ok(_) => return current.canonicalize(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error),
        }
    }
}

fn auth_file_lifecycle(target: &Path) -> std::io::Result<PathBuf> {
    let name = target
        .file_name()
        .ok_or_else(|| std::io::Error::other("auth file target has no name"))?;
    let parent = target
        .parent()
        .ok_or_else(|| std::io::Error::other("auth file target has no parent"))?;
    if name == "auth.json" || (cfg!(windows) && name.eq_ignore_ascii_case("auth.json")) {
        // A regular CODEX_HOME/auth.json is fenced by the home's own
        // lifecycle even when reached from another home.
        Ok(parent.join("auth-lifecycle"))
    } else {
        // Use the native file name, including on case-insensitive filesystems.
        // A directory keeps the full filename length available for the target.
        Ok(parent
            .join(".codex-auth-targets")
            .join(name)
            .join("lifecycle"))
    }
}

impl LockedAuthFile {
    fn check_route(&self) -> std::io::Result<()> {
        codex_file_system::validate_pinned_directories(&self.target_parents)
            .map_err(|_| auth_changed())?;
        match resolve_auth_file(&self.local) {
            Ok(target) if target == self.target => Ok(()),
            _ => Err(auth_changed()),
        }
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.check_route()?;
        let auth = match read_auth_json(&self.target) {
            Ok(auth) => Some(auth),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        self.check_route()?;
        Ok(auth)
    }

    fn save(&mut self, auth: &AuthDotJson, replacement: bool) -> std::io::Result<()> {
        self.check_route()?;
        validate_existing_auth_file(&self.target)?;
        let mut json = AuthFileWriteBuffer::default();
        if let Err(error) = serde_json::to_writer_pretty(&mut json, auth) {
            return Err(if json.exceeded {
                AuthFileSizeError::Proposed.into_io()
            } else {
                std::io::Error::from(error)
            });
        }
        self.check_route()?;
        if replacement && let Some((path, revision, _)) = self.shared_lifecycle.as_mut() {
            let next = new_revision();
            codex_file_system::write_atomically(path, &next)?;
            *revision = next;
        }
        // Never resolve the alias again for publication. A late retarget may
        // detach this home, but cannot redirect this write to a new account.
        self.check_route()?;
        codex_file_system::write_bytes_atomically_preserving_permissions(&self.target, &json.bytes)?;
        // The original target remains the only destination, but a detached
        // home must not report that its current auth file was updated.
        self.check_route()
    }

    fn delete(&self) -> std::io::Result<bool> {
        self.check_route()?;
        validate_existing_auth_file(&self.target)?;
        self.check_route()?;
        // Logout unlinks this home's entry, never a linked target.
        match std::fs::remove_file(&self.local) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }
}

struct AuthTransaction<'a> {
    source_home: &'a Path,
    home: PathBuf,
    lifecycle: PathBuf,
    revision: String,
    file: Option<LockedAuthFile>,
    started: Instant,
    wait: Duration,
}

impl AuthTransaction<'_> {
    fn check_home(&self) -> std::io::Result<()> {
        match self.source_home.canonicalize() {
            Ok(home) if home == self.home => Ok(()),
            _ => Err(auth_changed()),
        }
    }

    fn file(&mut self) -> std::io::Result<&mut LockedAuthFile> {
        if self.file.is_none() {
            self.check_home()?;
            let local = get_auth_file(&self.home);
            let target = resolve_auth_file(&local)?;
            let lifecycle = auth_file_lifecycle(&target)?;
            let lock = if lifecycle == self.lifecycle {
                None
            } else {
                Some(lock_lifecycle(&lifecycle, self.started, self.wait)?)
            };
            self.check_home()?;
            // The lifecycle lock makes the target parent exist. Keep its
            // canonical directory chain pinned across compare and publication.
            let target_parents = codex_file_system::lock_directory_chain(
                target.parent().ok_or_else(auth_changed)?,
            )?;
            let mut file = LockedAuthFile {
                local,
                target,
                target_parents,
                shared_lifecycle: None,
            };
            file.check_route()?;
            if let Some(lock) = lock {
                let revision = read_auth_lifecycle(&lifecycle)?;
                file.shared_lifecycle = Some((lifecycle, revision, lock));
            }
            self.file = Some(file);
        }
        self.file.as_mut().ok_or_else(auth_changed)
    }

    fn observed_file(&self) -> Option<ObservedFile> {
        self.file.as_ref().map(|file| ObservedFile {
            target: file.target.clone(),
            shared: file.shared_lifecycle.is_some(),
            revision: file.shared_lifecycle.as_ref().map_or_else(
                || self.revision.clone(),
                |(_, revision, _)| revision.clone(),
            ),
        })
    }

    fn observation(&self) -> ObservedLifecycle {
        ObservedLifecycle {
            lifecycle: self.lifecycle.clone(),
            revision: self.revision.clone(),
            file: self.observed_file(),
        }
    }

    /// Fails unless this transaction sees the lifecycle and file target that
    /// `expected` observed. The result reports whether `expected` observed a
    /// file target at all; unobserved targets must not be read or written.
    fn require(&mut self, expected: &ObservedLifecycle) -> std::io::Result<bool> {
        if self.lifecycle != expected.lifecycle || self.revision != expected.revision {
            return Err(auth_changed());
        }
        if let Some(expected_file) = &expected.file {
            let local = get_auth_file(&self.home);
            if !matches!(resolve_auth_file(&local), Ok(target) if target == expected_file.target) {
                return Err(auth_changed());
            }
            self.file()?;
            if self.observed_file().as_ref() != Some(expected_file) {
                return Err(auth_changed());
            }
        }
        Ok(expected.file.is_some())
    }

    fn prepare(&mut self) -> std::io::Result<()> {
        self.file()?;
        Ok(())
    }

    fn load(&mut self, allow_file: bool) -> std::io::Result<Option<AuthDotJson>> {
        self.check_home()?;
        if !allow_file {
            return Err(auth_changed());
        }
        self.file()?.load()
    }

    fn advance(&mut self) -> std::io::Result<()> {
        let next = new_revision();
        self.check_home()?;
        if let Some(file) = &self.file {
            file.check_route()?;
        }
        codex_file_system::write_atomically(&self.lifecycle, &next)?;
        self.revision = next;
        Ok(())
    }

    fn save(
        &mut self,
        auth: &AuthDotJson,
        replacement: bool,
        allow_file: bool,
    ) -> std::io::Result<()> {
        self.check_home()?;
        if !allow_file {
            return Err(auth_changed());
        }
        self.file()?.save(auth, replacement)
    }

    fn delete(&mut self) -> std::io::Result<bool> {
        self.check_home()?;
        self.file()?.delete()
    }
}

impl AuthStorage {
    pub(super) fn new(home: PathBuf) -> Self {
        Self {
            home,
            observed: Mutex::new(None),
        }
    }

    fn transaction<T>(
        &self,
        wait: Duration,
        action: impl FnOnce(&mut AuthTransaction<'_>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let started = Instant::now();
        let home = canonicalize_with_missing_ancestors(&self.home)?;
        let lifecycle = home.join("auth-lifecycle");
        let _lock = lock_lifecycle(&lifecycle, started, wait)?;
        if self.home.canonicalize()? != home {
            return Err(auth_changed());
        }
        let revision = read_auth_lifecycle(&lifecycle)?;
        action(&mut AuthTransaction {
            source_home: &self.home,
            home,
            lifecycle,
            revision,
            file: None,
            started,
            wait,
        })
    }

    fn record(&self, transaction: &AuthTransaction<'_>) -> std::io::Result<()> {
        *self
            .observed
            .lock()
            .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))? =
            Some(transaction.observation());
        Ok(())
    }

    fn require(&self, transaction: &mut AuthTransaction<'_>) -> std::io::Result<bool> {
        let observed = self
            .observed
            .lock()
            .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))?
            .clone()
            .ok_or_else(auth_changed)?;
        transaction.require(&observed)
    }

    fn save_replacement(
        &self,
        transaction: &mut AuthTransaction<'_>,
        auth: &AuthDotJson,
        allow_file: bool,
    ) -> std::io::Result<()> {
        // Invalidate old work even if the writer partially writes then fails.
        transaction.advance()?;
        self.record(transaction)?;
        let result = transaction.save(auth, true, allow_file);
        // When writing through an alias, also record any shared revision
        // advanced by the file writer before publication.
        self.record(transaction)?;
        result
    }

    /// Local credential lifecycle observed by this handle, stable across
    /// same-login token rotation but not across replacement login.
    pub(super) fn lifecycle_id(&self) -> Option<String> {
        self.observed
            .lock()
            .ok()
            .and_then(|observed| observed.as_ref().map(ObservedLifecycle::public_id))
    }

    /// Capture the authority generation without interpreting the stored
    /// credentials, so an explicit login can replace malformed old data.
    pub(super) fn prepare_replacement(&self) -> std::io::Result<()> {
        self.transaction(Duration::ZERO, |transaction| {
            transaction.prepare()?;
            self.record(transaction)
        })
    }

    pub(super) fn replace_if_unchanged(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.transaction(Duration::ZERO, |transaction| {
            let allow_file = self.require(transaction)?;
            self.save_replacement(transaction, auth, allow_file)
        })
    }

    pub(super) fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let auth = transaction.load(true)?;
            self.record(transaction)?;
            Ok(auth)
        })
    }

    pub(super) fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.transaction(Duration::ZERO, |transaction| {
            self.save_replacement(transaction, auth, true)
        })
    }

    pub(super) fn delete(&self) -> std::io::Result<bool> {
        self.transaction(Duration::ZERO, |transaction| {
            transaction.advance()?;
            self.record(transaction)?;
            transaction.delete()
        })
    }

    pub(super) fn delete_if_lifecycle_unchanged(&self) -> std::io::Result<bool> {
        self.transaction(Duration::ZERO, |transaction| {
            self.require(transaction)?;
            transaction.advance()?;
            self.record(transaction)?;
            transaction.delete()
        })
    }

    /// Read a snapshot without rebinding the lifecycle observed by this storage handle.
    pub(super) fn read_same_lifecycle(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let allow_file = self.require(transaction)?;
            transaction.load(allow_file)
        })
    }

    /// Merge an OAuth rotation into the current document if its predecessor
    /// credentials and login lifecycle still match.
    pub(super) fn update_managed_tokens(
        &self,
        expected: &AuthDotJson,
        update: &dyn Fn(&mut AuthDotJson),
    ) -> std::io::Result<()> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let allow_file = self.require(transaction)?;
            let current = transaction.load(allow_file)?.ok_or_else(auth_changed)?;
            let next = updated_managed_tokens(&current, expected, update)?;
            if next != current {
                transaction.save(&next, false, allow_file)?;
            }
            Ok(())
        })
    }
}

fn decode_auth_json(contents: &str) -> serde_json::Result<AuthDotJson> {
    #[derive(Deserialize)]
    struct CredentialRecord {
        #[serde(flatten)]
        auth: AuthDotJson,
        // Previous writers emitted null for absent key material. Allow null
        // extensions, but reject unknown credential data without naming old fields.
        #[serde(flatten)]
        _empty_extensions: HashMap<String, ()>,
    }

    serde_json::from_str::<CredentialRecord>(contents).map(|record| record.auth)
}

fn read_auth_json(auth_file: &Path) -> std::io::Result<AuthDotJson> {
    // The transaction already resolved any intentional alias. A later leaf
    // or ancestor reparse point is not another credential source.
    let mut file = codex_file_system::open_regular_file_no_follow(auth_file)?
        .take(AUTH_FILE_MAX_BYTES as u64 + 1);
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    if contents.len() > AUTH_FILE_MAX_BYTES {
        return Err(AuthFileSizeError::Existing.into_io());
    }
    let contents = std::str::from_utf8(&contents).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "auth.json is not valid UTF-8",
        )
    })?;
    decode_auth_json(contents)
        .map_err(|error| {
            credential_json_error(
                "unsupported or malformed auth.json (the file was left unchanged; run `codex login` to replace it)",
                &error,
            )
        })
}

#[derive(Default)]
struct AuthFileWriteBuffer {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl Write for AuthFileWriteBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > AUTH_FILE_MAX_BYTES - self.bytes.len() {
            self.exceeded = true;
            return Err(AuthFileSizeError::Proposed.into_io());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Resolve the closest existing ancestor before appending any missing suffix.
fn canonicalize_with_missing_ancestors(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    for ancestor in absolute.ancestors() {
        let normalized = match ancestor.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let suffix = absolute
            .strip_prefix(ancestor)
            .map_err(std::io::Error::other)?;
        return Ok(if suffix.as_os_str().is_empty() {
            normalized
        } else {
            normalized.join(suffix)
        });
    }
    Err(std::io::Error::other("auth path cannot be resolved"))
}

pub(super) fn create_auth_storage(codex_home: PathBuf) -> Arc<AuthStorage> {
    Arc::new(AuthStorage::new(codex_home))
}
