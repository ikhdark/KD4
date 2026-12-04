use std::fmt;

#[cfg(feature = "legacy")]
use std::collections::HashSet;

use base64::{Engine, prelude::BASE64_STANDARD};
use curve25519_dalek::edwards::EdwardsPoint;

#[cfg(feature = "legacy")]
use {
    age_core::{
        format::{FileKey, Stanza},
        primitives::{aead_encrypt, hkdf_into},
        secrecy::ExposeSecret,
    },
    base64::prelude::BASE64_STANDARD_NO_PAD,
    nom::{
        IResult, Parser,
        bytes::streaming::{is_not, tag},
        combinator::map_opt,
        sequence::{pair, preceded, separated_pair},
    },
    rand::{rand_core::UnwrapErr, rngs::SysRng},
    rsa::Oaep,
    sha2::Sha256,
    std::io,
    x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey, StaticSecret},
    zeroize::Zeroizing,
};

use super::{
    EncryptedKey, SSH_ED25519_KEY_PREFIX, SSH_RSA_KEY_PREFIX, UnsupportedKey,
    identity::{Identity, UnencryptedKey},
    read_ssh,
};

#[cfg(feature = "legacy")]
use {
    super::{
        SSH_ED25519_RECIPIENT_KEY_LABEL, SSH_ED25519_RECIPIENT_TAG, SSH_RSA_OAEP_LABEL,
        SSH_RSA_RECIPIENT_TAG, ssh_tag,
    },
    crate::{
        error::EncryptError,
        util::read::ssh_base64_token,
    },
};

/// A key that can be used to encrypt a file to a recipient.
///
/// SSH recipients are not safe against future cryptographically-relevant quantum
/// computers. Use [`pq::Recipient`] for new encryption.
///
/// [`pq::Recipient`]: crate::pq::Recipient
#[deprecated(
    since = "0.13.0",
    note = "SSH recipients are not safe against future cryptographically-relevant quantum computers. Use age::pq::Recipient for new encryption; keep existing recipients for compatibility."
)]
#[derive(Clone, Debug)]
pub enum Recipient {
    /// An ssh-rsa public key.
    SshRsa(Vec<u8>, rsa::PublicKey),
    /// An ssh-ed25519 public key.
    SshEd25519(Vec<u8>, EdwardsPoint),
}

/// Error conditions when parsing an SSH recipient.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseRecipientKeyError {
    /// The string is a parseable value that should be ignored. This case is for handling
    /// SSH recipient types that may occur in files we want to be able to parse, but that
    /// we do not directly support.
    Ignore,
    /// The string is not a valid SSH recipient.
    Invalid(&'static str),
    /// The string is an `ssh-rsa` public key with a modulus larger than we support.
    RsaModulusTooLarge,
    /// The string is a weak `ssh-rsa` public key with a modulus smaller than 2048 bits.
    RsaModulusTooSmall,
    /// The string is a parseable value that corresponds to an unsupported SSH key type.
    Unsupported(String),
}

#[cfg(feature = "legacy")]
impl std::str::FromStr for Recipient {
    type Err = ParseRecipientKeyError;

    /// Parses an SSH recipient from a string.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parsed = match s.split_once(' ').map(|(key_type, _)| key_type) {
            Some(SSH_RSA_KEY_PREFIX) => ssh_rsa_pubkey(s),
            Some(SSH_ED25519_KEY_PREFIX) => ssh_ed25519_pubkey(s),
            _ => ssh_ignore_pubkey(s),
        };
        match parsed {
            Ok((rest, recipient))
                if rest.is_empty() || rest.as_bytes()[0].is_ascii_whitespace() =>
            {
                recipient
            }
            _ => Err(ParseRecipientKeyError::Invalid("invalid SSH recipient")),
        }
    }
}

