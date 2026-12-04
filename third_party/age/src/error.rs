//! Error type.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::sync::Arc;

use crate::{wfl, wlnfl};

#[cfg(feature = "plugin")]
use age_core::format::Stanza;

#[cfg(feature = "plugin")]
use crate::plugin::CMD_ERROR;

/// Errors returned when converting an identity file to a recipients file.
#[derive(Debug)]
#[non_exhaustive]
pub enum IdentityFileConvertError {
    /// An I/O error occurred while writing out a recipient corresponding to an identity
    /// in this file.
    FailedToWriteOutput(io::Error),
    /// The identity file contains a plugin identity, which can be converted to a
    /// recipient for encryption purposes, but not for writing a recipients file.
    #[cfg(feature = "plugin")]
    #[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
    IdentityFileContainsPlugin {
        /// The given identity file.
        filename: Option<String>,
        /// The name of the plugin.
        plugin_name: String,
    },
    /// The identity file contains no identities, and thus cannot be used to produce a
    /// recipients file.
    NoIdentities {
        /// The given identity file.
        filename: Option<String>,
    },
}

impl fmt::Display for IdentityFileConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityFileConvertError::FailedToWriteOutput(e) => {
                wfl!(f, "err-failed-to-write-output", err = e.to_string())
            }
            #[cfg(feature = "plugin")]
            IdentityFileConvertError::IdentityFileContainsPlugin {
                filename,
                plugin_name,
            } => {
                wlnfl!(
                    f,
                    "err-identity-file-contains-plugin",
                    filename = filename.as_deref().unwrap_or_default(),
                    plugin_name = plugin_name.as_str(),
                )?;
                wfl!(
                    f,
                    "rec-identity-file-contains-plugin",
                    plugin_name = plugin_name.as_str(),
                )
            }
            IdentityFileConvertError::NoIdentities { filename } => match filename {
                Some(filename) => {
                    wfl!(f, "err-no-identities-in-file", filename = filename.as_str())
                }
                None => wfl!(f, "err-no-identities-in-stdin"),
            },
        }
    }
}

impl std::error::Error for IdentityFileConvertError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            IdentityFileConvertError::FailedToWriteOutput(e) => Some(e),
            _ => None,
        }
    }
}

/// Errors returned by a plugin.
///
/// These are user-visible diagnostics. Plugins must not put secrets in their error
/// messages or diagnostic metadata.
#[cfg(feature = "plugin")]
#[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
#[derive(Clone, Debug)]
pub enum PluginError {
    /// An error caused by a specific identity.
    Identity {
        /// The plugin's binary name.
        binary_name: String,
        /// The error message.
        message: String,
    },
    /// An error caused by a specific recipient.
    Recipient {
        /// The plugin's binary name.
        binary_name: String,
        /// The recipient.
        recipient: String,
        /// The error message.
        message: String,
    },
    /// Some other error we don't know about.
    Other {
        /// The error kind.
        kind: String,
        /// Any metadata associated with the error.
        metadata: Vec<String>,
        /// The error message.
        message: String,
    },
}

#[cfg(feature = "plugin")]
impl From<Stanza> for PluginError {
    /// Converts a stanza carrying diagnostics intended for display, not a secret reply.
    fn from(mut s: Stanza) -> Self {
        // Only the diagnostic fields leave the stanza; the original message bytes
        // remain owned by it and are zeroized on drop.
        let kind = if s.tag != CMD_ERROR {
            std::mem::take(&mut s.tag)
        } else if s.args.is_empty() {
            "unknown".into()
        } else {
            s.args.remove(0)
        };
        PluginError::Other {
            kind,
            metadata: std::mem::take(&mut s.args),
            message: String::from_utf8_lossy(&s.body).into_owned(),
        }
    }
}

#[cfg(feature = "plugin")]
impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PluginError::Identity {
                binary_name,
                message,
            } => wfl!(
                f,
                "err-plugin-identity",
                plugin_name = binary_name.as_str(),
                message = message.as_str(),
            ),
            PluginError::Recipient {
                binary_name,
                recipient,
                message,
            } => wfl!(
                f,
                "err-plugin-recipient",
                plugin_name = binary_name.as_str(),
                recipient = recipient.as_str(),
                message = message.as_str(),
            ),
            PluginError::Other {
                kind,
                metadata,
                message,
            } => {
                write!(f, "({kind}")?;
                for d in metadata {
                    write!(f, " {d}")?;
                }
                write!(f, ")")?;
                if !message.is_empty() {
                    write!(f, " {message}")?;
                }
                Ok(())
            }
        }
    }
}

