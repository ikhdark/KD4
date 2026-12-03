//! This file handles all logic related to managing MCP OAuth credentials.
//! Credentials are stored with Windows Credential Manager through the keyring crate.
//! https://crates.io/crates/keyring
//!
//! If the keyring is not available or fails, we fall back to CODEX_HOME/.credentials.json which is consistent with other coding CLI agents.

mod store_lock;


use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_secrets::LocalSecretsBackend;
use codex_secrets::LocalSecretsNamespace;
use codex_secrets::SecretName;
use codex_secrets::SecretScope;
use oauth2::AccessToken;
use oauth2::RefreshToken;
use oauth2::Scope;
use oauth2::TokenResponse;
use oauth2::basic::BasicTokenType;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationMetadata;
use rmcp::transport::auth::CredentialRefreshGuard;
use rmcp::transport::auth::OAuthTokenResponse;
use rmcp::transport::auth::StoredCredentials;
use rmcp::transport::auth::VendorExtraTokenFields;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::map::Map as JsonMap;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tempfile::NamedTempFile;
use tracing::warn;

use self::store_lock::OAuthStore;
use self::store_lock::OAuthStoreLock;
use self::store_lock::OAuthStoreLockFailure;

use codex_keyring_store::DefaultKeyringStore;
use codex_keyring_store::KeyringStore;
use rmcp::transport::auth::CredentialStore;
use rmcp::transport::auth::InMemoryCredentialStore;
use tokio::sync::Mutex;

const KEYRING_SERVICE: &str = "Codex MCP Credentials";
const MCP_OAUTH_SECRET_PREFIX: &str = "MCP_OAUTH";
const REFRESH_SKEW_MILLIS: u64 = 30_000;

/// Credential durability is separate from whether the server operation ran.
#[derive(Debug, thiserror::Error)]
pub enum OAuthPersistenceError {
    #[error("MCP OAuth credential persistence failed; durable authentication was not confirmed")]
    Failed(#[source] anyhow::Error),
    #[error("MCP OAuth credential durability is unconfirmed; persistence may still complete")]
    Pending,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum CredentialBackend {
    File,
    Direct,
    Secrets,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CredentialAuthority {
    backend: Option<CredentialBackend>,
    fingerprint: Option<String>,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    secure_slot: Option<u64>,
}

/// Only a successful publication updates a loaded client's claim. The staged
/// claim lets that same client recognize recovery of its own secure write.
#[derive(Default)]
struct OAuthAuthorityClaim {
    committed: Option<CredentialAuthority>,
    staged: Option<CredentialAuthority>,
}

#[derive(Clone)]
pub(crate) struct OAuthRequestAuthority {
    paths: Arc<AuthorityPaths>,
    claim: Arc<std::sync::Mutex<OAuthAuthorityClaim>>,
    login_attempt: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
#[error("MCP OAuth authority changed; reconnect after login or logout")]
struct OAuthAuthorityChanged;

impl OAuthRequestAuthority {
    fn new(paths: AuthorityPaths, state: &CredentialAuthorityRecord, login: bool) -> Self {
        Self {
            paths: Arc::new(paths),
            claim: Arc::new(std::sync::Mutex::new(OAuthAuthorityClaim {
                committed: state.committed.clone(),
                staged: None,
            })),
            login_attempt: login.then_some(state.login_attempt),
        }
    }

    fn lock_claim(&self) -> std::sync::MutexGuard<'_, OAuthAuthorityClaim> {
        self.claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn validate(
        &self,
        state: &CredentialAuthorityRecord,
        claim: &mut OAuthAuthorityClaim,
    ) -> Result<()> {
        // Routine refresh may replace committed credentials while login is open.
        if let Some(attempt) = self.login_attempt {
            return if state.login_attempt == attempt {
                Ok(())
            } else {
                Err(OAuthAuthorityChanged.into())
            };
        }
        if state.committed != claim.committed {
            if claim.staged.is_some() && state.committed == claim.staged {
                claim.committed = claim.staged.take();
            } else {
                return Err(OAuthAuthorityChanged.into());
            }
        }
        Ok(())
    }

    /// Reserve this identity before dispatch. Keep the reservation until
    /// publication, including after an ambiguous network or storage result.
    pub(crate) async fn reserve_refresh(&self) -> Result<()> {
        self.change_refresh_reservation(true).await
    }

    pub(crate) async fn release_refresh(&self) -> Result<()> {
        self.change_refresh_reservation(false).await
    }

    async fn change_refresh_reservation(&self, reserve: bool) -> Result<()> {
        let authority = self.clone();
        tokio::task::spawn_blocking(move || {
            anyhow::ensure!(authority.login_attempt.is_none(), "interactive OAuth cannot refresh");
            let paths = &authority.paths;
            let _writer = paths.lock_writer()?;
            let mut state = paths.read()?.context("MCP OAuth identity authority is missing")?;
            authority.validate(&state, &mut authority.lock_claim())?;
            if reserve && state.refreshing {
                anyhow::bail!("MCP OAuth refresh is in progress or unconfirmed; sign in again if it did not complete");
            }
            if state.refreshing != reserve {
                state.refreshing = reserve;
                paths.write(&state)?;
            }
            Ok(())
        })
        .await
        .context("MCP OAuth refresh reservation task failed")?
    }

    pub(crate) async fn check(&self) -> Result<()> {
        let authority = self.clone();
        tokio::task::spawn_blocking(move || {
            // Never wait for the cross-process writer or read a credential
            // backend. Atomic replacement yields one complete authority record.
            let mut claim = authority.lock_claim();
            let state = authority
                .paths
                .read()?
                .context("MCP OAuth identity authority is missing")?;
            authority.validate(&state, &mut claim)
        })
        .await
        .context("MCP OAuth authority admission task failed")?
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct CredentialAuthorityRecord {
    committed: Option<CredentialAuthority>,
    pending: Option<CredentialAuthority>,
    login_attempt: u64,
    write_generation: u64,
    #[serde(default)]
    refreshing: bool,
    #[serde(default)]
    retired: Vec<RetiredSecureSlot>,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct RetiredSecureSlot {
    backend: CredentialBackend,
    slot: Option<u64>,
}

impl CredentialAuthorityRecord {
    fn retire(&mut self, previous: Option<CredentialAuthority>) {
        if let Some(previous) = previous
            && let Some(backend) = previous.backend
        {
            self.record_cleanup(backend, previous.secure_slot);
        }
    }

    fn record_cleanup(&mut self, backend: CredentialBackend, slot: Option<u64>) {
        // A legacy Direct slot belongs to all homes, not to this record.
        if backend == CredentialBackend::File
            || backend == CredentialBackend::Direct && slot.is_none()
        {
            return;
        }
        let retired = RetiredSecureSlot { backend, slot };
        if !self.retired.contains(&retired) {
            self.retired.push(retired);
        }
    }
}

/// Read-only upgrade source. New authorities (including empty entries and
/// logout tombstones) never fall back to the aggregate once initialized.
#[derive(Deserialize)]
struct LegacyCredentialAuthorities {
    version: u32,
    entries: BTreeMap<String, CredentialAuthority>,
    #[serde(default)]
    login_attempts: BTreeMap<String, u64>,
}

struct AuthorityPaths {
    record: PathBuf,
    lock: PathBuf,
}

impl AuthorityPaths {
    fn new(home: &Path, server: &str, url: &str) -> Result<Self> {
        let identity = hex::encode(Sha256::digest(serde_json::to_vec(&(server, url))?));
        let directory = home.join("mcp-oauth-authorities");
        Ok(Self {
            record: directory.join(format!("{identity}.json")),
            lock: directory.join(format!("{identity}.lock")),
        })
    }

    fn lock_writer(&self) -> Result<fs::File> {
        fs::create_dir_all(self.lock.parent().context("missing OAuth authority directory")?)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock)
            .context("open OAuth identity writer lock")?;
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock)
                    if started.elapsed() < Duration::from_secs(60) =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    return Err(std::io::Error::from(error)).context("lock OAuth identity writer");
                }
            }
        }
    }

    fn read(&self) -> Result<Option<CredentialAuthorityRecord>> {
        match fs::read(&self.record) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .context("invalid OAuth identity authority"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("read OAuth identity authority"),
        }
    }

    fn initialize(&self, home: &Path, key: &str) -> Result<CredentialAuthorityRecord> {
        if let Some(record) = self.read()? {
            return Ok(record);
        }
        let mut record = CredentialAuthorityRecord::default();
        let legacy_path = home.join("mcp-oauth-authority.json");
        if legacy_path.try_exists()? {
            let _transaction = OAuthStoreLock::acquire(home, OAuthStore::Authority)?;
            let bytes = fs::read(legacy_path).context("read legacy OAuth credential authority")?;
            let mut legacy: LegacyCredentialAuthorities = serde_json::from_slice(&bytes)
                .context("invalid legacy OAuth credential authority")?;
            anyhow::ensure!(legacy.version == 1, "unsupported OAuth credential authority version");
            record.committed = legacy.entries.remove(key);
            record.login_attempt = legacy.login_attempts.remove(key).unwrap_or_default();
        }
        self.write(&record)?;
        Ok(record)
    }

    fn write(&self, state: &CredentialAuthorityRecord) -> Result<()> {
        replace_credential_file(&self.record, &serde_json::to_vec(state)?)?;
        // The authority directory itself may have just been created.
        let home = self.record.parent().and_then(Path::parent)
            .context("missing OAuth credential home")?;
        sync_credential_directory(home)
    }

    fn publish(
        &self,
        state: &CredentialAuthorityRecord,
        authority: Option<&OAuthRequestAuthority>,
    ) -> Result<()> {
        // For clones of the saving client, make replacement and updating
        // expected authority one observable operation. Other clients rely on CAS.
        let mut claim = authority.map(OAuthRequestAuthority::lock_claim);
        self.write(state).context("failed to publish OAuth credential authority")?;
        if let Some(claim) = claim.as_mut() {
            claim.committed.clone_from(&state.committed);
            claim.staged = None;
        }
        Ok(())
    }

    fn validate_claim(
        &self,
        state: &CredentialAuthorityRecord,
        authority: Option<&OAuthRequestAuthority>,
    ) -> Result<()> {
        if let Some(authority) = authority {
            anyhow::ensure!(
                self.record == authority.paths.record,
                "OAuth credential authority does not match the save target"
            );
            authority.validate(state, &mut authority.lock_claim())?;
        }
        Ok(())
    }
}

// This is a commitment to credential contents, never an expiry-based ordering.
// Exclude RMCP's relative expires_in, which is refreshed on every load, and use
// the common durable fields represented by both supported storage formats.
fn credential_fingerprint(tokens: &StoredOAuthTokens) -> Result<String> {
    let response = &tokens.token_response.0;
    let mut payload = serde_json::json!({
        "server_name": tokens.server_name, "url": tokens.url, "client_id": tokens.client_id,
        "access_token": response.access_token().secret(),
        "refresh_token": response.refresh_token().map(RefreshToken::secret),
        "scopes": response.scopes().map(|values| values.iter().map(|scope| scope.to_string()).collect::<Vec<_>>()).unwrap_or_default(),
        "expires_at": tokens.expires_at,
    });
    // Omit missing fields to keep already-committed legacy fingerprints valid.
    if let Some(binding) = &tokens.authorization_server {
        payload["authorization_server"] = serde_json::to_value(binding)?;
    }
    if let Some(resource) = &tokens.oauth_resource {
        payload["oauth_resource"] = serde_json::to_value(resource)?;
    }
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&payload)?)))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredOAuthTokens {
    pub server_name: String,
    pub url: String,
    pub client_id: String,
    pub token_response: WrappedOAuthTokenResponse,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_server: Option<OAuthAuthorizationServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_received_at: Option<u64>,
}

