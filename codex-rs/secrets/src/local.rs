use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::atomic::compiler_fence;

use age::decrypt;
use age::encrypt;
use age::scrypt::Identity as ScryptIdentity;
use age::scrypt::Recipient as ScryptRecipient;
use age::secrecy::ExposeSecret;
use age::secrecy::SecretString;
use anyhow::Context;
use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_keyring_store::KeyringStore;
use rand::TryRng;
use rand::rngs::SysRng;
use serde::Deserialize;
use serde::Serialize;
use tracing::warn;

use super::SecretListEntry;
use super::SecretName;
use super::SecretScope;
use super::SecretsBackend;
use super::compute_keyring_account;
use super::keyring_service;

const SECRETS_VERSION: u8 = 1;
const LOCAL_SECRETS_FILENAME: &str = "local.age";
const CODEX_AUTH_SECRETS_FILENAME: &str = "codex_auth.age";
const MCP_OAUTH_SECRETS_FILENAME: &str = "mcp_oauth.age";
const SECRETS_LOCK_FILENAME: &str = ".lock";
const SECRETS_KEY_INIT_LOCK_FILENAME: &str = ".key.lock";

/// Selects the local encrypted file used by a `LocalSecretsBackend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalSecretsNamespace {
    /// General managed secrets stored in `local.age`.
    #[default]
    ManagedSecrets,
    /// Codex authentication credentials used by the CLI, TUI, app server, and other clients.
    CodexAuth,
    /// OAuth credentials for external MCP servers.
    McpOAuth,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SecretsFile {
    version: u8,
    secrets: BTreeMap<String, String>,
}

impl SecretsFile {
    fn new_empty() -> Self {
        Self {
            version: SECRETS_VERSION,
            secrets: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalSecretsBackend {
    codex_home: PathBuf,
    keyring_store: Arc<dyn KeyringStore>,
    namespace: LocalSecretsNamespace,
}

impl LocalSecretsBackend {
    pub fn new(codex_home: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        Self::new_with_namespace(
            codex_home,
            keyring_store,
            LocalSecretsNamespace::ManagedSecrets,
        )
    }

    pub fn new_with_namespace(
        codex_home: PathBuf,
        keyring_store: Arc<dyn KeyringStore>,
        namespace: LocalSecretsNamespace,
    ) -> Self {
        Self {
            codex_home,
            keyring_store,
            namespace,
        }
    }

    /// Returns an error containing `io::ErrorKind::WouldBlock` if the namespace
    /// is busy, a legacy writer holds the home-wide lock, or the key is being
    /// initialized.
    pub fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        anyhow::ensure!(!value.is_empty(), "secret value must not be empty");
        validate_scope_for_write(scope)?;
        self.set_values(std::iter::once((scope.canonical_key(name), value)))
    }

    /// Applies a caller-supplied batch in one write transaction. All values
    /// must be nonempty; the last value for a repeated key wins.
    pub fn set_many(&self, updates: &[(&SecretScope, &SecretName, &str)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }

        let mut values = BTreeMap::new();
        for &(scope, name, value) in updates {
            anyhow::ensure!(!value.is_empty(), "secret value must not be empty");
            validate_scope_for_write(scope)?;
            values.insert(scope.canonical_key(name), value);
        }
        self.set_values(values)
    }

    fn set_values<'a>(&self, values: impl IntoIterator<Item = (String, &'a str)>) -> Result<()> {
        let _lock = self.lock_secrets()?;
        let (mut file, migration_required, loaded_passphrase) = self.load_file_with_state()?;
        let mut changed = false;
        for (key, value) in values {
            if file.secrets.get(&key).is_some_and(|old| old == value) {
                continue;
            }
            file.secrets.insert(key, value.to_string());
            changed = true;
        }

        if !migration_required && !changed {
            // Retain the second current-key lookup that saving performs. A
            // rotation/removal after decryption must not be hidden by a no-op.
            let current = self.load_or_create_passphrase()?;
            if loaded_passphrase.as_ref().is_some_and(|loaded|
                loaded.expose_secret() == current.expose_secret())
            {
                return Ok(());
            }
        }
        self.save_file(&file)
    }