/// The various errors that can be returned during the encryption process.
#[derive(Debug)]
#[non_exhaustive]
pub enum EncryptError {
    /// An error occured while decrypting passphrase-encrypted identities.
    EncryptedIdentities(DecryptError),
    /// The encryptor was given recipients that declare themselves incompatible.
    IncompatibleRecipients {
        /// The set of labels from the first recipient provided to the encryptor.
        l_labels: HashSet<String>,
        /// The set of labels from the first non-matching recipient.
        r_labels: HashSet<String>,
    },
    /// One or more of the labels from the first recipient provided to the encryptor are
    /// invalid.
    ///
    /// Labels must be valid age "arbitrary string"s (`1*VCHAR` in ABNF).
    InvalidRecipientLabels(HashSet<String>),
    /// An I/O error occurred during encryption.
    Io(io::Error),
    /// A classic identity's recipient requires legacy encryption, which is disabled in
    /// this build (the `legacy` feature flag is not enabled).
    LegacyEncryptionDisabled,
    /// The encryptor was not given any recipients that supplied a recipient stanza.
    MissingRecipients,
    /// [`scrypt::Recipient`] was mixed with other recipient types.
    ///
    /// [`scrypt::Recipient`]: crate::scrypt::Recipient
    MixedRecipientAndPassphrase,
    /// Errors from a plugin.
    #[cfg(feature = "plugin")]
    #[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
    Plugin(Vec<PluginError>),
    /// Errors from resolving a plugin.
    #[cfg(feature = "plugin")]
    #[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
    PluginResolve(crate::plugin::ResolveError),
}

impl From<io::Error> for EncryptError {
    fn from(e: io::Error) -> Self {
        EncryptError::Io(e)
    }
}

impl Clone for EncryptError {
    fn clone(&self) -> Self {
        match self {
            Self::EncryptedIdentities(e) => Self::EncryptedIdentities(e.clone()),
            Self::IncompatibleRecipients { l_labels, r_labels } => Self::IncompatibleRecipients {
                l_labels: l_labels.clone(),
                r_labels: r_labels.clone(),
            },
            Self::InvalidRecipientLabels(labels) => Self::InvalidRecipientLabels(labels.clone()),
            Self::Io(e) => Self::Io(clone_io_error(e)),
            Self::LegacyEncryptionDisabled => Self::LegacyEncryptionDisabled,
            Self::MissingRecipients => Self::MissingRecipients,
            Self::MixedRecipientAndPassphrase => Self::MixedRecipientAndPassphrase,
            #[cfg(feature = "plugin")]
            Self::Plugin(e) => Self::Plugin(e.clone()),
            #[cfg(feature = "plugin")]
            Self::PluginResolve(e) => Self::PluginResolve(e.clone()),
        }
    }
}

// Cache boundaries can share the original custom source before any clones are made.
#[derive(Clone, Debug)]
struct SharedIoError(Arc<dyn std::error::Error + Send + Sync>);

impl fmt::Display for SharedIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn clone_io_error(e: &io::Error) -> io::Error {
    if let Some(code) = e.raw_os_error() {
        io::Error::from_raw_os_error(code)
    } else if let Some(inner) = e.get_ref().and_then(|e| e.downcast_ref::<SharedIoError>()) {
        io::Error::new(e.kind(), inner.clone())
    } else if e.get_ref().is_none() {
        e.kind().into()
    } else {
        // The public Io variant can hold an arbitrary, non-cloneable custom error.
        io::Error::new(e.kind(), e.to_string())
    }
}

fn print_labels(labels: &HashSet<String>) -> String {
    let mut labels: Vec<_> = labels.iter().map(String::as_str).collect();
    labels.sort_unstable();
    labels.join(", ")
}

impl fmt::Display for EncryptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncryptError::EncryptedIdentities(e) => e.fmt(f),
            EncryptError::IncompatibleRecipients { l_labels, r_labels } => {
                match (l_labels.is_empty(), r_labels.is_empty()) {
                    (true, true) => {
                        f.write_str("Recipients were reported as incompatible without any labels")
                    }
                    (false, true) => {
                        wfl!(
                            f,
                            "err-incompatible-recipients-oneway",
                            labels = print_labels(l_labels),
                        )
                    }
                    (true, false) => {
                        wfl!(
                            f,
                            "err-incompatible-recipients-oneway",
                            labels = print_labels(r_labels),
                        )
                    }
                    (false, false) => wfl!(
                        f,
                        "err-incompatible-recipients-twoway",
                        left = print_labels(l_labels),
                        right = print_labels(r_labels),
                    ),
                }
            }
            EncryptError::InvalidRecipientLabels(labels) => wfl!(
                f,
                "err-invalid-recipient-labels",
                labels = print_labels(labels),
            ),
            EncryptError::Io(e) => e.fmt(f),
            EncryptError::LegacyEncryptionDisabled => wfl!(f, "err-legacy-encryption-disabled"),
            EncryptError::MissingRecipients => wfl!(f, "err-missing-recipients"),
            EncryptError::MixedRecipientAndPassphrase => {
                wfl!(f, "err-mixed-recipient-passphrase")
            }
            #[cfg(feature = "plugin")]
            EncryptError::Plugin(errors) => match &errors[..] {
                [] => f.write_str("Plugin reported an error without details"),
                [e] => write!(f, "{e}"),
                _ => {
                    wlnfl!(f, "err-plugin-multiple")?;
                    for e in errors {
                        writeln!(f, "- {e}")?;
                    }
                    Ok(())
                }
            },
            #[cfg(feature = "plugin")]
            EncryptError::PluginResolve(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for EncryptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EncryptError::EncryptedIdentities(inner) => Some(inner),
            EncryptError::Io(inner) => Some(inner),
            _ => None,
        }
    }
}