/// Providers without issuer metadata are supported without treating all
/// missing-issuer providers as equivalent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthAuthorizationServer {
    issuer: Option<String>,
    authorization_endpoint: String,
    token_endpoint: String,
}

impl OAuthAuthorizationServer {
    pub(crate) fn from_metadata(metadata: &AuthorizationMetadata) -> Self {
        Self {
            issuer: metadata.issuer.clone(),
            authorization_endpoint: metadata.authorization_endpoint.clone(),
            token_endpoint: metadata.token_endpoint.clone(),
        }
    }

    pub(crate) fn matches(&self, metadata: &AuthorizationMetadata) -> bool {
        match (&self.issuer, &metadata.issuer) {
            (Some(stored), Some(current)) => stored == current,
            (None, None) => self.authorization_endpoint == metadata.authorization_endpoint
                && self.token_endpoint == metadata.token_endpoint,
            _ => false,
        }
    }
}

impl StoredOAuthTokens {
    pub(crate) fn sdk_credentials(&self) -> StoredCredentials {
        let received_at = self.token_received_at.or_else(|| self.expires_at.map(|_| epoch_seconds()));
        let mut response = self.token_response.0.clone();
        if let (Some(expires_at), Some(received_at)) = (self.expires_at, received_at) {
            // Restore the same absolute expiry, not a lifetime measured from startup.
            let remaining_from_receipt = Duration::from_secs((expires_at / 1000).saturating_sub(received_at));
            response.set_expires_in(Some(&remaining_from_receipt));
        }
        let scopes = response.scopes()
            .map(|scopes| scopes.iter().map(|scope| AsRef::<str>::as_ref(scope).to_owned()).collect())
            .unwrap_or_default();
        StoredCredentials::new(self.client_id.clone(), Some(response), scopes, received_at)
            .with_issuer(self.authorization_server.as_ref().and_then(|binding| binding.issuer.clone()))
    }
}

fn epoch_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Wrap OAuthTokenResponse to allow for partial equality comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WrappedOAuthTokenResponse(pub OAuthTokenResponse);

