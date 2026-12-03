use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::fmt::Debug;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tracing::warn;

use super::BedrockApiKeyAuth;
use crate::token_data::TokenData;
use codex_agent_identity::AgentIdentityJwtClaims;
use codex_agent_identity::parse_unverified_agent_identity_jwt;
use codex_config::types::AuthCredentialsStoreMode;
pub use codex_config::types::AuthKeyringBackendKind;
use codex_keyring_store::DefaultKeyringStore;
use codex_keyring_store::KeyringStore;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::auth::AuthMode;
use codex_secrets::LocalSecretsNamespace;
use codex_secrets::SecretName;
use codex_secrets::SecretScope;
use codex_secrets::SecretsBackendKind;
use codex_secrets::SecretsManager;
use once_cell::sync::Lazy;

/// Expected structure for $CODEX_HOME/auth.json.
#[derive(Deserialize, Serialize, Clone, PartialEq)]
pub struct AuthDotJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_context: Option<OAuthContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,

    #[serde(rename = "OPENAI_API_KEY")]
    pub openai_api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_identity: Option<AgentIdentityStorage>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_access_token: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock_api_key: Option<BedrockApiKeyAuth>,
}

impl std::fmt::Debug for AuthDotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthDotJson")
            .field("auth_mode", &self.auth_mode)
            .field("has_oauth_context", &self.oauth_context.is_some())
            .field("last_refresh", &self.last_refresh)
            .field("has_openai_api_key", &self.openai_api_key.is_some())
            .field("tokens", &self.tokens)
            .field("agent_identity", &self.agent_identity)
            .field("has_personal_access_token", &self.personal_access_token.is_some())
            .field("bedrock_api_key", &self.bedrock_api_key)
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

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum AgentIdentityStorage {
    Jwt(String),
    Record(AgentIdentityAuthRecord),
}

impl std::fmt::Debug for AgentIdentityStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Jwt(_) => f.write_str("Jwt([redacted])"),
            Self::Record(record) => f.debug_tuple("Record").field(record).finish(),
        }
    }
}

impl AgentIdentityStorage {
    pub fn has_auth_material(&self) -> bool {
        match self {
            Self::Jwt(jwt) => !jwt.trim().is_empty(),
            Self::Record(record) => {
                !record.agent_runtime_id.trim().is_empty()
                    && !record.agent_private_key.trim().is_empty()
            }
        }
    }

    pub(crate) fn as_record(&self) -> Option<&AgentIdentityAuthRecord> {
        match self {
            Self::Jwt(_) => None,
            Self::Record(record) => Some(record),
        }
    }
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct AgentIdentityAuthRecord {
    /// Auth-service base URL that issued this signing identity. Legacy records
    /// remain readable, but managed bootstrap must register again before reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer_origin: Option<String>,
    pub agent_runtime_id: String,
    pub agent_private_key: String,
    pub account_id: String,
    pub chatgpt_user_id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_empty_string",
        serialize_with = "serialize_optional_string_as_empty"
    )]
    pub email: Option<String>,
    pub plan_type: AccountPlanType,
    pub chatgpt_account_is_fedramp: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

impl std::fmt::Debug for AgentIdentityAuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentIdentityAuthRecord")
            .field("is_fedramp", &self.chatgpt_account_is_fedramp)
            .field("has_task_id", &self.task_id.is_some())
            .finish_non_exhaustive()
    }
}

fn deserialize_optional_non_empty_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|value| value.filter(|value| !value.is_empty()))
}

fn serialize_optional_string_as_empty<S>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    value.as_deref().unwrap_or_default().serialize(serializer)
}

impl AgentIdentityAuthRecord {
    pub(crate) fn from_agent_identity_jwt(jwt: &str) -> std::io::Result<Self> {
        let claims = parse_unverified_agent_identity_jwt(jwt).map_err(|error| {
            if let Some(error) = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<serde_json::Error>())
            {
                credential_json_error("failed to decode agent identity JWT", error)
            } else {
                std::io::Error::other(error)
            }
        })?;

