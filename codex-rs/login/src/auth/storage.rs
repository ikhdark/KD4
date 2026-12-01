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
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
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

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(untagged)]
pub enum AgentIdentityStorage {
    Jwt(String),
    Record(AgentIdentityAuthRecord),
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

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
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

// Lock order: lifecycle transaction -> backend writer. No HTTP or manager/cache
// lock is held here. Contention is explicit, never an unbounded runtime wait.
#[derive(Debug)]
struct TransactionalAuthStorage {
    inner: Arc<dyn AuthStorageBackend>,
    home: PathBuf,
    ephemeral: bool,
    observed: Mutex<Option<String>>,
}

// Only wait for short overlap; a stuck writer remains visible as WouldBlock.
const AUTH_TRANSACTION_READ_WAIT: Duration = Duration::from_millis(250);

static EPHEMERAL_REVISIONS: Lazy<Mutex<HashMap<String, String>>> = Lazy::new(|| Mutex::new(HashMap::new()));

impl TransactionalAuthStorage {
    fn transaction<T>(
        &self,
        action: impl FnOnce(&mut String) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        self.transaction_with_wait(Duration::ZERO, action)
    }

    fn transaction_with_wait<T>(
        &self,
        wait: Duration,
        action: impl FnOnce(&mut String) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        if self.ephemeral {
            let key = compute_store_key(&self.home)?;
            let mut revisions = EPHEMERAL_REVISIONS
                .lock()
                .map_err(|_| std::io::Error::other("auth lifecycle lock poisoned"))?;
            return action(revisions.entry(key).or_default());
        }
        let path = self.home.join("auth-lifecycle");
        let started = Instant::now();
        let _lock = loop {
            if let Some(lock) = codex_file_system::try_acquire_atomic_write_lock(&path)? {
                break lock;
            }
            let remaining = wait.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "credential transaction is busy",
                ));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        };
        let mut revision = match std::fs::read_to_string(&path) {
            Ok(value) => value,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err),
        };
        action(&mut revision)
    }

    fn require_observed_lifecycle(&self, revision: &str) -> std::io::Result<()> {
        let observed = self
            .observed
            .lock()
            .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))?;
        if observed.as_deref() != Some(revision) {
            return Err(auth_changed());
        }
        Ok(())
    }

    fn load_recording_lifecycle(
        &self,
        load: impl FnOnce(&dyn AuthStorageBackend) -> std::io::Result<Option<AuthDotJson>>,
    ) -> std::io::Result<Option<AuthDotJson>> {
        self.transaction_with_wait(AUTH_TRANSACTION_READ_WAIT, |revision| {
            let auth = load(self.inner.as_ref())?;
            *self
                .observed
                .lock()
                .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))? =
                Some(revision.clone());
            Ok(auth)
        })
    }

    fn advance(&self, revision: &mut String) -> std::io::Result<()> {
        let next = format!("{:032x}", rand::random::<u128>());
        if !self.ephemeral {
            codex_file_system::write_atomically(&self.home.join("auth-lifecycle"), &next)?;
        }
        *revision = next.clone();
        *self
            .observed
            .lock()
            .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))? = Some(next);
        Ok(())
    }
}