impl PartialEq for WrappedOAuthTokenResponse {
    fn eq(&self, other: &Self) -> bool {
        // Provider extra fields can be HashMaps. Object member order is not
        // part of the token identity used for expiry and admitted writes.
        match (serde_json::to_value(self), serde_json::to_value(other)) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoredOAuthTokenStatus {
    Missing,
    Usable,
    AuthorizationRequired,
}

pub(crate) fn load_oauth_tokens(
    codex_home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<Option<StoredOAuthTokens>> {
    load_oauth_tokens_with_authority(codex_home, server_name, url, store_mode, keyring_backend_kind)
        .map(|(tokens, _)| tokens)
}

pub(crate) fn load_oauth_tokens_with_authority(
    codex_home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<(Option<StoredOAuthTokens>, OAuthRequestAuthority)> {
    let keyring_store = DefaultKeyringStore;
    load_oauth_tokens_coordinated(&keyring_store, codex_home, server_name, url, store_mode, keyring_backend_kind)
}

fn load_oauth_tokens_coordinated<K: KeyringStore + Clone + 'static>(
    keyring_store: &K,
    codex_home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<(Option<StoredOAuthTokens>, OAuthRequestAuthority)> {
    let key = compute_store_key(server_name, url)?;
    let paths = AuthorityPaths::new(codex_home, server_name, url)?;
    let _writer = paths.lock_writer()?;
    let mut state = paths.initialize(codex_home, &key)?;
    let secure = SecureCredentialStore::new(keyring_store, codex_home, server_name, url, &key);

    if state.pending.as_ref().and_then(|pending| pending.backend) == Some(CredentialBackend::File) {
        recover_pending_write(&paths, &mut state, &secure)?;
    } else if state.pending.as_ref().and_then(|pending| pending.backend).is_some_and(|backend| {
        secure_backend_for(keyring_backend_kind) == backend
            && store_mode != OAuthCredentialsStoreMode::File
    }) {
        if let Err(error) = recover_pending_write(&paths, &mut state, &secure) {
            // A failed reconcile has not replaced the former authority. It
            // remains safe to load only the exact formerly committed value.
            warn!(%error, "could not finish publishing staged MCP OAuth credentials");
        }
    }

    let tokens = if let Some(committed) = state.committed.clone() {
        match committed.backend {
            None => None,
            Some(backend) if store_mode == OAuthCredentialsStoreMode::File
                && backend != CredentialBackend::File
                || store_mode == OAuthCredentialsStoreMode::Keyring
                    && backend == CredentialBackend::File => None,
            Some(CredentialBackend::File) => {
                let tokens = load_oauth_tokens_from_file(codex_home, server_name, url)?
                    .context("committed OAuth credentials are unavailable")?;
                validate_committed_tokens(&committed, &tokens, server_name, url)?;
                Some(tokens)
            }
            Some(backend) => {
                anyhow::ensure!(
                    backend == secure_backend_for(keyring_backend_kind),
                    "OAuth credential authority belongs to a different secure backend"
                );
                let tokens = secure.read(backend, committed.secure_slot)?
                    .context("committed OAuth credentials are unavailable")?;
                validate_committed_tokens(&committed, &tokens, server_name, url)?;
                if backend == CredentialBackend::Direct && committed.secure_slot.is_none()
                    && state.pending.is_none()
                {
                    // The legacy Direct entry is shared. Copy only a value
                    // authenticated by this home's prior authority, and never
                    // remove the entry on behalf of one home.
                    let migrated = prepare_secure_write(
                        &paths, &mut state, backend, &tokens, committed.revision, None,
                    )?;
                    secure.write(backend, migrated, &tokens)?;
                    publish_secure_write(&paths, &mut state, &secure, None)?;
                }
                Some(tokens)
            }
        }
    } else if state.pending.is_some() {
        // A prepared secure transaction is not a license to fall back to
        // legacy credentials while its outcome remains unresolved.
        anyhow::bail!("MCP OAuth credential authority publication is pending");
    } else {
        let load_legacy_secure = || match keyring_backend_kind {
            // No trustworthy home can be derived from a bare legacy Direct
            // entry. Require fresh authorization rather than adopt it.
            AuthKeyringBackendKind::Direct => Ok(None),
            AuthKeyringBackendKind::Secrets => secure.read(CredentialBackend::Secrets, None),
        };
        match store_mode {
            OAuthCredentialsStoreMode::File => load_oauth_tokens_from_file(codex_home, server_name, url)?,
            OAuthCredentialsStoreMode::Keyring => load_legacy_secure()
                .context("failed to read OAuth tokens from keyring")?,
            OAuthCredentialsStoreMode::Auto => match load_legacy_secure() {
                Ok(Some(tokens)) => Some(tokens),
                Err(error) if error.downcast_ref::<OAuthStoreLockFailure>().is_some() => {
                    return Err(error);
                }
                result => {
                    if let Err(error) = result {
                        warn!(%error, "failed to read OAuth tokens from keyring");
                    }
                    load_oauth_tokens_from_file(codex_home, server_name, url)?
                }
            },
        }
    };

    Ok((tokens, OAuthRequestAuthority::new(paths, &state, false)))
}

fn validate_committed_tokens(
    authority: &CredentialAuthority,
    tokens: &StoredOAuthTokens,
    server: &str,
    url: &str,
) -> Result<()> {
    anyhow::ensure!(
        tokens.server_name == server && tokens.url == url
            && authority.fingerprint.as_deref() == Some(credential_fingerprint(tokens)?.as_str()),
        "OAuth credentials do not match their committed authority"
    );
    Ok(())
}

pub(crate) fn oauth_token_status(
    codex_home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<StoredOAuthTokenStatus> {
    Ok(
        match load_oauth_tokens(
            codex_home,
            server_name,
            url,
            store_mode,
            keyring_backend_kind,
        )?
        .as_ref()
        {
            None => StoredOAuthTokenStatus::Missing,
            Some(tokens) if oauth_tokens_are_usable(tokens) => StoredOAuthTokenStatus::Usable,
            Some(_) => StoredOAuthTokenStatus::AuthorizationRequired,
        },
    )
}

fn oauth_tokens_are_usable(tokens: &StoredOAuthTokens) -> bool {
    if tokens.client_id.trim().is_empty() || tokens.authorization_server.is_none() {
        return false;
    }

    let token_response = &tokens.token_response.0;
    if token_needs_refresh(tokens.expires_at) {
        return token_response
            .refresh_token()
            .is_some_and(|token| !token.secret().trim().is_empty());
    }

    !token_response.access_token().secret().trim().is_empty()
}

fn refresh_expires_in_from_timestamp(tokens: &mut StoredOAuthTokens) {
    let Some(expires_at) = tokens.expires_at else {
        return;
    };

    match expires_in_from_timestamp(expires_at) {
        Some(seconds) => {
            let duration = Duration::from_secs(seconds);
            tokens.token_response.0.set_expires_in(Some(&duration));
        }
        None => {
            // RMCP treats a missing expiry as unknown and uses the access token
            // as-is. Treat a known-expired timestamp as an explicit zero so
            // startup refreshes the token before the first request.
            tokens
                .token_response
                .0
                .set_expires_in(Some(&Duration::ZERO));
        }
    }
}


fn secure_backend_for(kind: AuthKeyringBackendKind) -> CredentialBackend {
    match kind {
        AuthKeyringBackendKind::Direct => CredentialBackend::Direct,
        AuthKeyringBackendKind::Secrets => CredentialBackend::Secrets,
    }
}

struct SecureCredentialStore<'a, K> {
    keyring: &'a K,
    home: &'a Path,
    server: &'a str,
    url: &'a str,
    legacy_key: &'a str,
}

impl<'a, K: KeyringStore + Clone + 'static> SecureCredentialStore<'a, K> {
    fn new(keyring: &'a K, home: &'a Path, server: &'a str, url: &'a str, legacy_key: &'a str) -> Self {
        Self { keyring, home, server, url, legacy_key }
    }

    fn direct_key(&self, slot: Option<u64>) -> Result<String> {
        let Some(slot) = slot else { return Ok(self.legacy_key.to_string()); };
        let home = fs::canonicalize(self.home).context("resolve MCP OAuth credential home")?;
        let mut hash = Sha256::new();
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            for unit in home.as_os_str().encode_wide() {
                hash.update(unit.to_le_bytes());
            }
        }
        #[cfg(not(windows))]
        hash.update(home.as_os_str().as_encoded_bytes());
        let home = hex::encode(hash.finalize());
        let identity = hex::encode(Sha256::digest(serde_json::to_vec(&(self.server, self.url))?));
        Ok(format!("v2:{home}:{identity}:{slot}"))
    }

    fn secret_name(&self, slot: Option<u64>) -> Result<SecretName> {
        match slot {
            None => compute_secret_name(self.server, self.url),
            Some(slot) => {
                let identity = hex::encode_upper(Sha256::digest(serde_json::to_vec(&(self.server, self.url))?));
                SecretName::new(&format!("{MCP_OAUTH_SECRET_PREFIX}_V2_{identity}_{slot}"))
            }
        }
    }

    fn secrets(&self) -> LocalSecretsBackend {
        LocalSecretsBackend::new_with_namespace(
            self.home.to_path_buf(),
            Arc::new(self.keyring.clone()),
            LocalSecretsNamespace::McpOAuth,
        )
    }

    fn read(&self, backend: CredentialBackend, slot: Option<u64>) -> Result<Option<StoredOAuthTokens>> {
        let raw = match backend {
            CredentialBackend::Direct => self.keyring
                .load(KEYRING_SERVICE, &self.direct_key(slot)?)
                .map_err(|error| Error::new(error.into_error()))?,
            CredentialBackend::Secrets => {
                let _store_lock = OAuthStoreLock::acquire(self.home, OAuthStore::Secrets)?;
                self.secrets().get(&SecretScope::Global, &self.secret_name(slot)?)
                    .context("failed to load MCP OAuth tokens from encrypted storage")?
            }
            CredentialBackend::File => anyhow::bail!("File is not a secure OAuth credential backend"),
        };
        let Some(raw) = raw else { return Ok(None); };
        let mut tokens: StoredOAuthTokens =
            serde_json::from_str(&raw).context("invalid secure MCP OAuth credentials")?;
        anyhow::ensure!(
            tokens.server_name == self.server && tokens.url == self.url,
            "secure OAuth credentials do not match their identity"
        );
        refresh_expires_in_from_timestamp(&mut tokens);
        Ok(Some(tokens))
    }

    fn write(&self, backend: CredentialBackend, slot: u64, tokens: &StoredOAuthTokens) -> Result<()> {
        let raw = serde_json::to_string(tokens).context("failed to serialize OAuth tokens")?;
        let slot = Some(slot);
        match backend {
            CredentialBackend::Direct => self.keyring.save(KEYRING_SERVICE, &self.direct_key(slot)?, &raw)
                .map_err(|error| Error::new(error.into_error()))
                .context("failed to write OAuth tokens to keyring"),
            CredentialBackend::Secrets => {
                let _store_lock = OAuthStoreLock::acquire(self.home, OAuthStore::Secrets)?;
                self.secrets().set(&SecretScope::Global, &self.secret_name(slot)?, &raw)
                    .context("failed to write OAuth tokens to encrypted storage")
            }
            CredentialBackend::File => anyhow::bail!("File is not a secure OAuth credential backend"),
        }
    }

    fn delete(&self, backend: CredentialBackend, slot: Option<u64>) -> Result<bool> {
        match backend {
            // One home cannot delete the global legacy Direct copy.
            CredentialBackend::Direct if slot.is_none() => Ok(false),
            CredentialBackend::Direct => self.keyring.delete(KEYRING_SERVICE, &self.direct_key(slot)?)
                .map_err(|error| Error::new(error.into_error())),
            CredentialBackend::Secrets => {
                let _store_lock = OAuthStoreLock::acquire(self.home, OAuthStore::Secrets)?;
                self.secrets().delete(&SecretScope::Global, &self.secret_name(slot)?)
                    .context("failed to delete OAuth tokens from encrypted storage")
            }
            CredentialBackend::File => Ok(false),
        }
    }

    fn cleanup_retired(
        &self,
        paths: &AuthorityPaths,
        state: &mut CredentialAuthorityRecord,
    ) -> Result<bool> {
        let mut remaining = Vec::new();
        let mut removed = false;
        let mut failure = None;
        for retired in &state.retired {
            match self.delete(retired.backend, retired.slot) {
                Ok(deleted) => removed |= deleted,
                Err(error) => {
                    remaining.push(*retired);
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }
        }
        if state.retired != remaining {
            let mut next = state.clone();
            next.retired = remaining;
            paths.write(&next)?;
            *state = next;
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }
}

fn prepare_secure_write(
    paths: &AuthorityPaths,
    state: &mut CredentialAuthorityRecord,
    backend: CredentialBackend,
    tokens: &StoredOAuthTokens,
    revision: u64,
    authority: Option<&OAuthRequestAuthority>,
) -> Result<u64> {
    let generation = state.write_generation.checked_add(1)
        .context("MCP OAuth secure write generation exhausted")?;
    let candidate = CredentialAuthority {
        backend: Some(backend),
        fingerprint: Some(credential_fingerprint(tokens)?),
        revision,
        secure_slot: Some(generation),
    };
    state.write_generation = generation;
    let superseded = state.pending.replace(candidate.clone());
    state.retire(superseded);
    // Commit a token-free intent for a new slot before touching the backend.
    // The old authoritative slot stays readable until pointer publication.
    paths.write(state).context("prepare MCP OAuth secure write")?;
    if let Some(authority) = authority {
        authority.lock_claim().staged = Some(candidate);
    }
    Ok(generation)
}

fn publish_secure_write<K: KeyringStore + Clone + 'static>(
    paths: &AuthorityPaths,
    state: &mut CredentialAuthorityRecord,
    secure: &SecureCredentialStore<'_, K>,
    authority: Option<&OAuthRequestAuthority>,
) -> Result<()> {
    let mut next = state.clone();
    let candidate = next.pending.take().context("missing MCP OAuth secure write intent")?;
    let previous = next.committed.replace(candidate);
    next.refreshing = false;
    next.retire(previous);
    paths.publish(&next, authority)?;
    *state = next;
    if let Err(error) = secure.cleanup_retired(paths, state) {
        warn!(%error, "MCP OAuth credentials were committed but obsolete secure storage cleanup failed");
    }
    if let Err(error) = delete_oauth_tokens_from_file(secure.home, secure.legacy_key) {
        warn!(%error, "secure OAuth credentials were committed but plaintext fallback cleanup failed");
    }
    Ok(())
}

fn recover_pending_write<K: KeyringStore + Clone + 'static>(
    paths: &AuthorityPaths,
    state: &mut CredentialAuthorityRecord,
    secure: &SecureCredentialStore<'_, K>,
) -> Result<()> {
    let Some(pending) = &state.pending else { return Ok(()); };
    let backend = pending.backend.context("missing staged OAuth credential backend")?;
    if backend == CredentialBackend::File {
        let tokens = load_oauth_tokens_from_file(secure.home, secure.server, secure.url)?;
        if tokens.as_ref().is_some_and(|tokens| {
            validate_committed_tokens(pending, tokens, secure.server, secure.url).is_ok()
        }) {
            // An interrupted writer may have stopped immediately after rename.
            sync_credential_directory(secure.home)?;
            return publish_file_write(paths, state, secure, None);
        }
        if let Some(committed) = state.committed.as_ref().filter(|entry| {
            entry.backend == Some(CredentialBackend::File)
        }) {
            validate_committed_tokens(
                committed,
                &tokens.context("committed OAuth credentials are unavailable")?,
                secure.server,
                secure.url,
            )?;
        }
        // The candidate was not installed. Keep the preceding authority.
        let mut next = state.clone();
        next.pending = None;
        paths.write(&next)?;
        *state = next;
        return Ok(());
    }
    let slot = pending.secure_slot.context("missing staged OAuth credential slot")?;
    if let Some(tokens) = secure.read(backend, Some(slot))? {
        validate_committed_tokens(pending, &tokens, secure.server, secure.url)?;
        if backend == CredentialBackend::Secrets {
            // The previous writer may have stopped after installing ciphertext
            // but before its durability barrier. Recommit the exact candidate
            // before the authority can retire the preceding slot.
            secure.write(backend, slot, &tokens)?;
        }
        publish_secure_write(paths, state, secure, None)
    } else {
        // No value at this exact generation: the backend write did not complete.
        let mut next = state.clone();
        next.pending = None;
        paths.write(&next)?;
        *state = next;
        Ok(())
    }
}

fn publish_file_write<K: KeyringStore + Clone + 'static>(
    paths: &AuthorityPaths,
    state: &mut CredentialAuthorityRecord,
    secure: &SecureCredentialStore<'_, K>,
    authority: Option<&OAuthRequestAuthority>,
) -> Result<()> {
    let mut next = state.clone();
    let candidate = next.pending.take().context("missing MCP OAuth fallback write intent")?;
    let previous = next.committed.replace(candidate);
    next.refreshing = false;
    next.retire(previous);
    paths.publish(&next, authority)?;
    *state = next;
    // Retire conclusively removed/absent slots on fallback commits too.
    if let Err(error) = secure.cleanup_retired(paths, state) {
        warn!(%error, "MCP OAuth fallback credentials were committed but obsolete secure storage cleanup failed");
    }
    Ok(())
}

pub fn save_oauth_tokens(
    codex_home: &Path,
    server_name: &str,
    tokens: &StoredOAuthTokens,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<()> {
    let mut tokens = tokens.clone();
    tokens.token_received_at.get_or_insert_with(epoch_seconds);
    save_oauth_tokens_coordinated(
        &DefaultKeyringStore, codex_home, keyring_backend_kind, server_name, &tokens, store_mode,
        None, None,
    )
}

pub(crate) async fn begin_oauth_login(
    home: &Path,
    server: &str,
    url: &str,
    active: impl Fn() -> bool + Send + 'static,
) -> Result<OAuthRequestAuthority> {
    let (home, server, url) = (home.to_path_buf(), server.to_string(), url.to_string());
    tokio::task::spawn_blocking(move || {
        let key = compute_store_key(&server, &url)?;
        let paths = AuthorityPaths::new(&home, &server, &url)?;
        let _writer = paths.lock_writer()?;
        anyhow::ensure!(active(), "MCP OAuth login is no longer active");
        let mut state = paths.initialize(&home, &key)?;
        let secure = SecureCredentialStore::new(&DefaultKeyringStore, &home, &server, &url, &key);
        if state.pending.as_ref().and_then(|pending| pending.backend) == Some(CredentialBackend::File) {
            // A transient error must not erase an intent for plaintext that
            // may already have replaced its preceding authoritative value.
            recover_pending_write(&paths, &mut state, &secure)?;
        } else if let Err(error) = recover_pending_write(&paths, &mut state, &secure) {
            // A newer explicit login may supersede a pending secure write
            // whose backend cannot be reached, but a canceled login cannot.
            warn!(%error, "new MCP OAuth login supersedes an unresolved secure write");
            let pending = state.pending.take();
            state.retire(pending);
        }
        anyhow::ensure!(active(), "MCP OAuth login is no longer active");
        state.login_attempt = state.login_attempt.checked_add(1)
            .context("MCP OAuth login generation exhausted")?;
        paths.write(&state)?;
        Ok(OAuthRequestAuthority::new(paths, &state, true))
    }).await.context("MCP OAuth login admission failed")?
}

pub(crate) fn save_oauth_login_tokens(
    home: &Path,
    server: &str,
    tokens: &StoredOAuthTokens,
    mode: OAuthCredentialsStoreMode,
    backend: AuthKeyringBackendKind,
    authority: &OAuthRequestAuthority,
    active: impl Fn() -> bool,
) -> Result<()> {
    save_oauth_tokens_coordinated(
        &DefaultKeyringStore, home, backend, server, tokens, mode, Some(authority), Some(&active),
    )
}

#[allow(clippy::too_many_arguments)]
fn save_oauth_tokens_coordinated<K: KeyringStore + Clone + 'static>(
    keyring_store: &K,
    codex_home: &Path,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    tokens: &StoredOAuthTokens,
    mode: OAuthCredentialsStoreMode,
    expected: Option<&OAuthRequestAuthority>,
    active: Option<&dyn Fn() -> bool>,
) -> Result<()> {
    anyhow::ensure!(server_name == tokens.server_name, "OAuth credential server identity does not match the save target");
    let key = compute_store_key(server_name, &tokens.url)?;
    let paths = AuthorityPaths::new(codex_home, server_name, &tokens.url)?;
    let _writer = paths.lock_writer()?;
    anyhow::ensure!(active.is_none_or(|active| active()), "MCP OAuth login is no longer active");
    let mut state = paths.initialize(codex_home, &key)?;
    paths.validate_claim(&state, expected)?;

    let secure = SecureCredentialStore::new(keyring_store, codex_home, server_name, &tokens.url, &key);
    let backend = secure_backend_for(keyring_backend_kind);
    if state.pending.as_ref().is_some_and(|pending| {
        pending.backend == Some(CredentialBackend::File)
            || expected.is_some() && mode != OAuthCredentialsStoreMode::File
                && pending.backend == Some(backend)
    }) {
        recover_pending_write(&paths, &mut state, &secure)?;
        paths.validate_claim(&state, expected)?;
    }

    let revision = next_credential_revision(&state)?;
    let mut tokens = tokens.clone();
    tokens.expires_at = tokens.expires_at.or_else(|| {
        compute_expires_at_millis(&tokens.token_response.0, tokens.token_received_at)
    });
    // The admission fence has passed. An admitted save must finish or leave
    // enough durable evidence for later reconciliation, even for login.
    anyhow::ensure!(active.is_none_or(|active| active()), "MCP OAuth login is no longer active");
    let fallback_message = if mode == OAuthCredentialsStoreMode::File {
        None
    } else {
        let slot = prepare_secure_write(&paths, &mut state, backend, &tokens, revision, expected)?;
        match secure.write(backend, slot, &tokens) {
            Ok(()) => return publish_secure_write(&paths, &mut state, &secure, expected),
            Err(error)
                if mode == OAuthCredentialsStoreMode::Keyring
                    || LocalSecretsBackend::write_may_be_published(&error)
                    || error.downcast_ref::<OAuthStoreLockFailure>().is_some()
                    || error.downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == ErrorKind::WouldBlock) =>
            {
                return Err(error);
            }
            Err(error) => {
                let message = error.to_string();
                warn!("falling back to file storage for OAuth tokens: {message}");
                Some(message)
            }
        }
    };
    let candidate = CredentialAuthority {
        backend: Some(CredentialBackend::File),
        fingerprint: Some(credential_fingerprint(&tokens)?),
        revision,
        secure_slot: None,
    };
    let superseded = state.pending.replace(candidate.clone());
    state.retire(superseded);
    // Persist a token-free intent before replacing the aggregate. Recovery
    // compares the installed entry with this exact candidate or the old pointer.
    paths.write(&state).context("prepare MCP OAuth fallback write")?;
    if let Some(authority) = expected {
        authority.lock_claim().staged = Some(candidate);
    }
    save_oauth_tokens_to_file(codex_home, &tokens).map_err(|error| match fallback_message {
        Some(message) => error.context(format!("failed to write OAuth tokens to keyring: {message}")),
        None => error,
    })?;
    publish_file_write(&paths, &mut state, &secure, expected)
}