        Ok(claims.into())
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

impl From<AgentIdentityJwtClaims> for AgentIdentityAuthRecord {
    fn from(claims: AgentIdentityJwtClaims) -> Self {
        Self {
            agent_runtime_id: claims.agent_runtime_id,
            issuer_origin: None,
            agent_private_key: claims.agent_private_key,
            account_id: claims.account_id,
            chatgpt_user_id: claims.chatgpt_user_id,
            email: claims.email,
            plan_type: claims.plan_type.into(),
            chatgpt_account_is_fedramp: claims.chatgpt_account_is_fedramp,
            task_id: None,
        }
    }
}

pub(super) fn get_auth_file(codex_home: &Path) -> PathBuf {
    codex_home.join("auth.json")
}

const AUTH_FILE_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthFileSizeError {
    #[error("auth.json exceeds the 16 MiB limit; move it to a secure backup outside CODEX_HOME, then log in again")]
    Existing,
    #[error("new auth.json would exceed the 16 MiB limit; use smaller credentials or a keyring that supports them")]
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

fn validate_local_auth_file(codex_home: &Path) -> std::io::Result<()> {
    validate_existing_auth_file(&get_auth_file(codex_home))
}

fn delete_file_if_exists(codex_home: &Path) -> std::io::Result<bool> {
    let auth_file = get_auth_file(codex_home);
    validate_existing_auth_file(&auth_file)?;
    match std::fs::remove_file(&auth_file) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

pub(super) trait AuthStorageBackend: Debug + Send + Sync {
    fn lifecycle_id(&self) -> Option<String> {
        None
    }
    fn load(&self) -> std::io::Result<Option<AuthDotJson>>;
    fn load_for_logout(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load()
    }
    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()>;
    fn delete(&self) -> std::io::Result<bool>;
    fn delete_if_lifecycle_unchanged(&self, expected: Option<&AuthDotJson>) -> std::io::Result<bool> {
        if self.load()?.as_ref() != expected {
            return Err(auth_changed());
        }
        self.delete()
    }
    fn save_if_unchanged(
        &self,
        expected: Option<&AuthDotJson>,
        auth: &AuthDotJson,
    ) -> std::io::Result<()> {
        if self.load()?.as_ref() != expected {
            return Err(auth_changed());
        }
        self.save(auth)
    }
    /// Read a snapshot without rebinding the lifecycle observed by this storage handle.
    fn read_same_lifecycle(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load()
    }

    /// Merge an OAuth rotation into the current document if its predecessor
    /// credentials and login lifecycle still match.
    fn update_managed_tokens(
        &self,
        expected: &AuthDotJson,
        update: &dyn Fn(&mut AuthDotJson),
    ) -> std::io::Result<()> {
        let current = self.load()?.ok_or_else(auth_changed)?;
        let next = updated_managed_tokens(&current, expected, update)?;
        if next == current {
            return Ok(());
        }
        self.save_if_unchanged(Some(&current), &next)
    }

    fn prepare_replacement(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn replace_if_unchanged(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.save(auth)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("authentication changed before credential commit")]
struct AuthCommitChanged;

pub(super) fn same_managed_oauth_predecessor(a: &AuthDotJson, b: &AuthDotJson) -> bool {
    a.resolved_mode() == AuthMode::Chatgpt
        && b.resolved_mode() == AuthMode::Chatgpt
        && a.oauth_context == b.oauth_context
        && a.tokens == b.tokens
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

// Lock order: home lifecycle -> linked file's lifecycle -> backend writer. A
// physical auth.json can be a home lifecycle owner, but has no outgoing leaf
// alias of its own. If paths are being changed concurrently, bounded lock
// acquisition still cannot deadlock.
#[derive(Debug)]
struct TransactionalAuthStorage {
    home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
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
    origin: LifecycleOrigin,
    revision: String,
    file: Option<ObservedFile>,
}

#[derive(Clone, Debug)]
enum LifecycleOrigin {
    Home(PathBuf),
    Ephemeral(Arc<EphemeralLifecycle>),
}

impl LifecycleOrigin {
    fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Home(a), Self::Home(b)) => a == b,
            (Self::Ephemeral(a), Self::Ephemeral(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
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
        // Preserve the existing File/Auto/Keyring authority for a regular
        // CODEX_HOME/auth.json even when reached from another home.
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

struct DiskAuthTransaction<'a> {
    source_home: &'a Path,
    home: PathBuf,
    lifecycle: PathBuf,
    revision: String,
    keyring: Option<Arc<dyn AuthStorageBackend>>,
    mode: AuthCredentialsStoreMode,
    file: Option<LockedAuthFile>,
    started: Instant,
    wait: Duration,
}

impl DiskAuthTransaction<'_> {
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

    fn prepare(&mut self) -> std::io::Result<()> {
        match self.mode {
            AuthCredentialsStoreMode::File => {
                self.file()?;
            }
            AuthCredentialsStoreMode::Auto => {
                // A keyring login may still be prepared if the fallback is
                // unavailable, but that commit must not use an unfenced file.
                let _ = self.file();
            }
            _ => {}
        }
        Ok(())
    }

    fn load(&mut self, for_logout: bool, allow_file: bool) -> std::io::Result<Option<AuthDotJson>> {
        self.check_home()?;
        if let Some(keyring) = &self.keyring {
            let auth = if for_logout {
                keyring.load_for_logout()?
            } else {
                keyring.load()?
            };
            if auth.is_some() || self.mode == AuthCredentialsStoreMode::Keyring {
                return Ok(auth);
            }
        }
        if !allow_file {
            return Err(auth_changed());
        }
        self.file()?.load()
    }

    fn save(
        &mut self,
        auth: &AuthDotJson,
        replacement: bool,
        allow_file: bool,
    ) -> std::io::Result<()> {
        self.check_home()?;
        if let Some(keyring) = &self.keyring {
            match keyring.save(auth) {
                Ok(()) => return Ok(()),
                Err(err)
                    if self.mode == AuthCredentialsStoreMode::Keyring
                        || err.kind() == std::io::ErrorKind::WouldBlock
                        || AuthFileSizeError::from_io(&err).is_some() =>
                {
                    return Err(err);
                }
                Err(err) => {
                    // An unreadable or present preferred authority is not
                    // evidence that fallback belongs to the selected account.
                    if !matches!(keyring.load(), Ok(None)) {
                        return Err(err);
                    }
                    if !allow_file {
                        return Err(auth_changed());
                    }
                    warn!("failed to save auth to keyring, falling back to file storage: {err}");
                }
            }
        }
        if !allow_file {
            return Err(auth_changed());
        }
        self.file()?.save(auth, replacement)
    }

    fn delete(&mut self) -> std::io::Result<bool> {
        self.check_home()?;
        if let Some(keyring) = &self.keyring {
            // Both keyring implementations delete the local file entry too.
            return keyring.delete();
        }
        self.file()?.delete()
    }
}

enum AuthTransaction<'a> {
    Disk(DiskAuthTransaction<'a>),
    Ephemeral(EphemeralAuthTransaction<'a>),
}

impl AuthTransaction<'_> {
    fn observation(&self) -> ObservedLifecycle {
        match self {
            Self::Disk(disk) => ObservedLifecycle {
                origin: LifecycleOrigin::Home(disk.lifecycle.clone()),
                revision: disk.revision.clone(),
                file: disk.observed_file(),
            },
            Self::Ephemeral(memory) => ObservedLifecycle {
                origin: LifecycleOrigin::Ephemeral(Arc::clone(memory.lifecycle)),
                revision: memory.state.revision.clone(),
                file: None,
            },
        }
    }

    fn require(&mut self, expected: &ObservedLifecycle) -> std::io::Result<bool> {
        let current = self.observation();
        if !current.origin.same_as(&expected.origin) || current.revision != expected.revision {
            return Err(auth_changed());
        }
        if let Some(expected_file) = &expected.file
            && let Self::Disk(disk) = self
        {
            let local = get_auth_file(&disk.home);
            if !matches!(resolve_auth_file(&local), Ok(target) if target == expected_file.target) {
                return Err(auth_changed());
            }
            disk.file()?;
            if disk.observed_file().as_ref() != Some(expected_file) {
                return Err(auth_changed());
            }
        }
        Ok(expected.file.is_some())
    }

    fn prepare(&mut self) -> std::io::Result<()> {
        if let Self::Disk(disk) = self {
            disk.prepare()?;
        }
        Ok(())
    }

    fn load(&mut self, for_logout: bool, allow_file: bool) -> std::io::Result<Option<AuthDotJson>> {
        match self {
            Self::Disk(disk) => disk.load(for_logout, allow_file),
            Self::Ephemeral(memory) => Ok(memory.record().map(|record| record.as_ref().clone())),
        }
    }

    fn advance(&mut self) -> std::io::Result<()> {
        let next = new_revision();
        match self {
            Self::Disk(disk) => {
                disk.check_home()?;
                if let Some(file) = &disk.file {
                    file.check_route()?;
                }
                codex_file_system::write_atomically(&disk.lifecycle, &next)?;
                disk.revision = next;
            }
            Self::Ephemeral(memory) => memory.state.revision = next,
        }
        Ok(())
    }

    fn save(
        &mut self,
        auth: &AuthDotJson,
        replacement: bool,
        allow_file: bool,
    ) -> std::io::Result<()> {
        match self {
            Self::Disk(disk) => disk.save(auth, replacement, allow_file),
            Self::Ephemeral(memory) => {
                memory
                    .records
                    .insert(memory.key.to_owned(), Arc::new(auth.clone()));
                Ok(())
            }
        }
    }

    fn delete(&mut self) -> std::io::Result<bool> {
        match self {
            Self::Disk(disk) => disk.delete(),
            Self::Ephemeral(memory) => Ok(memory.records.remove(memory.key).is_some()),
        }
    }
}

impl TransactionalAuthStorage {
    fn transaction<T>(
        &self,
        wait: Duration,
        action: impl FnOnce(&mut AuthTransaction<'_>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        if self.mode == AuthCredentialsStoreMode::Ephemeral {
            return ephemeral_transaction(&self.home, |memory| {
                action(&mut AuthTransaction::Ephemeral(memory))
            });
        }

        let started = Instant::now();
        let home = canonicalize_with_missing_ancestors(&self.home)?;
        let lifecycle = home.join("auth-lifecycle");
        let _lock = lock_lifecycle(&lifecycle, started, wait)?;
        if self.home.canonicalize()? != home {
            return Err(auth_changed());
        }
        let revision = read_auth_lifecycle(&lifecycle)?;
        let keyring = match self.mode {
            AuthCredentialsStoreMode::Keyring | AuthCredentialsStoreMode::Auto => {
                Some(create_keyring_auth_storage(
                    home.clone(),
                    Arc::new(DefaultKeyringStore),
                    self.keyring_backend_kind,
                ))
            }
            _ => None,
        };
        action(&mut AuthTransaction::Disk(DiskAuthTransaction {
            source_home: &self.home,
            home,
            lifecycle,
            revision,
            keyring,
            mode: self.mode,
            file: None,
            started,
            wait,
        }))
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

    fn load_recording_lifecycle(&self, for_logout: bool) -> std::io::Result<Option<AuthDotJson>> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let auth = transaction.load(for_logout, true)?;
            self.record(transaction)?;
            Ok(auth)
        })
    }

    fn save_replacement(
        &self,
        transaction: &mut AuthTransaction<'_>,
        auth: &AuthDotJson,
        allow_file: bool,
    ) -> std::io::Result<()> {
        // Invalidate old work even if a backend partially writes then fails.
        transaction.advance()?;
        self.record(transaction)?;
        let result = transaction.save(auth, true, allow_file);
        // When writing through an alias, also record any shared revision
        // advanced by the actual fallback/file writer before publication.
        self.record(transaction)?;
        result
    }
}

impl AuthStorageBackend for TransactionalAuthStorage {
    fn lifecycle_id(&self) -> Option<String> {
        self.observed
            .lock()
            .ok()
            .and_then(|observed| observed.as_ref().map(ObservedLifecycle::public_id))
    }

    fn prepare_replacement(&self) -> std::io::Result<()> {
        self.transaction(Duration::ZERO, |transaction| {
            transaction.prepare()?;
            self.record(transaction)
        })
    }

    fn replace_if_unchanged(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.transaction(Duration::ZERO, |transaction| {
            let allow_file = self.require(transaction)?;
            self.save_replacement(transaction, auth, allow_file)
        })
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load_recording_lifecycle(false)
    }

    fn load_for_logout(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load_recording_lifecycle(true)
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.transaction(Duration::ZERO, |transaction| {
            self.save_replacement(transaction, auth, true)
        })
    }

    fn delete(&self) -> std::io::Result<bool> {
        self.transaction(Duration::ZERO, |transaction| {
            transaction.advance()?;
            self.record(transaction)?;
            transaction.delete()
        })
    }

    fn delete_if_lifecycle_unchanged(
        &self,
        expected: Option<&AuthDotJson>,
    ) -> std::io::Result<bool> {
        self.transaction(Duration::ZERO, |transaction| {
            self.require(transaction)?;
            // Managed refreshes keep their lifecycle and must still be
            // retired. Runtime external credentials also have direct
            // process-local writers, so fence their payload separately.
            if self.mode == AuthCredentialsStoreMode::Ephemeral
                && transaction.load(false, false)?.as_ref() != expected
            {
                return Err(auth_changed());
            }
            transaction.advance()?;
            self.record(transaction)?;
            transaction.delete()
        })
    }

    fn save_if_unchanged(
        &self,
        expected: Option<&AuthDotJson>,
        auth: &AuthDotJson,
    ) -> std::io::Result<()> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let allow_file = self.require(transaction)?;
            let current = transaction.load(false, allow_file)?;
            if current.as_ref() != expected {
                return Err(auth_changed());
            }
            if current.as_ref() != Some(auth) {
                transaction.save(auth, false, allow_file)?;
            }
            Ok(())
        })
    }

    fn read_same_lifecycle(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let allow_file = self.require(transaction)?;
            transaction.load(false, allow_file)
        })
    }

    fn update_managed_tokens(
        &self,
        expected: &AuthDotJson,
        update: &dyn Fn(&mut AuthDotJson),
    ) -> std::io::Result<()> {
        self.transaction(AUTH_TRANSACTION_READ_WAIT, |transaction| {
            let allow_file = self.require(transaction)?;
            let current = transaction
                .load(false, allow_file)?
                .ok_or_else(auth_changed)?;
            let next = updated_managed_tokens(&current, expected, update)?;
            if next != current {
                transaction.save(&next, false, allow_file)?;
            }
            Ok(())
        })
    }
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
    serde_json::from_str(contents)
        .map_err(|error| credential_json_error("failed to deserialize CLI auth from file", &error))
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

