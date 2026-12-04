//! Support for the age plugin system.

use age_core::{
    format::{FileKey, Stanza},
    io::{DebugReader, DebugWriter},
    plugin::{Connection, IDENTITY_V1, RECIPIENT_V1, Reply, Response, UnidirSend},
    primitives::{bech32_decode, bech32_encode},
    secrecy::{
        ExposeSecret, SecretString,
        zeroize::{Zeroize, Zeroizing},
    },
};
use base64::{Engine, prelude::BASE64_STANDARD_NO_PAD};
use bech32::Hrp;

use std::borrow::Borrow;
use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::iter;
use std::path::PathBuf;
use std::process::{ChildStdin, ChildStdout};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::{
    Callbacks,
    error::{DecryptError, EncryptError, PluginError},
    fl, wfl, wlnfl,
};

// Plugin HRPs are age1[name] and AGE-PLUGIN-[NAME]-
const PLUGIN_RECIPIENT_PREFIX: &str = "age1";
const PLUGIN_IDENTITY_PREFIX: &str = "AGE-PLUGIN-";
const PLUGIN_BINARY_PREFIX: &str = "age-plugin-";

pub(crate) const CMD_ERROR: &str = "error";
const CMD_RECIPIENT_STANZA: &str = "recipient-stanza";
const CMD_LABELS: &str = "labels";
const CMD_MSG: &str = "msg";
const CMD_CONFIRM: &str = "confirm";
const CMD_REQUEST_PUBLIC: &str = "request-public";
const CMD_REQUEST_SECRET: &str = "request-secret";
const CMD_FILE_KEY: &str = "file-key";

const TEN_SECONDS: Duration = Duration::from_secs(10);

#[inline]
fn valid_plugin_name(plugin_name: &str) -> bool {
    plugin_name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() | matches!(b, b'+' | b'-' | b'.' | b'_'))
        && !plugin_name.is_empty()
}

fn normalize_plugin_name(plugin_name: &str) -> Result<String, ResolveError> {
    if valid_plugin_name(plugin_name) {
        Ok(plugin_name.to_ascii_lowercase())
    } else {
        Err(ResolveError::InvalidPluginName {
            name: plugin_name.into(),
        })
    }
}

fn binary_name(plugin_name: &str) -> String {
    format!("{PLUGIN_BINARY_PREFIX}{plugin_name}")
}

#[allow(dead_code)]
struct SlowPluginGuard(mpsc::Sender<()>);

impl SlowPluginGuard {
    /// Starts a thread to print out a progress message after 10 seconds if the plugin
    /// hasn't finished.
    ///
    /// Returns a guard that can be dropped once the plugin finishes to cancel the timer.
    fn new<C: Callbacks>(callbacks: C, plugin_binary_name: String) -> Self {
        // We use a channel to detect when the guard is dropped.
        let (send, recv) = mpsc::channel::<()>();

        thread::spawn(move || {
            // Dropping the sender cancels the wait without polling.
            if matches!(
                recv.recv_timeout(TEN_SECONDS),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                callbacks.display_message(&fl!(
                    "plugin-waiting-on-binary",
                    binary_name = plugin_binary_name,
                ));
            }
        });

        SlowPluginGuard(send)
    }
}

/// A plugin-compatible recipient.
#[derive(Clone)]
pub struct Recipient {
    /// The plugin name, extracted from `recipient`.
    name: String,
    /// The recipient.
    recipient: String,
}

impl std::str::FromStr for Recipient {
    type Err = &'static str;

    /// Parses a plugin recipient from a string.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        bech32_decode(
            s,
            |_| "invalid Bech32 encoding",
            |hrp| {
                (hrp.len() > PLUGIN_RECIPIENT_PREFIX.len()
                    && hrp.as_str().starts_with(PLUGIN_RECIPIENT_PREFIX))
                .then_some(())
                .ok_or("invalid HRP")
            },
            |hrp, _| {
                let name = hrp
                    .as_str()
                    .split_at(PLUGIN_RECIPIENT_PREFIX.len())
                    .1
                    .to_owned();
                if valid_plugin_name(&name) {
                    Ok(Recipient {
                        name,
                        recipient: s.to_owned(),
                    })
                } else {
                    Err("invalid plugin name")
                }
            },
        )
    }
}

impl fmt::Display for Recipient {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.recipient)
    }
}