impl fmt::Display for Recipient {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Recipient::SshRsa(ssh_key, _) => {
                write!(
                    f,
                    "{} {}",
                    SSH_RSA_KEY_PREFIX,
                    BASE64_STANDARD.encode(ssh_key)
                )
            }
            Recipient::SshEd25519(ssh_key, _) => {
                write!(
                    f,
                    "{} {}",
                    SSH_ED25519_KEY_PREFIX,
                    BASE64_STANDARD.encode(ssh_key)
                )
            }
        }
    }
}

fn invalid_pubkey() -> ParseRecipientKeyError {
    ParseRecipientKeyError::Invalid("Invalid SSH pubkey in SSH privkey")
}

impl TryFrom<Identity> for Recipient {
    type Error = ParseRecipientKeyError;

    fn try_from(identity: Identity) -> Result<Self, Self::Error> {
        match identity {
            Identity::Unencrypted(UnencryptedKey::SshRsa(ssh_key, _))
            | Identity::Unencrypted(UnencryptedKey::SshEd25519(ssh_key, _))
            | Identity::Encrypted(EncryptedKey { ssh_key, .. }) => {
                match read_ssh::string(&ssh_key).ok().map(|(_, kind)| kind) {
                    Some(b"ssh-rsa") => {
                        let ([], key) =
                            read_ssh::rsa_pubkey(&ssh_key).map_err(|_| invalid_pubkey())?
                        else {
                            return Err(invalid_pubkey());
                        };
                        key.map(|key| Recipient::SshRsa(ssh_key, key))
                    }
                    Some(b"ssh-ed25519") => {
                        let ([], key) =
                            read_ssh::ed25519_pubkey(&ssh_key).map_err(|_| invalid_pubkey())?
                        else {
                            return Err(invalid_pubkey());
                        };
                        Ok(Recipient::SshEd25519(ssh_key, key))
                    }
                    Some(kind) => Err(ParseRecipientKeyError::Unsupported(
                        String::from_utf8_lossy(kind).into_owned(),
                    )),
                    None => Err(invalid_pubkey()),
                }
            }
            Identity::Unsupported(
                UnsupportedKey::Hardware(key_type) | UnsupportedKey::Type(key_type),
            ) => Err(ParseRecipientKeyError::Unsupported(key_type)),
            Identity::Unsupported(_) => Err(ParseRecipientKeyError::Ignore),
        }
    }
}

#[cfg(feature = "legacy")]
impl crate::Recipient for Recipient {
    fn wrap_file_key(
        &self,
        file_key: &FileKey,
    ) -> Result<(Vec<Stanza>, HashSet<String>), EncryptError> {
        let mut rng = UnwrapErr(SysRng);
        let invalid_recipient =
            || io::Error::new(io::ErrorKind::InvalidInput, "invalid SSH recipient");

        let stanzas = match self {
            Recipient::SshRsa(ssh_key, pk) => {
                if !matches!(read_ssh::rsa_pubkey(ssh_key), Ok(([], Ok(ref parsed))) if parsed == pk)
                {
                    return Err(invalid_recipient().into());
                }
                let encrypted_file_key = pk
                    .encrypt(
                        &mut rng,
                        Oaep::<Sha256>::new_with_label(SSH_RSA_OAEP_LABEL),
                        file_key.expose_secret(),
                    )
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;

                let encoded_tag = BASE64_STANDARD_NO_PAD.encode(ssh_tag(ssh_key));

                vec![Stanza {
                    tag: SSH_RSA_RECIPIENT_TAG.to_owned(),
                    args: vec![encoded_tag],
                    body: encrypted_file_key,
                }]
            }
            Recipient::SshEd25519(ssh_key, ed25519_pk) => {
                if !matches!(read_ssh::ed25519_pubkey(ssh_key), Ok(([], ref parsed)) if parsed == ed25519_pk)
                {
                    return Err(invalid_recipient().into());
                }
                let pk: X25519PublicKey = ed25519_pk.to_montgomery().to_bytes().into();

                let esk = EphemeralSecret::random_from_rng(&mut rng);
                let epk: X25519PublicKey = (&esk).into();

                let mut tweak_bytes = Zeroizing::new([0; 32]);
                hkdf_into(
                    ssh_key,
                    SSH_ED25519_RECIPIENT_KEY_LABEL,
                    &[],
                    &mut tweak_bytes,
                );
                let tweak = StaticSecret::from(*tweak_bytes);
                let shared_secret =
                    tweak.diffie_hellman(&(*esk.diffie_hellman(&pk).as_bytes()).into());

                let mut salt = [0; 64];
                salt[..32].copy_from_slice(epk.as_bytes());
                salt[32..].copy_from_slice(pk.as_bytes());

                let mut enc_key = Zeroizing::new([0; 32]);
                hkdf_into(
                    &salt,
                    SSH_ED25519_RECIPIENT_KEY_LABEL,
                    shared_secret.as_bytes(),
                    &mut enc_key,
                );
                let encrypted_file_key = aead_encrypt(&enc_key, file_key.expose_secret());

                let encoded_tag = BASE64_STANDARD_NO_PAD.encode(ssh_tag(ssh_key));
                let encoded_epk = BASE64_STANDARD_NO_PAD.encode(epk.as_bytes());

                vec![Stanza {
                    tag: SSH_ED25519_RECIPIENT_TAG.to_owned(),
                    args: vec![encoded_tag, encoded_epk],
                    body: encrypted_file_key,
                }]
            }
        };

        Ok((stanzas, HashSet::new()))
    }
}