static CODEX_AUTH_SECRET_NAME: Lazy<SecretName> =
    Lazy::new(|| match SecretName::new("CODEX_AUTH") {
        Ok(name) => name,
        Err(err) => unreachable!("CODEX_AUTH should be a valid secret name: {err}"),
    });
const KEYRING_SERVICE: &str = "Codex Auth";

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

// Keep the established key for existing Unicode homes.
fn compute_store_key(codex_home: &Path) -> std::io::Result<String> {
    let canonical = canonicalize_with_missing_ancestors(codex_home)?;
    if let Some(unicode) = canonical.to_str() {
        let hex = hex::encode(Sha256::digest(unicode.as_bytes()));
        Ok(format!("cli|{}", &hex[..16]))
    } else {
        let mut hasher = Sha256::new();
        // The legacy lossy key cannot establish ownership of these credentials.
        hasher.update(b"codex-auth-native-home-v1\0");
        hasher.update(canonical.as_os_str().as_encoded_bytes());
        Ok(format!("cli|native-v1-{}", hex::encode(hasher.finalize())))
    }
}

#[derive(Clone, Debug)]
struct DirectKeyringAuthStorage {
    codex_home: PathBuf,
    keyring_store: Arc<dyn KeyringStore>,
}

impl DirectKeyringAuthStorage {
    fn new(codex_home: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        Self {
            codex_home,
            keyring_store,
        }
    }