fn next_credential_revision(state: &CredentialAuthorityRecord) -> Result<u64> {
    state.committed.as_ref().map_or(0, |authority| authority.revision)
        .checked_add(1).context("MCP OAuth authority revision exhausted")
}

pub fn delete_oauth_tokens(
    codex_home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<bool> {
    delete_oauth_tokens_from_keyring_and_file(
        &DefaultKeyringStore, codex_home, store_mode, keyring_backend_kind, server_name, url, None,
    )
}

fn delete_oauth_tokens_from_keyring_and_file<K: KeyringStore + Clone + 'static>(
    keyring_store: &K,
    codex_home: &Path,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    url: &str,
    expected: Option<&OAuthRequestAuthority>,
) -> Result<bool> {
    let key = compute_store_key(server_name, url)?;
    let paths = AuthorityPaths::new(codex_home, server_name, url)?;
    let _writer = paths.lock_writer()?;
    let mut state = paths.initialize(codex_home, &key)?;
    paths.validate_claim(&state, expected)?;
    let revision = next_credential_revision(&state)?;
    if expected.is_none() {
        state.login_attempt = state.login_attempt.checked_add(1)
            .context("MCP OAuth login generation exhausted")?;
    }
    let previous = state.committed.replace(CredentialAuthority {
        backend: None,
        fingerprint: None,
        revision,
        secure_slot: None,
    });
    let pending = state.pending.take();
    let removed = previous.as_ref().is_some_and(|authority| authority.backend.is_some());
    let uses_secrets = keyring_backend_kind == AuthKeyringBackendKind::Secrets
        || [&previous, &pending].iter().any(|authority| {
            authority.as_ref().and_then(|authority| authority.backend)
                == Some(CredentialBackend::Secrets)
        });
    state.retire(previous);
    state.retire(pending);
    if uses_secrets {
        state.record_cleanup(CredentialBackend::Secrets, None);
    }
    state.refreshing = false;
    // Revoke before potentially slow cleanup, retaining physical cleanup
    // custody in the tombstone if the backend is temporarily unavailable.
    paths.publish(&state, expected)?;

    let secure = SecureCredentialStore::new(keyring_store, codex_home, server_name, url, &key);
    let keyring_removed = match secure.cleanup_retired(&paths, &mut state) {
        Ok(deleted) => Ok(deleted),
        Err(error) => {
            warn!(%error, "failed to delete MCP OAuth credentials after revoking authority");
            if store_mode == OAuthCredentialsStoreMode::File {
                Ok(false)
            } else {
                Err(error).context("failed to delete OAuth tokens from keyring")
            }
        }
    };
    let file_removed = delete_oauth_tokens_from_file(codex_home, &key)?;
    Ok(keyring_removed? || removed || file_removed)
}