impl AuthStorageBackend for TransactionalAuthStorage {
    fn lifecycle_id(&self) -> Option<String> {
        self.observed
            .lock()
            .ok()
            .and_then(|revision| revision.clone())
    }
    fn prepare_replacement(&self) -> std::io::Result<()> {
        self.transaction(|revision| {
            *self
                .observed
                .lock()
                .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))? =
                Some(revision.clone());
            Ok(())
        })
    }

    fn replace_if_unchanged(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.transaction(|revision| {
            let observed = self
                .observed
                .lock()
                .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))?
                .clone();
            if observed.as_deref() != Some(revision.as_str()) {
                return Err(auth_changed());
            }
            self.advance(revision)?;
            self.inner.save(auth)
        })
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load_recording_lifecycle(|inner| inner.load())
    }

    fn load_for_logout(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load_recording_lifecycle(|inner| inner.load_for_logout())
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.transaction(|revision| {
            // Invalidate old work even if a backend partially writes then fails.
            self.advance(revision)?;
            self.inner.save(auth)
        })
    }

    fn delete(&self) -> std::io::Result<bool> {
        self.transaction(|revision| {
            self.advance(revision)?;
            self.inner.delete()
        })
    }

    fn delete_if_lifecycle_unchanged(&self, expected: Option<&AuthDotJson>) -> std::io::Result<bool> {
        self.transaction(|revision| {
            let observed = self
                .observed
                .lock()
                .map_err(|_| std::io::Error::other("auth snapshot lock poisoned"))?
                .clone();
            // Managed refreshes keep their lifecycle and must still be
            // retired. Runtime external credentials also have direct
            // process-local writers, so fence their payload separately.
            if observed.as_deref() != Some(revision.as_str())
                || (self.ephemeral && self.inner.load()?.as_ref() != expected)
            {
                return Err(auth_changed());
            }
            self.advance(revision)?;
            self.inner.delete()
        })
    }

    fn save_if_unchanged(
        &self,
        expected: Option<&AuthDotJson>,
        auth: &AuthDotJson,
    ) -> std::io::Result<()> {
        self.transaction_with_wait(AUTH_TRANSACTION_READ_WAIT, |revision| {
            self.require_observed_lifecycle(revision)?;
            let current = self.inner.load()?;
            if current.as_ref() != expected {
                return Err(auth_changed());
            }
            if current.as_ref() != Some(auth) {
                self.inner.save(auth)?;
            }
            Ok(())
        })
    }

    fn read_same_lifecycle(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.transaction_with_wait(AUTH_TRANSACTION_READ_WAIT, |revision| {
            self.require_observed_lifecycle(revision)?;
            self.inner.load()
        })
    }

    fn update_managed_tokens(
        &self,
        expected: &AuthDotJson,
        update: &dyn Fn(&mut AuthDotJson),
    ) -> std::io::Result<()> {
        self.transaction_with_wait(AUTH_TRANSACTION_READ_WAIT, |revision| {
            self.require_observed_lifecycle(revision)?;
            let current = self.inner.load()?.ok_or_else(auth_changed)?;
            let next = updated_managed_tokens(&current, expected, update)?;
            if next != current {
                self.inner.save(&next)?;
            }
            Ok(())
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct FileAuthStorage {
    codex_home: PathBuf,
}

impl FileAuthStorage {
    pub(super) fn new(codex_home: PathBuf) -> Self {
        Self { codex_home }
    }

    /// Attempt to read and parse the `auth.json` file in the given `CODEX_HOME` directory.
    /// Returns the full AuthDotJson structure.
    pub(super) fn try_read_auth_json(&self, auth_file: &Path) -> std::io::Result<AuthDotJson> {
        let mut file = File::open(auth_file)?.take(AUTH_FILE_MAX_BYTES as u64 + 1);
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        if contents.len() > AUTH_FILE_MAX_BYTES {
            return Err(AuthFileSizeError::Existing.into_io());
        }
        let contents = std::str::from_utf8(&contents).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "auth.json is not valid UTF-8")
        })?;
        let auth_dot_json: AuthDotJson = serde_json::from_str(contents).map_err(|error| {
            credential_json_error("failed to deserialize CLI auth from file", &error)
        })?;

        Ok(auth_dot_json)
    }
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

impl AuthStorageBackend for FileAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        let auth_file = get_auth_file(&self.codex_home);
        let auth_dot_json = match self.try_read_auth_json(&auth_file) {
            Ok(auth) => auth,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some(auth_dot_json))
    }

    fn save(&self, auth_dot_json: &AuthDotJson) -> std::io::Result<()> {
        let auth_file = get_auth_file(&self.codex_home);
        validate_existing_auth_file(&auth_file)?;
        let mut json = AuthFileWriteBuffer::default();
        if let Err(error) = serde_json::to_writer_pretty(&mut json, auth_dot_json) {
            return Err(if json.exceeded {
                AuthFileSizeError::Proposed.into_io()
            } else {
                std::io::Error::from(error)
            });
        }
        if let Some(parent) = auth_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let paths = codex_file_system::resolve_symlink_write_paths(&auth_file)?;
        validate_existing_auth_file(&paths.write_path)?;
        codex_file_system::write_bytes_atomically_preserving_permissions(
            &paths.write_path, &json.bytes,
        )
    }

    fn delete(&self) -> std::io::Result<bool> {
        delete_file_if_exists(&self.codex_home)
    }
}

static CODEX_AUTH_SECRET_NAME: Lazy<SecretName> =
    Lazy::new(|| match SecretName::new("CODEX_AUTH") {
        Ok(name) => name,
        Err(err) => unreachable!("CODEX_AUTH should be a valid secret name: {err}"),
    });
const KEYRING_SERVICE: &str = "Codex Auth";