    fn load_from_keyring(&self, key: &str) -> std::io::Result<Option<AuthDotJson>> {
        match self.keyring_store.load(KEYRING_SERVICE, key) {
            Ok(Some(serialized)) => serde_json::from_str(&serialized).map(Some).map_err(|err| {
                credential_json_error("failed to deserialize CLI auth from keyring", &err)
            }),
            Ok(None) => Ok(None),
            Err(error) => {
                let error = std::io::Error::from(error);
                Err(std::io::Error::new(
                    error.kind(),
                    format!("failed to load CLI auth from keyring: {error}"),
                ))
            }
        }
    }

    fn save_to_keyring(&self, key: &str, value: &str) -> std::io::Result<()> {
        match self.keyring_store.save(KEYRING_SERVICE, key, value) {
            Ok(()) => Ok(()),
            Err(error) => {
                let message = format!(
                    "failed to write OAuth tokens to keyring: {}",
                    error.message()
                );
                warn!("{message}");
                let error = std::io::Error::from(error);
                Err(std::io::Error::new(error.kind(), message))
            }
        }
    }
}

impl AuthStorageBackend for DirectKeyringAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        let key = compute_store_key(&self.codex_home)?;
        self.load_from_keyring(&key)
    }

    fn load_for_logout(&self) -> std::io::Result<Option<AuthDotJson>> {
        validate_local_auth_file(&self.codex_home)?;
        self.load()
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        validate_local_auth_file(&self.codex_home)?;
        let key = compute_store_key(&self.codex_home)?;
        // Simpler error mapping per style: prefer method reference over closure
        let serialized = serde_json::to_string(auth).map_err(std::io::Error::other)?;
        self.save_to_keyring(&key, &serialized)?;
        delete_file_if_exists(&self.codex_home)?;
        Ok(())
    }

    fn delete(&self) -> std::io::Result<bool> {
        validate_local_auth_file(&self.codex_home)?;
        let key = compute_store_key(&self.codex_home)?;
        let keyring_removed = self
            .keyring_store
            .delete(KEYRING_SERVICE, &key)
            .map_err(|err| {
                std::io::Error::other(format!("failed to delete auth from keyring: {err}"))
            })?;
        let file_removed = delete_file_if_exists(&self.codex_home)?;
        Ok(keyring_removed || file_removed)
    }
}