impl Recipient {
    /// Returns the plugin name for this recipient.
    pub fn plugin(&self) -> &str {
        &self.name
    }
}

/// A plugin-compatible identity.
#[derive(Clone)]
pub struct Identity {
    /// The plugin name, extracted from `identity`.
    name: String,
    /// The identity.
    identity: SecretString,
}

impl std::str::FromStr for Identity {
    type Err = &'static str;

    /// Parses a plugin identity from a string.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        bech32_decode(
            s,
            |_| "invalid Bech32 encoding",
            |_| Ok(()),
            |hrp, _| {
                let name = hrp
                    .as_str()
                    .strip_prefix(PLUGIN_IDENTITY_PREFIX)
                    .and_then(|name| name.strip_suffix('-'))
                    .ok_or("invalid HRP")?
                    .to_ascii_lowercase();
                if valid_plugin_name(&name) {
                    Ok(Identity {
                        name,
                        identity: SecretString::from(s.to_owned()),
                    })
                } else {
                    Err("invalid plugin name")
                }
            },
        )
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.identity.expose_secret())
    }
}

impl Identity {
    /// Returns the identity corresponding to the given plugin name in its default mode.
    pub fn default_for_plugin(plugin_name: &str) -> Result<Self, ResolveError> {
        let name = normalize_plugin_name(plugin_name)?;
        let hrp = Hrp::parse(&format!(
            "{PLUGIN_IDENTITY_PREFIX}{}-",
            name.to_ascii_uppercase()
        ))
        .map_err(|_| ResolveError::InvalidPluginName {
            name: plugin_name.into(),
        })?;
        let mut encoded = Zeroizing::new(bech32_encode(hrp, &[]));
        encoded.make_ascii_uppercase();
        Ok(Self {
            name,
            identity: SecretString::from(encoded.to_string()),
        })
    }

    /// Returns the plugin name for this identity.
    pub fn plugin(&self) -> &str {
        &self.name
    }
}

fn absolute_search_path(paths: &OsStr) -> Option<OsString> {
    // Filter the original entries, before the resolver can interpret them relative to the
    // current directory or expand them. Keep order and native PATH quoting.
    env::join_paths(env::split_paths(paths).filter(|dir| dir.is_absolute()))
        .ok()
        .filter(|paths| !paths.is_empty())
}

fn find_plugin_in(binary_name: &str, paths: &OsStr) -> Option<PathBuf> {
    let paths = absolute_search_path(paths)?;
    let find = |name: &str| {
        which::WhichConfig::new()
            .binary_name(name.into())
            .custom_path_list(paths.clone())
            .system_cwd(false)
            .first_result()
            .ok()
    };
    find(binary_name).or_else(|| {
        // Windows-host plugins are available in WSL, but which only applies PATHEXT
        // automatically when compiled for Windows.
        if wsl::is_wsl() {
            find(&format!("{binary_name}.exe"))
        } else {
            None
        }
    })
}

/// An age plugin.
pub(crate) struct Plugin {
    binary_name: String,
    path: PathBuf,
}

impl Plugin {
    /// Finds the age plugin with the given name in absolute directories in `$PATH`.
    pub(crate) fn new(name: &str) -> Result<Self, ResolveError> {
        let binary_name = binary_name(&normalize_plugin_name(name)?);
        match env::var_os("PATH").and_then(|paths| find_plugin_in(&binary_name, &paths)) {
            Some(path) => Ok(Plugin { binary_name, path }),
            None => Err(ResolveError::MissingPlugin { binary_name }),
        }
    }

    fn matching_entries<T: Clone>(&self, entries: &[T], name_of: impl Fn(&T) -> &str) -> Vec<T> {
        let name = &self.binary_name[PLUGIN_BINARY_PREFIX.len()..];
        entries
            .iter()
            .filter(|entry| name_of(entry) == name)
            .cloned()
            .collect()
    }

    fn connect(&self, state_machine: &str) -> io::Result<BlastFurnace> {
        let conn = Connection::open(&self.path, state_machine)?;
        Ok(BlastFurnace {
            binary_name: self.binary_name.clone(),
            conn,
        })
    }
}

/// Wraps a connection and gracefully handles plugin explosions.
struct BlastFurnace {
    binary_name: String,
    conn: Connection<DebugReader<ChildStdout>, DebugWriter<ChildStdin>>,
}