#[derive(Clone)]
pub(crate) struct OAuthPersistor {
    inner: Arc<OAuthPersistorInner>,
}

struct OAuthPersistorInner {
    credential_store: InMemoryCredentialStore,
    refresh_lock: Arc<Mutex<()>>,
    persistence: OAuthPersistenceState,
    authority: OAuthRequestAuthority,
    retrying: std::sync::atomic::AtomicBool,
    retry_generation: std::sync::atomic::AtomicU64,
}

enum OAuthPersistenceOperation {
    Save {
        server_name: String,
        tokens: Box<StoredOAuthTokens>,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
    },
    Delete {
        server_name: String,
        url: String,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
    },
}

impl OAuthPersistenceOperation {
    fn execute(self, codex_home: &Path, authority: &OAuthRequestAuthority) -> Result<()> {
        match self {
            Self::Save {
                server_name,
                tokens,
                store_mode,
                keyring_backend_kind,
            } => save_oauth_tokens_coordinated(
                &DefaultKeyringStore, codex_home, keyring_backend_kind,
                &server_name, &tokens, store_mode, Some(authority), None,
            ),
            Self::Delete {
                server_name,
                url,
                store_mode,
                keyring_backend_kind,
            } => delete_oauth_tokens_from_keyring_and_file(
                &DefaultKeyringStore, codex_home, store_mode, keyring_backend_kind,
                &server_name, &url, Some(authority),
            )
            .map(drop),
        }
    }
}