#[derive(Clone)]
struct SecretsKeyringAuthStorage {
    codex_home: PathBuf,
    direct_storage: DirectKeyringAuthStorage,
    secrets_manager: SecretsManager,
}

impl Debug for SecretsKeyringAuthStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretsKeyringAuthStorage")
            .field("codex_home", &self.codex_home)
            .finish_non_exhaustive()
    }
}

impl SecretsKeyringAuthStorage {
    fn new(codex_home: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        let direct_storage =
            DirectKeyringAuthStorage::new(codex_home.clone(), Arc::clone(&keyring_store));
        let secrets_manager = SecretsManager::new_with_keyring_store_and_namespace(
            codex_home.clone(),
            SecretsBackendKind::Local,
            keyring_store,
            LocalSecretsNamespace::CodexAuth,
        );
        Self {
            codex_home,
            direct_storage,
            secrets_manager,
        }
    }
}

impl AuthStorageBackend for SecretsKeyringAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        match self
            .secrets_manager
            .get(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME)
            .map_err(|err| {
                std::io::Error::new(
                    err.downcast_ref::<std::io::Error>()
                        .map_or(std::io::ErrorKind::Other, std::io::Error::kind),
                    format!("failed to load CLI auth from encrypted auth storage: {err}"),
                )
            })? {
            Some(serialized) => serde_json::from_str(&serialized).map(Some).map_err(|err| {
                credential_json_error(
                    "failed to deserialize CLI auth from encrypted auth storage",
                    &err,
                )
            }),
            None => Ok(None),
        }
    }

    fn load_for_logout(&self) -> std::io::Result<Option<AuthDotJson>> {
        validate_local_auth_file(&self.codex_home)?;
        self.load()
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        validate_local_auth_file(&self.codex_home)?;
        let serialized = serde_json::to_string(auth).map_err(std::io::Error::other)?;
        self.secrets_manager
            .set(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME, &serialized)
            .map_err(|err| {
                let message =
                    format!("failed to write OAuth tokens to encrypted auth storage: {err}");
                warn!("{message}");
                let kind = err
                    .downcast_ref::<std::io::Error>()
                    .map_or(std::io::ErrorKind::Other, std::io::Error::kind);
                std::io::Error::new(kind, message)
            })?;
        delete_file_if_exists(&self.codex_home)?;
        Ok(())
    }

    fn delete(&self) -> std::io::Result<bool> {
        validate_local_auth_file(&self.codex_home)?;
        let keyring_removed = self
            .secrets_manager
            .delete(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME)
            .map_err(|err| {
                std::io::Error::other(format!(
                    "failed to delete auth from encrypted auth storage: {err}"
                ))
            })?;
        let file_removed = delete_file_if_exists(&self.codex_home)?;
        let direct_removed = self.direct_storage.delete()?;
        Ok(keyring_removed || file_removed || direct_removed)
    }
}