impl BlastFurnace {
    fn handle_errors(&self, res: io::Result<()>) -> io::Result<()> {
        res.map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::new(
                io::ErrorKind::ConnectionAborted,
                PluginDiedError {
                    binary_name: self.binary_name.clone(),
                },
            ),
            _ => e,
        })
    }

    fn unidir_send<
        P: FnOnce(UnidirSend<DebugReader<ChildStdout>, DebugWriter<ChildStdin>>) -> io::Result<()>,
    >(
        &mut self,
        phase_steps: P,
    ) -> io::Result<()> {
        let res = self.conn.unidir_send(phase_steps);
        self.handle_errors(res)
    }

    fn bidir_receive<H>(&mut self, commands: &[&str], handler: H) -> io::Result<()>
    where
        H: FnMut(Stanza, Reply<DebugReader<ChildStdout>, DebugWriter<ChildStdin>>) -> Response,
    {
        let res = self.conn.bidir_receive(commands, handler);
        self.handle_errors(res)
    }
}

#[derive(Debug)]
struct PluginDiedError {
    binary_name: String,
}

impl fmt::Display for PluginDiedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        wlnfl!(
            f,
            "err-plugin-died",
            plugin_name = self.binary_name.as_str(),
        )?;
        wlnfl!(f, "rec-plugin-died-1", env_var = "AGEDEBUG=plugin")?;
        wfl!(f, "rec-plugin-died-2")
    }
}

impl std::error::Error for PluginDiedError {}

fn handle_confirm<R: io::Read, W: io::Write, C: Callbacks>(
    command: Stanza,
    reply: Reply<R, W>,
    errors: &mut Vec<PluginError>,
    callbacks: &C,
) -> Response {
    let message = String::from_utf8_lossy(&command.body);
    let mut strings = command
        .args
        .iter()
        .take(2)
        .map(|s| BASE64_STANDARD_NO_PAD.decode(s));
    let (yes_string, no_string) = match (strings.next(), strings.next()) {
        (None, _) => {
            errors.push(PluginError::Other {
                kind: "internal".to_owned(),
                metadata: vec![],
                message: format!("{CMD_CONFIRM} command must have at least one metadata argument"),
            });
            return reply.fail();
        }
        (Some(Err(_)), _) | (_, Some(Err(_))) => {
            errors.push(PluginError::Other {
                kind: "internal".to_owned(),
                metadata: vec![],
                message: format!(
                    "The first two metadata arguments to the {CMD_CONFIRM} command must be Base64-encoded"
                ),
            });
            return reply.fail();
        }
        (Some(Ok(yes_string)), None) => (yes_string, None),
        (Some(Ok(yes_string)), Some(Ok(no_string))) => (yes_string, Some(no_string)),
    };
    if let Some(value) = callbacks.confirm(
        &message,
        &String::from_utf8_lossy(&yes_string),
        no_string
            .as_ref()
            .map(|s| String::from_utf8_lossy(s))
            .as_ref()
            .map(|s| s.borrow()),
    ) {
        reply.ok_with_metadata(&[if value { "yes" } else { "no" }], None)
    } else {
        reply.fail()
    }
}

/// An age plugin with an associated set of recipients.
///
/// This struct implements [`Recipient`], enabling the plugin to encrypt a file to the
/// entire set of recipients.
pub struct RecipientPluginV1<C: Callbacks> {
    plugin: Plugin,
    recipients: Vec<Recipient>,
    identities: Vec<Identity>,
    callbacks: C,
}

impl<C: Callbacks> RecipientPluginV1<C> {
    /// Creates an age plugin from a plugin name and lists of recipients and identities.
    ///
    /// The lists of recipients and identities are filtered by the case-insensitive plugin
    /// name; entries that don't match are ignored.
    ///
    /// Returns an error if the plugin's binary cannot be found in an absolute directory
    /// listed in `$PATH`.
    pub fn new(
        plugin_name: &str,
        recipients: &[Recipient],
        identities: &[Identity],
        callbacks: C,
    ) -> Result<Self, ResolveError> {
        Plugin::new(plugin_name).map(|plugin| RecipientPluginV1 {
            recipients: plugin.matching_entries(recipients, Recipient::plugin),
            identities: plugin.matching_entries(identities, Identity::plugin),
            plugin,
            callbacks,
        })
    }
}