type OAuthPersistenceExecutor = Arc<dyn Fn(OAuthPersistenceOperation) -> Result<()> + Send + Sync>;

struct OAuthPersistenceState {
    server_name: String,
    url: String,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    operation_lock: Arc<Mutex<()>>,
    last_credentials: Arc<Mutex<Option<StoredOAuthTokens>>>,
    pending_write: Arc<std::sync::Mutex<Option<PendingOAuthWrite>>>,
    next_write_generation: std::sync::atomic::AtomicU64,
    executor: OAuthPersistenceExecutor,
}

struct PendingOAuthWrite {
    generation: u64,
    credentials: Option<StoredOAuthTokens>,
}

struct PendingOAuthWriteGuard {
    pending: Arc<std::sync::Mutex<Option<PendingOAuthWrite>>>,
    generation: u64,
}

impl Drop for PendingOAuthWriteGuard {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending
            .as_ref()
            .is_some_and(|write| write.generation == self.generation)
        {
            *pending = None;
        }
    }
}

impl OAuthPersistenceState {
    fn new(
        server_name: String,
        url: String,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        initial_credentials: Option<StoredOAuthTokens>,
        executor: OAuthPersistenceExecutor,
    ) -> Self {
        Self {
            server_name,
            url,
            store_mode,
            keyring_backend_kind,
            operation_lock: Arc::new(Mutex::new(())),
            last_credentials: Arc::new(Mutex::new(initial_credentials)),
            pending_write: Arc::default(),
            next_write_generation: std::sync::atomic::AtomicU64::new(0),
            executor,
        }
    }


    async fn persist_with_guard(
        &self,
        credentials: Option<StoredCredentials>,
        operation_guard: tokio::sync::OwnedMutexGuard<()>,
        custody: OAuthPersistor,
    ) -> Result<()> {
        let credential = credentials.and_then(|stored| {
            stored.token_response.map(|response| (stored.client_id, response, stored.token_received_at))
        });
        match credential {
            Some((client_id, credentials, token_received_at)) => {
                let previous = self.last_credentials.lock().await.clone();
                let expires_at = compute_expires_at_millis(&credentials, token_received_at);
                let new_token_response = WrappedOAuthTokenResponse(credentials);
                let same_token = previous
                    .as_ref()
                    .map(|previous| previous.token_response == new_token_response
                        && previous.token_received_at == token_received_at)
                    .unwrap_or(false);
                let expires_at = if same_token {
                    previous.as_ref().and_then(|previous| previous.expires_at)
                } else {
                    expires_at
                };
                let stored = StoredOAuthTokens {
                    server_name: self.server_name.clone(),
                    url: self.url.clone(),
                    client_id,
                    token_response: new_token_response,
                    expires_at,
                    authorization_server: previous.as_ref().and_then(|tokens| tokens.authorization_server.clone()),
                    oauth_resource: previous.as_ref().and_then(|tokens| tokens.oauth_resource.clone()),
                    token_received_at,
                };
                if !same_token
                    || !previous.as_ref().is_some_and(|previous| {
                        previous.server_name == stored.server_name
                            && previous.url == stored.url
                            && previous.client_id == stored.client_id
                            && previous.expires_at == stored.expires_at
                    })
                {
                    self.execute(
                        OAuthPersistenceOperation::Save {
                            server_name: self.server_name.clone(),
                            tokens: Box::new(stored),
                            store_mode: self.store_mode,
                            keyring_backend_kind: self.keyring_backend_kind,
                        },
                        operation_guard,
                        custody,
                    )
                    .await?;
                }
            }
            None => {
                if self.last_credentials.lock().await.is_some() {
                    self
                        .execute(
                            OAuthPersistenceOperation::Delete {
                                server_name: self.server_name.clone(),
                                url: self.url.clone(),
                                store_mode: self.store_mode,
                                keyring_backend_kind: self.keyring_backend_kind,
                            },
                            operation_guard,
                            custody,
                        )
                        .await?;
                }
            }
        }

        Ok(())
    }

    async fn execute(
        &self,
        operation: OAuthPersistenceOperation,
        operation_guard: tokio::sync::OwnedMutexGuard<()>,
        custody: OAuthPersistor,
    ) -> Result<()> {
        let executor = Arc::clone(&self.executor);
        let last_credentials = Arc::clone(&self.last_credentials);
        let next_credentials = match &operation {
            OAuthPersistenceOperation::Save { tokens, .. } => Some(*tokens.clone()),
            OAuthPersistenceOperation::Delete { .. } => None,
        };
        let generation = self
            .next_write_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *self
            .pending_write
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingOAuthWrite {
            generation,
            credentials: next_credentials.clone(),
        });
        let pending_guard = PendingOAuthWriteGuard {
            pending: Arc::clone(&self.pending_write),
            generation,
        };
        tokio::task::spawn_blocking(move || {
            let _operation_guard = operation_guard;
            let _pending_guard = pending_guard;
            executor(operation).inspect_err(|error| {
                // The original observer may have timed out or coalesced. The
                // admitted owner must still surface a late durability failure.
                warn!(%error, "OAuth credential persistence failed");
                custody.retain_for_retry();
            })?;
            // The durable write and bookkeeping share ownership even if the waiter is dropped.
            *last_credentials.blocking_lock() = next_credentials;
            Ok(())
        })
        .await
        .context("OAuth credential persistence task failed")?
    }
}