// turns codex_home path into a stable, short key string
fn compute_store_key(codex_home: &Path) -> std::io::Result<String> {
    let canonical = codex_home
        .canonicalize()
        .unwrap_or_else(|_| codex_home.to_path_buf());
    let path_str = canonical.to_string_lossy();
    let mut hasher = Sha256::new();
    hasher.update(path_str.as_bytes());
    let hex = hex::encode(hasher.finalize());
    let truncated = hex.get(..16).unwrap_or(&hex);
    Ok(format!("cli|{truncated}"))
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

#[derive(Clone, Debug)]
struct AutoAuthStorage {
    keyring_storage: Arc<dyn AuthStorageBackend>,
    file_storage: Arc<FileAuthStorage>,
}

impl AutoAuthStorage {
    fn new(
        codex_home: PathBuf,
        keyring_store: Arc<dyn KeyringStore>,
        keyring_backend_kind: AuthKeyringBackendKind,
    ) -> Self {
        Self {
            keyring_storage: create_keyring_auth_storage(
                codex_home.clone(),
                keyring_store,
                keyring_backend_kind,
            ),
            file_storage: Arc::new(FileAuthStorage::new(codex_home)),
        }
    }
}

impl AuthStorageBackend for AutoAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        match self.keyring_storage.load() {
            Ok(Some(auth)) => Ok(Some(auth)),
            Ok(None) => self.file_storage.load(),
            // An unreadable preferred authority is not evidence that fallback
            // credentials belong to the currently selected account.
            Err(err) => Err(err),
        }
    }

    fn load_for_logout(&self) -> std::io::Result<Option<AuthDotJson>> {
        match self.keyring_storage.load_for_logout()? {
            Some(auth) => Ok(Some(auth)),
            None => self.file_storage.load(),
        }
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        match self.keyring_storage.save(auth) {
            Ok(()) => Ok(()),
            // Contention is not backend unavailability: a fallback would hide
            // the new credential behind the existing encrypted value.
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || AuthFileSizeError::from_io(&err).is_some() =>
            {
                Err(err)
            }
            Err(err) => {
                match self.keyring_storage.load() {
                    Ok(None) => {}
                    Ok(Some(_)) | Err(_) => return Err(err),
                }
                warn!("failed to save auth to keyring, falling back to file storage: {err}");
                self.file_storage.save(auth)
            }
        }
    }

    fn delete(&self) -> std::io::Result<bool> {
        // Keyring storage will delete from disk as well
        self.keyring_storage.delete()
    }
}

// A global in-memory store for mapping codex_home -> AuthDotJson.
static EPHEMERAL_AUTH_STORE: Lazy<Mutex<HashMap<String, AuthDotJson>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));



#[derive(Clone, Debug)]
struct EphemeralAuthStorage {
    codex_home: PathBuf,
}

impl EphemeralAuthStorage {
    fn new(codex_home: PathBuf) -> Self {
        Self { codex_home }
    }

    fn with_store<F, T>(&self, action: F) -> std::io::Result<T>
    where
        F: FnOnce(&mut HashMap<String, AuthDotJson>, String) -> std::io::Result<T>,
    {
        let key = compute_store_key(&self.codex_home)?;
        let mut store = EPHEMERAL_AUTH_STORE
            .lock()
            .map_err(|_| std::io::Error::other("failed to lock ephemeral auth storage"))?;
        action(&mut store, key)
    }
}

impl AuthStorageBackend for EphemeralAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.with_store(|store, key| Ok(store.get(&key).cloned()))
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.with_store(|store, key| {
            store.insert(key, auth.clone());
            Ok(())
        })
    }

    fn delete(&self) -> std::io::Result<bool> {
        self.with_store(|store, key| Ok(store.remove(&key).is_some()))
    }
}

/// Prepare the store key and acquire the store before entering a caller's short memory transaction.
pub(super) fn with_ephemeral_auth_entry<T>(
    codex_home: &Path,
    action: impl FnOnce(std::collections::hash_map::Entry<'_, String, AuthDotJson>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    with_keyed_ephemeral_auth_entry(ephemeral_auth_entry_key(codex_home)?, action)
}

pub(super) fn ephemeral_auth_entry_key(codex_home: &Path) -> std::io::Result<String> {
    compute_store_key(codex_home)
}

/// Enter the same store transaction with a key already resolved by the caller.
pub(super) fn with_keyed_ephemeral_auth_entry<T>(
    key: String,
    action: impl FnOnce(std::collections::hash_map::Entry<'_, String, AuthDotJson>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut store = EPHEMERAL_AUTH_STORE
        .lock()
        .map_err(|_| std::io::Error::other("failed to lock ephemeral auth storage"))?;
    action(store.entry(key))
}

pub(super) fn create_auth_storage(
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Arc<dyn AuthStorageBackend> {
    let keyring_store: Arc<dyn KeyringStore> = Arc::new(DefaultKeyringStore);
    let home = codex_home.clone();
    let inner: Arc<dyn AuthStorageBackend> = match mode {
        AuthCredentialsStoreMode::File => Arc::new(FileAuthStorage::new(codex_home)),
        AuthCredentialsStoreMode::Keyring => {
            create_keyring_auth_storage(codex_home, keyring_store, keyring_backend_kind)
        }
        AuthCredentialsStoreMode::Auto => Arc::new(AutoAuthStorage::new(
            codex_home,
            keyring_store,
            keyring_backend_kind,
        )),
        AuthCredentialsStoreMode::Ephemeral => Arc::new(EphemeralAuthStorage::new(codex_home)),
    };
    Arc::new(TransactionalAuthStorage {
        inner,
        home,
        ephemeral: mode == AuthCredentialsStoreMode::Ephemeral,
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