impl<C: Callbacks> crate::Recipient for RecipientPluginV1<C> {
    fn wrap_file_key(
        &self,
        file_key: &FileKey,
    ) -> Result<(Vec<Stanza>, HashSet<String>), EncryptError> {
        // Open connection
        let mut conn = self.plugin.connect(RECIPIENT_V1)?;

        let _guard = SlowPluginGuard::new(self.callbacks.clone(), self.plugin.binary_name.clone());

        // Phase 1: add recipients, identities, and file key to wrap
        conn.unidir_send(|mut phase| {
            for recipient in &self.recipients {
                phase.send("add-recipient", &[&recipient.recipient], &[])?;
            }
            for identity in &self.identities {
                phase.send("add-identity", &[identity.identity.expose_secret()], &[])?;
            }
            phase.send("extension-labels", &[], &[])?;
            phase.send("wrap-file-key", &[], file_key.expose_secret())
        })?;

        // Phase 2: collect either stanzas or errors
        let mut stanzas = vec![];
        let mut labels = None;
        let mut errors = vec![];
        if let Err(e) = conn.bidir_receive(
            &[
                CMD_MSG,
                CMD_CONFIRM,
                CMD_REQUEST_PUBLIC,
                CMD_REQUEST_SECRET,
                CMD_RECIPIENT_STANZA,
                CMD_LABELS,
                CMD_ERROR,
            ],
            |mut command, reply| match command.tag.as_str() {
                CMD_MSG => {
                    self.callbacks
                        .display_message(&String::from_utf8_lossy(&command.body));
                    reply.ok(None)
                }
                CMD_CONFIRM => handle_confirm(command, reply, &mut errors, &self.callbacks),
                CMD_REQUEST_PUBLIC => {
                    match self
                        .callbacks
                        .request_public_string(&String::from_utf8_lossy(&command.body))
                    {
                        Some(value) => reply.ok(Some(value.as_bytes())),
                        _ => reply.fail(),
                    }
                }
                CMD_REQUEST_SECRET => {
                    match self
                        .callbacks
                        .request_passphrase(&String::from_utf8_lossy(&command.body))
                    {
                        Some(secret) => reply.ok(Some(secret.expose_secret().as_bytes())),
                        _ => reply.fail(),
                    }
                }
                CMD_RECIPIENT_STANZA => {
                    if command.args.len() >= 2 {
                        // We only requested one file key be wrapped.
                        if command.args[0] == "0" {
                            // Promote the nested tag without copying it. Erase the two
                            // outer protocol fields before discarding them.
                            std::mem::swap(&mut command.tag, &mut command.args[1]);
                            command.args.drain(..2).for_each(|mut arg| arg.zeroize());
                            stanzas.push(command);
                        } else {
                            errors.push(PluginError::Other {
                                kind: "internal".to_owned(),
                                metadata: vec![],
                                message: "plugin wrapped file key to a file we didn't provide"
                                    .to_owned(),
                            });
                        }
                    } else {
                        errors.push(PluginError::Other {
                            kind: "internal".to_owned(),
                            metadata: vec![],
                            message: format!(
                                "{CMD_RECIPIENT_STANZA} command must have at least two metadata arguments"
                            ),
                        });
                    }
                    reply.ok(None)
                }
                CMD_LABELS => {
                    if labels.is_none() {
                        let distinct_labels = command.args.iter().collect::<HashSet<_>>().len();
                        if distinct_labels == command.args.len() {
                            // Protocol labels are public recipient constraints. Release
                            // them only after validation; the body remains zeroizing.
                            labels = Some(std::mem::take(&mut command.args).into_iter().collect());
                        } else {
                            errors.push(PluginError::Other {
                                kind: "internal".to_owned(),
                                metadata: vec![],
                                message: format!(
                                    "{CMD_LABELS} command must not contain duplicate labels"
                                ),
                            });
                        }
                    } else {
                        errors.push(PluginError::Other {
                            kind: "internal".to_owned(),
                            metadata: vec![],
                            message: format!(
                                "{CMD_LABELS} command must not be sent more than once"
                            ),
                        });
                    }
                    reply.ok(None)
                }
                CMD_ERROR => {
                    if command.args.len() == 2 && command.args[0] == "recipient" {
                        if let Some(r) = command.args[1]
                            .parse()
                            .ok()
                            .and_then(|index: usize| self.recipients.get(index))
                        {
                            errors.push(PluginError::Recipient {
                                binary_name: binary_name(&r.name),
                                recipient: r.recipient.clone(),
                                message: String::from_utf8_lossy(&command.body).into_owned(),
                            });
                        } else {
                            errors.push(PluginError::from(command));
                        }
                    } else if command.args.len() == 2 && command.args[0] == "identity" {
                        if let Some(identity) = command.args[1]
                            .parse()
                            .ok()
                            .and_then(|index: usize| self.identities.get(index))
                        {
                            errors.push(PluginError::Identity {
                                binary_name: binary_name(&identity.name),
                                message: String::from_utf8_lossy(&command.body).into_owned(),
                            });
                        } else {
                            errors.push(PluginError::from(command));
                        }
                    } else {
                        errors.push(PluginError::from(command));
                    }
                    reply.ok(None)
                }
                _ => unreachable!(),
            },
        ) {
            return Err(e.into());
        };
        match (stanzas.is_empty(), errors.is_empty()) {
            (false, true) => Ok((stanzas, labels.unwrap_or_default())),
            (a, b) => {
                if a & b {
                    errors.push(PluginError::Other {
                        kind: "internal".to_owned(),
                        metadata: vec![],
                        message: "Plugin returned neither stanzas nor errors".to_owned(),
                    });
                } else if !a & !b {
                    errors.push(PluginError::Other {
                        kind: "internal".to_owned(),
                        metadata: vec![],
                        message: "Plugin returned both stanzas and errors".to_owned(),
                    });
                }
                Err(EncryptError::Plugin(errors))
            }
        }
    }
}