    pub fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        let canonical_key = scope.canonical_key(name);
        let file = self.load_file()?;
        Ok(file.secrets.get(&canonical_key).cloned())
    }

    /// Returns a value for each requested key, in input order, from one
    /// decrypted snapshot. A missing key is returned as `None`.
    pub fn get_many(&self, keys: &[(&SecretScope, &SecretName)]) -> Result<Vec<Option<String>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let file = self.load_file()?;
        Ok(keys
            .iter()
            .map(|(scope, name)| file.secrets.get(&scope.canonical_key(name)).cloned())
            .collect())
    }

    /// Uses the same nonblocking write locks as [`Self::set`].
    pub fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        let _lock = self.lock_secrets()?;
        let canonical_key = scope.canonical_key(name);
        let mut file = self.load_file()?;
        let removed = file.secrets.remove(&canonical_key).is_some();
        if removed {
            self.save_file(&file)?;
        }
        Ok(removed)
    }

    pub fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        let file = self.load_file()?;
        let mut entries = Vec::new();
        for canonical_key in file.secrets.keys() {
            let Some(entry) = parse_canonical_key(canonical_key) else {
                warn!("skipping invalid canonical secret key: {canonical_key}");
                continue;
            };
            if let Some(scope) = scope_filter
                && entry.scope != *scope
            {
                continue;
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    fn secrets_dir(&self) -> PathBuf {
        self.codex_home.join("secrets")
    }

    /// Keep the old home-wide lock shared for compatibility with older writers
    /// that acquire it exclusively. A separate exclusive lock serializes updates
    /// to the same ciphertext without blocking writers in another namespace.
    fn lock_secrets(&self) -> Result<(fs::File, fs::File)> {
        let dir = self.secrets_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create secrets dir {}", dir.display()))?;
        let home_lock = open_lock_file(&dir.join(SECRETS_LOCK_FILENAME))?;
        home_lock
            .try_lock_shared()
            .map_err(std::io::Error::from)
            .context("secrets store is unavailable for writing")?;
        let namespace_lock = try_lock_exclusive(&self.secrets_path().with_extension("lock"))?;
        Ok((home_lock, namespace_lock))
    }

    fn secrets_path(&self) -> PathBuf {
        let filename = match self.namespace {
            LocalSecretsNamespace::ManagedSecrets => LOCAL_SECRETS_FILENAME,
            LocalSecretsNamespace::CodexAuth => CODEX_AUTH_SECRETS_FILENAME,
            LocalSecretsNamespace::McpOAuth => MCP_OAUTH_SECRETS_FILENAME,
        };
        self.secrets_dir().join(filename)
    }

    fn load_file(&self) -> Result<SecretsFile> {
        self.load_file_with_state().map(|(file, _, _)| file)
    }

    fn load_file_with_state(&self) -> Result<(SecretsFile, bool, Option<SecretString>)> {
        let path = self.secrets_path();
        let ciphertext = match fs::read(&path) {
            Ok(ciphertext) => ciphertext,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((SecretsFile::new_empty(), false, None));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read secrets file at {}", path.display()));
            }
        };
        // Reads must never create a replacement key for existing ciphertext.
        // Only a writer holding the key initialization lock may initialize it.
        let account = compute_keyring_account(&self.codex_home);
        let passphrase = self
            .load_passphrase(&account)?
            .context("secrets key is missing from keyring")?;
        let plaintext = decrypt_with_passphrase(&ciphertext, &passphrase)?;
        let mut parsed: SecretsFile = serde_json::from_slice(&plaintext).with_context(|| {
            format!(
                "failed to deserialize decrypted secrets file at {}",
                path.display()
            )
        })?;
        let migration_required = parsed.version == 0;
        if migration_required {
            parsed.version = SECRETS_VERSION;
        }
        anyhow::ensure!(
            parsed.version <= SECRETS_VERSION,
            "secrets file version {} is newer than supported version {}",
            parsed.version,
            SECRETS_VERSION
        );
        Ok((parsed, migration_required, Some(passphrase)))
    }

    fn save_file(&self, file: &SecretsFile) -> Result<()> {
        let dir = self.secrets_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create secrets dir {}", dir.display()))?;

        let passphrase = self.load_or_create_passphrase()?;
        let plaintext = serde_json::to_vec(file).context("failed to serialize secrets file")?;
        let ciphertext = encrypt_with_passphrase(&plaintext, &passphrase)?;
        let path = self.secrets_path();
        if self.namespace == LocalSecretsNamespace::McpOAuth {
            codex_file_system::write_credential_bytes_durably(&path, &ciphertext)
                .context("failed to publish encrypted MCP OAuth credentials durably")?;
        } else {
            write_file_atomically(&path, &ciphertext)?;
        }
        Ok(())
    }

    /// True if an encrypted credential mutation may already be installed.
    pub fn write_may_be_published(error: &anyhow::Error) -> bool {
        error.chain().any(|error| {
            error.downcast_ref::<std::io::Error>()
                .is_some_and(codex_file_system::atomic_write_error_was_published)
        })
    }

    fn load_passphrase(&self, account: &str) -> Result<Option<SecretString>> {
        let loaded = self
            .keyring_store
            .load(keyring_service(), account)
            .map_err(std::io::Error::from)
            .with_context(|| format!("failed to load secrets key from keyring for {account}"))?;
        Ok(loaded.map(SecretString::from))
    }

    fn load_or_create_passphrase(&self) -> Result<SecretString> {
        let account = compute_keyring_account(&self.codex_home);
        match self.load_passphrase(&account)? {
            Some(existing) => Ok(existing),
            None => {
                // Serialize first-time initialization across namespaces, then
                // check again while locked so another writer's key is never
                // replaced by a new one.
                let _lock =
                    try_lock_exclusive(&self.secrets_dir().join(SECRETS_KEY_INIT_LOCK_FILENAME))?;
                if let Some(existing) = self.load_passphrase(&account)? {
                    return Ok(existing);
                }
                let generated = generate_passphrase()?;
                self.keyring_store
                    .save(keyring_service(), &account, generated.expose_secret())
                    .map_err(std::io::Error::from)
                    .context("failed to persist secrets key in keyring")?;
                Ok(generated)
            }
        }
    }
}