fn compact_sparse_auth_map<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    if map.capacity() > 16 && map.len() < map.capacity() / 4 {
        map.shrink_to_fit();
    }
}

#[derive(Default)]
struct EphemeralAuthStore {
    records: HashMap<String, Arc<AuthDotJson>>,
    // A stored credential retains its lifecycle even if no snapshot is live.
    lifecycles_with_records: HashMap<String, Arc<EphemeralLifecycle>>,
}

static EPHEMERAL_AUTH_STORE: Lazy<Mutex<EphemeralAuthStore>> =
    Lazy::new(|| Mutex::new(EphemeralAuthStore::default()));
static EPHEMERAL_LIFECYCLES: Lazy<Mutex<HashMap<String, std::sync::Weak<EphemeralLifecycle>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Debug)]
struct EphemeralLifecycle {
    key: String,
    state: Mutex<EphemeralLifecycleState>,
}

#[derive(Debug, Default)]
struct EphemeralLifecycleState {
    revision: String,
    record: Option<std::sync::Weak<AuthDotJson>>,
}

impl Drop for EphemeralLifecycle {
    fn drop(&mut self) {
        // The registry lock never nests a store or lifecycle-state lock.
        // Snapshot disposal is therefore safe even under a manager's store ->
        // source -> cache transaction.
        if let Ok(mut lifecycles) = EPHEMERAL_LIFECYCLES.lock()
            && lifecycles
                .get(&self.key)
                .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
        {
            lifecycles.remove(&self.key);
            compact_sparse_auth_map(&mut lifecycles);
        }
    }
}