/// An age plugin with an associated set of identities.
///
/// This struct implements [`Identity`], enabling the plugin to decrypt a file with any
/// identity in the set of identities.
pub struct IdentityPluginV1<C: Callbacks> {
    plugin: Plugin,
    identities: Vec<Identity>,
    callbacks: C,
}

impl<C: Callbacks> IdentityPluginV1<C> {
    /// Creates an age plugin from a plugin name and a list of identities.
    ///
    /// The list of identities is filtered by the case-insensitive plugin name; identities
    /// that don't match are ignored.
    ///
    /// Returns an error if the plugin's binary cannot be found in an absolute directory
    /// listed in `$PATH`.
    pub fn new(
        plugin_name: &str,
        identities: &[Identity],
        callbacks: C,
    ) -> Result<Self, ResolveError> {
        Plugin::new(plugin_name).map(|plugin| {
            let identities = plugin.matching_entries(identities, Identity::plugin);
            Self::from_parts(plugin, identities, callbacks)
        })
    }

    pub(crate) fn from_parts(plugin: Plugin, identities: Vec<Identity>, callbacks: C) -> Self {
        IdentityPluginV1 {
            plugin,
            identities,
            callbacks,
        }
    }

    fn unwrap_stanzas<'a>(
        &self,
        stanzas: impl Iterator<Item = &'a Stanza>,
    ) -> Option<Result<FileKey, DecryptError>> {
        // Opening the connection does not negotiate the state machine. An I/O error
        // here is a startup failure, not evidence that no identity matched.
        let mut conn = match self.plugin.connect(IDENTITY_V1) {
            Ok(conn) => conn,
            Err(e) => return Some(Err(e.into())),
        };

        let _guard = SlowPluginGuard::new(self.callbacks.clone(), self.plugin.binary_name.clone());

        // Phase 1: add identities and stanzas
        if let Err(e) = conn.unidir_send(|mut phase| {
            for identity in &self.identities {
                phase.send("add-identity", &[identity.identity.expose_secret()], &[])?;
            }
            for stanza in stanzas {
                phase.send_stanza("recipient-stanza", &["0"], stanza)?;
            }
            Ok(())
        }) {
            return Some(Err(e.into()));
        };

        // Phase 2: interactively unwrap
        let mut file_key = None;
        let mut errors = vec![];
        if let Err(e) = conn.bidir_receive(
            &[
                CMD_MSG,
                CMD_CONFIRM,
                CMD_REQUEST_PUBLIC,
                CMD_REQUEST_SECRET,
                CMD_FILE_KEY,
                CMD_ERROR,
            ],
            |command, reply| match command.tag.as_str() {
                CMD_MSG => {
                    self.callbacks
                        .display_message(&String::from_utf8_lossy(&command.body));
                    reply.ok(None)
                }
                CMD_CONFIRM => handle_confirm(command, reply, &mut errors, &self.callbacks),
                CMD_REQUEST_PUBLIC => {
                    match self
                        .callbacks
                        .request_public_string(&String::from_utf8_lossy(&command.body))
                    {
                        Some(value) => reply.ok(Some(value.as_bytes())),
                        _ => reply.fail(),
                    }
                }
                CMD_REQUEST_SECRET => {
                    match self
                        .callbacks
                        .request_passphrase(&String::from_utf8_lossy(&command.body))
                    {
                        Some(secret) => reply.ok(Some(secret.expose_secret().as_bytes())),
                        _ => reply.fail(),
                    }
                }
                CMD_FILE_KEY => {
                    // We only requested one file key be unwrapped. Keep the reply
                    // in the stanza and copy directly into the protected FileKey.
                    if command.args.len() == 1 && command.args[0] == "0" && file_key.is_none() {
                        file_key = Some(FileKey::try_init_with_mut(|file_key| {
                            if command.body.len() == file_key.len() {
                                file_key.copy_from_slice(&command.body);
                                Ok(())
                            } else {
                                Err(DecryptError::DecryptionFailed)
                            }
                        }));
                        reply.ok(None)
                    } else {
                        reply.fail()
                    }
                }
                CMD_ERROR => {
                    if command.args.len() == 2 && command.args[0] == "identity" {
                        if let Some(identity) = command.args[1]
                            .parse()
                            .ok()
                            .and_then(|index: usize| self.identities.get(index))
                        {
                            errors.push(PluginError::Identity {
                                binary_name: binary_name(&identity.name),
                                message: String::from_utf8_lossy(&command.body).into_owned(),
                            });
                        } else {
                            errors.push(PluginError::from(command));
                        }
                    } else {
                        errors.push(PluginError::from(command));
                    }
                    reply.ok(None)
                }
                _ => unreachable!(),
            },
        ) {
            return Some(Err(e.into()));
        };

        if file_key.is_none() && !errors.is_empty() {
            Some(Err(DecryptError::Plugin(errors)))
        } else {
            file_key
        }
    }
}