/// The various errors that can be returned during the decryption process.
#[derive(Debug)]
#[non_exhaustive]
pub enum DecryptError {
    /// The age file failed to decrypt.
    DecryptionFailed,
    /// The age file used an excessive work factor for passphrase encryption.
    ExcessiveWork {
        /// The work factor required to decrypt.
        required: u8,
        /// The target work factor for this device (around 1 second of work).
        target: u8,
    },
    /// The age header was invalid.
    InvalidHeader,
    /// The header exceeded configured size limits or its permitted number of recipient stanzas.
    HeaderLimitExceeded,
    /// The MAC in the age header was invalid.
    InvalidMac,
    /// An I/O error occurred during decryption.
    Io(io::Error),
    /// Failed to decrypt an encrypted key.
    KeyDecryptionFailed,
    /// None of the provided keys could be used to decrypt the age file.
    NoMatchingKeys,
    /// Errors from a plugin.
    #[cfg(feature = "plugin")]
    #[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
    Plugin(Vec<PluginError>),
    /// Errors from resolving a plugin.
    #[cfg(feature = "plugin")]
    #[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
    PluginResolve(crate::plugin::ResolveError),
    /// An unknown age format, probably from a newer version.
    UnknownFormat,
}

impl DecryptError {
    pub(crate) fn into_cloneable(self) -> Self {
        match self {
            Self::Io(e)
                if e.get_ref()
                    .is_some_and(|inner| !inner.is::<SharedIoError>()) =>
            {
                let kind = e.kind();
                let inner = Arc::from(e.into_inner().expect("has a custom error"));
                Self::Io(io::Error::new(kind, SharedIoError(inner)))
            }
            other => other,
        }
    }
}

impl Clone for DecryptError {
    fn clone(&self) -> Self {
        match self {
            Self::DecryptionFailed => Self::DecryptionFailed,
            Self::ExcessiveWork { required, target } => Self::ExcessiveWork {
                required: *required,
                target: *target,
            },
            Self::InvalidHeader => Self::InvalidHeader,
            Self::HeaderLimitExceeded => Self::HeaderLimitExceeded,
            Self::InvalidMac => Self::InvalidMac,
            Self::Io(e) => Self::Io(clone_io_error(e)),
            Self::KeyDecryptionFailed => Self::KeyDecryptionFailed,
            Self::NoMatchingKeys => Self::NoMatchingKeys,
            #[cfg(feature = "plugin")]
            Self::Plugin(e) => Self::Plugin(e.clone()),
            #[cfg(feature = "plugin")]
            Self::PluginResolve(e) => Self::PluginResolve(e.clone()),
            Self::UnknownFormat => Self::UnknownFormat,
        }
    }
}

impl fmt::Display for DecryptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecryptError::DecryptionFailed => wfl!(f, "err-decryption-failed"),
            DecryptError::ExcessiveWork { required, target } => {
                wlnfl!(f, "err-excessive-work")?;
                match required.checked_sub(*target) {
                    Some(exponent) => match 1u64.checked_shl(u32::from(exponent)) {
                        Some(duration) => wfl!(f, "rec-excessive-work", duration = duration),
                        None => wfl!(f, "rec-excessive-work", duration = format!("2^{exponent}")),
                    },
                    None => wfl!(f, "rec-excessive-work", duration = "<1"),
                }
            }
            DecryptError::InvalidHeader => wfl!(f, "err-header-invalid"),
            DecryptError::HeaderLimitExceeded => {
                f.write_str("Age header exceeded its resource limits")
            }
            DecryptError::InvalidMac => wfl!(f, "err-header-mac-invalid"),
            DecryptError::Io(e) => e.fmt(f),
            DecryptError::KeyDecryptionFailed => wfl!(f, "err-key-decryption"),
            DecryptError::NoMatchingKeys => wfl!(f, "err-no-matching-keys"),
            #[cfg(feature = "plugin")]
            DecryptError::Plugin(errors) => match &errors[..] {
                [] => f.write_str("Plugin reported an error without details"),
                [e] => write!(f, "{e}"),
                _ => {
                    wlnfl!(f, "err-plugin-multiple")?;
                    for e in errors {
                        writeln!(f, "- {e}")?;
                    }
                    Ok(())
                }
            },
            #[cfg(feature = "plugin")]
            DecryptError::PluginResolve(e) => e.fmt(f),
            DecryptError::UnknownFormat => {
                wlnfl!(f, "err-unknown-format")?;
                wfl!(f, "rec-unknown-format")
            }
        }
    }
}