impl SecretsBackend for LocalSecretsBackend {
    fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        LocalSecretsBackend::set(self, scope, name, value)
    }

    fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        LocalSecretsBackend::get(self, scope, name)
    }

    fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        LocalSecretsBackend::delete(self, scope, name)
    }

    fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        LocalSecretsBackend::list(self, scope_filter)
    }
}

fn open_lock_file(path: &Path) -> Result<fs::File> {
    // Keep lock files after release so other processes always lock the same object.
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .context("failed to open secrets write lock")
}

fn try_lock_exclusive(path: &Path) -> Result<fs::File> {
    let lock = open_lock_file(path)?;
    lock.try_lock()
        .map_err(std::io::Error::from)
        .context("secrets store is unavailable for writing")?;
    Ok(lock)
}

fn write_file_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    // Keep publication as the last fallible operation. In particular, a later
    // parent-sync error must not cause consumers to fall back to plaintext or
    // leave their credential-authority fingerprint behind installed ciphertext.
    codex_file_system::write_bytes_atomically_with_file_sync(path, contents)
        .with_context(|| format!("failed to atomically replace secrets file at {}", path.display()))
}

fn generate_passphrase() -> Result<SecretString> {
    let mut bytes = [0_u8; 32];
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes)
        .context("failed to generate random secrets key")?;
    // Base64 keeps the keyring payload ASCII-safe without reducing entropy.
    let encoded = BASE64_STANDARD.encode(bytes);
    wipe_bytes(&mut bytes);
    Ok(SecretString::from(encoded))
}

fn wipe_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // Volatile writes make it much harder for the compiler to elide the wipe.
        // SAFETY: `byte` is a valid mutable reference into `bytes`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn encrypt_with_passphrase(plaintext: &[u8], passphrase: &SecretString) -> Result<Vec<u8>> {
    let recipient = ScryptRecipient::new(passphrase.clone());
    encrypt(&recipient, plaintext).context("failed to encrypt secrets file")
}

fn decrypt_with_passphrase(ciphertext: &[u8], passphrase: &SecretString) -> Result<Vec<u8>> {
    let identity = ScryptIdentity::new(passphrase.clone());
    decrypt(&identity, ciphertext).context("failed to decrypt secrets file")
}

fn validate_scope_for_write(scope: &SecretScope) -> Result<()> {
    if let SecretScope::Environment(id) = scope {
        anyhow::ensure!(!id.trim().is_empty(), "environment id must not be empty");
    }
    Ok(())
}

fn parse_canonical_key(canonical_key: &str) -> Option<SecretListEntry> {
    let (scope_kind, remainder) = canonical_key.split_once('/')?;
    match scope_kind {
        "global" => {
            let name = SecretName::new(remainder).ok()?;
            Some(SecretListEntry {
                scope: SecretScope::Global,
                name,
            })
        }
        "env" => {
            // Environment IDs are opaque; only secret names exclude slashes.
            let (environment_id, name) = remainder.rsplit_once('/')?;
            let name = SecretName::new(name).ok()?;
            // Decode exactly for get/list/delete, including legacy raw keys.
            let scope = SecretScope::Environment(environment_id.to_string());
            Some(SecretListEntry { scope, name })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_passphrase_codec_round_trips_and_checks_integrity() {
        let passphrase = SecretString::from("disposable test passphrase".to_owned());
        let plaintext = b"synthetic secret-store payload";
        let mut ciphertext = encrypt_with_passphrase(plaintext, &passphrase).unwrap();
        assert_eq!(
            decrypt_with_passphrase(&ciphertext, &passphrase).unwrap(),
            plaintext
        );
        *ciphertext.last_mut().unwrap() ^= 1;
        assert!(decrypt_with_passphrase(&ciphertext, &passphrase).is_err());
    }
}