impl<C: Callbacks> crate::Identity for IdentityPluginV1<C> {
    fn unwrap_stanza(&self, stanza: &Stanza) -> Option<Result<FileKey, DecryptError>> {
        self.unwrap_stanzas(iter::once(stanza))
    }

    fn unwrap_stanzas(&self, stanzas: &[Stanza]) -> Option<Result<FileKey, DecryptError>> {
        self.unwrap_stanzas(stanzas.iter())
    }
}

/// Errors returned when resolving a plugin.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ResolveError {
    /// A provided plugin name was invalid.
    InvalidPluginName {
        /// The provided name.
        name: String,
    },
    /// A required plugin could not be found.
    MissingPlugin {
        /// The plugin's binary name.
        binary_name: String,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::InvalidPluginName { name } => {
                wfl!(f, "err-invalid-plugin-name", name = name.as_str())
            }
            ResolveError::MissingPlugin { binary_name } => {
                wlnfl!(f, "err-missing-plugin", plugin_name = binary_name.as_str())?;
                wfl!(f, "rec-missing-plugin")
            }
        }
    }
}

impl std::error::Error for ResolveError {}

#[cfg(test)]
mod tests {
    use age_core::primitives::bech32_encode;
    use bech32::Hrp;
    use std::path::PathBuf;
    use std::time::Instant;

    use crate::{Callbacks, NoCallbacks};

    use super::{
        Identity, IdentityPluginV1, PLUGIN_IDENTITY_PREFIX, PLUGIN_RECIPIENT_PREFIX, Plugin,
        Recipient, RecipientPluginV1, ResolveError, SlowPluginGuard, TEN_SECONDS,
        absolute_search_path, binary_name, env, find_plugin_in, mpsc, normalize_plugin_name,
    };

    const INVALID_PLUGIN_NAME: &str = "foobar/../../../../../../../usr/bin/echo";

    #[test]
    fn default_for_plugin() {
        assert_eq!(
            Identity::default_for_plugin("foobar").unwrap().to_string(),
            "AGE-PLUGIN-FOOBAR-1QVHULF",
        );
    }