#[cfg(feature = "legacy")]
fn ssh_rsa_pubkey(input: &str) -> IResult<&str, Result<Recipient, ParseRecipientKeyError>> {
    preceded(
        pair(tag(SSH_RSA_KEY_PREFIX), tag(" ")),
        map_opt(
            ssh_base64_token,
            |ssh_key| match read_ssh::rsa_pubkey(&ssh_key) {
                Ok(([], pk)) => Some(pk.map(|pk| Recipient::SshRsa(ssh_key, pk))),
                _ => None,
            },
        ),
    )
    .parse(input)
}

#[cfg(feature = "legacy")]
fn ssh_ed25519_pubkey(input: &str) -> IResult<&str, Result<Recipient, ParseRecipientKeyError>> {
    preceded(
        pair(tag(SSH_ED25519_KEY_PREFIX), tag(" ")),
        map_opt(
            ssh_base64_token,
            |ssh_key| match read_ssh::ed25519_pubkey(&ssh_key) {
                Ok(([], pk)) => Some(Ok(Recipient::SshEd25519(ssh_key, pk))),
                _ => None,
            },
        ),
    )
    .parse(input)
}

#[cfg(feature = "legacy")]
fn ssh_ignore_pubkey(input: &str) -> IResult<&str, Result<Recipient, ParseRecipientKeyError>> {
    // We rely on the invariant that SSH public keys are always of the form
    // `key_type Base64(string(key_type) || ...)` to detect valid pubkeys.
    map_opt(
        separated_pair(
            is_not(" "),
            tag(" "),
            ssh_base64_token,
        ),
        |(key_type, ssh_key)| {
            read_ssh::string_tag(key_type)(&ssh_key)
                .map(|_| Err(ParseRecipientKeyError::Unsupported(key_type.to_string())))
                .ok()
        },
    )
    .parse(input)
}

#[cfg(all(test, feature = "legacy"))]
pub(crate) mod tests {
    use base64::{Engine, prelude::BASE64_STANDARD};
    use cookie_factory::gen_simple;

    use super::{ParseRecipientKeyError, Recipient};
    use crate::ssh::{EncryptedKey, Identity, OpenSshCipher, OpenSshKdf, write_ssh};