impl OAuthPersistor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        server_name: String,
        url: String,
        codex_home: PathBuf,
        credential_store: InMemoryCredentialStore,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        initial_credentials: Option<StoredOAuthTokens>,
        authority: OAuthRequestAuthority,
    ) -> Self {
        let write_authority = authority.clone();
        let executor: OAuthPersistenceExecutor =
            Arc::new(move |operation| operation.execute(&codex_home, &write_authority));
        Self {
            inner: Arc::new(OAuthPersistorInner {
                credential_store,
                refresh_lock: Arc::default(),
                authority,
                retrying: std::sync::atomic::AtomicBool::new(false),
                retry_generation: std::sync::atomic::AtomicU64::new(0),
                persistence: OAuthPersistenceState::new(
                    server_name,
                    url,
                    store_mode,
                    keyring_backend_kind,
                    initial_credentials,
                    executor,
                ),
            }),
        }
    }

    /// Bound the caller's wait, not the lifetime of an admitted disk write.
    /// A timeout retains a persistence-only owner of the latest credentials.
    /// After admission, the blocking write still owns the lock and bookkeeping.
    pub(crate) async fn persist_if_needed(&self) -> Result<()> {
        match tokio::time::timeout(OAUTH_PERSISTENCE_TIMEOUT, self.persist_latest()).await {
            Ok(result) => result.map_err(|error| {
                self.retain_for_retry();
                OAuthPersistenceError::Failed(error).into()
            }),
            Err(_) => {
                self.retain_for_retry();
                Err(OAuthPersistenceError::Pending.into())
            }
        }
    }

    /// Post-result observation may join an already admitted generation without
    /// awaiting the same slow write again. This is not a durability receipt:
    /// initialize/recovery use persist_if_needed in a separate durability owner.
    pub(crate) async fn observe_after_operation(&self) -> Result<()> {
        let result = tokio::time::timeout(OAUTH_PERSISTENCE_TIMEOUT, async {
            let stored = self.inner.credential_store.load().await?;
            let already_admitted = {
                let pending = self
                    .inner
                    .persistence
                    .pending_write
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pending
                    .as_ref()
                    .is_some_and(|write| match (&write.credentials, &stored) {
                        (Some(admitted), Some(current)) => {
                            current.token_response.as_ref().is_some_and(|token| {
                                admitted.client_id == current.client_id
                                    && admitted.token_received_at == current.token_received_at
                                    && admitted.token_response
                                        == WrappedOAuthTokenResponse(token.clone())
                            })
                        }
                        (None, None) => true,
                        (None, Some(current)) => current.token_response.is_none(),
                        _ => false,
                    })
            };
            if already_admitted {
                return Err(OAuthPersistenceError::Pending.into());
            }
            // Sample again after acquiring write order. A differing old save or
            // delete must finish before we decide that the latest state is saved.
            self.persist_latest().await
        })
        .await;
        match result {
            Ok(Err(error)) if error.downcast_ref::<OAuthPersistenceError>().is_some() => Err(error),
            Ok(result) => result.map_err(|error| {
                self.retain_for_retry();
                OAuthPersistenceError::Failed(error).into()
            }),
            Err(_) => {
                self.retain_for_retry();
                Err(OAuthPersistenceError::Pending.into())
            }
        }
    }

    /// A failed startup may drop its client. Keep one persistence-only owner of
    /// replacement credentials until storage recovers or a newer login/logout
    /// fences it. Retries use the existing write admission and never replay MCP
    /// or OAuth network operations.
    fn retain_for_retry(&self) {
        use std::sync::atomic::Ordering;
        self.inner.retry_generation.fetch_add(1, Ordering::AcqRel);
        if self.inner.retrying.swap(true, Ordering::AcqRel) {
            return;
        }
        let runtime = self.clone();
        tokio::spawn(async move {
            let mut delay = Duration::from_secs(1);
            loop {
                tokio::time::sleep(delay).await;
                if let Err(error) = runtime.inner.authority.check().await {
                    if error.downcast_ref::<OAuthAuthorityChanged>().is_some() {
                        runtime.inner.retrying.store(false, Ordering::Release);
                        return;
                    }
                    delay = (delay * 2).min(Duration::from_secs(30));
                    continue;
                }
                let generation = runtime.inner.retry_generation.load(Ordering::Acquire);
                if runtime.persist_latest().await.is_ok() {
                    runtime.inner.retrying.store(false, Ordering::Release);
                    // A concurrent failed generation must not lose its retry
                    // while the successful owner was releasing write order.
                    if runtime.inner.retry_generation.load(Ordering::Acquire) != generation {
                        runtime.retain_for_retry();
                    }
                    return;
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        });
    }

    /// Persists the latest stored credentials if they have changed.
    /// Deletes the credentials if they are no longer present.
    async fn persist_latest(&self) -> Result<()> {
        let operation_guard = Arc::clone(&self.inner.persistence.operation_lock)
            .lock_owned()
            .await;
        // Sample after write admission, but never join a network refresh just
        // to persist the last committed credentials of a completed operation.
        let credentials = self.inner.credential_store.load().await?;

        self.inner
            .persistence
            .persist_with_guard(credentials, operation_guard, self.clone())
            .await
    }
}

// rmcp 3.12's CredentialStore uses boxed futures (async_trait). Use its
// native signatures here so the wrapper needs no separate proc macro dependency.
type StoreFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = Result<T, AuthError>> + Send + 'a>>;

impl CredentialStore for OAuthPersistor {
    fn load<'a, 'f>(&'a self) -> StoreFuture<'f, Option<StoredCredentials>>
    where
        'a: 'f,
        Self: 'f,
    {
        self.inner.credential_store.load()
    }

    fn save<'a, 'f>(&'a self, credentials: StoredCredentials) -> StoreFuture<'f, ()>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async move {
            let previous = self.inner.credential_store.load().await?;
            let unchanged = previous.is_some_and(|previous| {
                previous.client_id == credentials.client_id
                    && previous.token_received_at == credentials.token_received_at
                    && previous.token_response.map(WrappedOAuthTokenResponse)
                        == credentials.token_response.clone().map(WrappedOAuthTokenResponse)
            });
            self.inner.credential_store.save(credentials).await?;
            if unchanged {
                self.inner.authority.release_refresh().await
                    .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
            } else {
                // Ensure a canceled or long-running MCP operation cannot lose
                // custody of a replacement returned by the token endpoint.
                self.retain_for_retry();
            }
            Ok(())
        })
    }

    fn clear<'a, 'f>(&'a self) -> StoreFuture<'f, ()>
    where
        'a: 'f,
        Self: 'f,
    {
        self.inner.credential_store.clear()
    }

    fn acquire_refresh_guard<'a, 'f>(&'a self) -> StoreFuture<'f, Option<CredentialRefreshGuard>>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async move {
            // The adapter reserves across processes. This lock additionally
            // orders the SDK's load/exchange/save within one shared authority.
            let guard = Arc::clone(&self.inner.refresh_lock).lock_owned().await;
            Ok(Some(CredentialRefreshGuard::new(guard)))
        })
    }
}

const OAUTH_PERSISTENCE_TIMEOUT: Duration = Duration::from_secs(1);

const FALLBACK_FILENAME: &str = ".credentials.json";
const MCP_SERVER_TYPE: &str = "http";

type FallbackFile = BTreeMap<String, FallbackTokenEntry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FallbackTokenEntry {
    server_name: String,
    server_url: String,
    client_id: String,
    access_token: String,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authorization_server: Option<OAuthAuthorizationServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oauth_resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_received_at: Option<u64>,
}

fn load_oauth_tokens_from_file(
    codex_home: &Path,
    server_name: &str,
    url: &str,
) -> Result<Option<StoredOAuthTokens>> {
    let _store_lock = OAuthStoreLock::acquire(codex_home, OAuthStore::File)?;
    let Some(store) = read_fallback_file_unlocked(codex_home)? else {
        return Ok(None);
    };

    let key = compute_store_key(server_name, url)?;

    for entry in store.get(&key).into_iter().chain(store.values()) {
        let entry_key = compute_store_key(&entry.server_name, &entry.server_url)?;
        if entry_key != key || entry.server_name != server_name || entry.server_url != url {
            continue;
        }

        let mut token_response = OAuthTokenResponse::new(
            AccessToken::new(entry.access_token.clone()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields::default(),
        );

        if let Some(refresh) = entry.refresh_token.clone() {
            token_response.set_refresh_token(Some(RefreshToken::new(refresh)));
        }

        let scopes = entry.scopes.clone();
        if !scopes.is_empty() {
            token_response.set_scopes(Some(scopes.into_iter().map(Scope::new).collect()));
        }

        let mut stored = StoredOAuthTokens {
            server_name: entry.server_name.clone(),
            url: entry.server_url.clone(),
            client_id: entry.client_id.clone(),
            token_response: WrappedOAuthTokenResponse(token_response),
            expires_at: entry.expires_at,
            authorization_server: entry.authorization_server.clone(),
            oauth_resource: entry.oauth_resource.clone(),
            token_received_at: entry.token_received_at,
        };
        refresh_expires_in_from_timestamp(&mut stored);

        return Ok(Some(stored));
    }

    Ok(None)
}

fn save_oauth_tokens_to_file(codex_home: &Path, tokens: &StoredOAuthTokens) -> Result<()> {
    let _store_lock = OAuthStoreLock::acquire(codex_home, OAuthStore::File)?;
    let key = compute_store_key(&tokens.server_name, &tokens.url)?;
    let mut store = read_fallback_file_unlocked(codex_home)?.unwrap_or_default();

    let token_response = &tokens.token_response.0;
    let expires_at = tokens.expires_at;
    let refresh_token = token_response
        .refresh_token()
        .map(|token| token.secret().to_string());
    let scopes = token_response
        .scopes()
        .map(|s| s.iter().map(|s| s.to_string()).collect())
        .unwrap_or_default();
    let entry = FallbackTokenEntry {
        server_name: tokens.server_name.clone(),
        server_url: tokens.url.clone(),
        client_id: tokens.client_id.clone(),
        access_token: token_response.access_token().secret().to_string(),
        expires_at,
        refresh_token,
        scopes,
        authorization_server: tokens.authorization_server.clone(),
        oauth_resource: tokens.oauth_resource.clone(),
        token_received_at: tokens.token_received_at,
    };

    remove_fallback_identity(&mut store, &key)?;
    store.insert(key, entry);
    write_fallback_file(codex_home, &store)
}

fn delete_oauth_tokens_from_file(codex_home: &Path, key: &str) -> Result<bool> {
    let _store_lock = OAuthStoreLock::acquire(codex_home, OAuthStore::File)?;
    let mut store = match read_fallback_file_unlocked(codex_home)? {
        Some(store) => store,
        None => return Ok(false),
    };

    let removed = remove_fallback_identity(&mut store, key)?;

    if removed {
        write_fallback_file(codex_home, &store)?;
    }

    Ok(removed)
}

// Legacy files may store a credential under an alias. Mutations must remove
// every identity accepted by the loader, including plaintext secure-save cleanup.
fn remove_fallback_identity(store: &mut FallbackFile, key: &str) -> Result<bool> {
    let aliases = store
        .iter()
        .map(|(stored_key, entry)| {
            Ok((
                stored_key.clone(),
                stored_key == key
                    || compute_store_key(&entry.server_name, &entry.server_url)? == key,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut removed = false;
    for (alias, matches) in aliases {
        if matches {
            removed |= store.remove(&alias).is_some();
        }
    }
    Ok(removed)
}

pub(crate) fn compute_expires_at_millis(
    response: &OAuthTokenResponse,
    token_received_at: Option<u64>,
) -> Option<u64> {
    let expires_in = response.expires_in()?;
    let expiry = Duration::from_secs(token_received_at?).saturating_add(expires_in);
    let millis = expiry.as_millis();
    if millis > u128::from(u64::MAX) {
        Some(u64::MAX)
    } else {
        Some(millis as u64)
    }
}

fn expires_in_from_timestamp(expires_at: u64) -> Option<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let now_ms = now.as_millis() as u64;

    if expires_at <= now_ms {
        None
    } else {
        Some((expires_at - now_ms) / 1000)
    }
}

fn token_needs_refresh(expires_at: Option<u64>) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0))
        .as_millis() as u64;

    now.saturating_add(REFRESH_SKEW_MILLIS) >= expires_at
}

fn compute_store_key(server_name: &str, server_url: &str) -> Result<String> {
    let mut payload = JsonMap::new();
    payload.insert(
        "type".to_string(),
        Value::String(MCP_SERVER_TYPE.to_string()),
    );
    payload.insert("url".to_string(), Value::String(server_url.to_string()));
    payload.insert("headers".to_string(), Value::Object(JsonMap::new()));

    let truncated = sha_256_prefix(&Value::Object(payload))?;
    Ok(format!("{server_name}|{truncated}"))
}

/// Derive a valid secret-store name from the MCP OAuth store key.
///
/// `compute_store_key` intentionally includes readable identity components and
/// a pipe separator, but `SecretName` only allows `A-Z`, `0-9`, and `_`.
/// Re-hashing keeps the secret key deterministic while satisfying that
/// restricted alphabet.
fn compute_secret_name(server_name: &str, server_url: &str) -> Result<SecretName> {
    let key = compute_store_key(server_name, server_url)?;
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let hex = hex::encode_upper(digest);
    SecretName::new(&format!("{MCP_OAUTH_SECRET_PREFIX}_{}", &hex[..32]))
}

fn fallback_file_path(codex_home: &Path) -> PathBuf {
    codex_home.join(FALLBACK_FILENAME)
}

fn read_fallback_file_unlocked(codex_home: &Path) -> Result<Option<FallbackFile>> {
    read_fallback_file_contents_unlocked(codex_home)?
        .map(|contents| parse_fallback_file(codex_home, &contents))
        .transpose()
}

fn read_fallback_file_contents_unlocked(codex_home: &Path) -> Result<Option<String>> {
    let path = fallback_file_path(codex_home);
    match fs::read_to_string(&path) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| {
            format!("failed to read credentials file at {}", path.display())
        }),
    }
}