    #[test]
    fn identity_preserves_trailing_hyphens() {
        for (input, name) in [
            ("FoO-", "foo-"),
            ("-", "-"),
            ("---", "---"),
            ("FoO--", "foo--"),
        ] {
            let identity = Identity::default_for_plugin(input).unwrap();
            assert_eq!(identity.plugin(), name);
            let parsed = identity.to_string().parse::<Identity>().unwrap();
            assert_eq!(parsed.plugin(), name);
        }
    }

    #[test]
    fn identity_default_for_plugin_checks_hrp_limit() {
        let longest = "A".repeat(71);
        let identity = Identity::default_for_plugin(&longest).unwrap();
        let parsed = identity.to_string().parse::<Identity>().unwrap();
        assert_eq!(parsed.plugin(), longest.to_ascii_lowercase());

        let too_long = "A".repeat(72);
        assert!(matches!(
            Identity::default_for_plugin(&too_long),
            Err(ResolveError::InvalidPluginName { name }) if name == too_long,
        ));
    }

    #[test]
    fn mixed_case_plugin_name_matches_canonical_entries() {
        let plugin = Plugin {
            binary_name: binary_name(&normalize_plugin_name("FoO-").unwrap()),
            path: PathBuf::new(),
        };
        assert_eq!(plugin.binary_name, "age-plugin-foo-");

        let matching = Identity::default_for_plugin("foo-").unwrap();
        let other = Identity::default_for_plugin("foo").unwrap();
        let identities = plugin.matching_entries(&[other, matching], Identity::plugin);
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].plugin(), "foo-");

        let recipient = |name| {
            bech32_encode(
                Hrp::parse(&format!("{PLUGIN_RECIPIENT_PREFIX}{name}")).unwrap(),
                &[],
            )
            .parse::<Recipient>()
            .unwrap()
        };
        let recipients =
            plugin.matching_entries(&[recipient("foo"), recipient("foo-")], Recipient::plugin);
        assert_eq!(recipients.len(), 1);
        assert_eq!(recipients[0].plugin(), "foo-");
    }

    #[test]
    #[cfg(windows)]
    fn plugin_search_path_keeps_only_absolute_entries_in_order() {
        let paths = env::join_paths([
            "",
            ".",
            "relative",
            r"C:drive-relative",
            r"\root-relative",
            r"~\home-relative",
            r"C:\absolute;one",
            r"\\server\share\absolute",
        ])
        .unwrap();
        let filtered = absolute_search_path(&paths).unwrap();
        assert_eq!(
            env::split_paths(&filtered).collect::<Vec<_>>(),
            [
                PathBuf::from(r"C:\absolute;one"),
                PathBuf::from(r"\\server\share\absolute")
            ]
        );
        let only_relative = env::join_paths(["", ".", "relative"]).unwrap();
        assert!(absolute_search_path(&only_relative).is_none());
    }

    #[test]
    fn plugin_lookup_preserves_absolute_search() {
        let exe = env::current_exe().unwrap();
        let paths = env::join_paths([exe.parent().unwrap()]).unwrap();
        let name = exe.file_name().unwrap();
        let found = find_plugin_in(name.to_str().unwrap(), &paths).unwrap();
        assert_eq!(found.canonicalize().unwrap(), exe.canonicalize().unwrap());
    }

    #[test]
    fn identity_reports_startup_io_error() {
        let path = env::current_exe().unwrap().join("nonexistent-plugin");
        let expected = path.canonicalize().unwrap_err();
        let identity = IdentityPluginV1::from_parts(
            Plugin {
                binary_name: binary_name("test"),
                path,
            },
            vec![],
            NoCallbacks,
        );
        let stanzas = [age_core::format::Stanza {
            tag: "test".to_owned(),
            args: vec![],
            body: vec![],
        }];
        assert!(matches!(
            crate::Identity::unwrap_stanzas(&identity, &stanzas),
            Some(Err(crate::DecryptError::Io(actual))) if actual.kind() == expected.kind()
                && actual.raw_os_error() == expected.raw_os_error(),
        ));
    }

    #[derive(Clone)]
    struct ProgressMessages(mpsc::Sender<String>);

    impl Callbacks for ProgressMessages {
        fn display_message(&self, message: &str) {
            self.0.send(message.into()).unwrap();
        }

        fn confirm(&self, _: &str, _: &str, _: Option<&str>) -> Option<bool> {
            None
        }

        fn request_public_string(&self, _: &str) -> Option<String> {
            None
        }

        fn request_passphrase(&self, _: &str) -> Option<age_core::secrecy::SecretString> {
            None
        }
    }

    #[test]
    fn fast_plugin_cancels_progress_message() {
        let (tx, rx) = mpsc::channel();
        let guard = SlowPluginGuard::new(ProgressMessages(tx), "age-plugin-fast".into());
        drop(guard);
        assert_eq!(
            rx.recv_timeout(TEN_SECONDS),
            Err(mpsc::RecvTimeoutError::Disconnected),
        );
    }

    #[test]
    fn slow_plugin_reports_progress_once() {
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        let _guard = SlowPluginGuard::new(ProgressMessages(tx), "age-plugin-slow".into());
        let message = rx.recv_timeout(TEN_SECONDS * 3).unwrap();
        assert!(started.elapsed() >= TEN_SECONDS);
        assert!(message.contains("age-plugin-slow"), "{message}");
        assert_eq!(
            rx.recv_timeout(TEN_SECONDS),
            Err(mpsc::RecvTimeoutError::Disconnected),
        );
    }

    #[test]
    fn recipient_rejects_empty_name() {
        let invalid_recipient = bech32_encode(Hrp::parse_unchecked(PLUGIN_RECIPIENT_PREFIX), &[]);
        assert!(invalid_recipient.parse::<Recipient>().is_err());
    }

    #[test]
    fn recipient_rejects_invalid_chars() {
        let invalid_recipient = bech32_encode(
            Hrp::parse_unchecked(&format!("{PLUGIN_RECIPIENT_PREFIX}{INVALID_PLUGIN_NAME}")),
            &[],
        );
        assert!(invalid_recipient.parse::<Recipient>().is_err());
    }

    #[test]
    fn identity_rejects_empty_name() {
        let invalid_identity = bech32_encode(
            Hrp::parse_unchecked(&format!("{PLUGIN_IDENTITY_PREFIX}-")),
            &[],
        )
        .to_uppercase();
        assert!(invalid_identity.parse::<Identity>().is_err());
    }

    #[test]
    fn identity_rejects_invalid_chars() {
        let invalid_identity = bech32_encode(
            Hrp::parse_unchecked(&format!("{PLUGIN_IDENTITY_PREFIX}{INVALID_PLUGIN_NAME}-")),
            &[],
        )
        .to_uppercase();
        assert!(invalid_identity.parse::<Identity>().is_err());
    }

    #[test]
    fn identity_default_for_plugin_rejects_empty_name() {
        assert!(matches!(
            Identity::default_for_plugin(""),
            Err(ResolveError::InvalidPluginName { name }) if name.is_empty(),
        ));
    }

    #[test]
    fn identity_default_for_plugin_rejects_invalid_chars() {
        assert!(matches!(
            Identity::default_for_plugin(INVALID_PLUGIN_NAME),
            Err(ResolveError::InvalidPluginName { name }) if name == INVALID_PLUGIN_NAME,
        ));
    }

    #[test]
    fn recipient_plugin_v1_rejects_empty_name() {
        assert!(matches!(
            RecipientPluginV1::new("", &[], &[], NoCallbacks),
            Err(ResolveError::InvalidPluginName { name }) if name.is_empty(),
        ));
    }

    #[test]
    fn recipient_plugin_v1_rejects_invalid_chars() {
        assert!(matches!(
            RecipientPluginV1::new(INVALID_PLUGIN_NAME, &[], &[], NoCallbacks),
            Err(ResolveError::InvalidPluginName { name }) if name == INVALID_PLUGIN_NAME,
        ));
    }

    #[test]
    fn identity_plugin_v1_rejects_empty_name() {
        assert!(matches!(
            IdentityPluginV1::new("", &[], NoCallbacks),
            Err(ResolveError::InvalidPluginName { name }) if name.is_empty(),
        ));
    }

    #[test]
    fn identity_plugin_v1_rejects_invalid_chars() {
        assert!(matches!(
            IdentityPluginV1::new(INVALID_PLUGIN_NAME, &[], NoCallbacks),
            Err(ResolveError::InvalidPluginName { name }) if name == INVALID_PLUGIN_NAME,
        ));
    }
}