fn ephemeral_lifecycle(key: &str) -> std::io::Result<Arc<EphemeralLifecycle>> {
    let mut lifecycles = EPHEMERAL_LIFECYCLES
        .lock()
        .map_err(|_| std::io::Error::other("auth lifecycle registry lock poisoned"))?;
    if let Some(lifecycle) = lifecycles.get(key).and_then(std::sync::Weak::upgrade) {
        return Ok(lifecycle);
    }
    let lifecycle = Arc::new(EphemeralLifecycle {
        key: key.to_owned(),
        state: Mutex::default(),
    });
    lifecycles.insert(key.to_owned(), Arc::downgrade(&lifecycle));
    Ok(lifecycle)
}

struct EphemeralAuthTransaction<'a> {
    records: &'a mut HashMap<String, Arc<AuthDotJson>>,
    key: &'a str,
    lifecycle: &'a Arc<EphemeralLifecycle>,
    state: &'a mut EphemeralLifecycleState,
}

impl EphemeralAuthTransaction<'_> {
    fn record(&self) -> Option<&Arc<AuthDotJson>> {
        self.records.get(self.key)
    }
}

fn ephemeral_transaction<T>(
    home: &Path,
    action: impl FnOnce(EphemeralAuthTransaction<'_>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let key = compute_store_key(home)?;
    let mut store = EPHEMERAL_AUTH_STORE
        .lock()
        .map_err(|_| std::io::Error::other("failed to lock ephemeral auth storage"))?;
    let lifecycle = ephemeral_lifecycle(&key)?;
    let mut state = lifecycle
        .state
        .lock()
        .map_err(|_| std::io::Error::other("auth lifecycle lock poisoned"))?;
    let record = store.records.get(&key);
    let changed = match (&state.record, record) {
        (Some(previous), Some(current)) => !std::ptr::eq(previous.as_ptr(), Arc::as_ptr(current)),
        (None, None) => false,
        _ => true,
    };
    if changed {
        // Runtime mirrors can replace the payload outside the backend. A
        // newer mirror must be fenced even if its credentials compare equal.
        state.revision = new_revision();
    }
    let result = action(EphemeralAuthTransaction {
        records: &mut store.records,
        key: &key,
        lifecycle: &lifecycle,
        state: &mut state,
    });
    state.record = store.records.get(&key).map(Arc::downgrade);
    if state.record.is_some() {
        store
            .lifecycles_with_records
            .insert(key, Arc::clone(&lifecycle));
    } else {
        if store.lifecycles_with_records.remove(&key).is_some() {
            compact_sparse_auth_map(&mut store.lifecycles_with_records);
            compact_sparse_auth_map(&mut store.records);
        }
    }
    result
}

/// Prepare the store key and acquire the store before entering a caller's short memory transaction.
pub(super) fn with_ephemeral_auth_entry<T>(
    codex_home: &Path,
    action: impl FnOnce(
        std::collections::hash_map::Entry<'_, String, Arc<AuthDotJson>>,
    ) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let key = ephemeral_auth_entry_key(codex_home)?;
    with_ephemeral_auth_store(|store| action(store.entry(key)))
}

pub(super) fn ephemeral_auth_entry_key(codex_home: &Path) -> std::io::Result<String> {
    compute_store_key(codex_home)
}

/// Run a short in-memory transaction in store -> source -> cache lock order.
pub(super) fn with_ephemeral_auth_store<T>(
    action: impl FnOnce(&mut HashMap<String, Arc<AuthDotJson>>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut store = EPHEMERAL_AUTH_STORE
        .lock()
        .map_err(|_| std::io::Error::other("failed to lock ephemeral auth storage"))?;
    let EphemeralAuthStore {
        records,
        lifecycles_with_records,
    } = &mut *store;
    let result = action(records);
    lifecycles_with_records.retain(|key, _| records.contains_key(key));
    compact_sparse_auth_map(lifecycles_with_records);
    compact_sparse_auth_map(records);
    result
}

pub(super) fn create_auth_storage(
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Arc<dyn AuthStorageBackend> {
    Arc::new(TransactionalAuthStorage {
        home: codex_home,
        mode,
        keyring_backend_kind,
        observed: Mutex::new(None),
    })
}

fn create_keyring_auth_storage(
    codex_home: PathBuf,
    keyring_store: Arc<dyn KeyringStore>,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Arc<dyn AuthStorageBackend> {
    match keyring_backend_kind {
        AuthKeyringBackendKind::Direct => {
            Arc::new(DirectKeyringAuthStorage::new(codex_home, keyring_store))
        }
        AuthKeyringBackendKind::Secrets => {
            Arc::new(SecretsKeyringAuthStorage::new(codex_home, keyring_store))
        }
    }
}