fn parse_fallback_file(codex_home: &Path, contents: &str) -> Result<FallbackFile> {
    serde_json::from_str(contents).with_context(|| {
        format!(
            "failed to parse credentials file at {}",
            fallback_file_path(codex_home).display()
        )
    })
}

fn write_fallback_file(codex_home: &Path, store: &FallbackFile) -> Result<()> {
    let path = fallback_file_path(codex_home);

    if store.is_empty() {
        if path.exists() {
            fs::remove_file(&path)?;
            sync_credential_directory(path.parent().context("credentials path has no parent")?)?;
        }
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let serialized = serde_json::to_string(store)?;
    replace_credential_file(&path, serialized.as_bytes())
}

fn replace_credential_file(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("credentials path has no parent: {}", path.display()))?;
    let mut temporary = NamedTempFile::new_in(parent)?;

    temporary.write_all(contents)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    persist_credential_file(temporary, path)?;
    sync_credential_directory(parent)
}

#[cfg(unix)]
fn sync_credential_directory(path: &Path) -> Result<()> {
    fs::File::open(path)?.sync_all().context("sync OAuth credential directory")
}

#[cfg(not(unix))]
fn sync_credential_directory(_path: &Path) -> Result<()> {
    // Windows publication requests write-through on the rename itself.
    Ok(())
}

#[cfg(not(windows))]
fn persist_credential_file(temporary: NamedTempFile, path: &Path) -> Result<()> {
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(windows)]
fn persist_credential_file(mut temporary: NamedTempFile, path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(file: *const u16, attributes: u32) -> i32;
        fn MoveFileExW(existing_file: *const u16, new_file: *const u16, flags: u32) -> i32;
    }

    // Canonicalize the directory, not the destination, to preserve replacement
    // semantics and use a verbatim path for Win32 long-path users.
    let parent = fs::canonicalize(path.parent().context("credentials path has no parent")?)?;
    let source = parent.join(temporary.path().file_name().context("temporary file has no filename")?);
    let destination = parent.join(path.file_name().context("credentials path has no filename")?);
    let wide = |path: &Path| {
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect::<Vec<_>>()
    };
    let source = wide(&source);
    let destination = wide(&destination);
    // Match tempfile::persist: do not publish a file with TEMPORARY caching semantics.
    // SAFETY: The path pointer addresses a live NUL-terminated UTF-16 buffer.
    if unsafe { SetFileAttributesW(source.as_ptr(), FILE_ATTRIBUTE_NORMAL) } == 0 {
        return Err(std::io::Error::last_os_error()).context("set OAuth credential file attributes");
    }
    temporary.as_file().sync_all()?;
    // SAFETY: Both path pointers address live NUL-terminated UTF-16 buffers.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(std::io::Error::last_os_error()).context("publish OAuth credential file");
    }
    temporary.disable_cleanup(true);
    Ok(())
}

fn sha_256_prefix(value: &Value) -> Result<String> {
    let serialized =
        serde_json::to_string(&value).context("failed to serialize MCP OAuth key payload")?;
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    let hex = hex::encode(hasher.finalize());
    let truncated = &hex[..16];
    Ok(truncated.to_string())
}