impl From<chacha20poly1305::aead::Error> for DecryptError {
    fn from(_: chacha20poly1305::aead::Error) -> Self {
        DecryptError::DecryptionFailed
    }
}

impl From<io::Error> for DecryptError {
    fn from(e: io::Error) -> Self {
        DecryptError::Io(e)
    }
}

impl From<hmac::digest::MacError> for DecryptError {
    fn from(_: hmac::digest::MacError) -> Self {
        DecryptError::InvalidMac
    }
}

#[cfg(all(feature = "legacy-decrypt", feature = "ssh"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "legacy-decrypt", feature = "ssh"))))]
impl From<rsa::errors::Error> for DecryptError {
    fn from(_: rsa::errors::Error) -> Self {
        DecryptError::DecryptionFailed
    }
}

impl std::error::Error for DecryptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DecryptError::Io(inner) => Some(inner),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn work_estimate_is_total() {
        for (required, target) in [(40, 8), (39, 8), (255, 0), (8, 9), (8, 8)] {
            let message = DecryptError::ExcessiveWork { required, target }.to_string();
            assert!(!message.is_empty());
            if required == 255 {
                assert!(message.contains("2^255"));
            }
            if required < target {
                assert!(message.contains("<1"));
            }
        }
    }

    #[test]
    fn label_display_is_sorted_and_has_separators() {
        assert_eq!(
            print_labels(&HashSet::from(["c".into(), "a".into(), "b".into()])),
            "a, b, c"
        );
        assert!(
            !EncryptError::IncompatibleRecipients {
                l_labels: HashSet::new(),
                r_labels: HashSet::new(),
            }
            .to_string()
            .is_empty()
        );
    }

    #[cfg(feature = "plugin")]
    #[test]
    fn malformed_plugin_errors_can_be_displayed() {
        assert!(!EncryptError::Plugin(vec![]).to_string().is_empty());
        assert!(!DecryptError::Plugin(vec![]).to_string().is_empty());
        let error = PluginError::from(Stanza {
            tag: "unrecognized".into(),
            args: vec!["metadata".into()],
            body: b"reason".into(),
        });
        assert_eq!(error.to_string(), "(unrecognized metadata) reason");
    }

    #[cfg(feature = "plugin")]
    #[test]
    fn plugin_error_preserves_public_diagnostics() {
        let error = PluginError::from(Stanza {
            tag: CMD_ERROR.into(),
            args: vec!["kind".into(), "detail".into()],
            body: b"reason\xff".to_vec(),
        });
        let PluginError::Other {
            kind,
            metadata,
            message,
        } = error
        else {
            panic!("wrong variant");
        };
        assert_eq!(kind, "kind");
        assert_eq!(metadata, ["detail"]);
        assert_eq!(message, "reason\u{fffd}");

        assert!(matches!(
            PluginError::from(Stanza { tag: CMD_ERROR.into(), args: vec![], body: vec![] }),
            PluginError::Other { kind, metadata, message }
                if kind == "unknown" && metadata.is_empty() && message.is_empty(),
        ));
    }

    #[test]
    fn io_error_clones_keep_raw_code_and_shared_source() {
        let error = EncryptError::Io(io::Error::from_raw_os_error(5));
        let EncryptError::Io(cloned) = error.clone() else {
            panic!("wrong variant")
        };
        assert_eq!(cloned.raw_os_error(), Some(5));

        #[derive(Debug)]
        struct Underlying;
        impl fmt::Display for Underlying {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("underlying")
            }
        }
        impl Error for Underlying {}

        let error = DecryptError::Io(io::Error::new(io::ErrorKind::BrokenPipe, Underlying))
            .into_cloneable();
        let cloned = error.clone();
        for candidate in [&error, &cloned] {
            let DecryptError::Io(io_error) = candidate else {
                panic!("wrong variant")
            };
            assert_eq!(io_error.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(io_error.to_string(), "underlying");
            assert!(io_error.source().unwrap().is::<Underlying>());
        }
    }
}