    pub(crate) const TEST_SSH_RSA_PK: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQDE7nIXTGNuaRBN9toI/wNALuQec8mvlt0iJ7o3OaD2UvoKHJ7S8rmIn4FiQDUed/Vac3OhUibei1k+TBmm16u2Rj3klgWZOIDgi8d4vXKI5N3YBhxr3jsQ+kz1c+iZ4z/tTtz306+4K46XViVMWwyyg9j82Jn41mOAy9vdeDIfQ5fLeaGqn5KwlT61GNkZ+ozWK/ZNlQIlNCcoXxhJULIs9XrtczWyVBAea1nlDo0WHODePxoJjmsNHrpQXn5mf9O83xs10qfTUjnRUt48jRmedFy4tcra3QGmSTQ3KZne+wXXSb0cIpXLGvZjQSPHgG1hc4r3uBpiSzvesGLv79XL alice@rust";
    pub(crate) const TEST_SSH_ED25519_PK: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHsKLqeplhpW+uObz5dvMgjz1OxfM/XXUB+VHtZ6isGN alice@rust";
    const TEST_SSH_UNSUPPORTED_PK: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBHFliOyIZs1gxGF3fmDxFykQhE88wy6AKDGFBfn0R6ZuvRmENABZQa9+pj9hMki+LX0qDJbmHTiWDbYv/cmFt/Q=";
    const TEST_SSH_INVALID_PK: &str = "ecdsa-sha2-nistp256 AAAAC3NzaC1lZDI1NTE5AAAAIHsKLqeplhpW+uObz5dvMgjz1OxfM/XXUB+VHtZ6isGN alice@rust";

    #[test]
    fn ssh_rsa_encoding() {
        let pk: Recipient = TEST_SSH_RSA_PK.parse().unwrap();
        assert_eq!(pk.to_string() + " alice@rust", TEST_SSH_RSA_PK);
    }

    #[test]
    fn ssh_rsa_modulus_limits() {
        let max_size = rsa::PublicKey::MAX_SIZE;
        for (bits, expected) in [
            (2047, Err(ParseRecipientKeyError::RsaModulusTooSmall)),
            (2048, Ok(())),
            (max_size, Ok(())),
            (
                max_size + 1,
                Err(ParseRecipientKeyError::RsaModulusTooLarge),
            ),
        ] {
            // Only the public components matter for testing the parser's size limits.
            let mut modulus = vec![0; bits.div_ceil(8)];
            modulus[0] = 1 << ((bits - 1) % 8);
            *modulus.last_mut().unwrap() |= 1;
            let key = rsa::PublicKey::new_with_size_limits(
                rsa::BoxedUint::from_be_slice_vartime(&modulus),
                65537u64.into(),
                bits..=bits,
            )
            .unwrap();
            let ssh_key = gen_simple(write_ssh::rsa_pubkey(&key), Vec::new()).unwrap();
            let public_key = format!("ssh-rsa {}", BASE64_STANDARD.encode(&ssh_key));
            assert_eq!(public_key.parse::<Recipient>().map(drop), expected);

            // Extracting a recipient only reads the public key, not the ciphertext.
            let identity = Identity::Encrypted(EncryptedKey {
                ssh_key,
                cipher: OpenSshCipher::Aes256Ctr,
                kdf: OpenSshKdf::Bcrypt {
                    salt: vec![],
                    rounds: 1,
                },
                encrypted: vec![],
                filename: None,
            });
            assert_eq!(Recipient::try_from(identity).map(drop), expected);
        }
    }

    #[test]
    fn ssh_ed25519_encoding() {
        let pk: Recipient = TEST_SSH_ED25519_PK.parse().unwrap();
        assert_eq!(pk.to_string() + " alice@rust", TEST_SSH_ED25519_PK);
    }

    #[test]
    fn ssh_unsupported_key_type() {
        let pk: Result<Recipient, ParseRecipientKeyError> = TEST_SSH_UNSUPPORTED_PK.parse();
        assert_eq!(
            pk.unwrap_err(),
            ParseRecipientKeyError::Unsupported("ecdsa-sha2-nistp256".to_string()),
        );
    }

    #[test]
    fn ssh_invalid_encoding() {
        let pk: Result<Recipient, ParseRecipientKeyError> = TEST_SSH_INVALID_PK.parse();
        assert_eq!(
            pk.unwrap_err(),
            ParseRecipientKeyError::Invalid("invalid SSH recipient")
        );
    }
}
