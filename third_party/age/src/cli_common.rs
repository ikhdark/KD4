//! Common helpers for CLI binaries.

use age_core::secrecy::{ExposeSecret, SecretString};
use pinentry::{ConfirmationDialog, PassphraseInput};
use rand::{
    CryptoRng,
    distr::{Distribution, Uniform},
    rand_core::UnwrapErr,
    rngs::SysRng,
};
use rpassword::prompt_password;

use std::io;
use subtle::ConstantTimeEq;

use crate::{Callbacks, fl};

mod error;
pub use error::ReadError;

pub mod file_io;

mod identities;
pub use identities::read_identities;

mod recipients;
pub use recipients::read_recipients;

const BIP39_WORDLIST: &str = include_str!("../assets/bip39-english.txt");

/// A guard that helps to ensure that standard input is only used once.
pub struct StdinGuard {
    stdin_used: bool,
}

impl StdinGuard {
    /// Constructs a new `StdinGuard`.
    ///
    /// `input_is_stdin` should be set to `true` if standard input is being used for
    /// plaintext input during encryption, or ciphertext input during decryption.
    pub fn new(input_is_stdin: bool) -> Self {
        Self {
            stdin_used: input_is_stdin,
        }
    }

    fn open(&mut self, filename: String) -> Result<file_io::InputReader, ReadError> {
        let input = file_io::InputReader::new(Some(filename))?;
        if matches!(input, file_io::InputReader::Stdin(_)) {
            if self.stdin_used {
                return Err(ReadError::MultipleStdin);
            }
            self.stdin_used = true;
        }
        Ok(input)
    }
}

// Use the same explicitly configured binary for both kinds of prompt.
fn pinentry_program() -> String {
    std::env::var("PINENTRY_PROGRAM").unwrap_or_else(|_| "pinentry".to_owned())
}

fn confirm(query: &str, ok: &str, cancel: Option<&str>) -> pinentry::Result<bool> {
    if let Some(mut input) = ConfirmationDialog::with_binary(pinentry_program()) {
        input.with_ok(ok).with_timeout(30);
        if let Some(cancel) = cancel {
            input.with_cancel(cancel);
        }
        input.confirm(query)
    } else {
        let term = console::Term::stderr();
        confirm_in_terminal(term.is_term(), query, ok, cancel, |prompt| {
            term.write_str(prompt)?;
            term.read_line()
        })
    }
}

fn confirm_in_terminal(
    attended: bool,
    query: &str,
    ok: &str,
    cancel: Option<&str>,
    mut read: impl FnMut(&str) -> io::Result<String>,
) -> pinentry::Result<bool> {
    if !attended {
        return Err(pinentry::Error::Cancelled);
    }

    let cancel = cancel.unwrap_or("No");
    let prompt = format!("{query}: (y) {ok} / (n) {cancel} ");
    loop {
        let response = read(&prompt)?;
        let response = response.trim();
        if response.is_empty() {
            return Err(pinentry::Error::Cancelled);
        } else if response.eq_ignore_ascii_case("y") || response.eq_ignore_ascii_case("yes") {
            return Ok(true);
        } else if response.eq_ignore_ascii_case("n") || response.eq_ignore_ascii_case("no") {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::confirm_in_terminal;

    #[test]
    fn confirmation_without_a_terminal_does_not_prompt() {
        assert!(matches!(
            confirm_in_terminal(false, "Continue?", "Yes", None, |_| panic!("not attended")),
            Err(pinentry::Error::Cancelled)
        ));
    }

    #[test]
    fn confirmation_shows_both_labels_and_retries_unrecognized_input() {
        let mut responses = ["maybe", "YES"].into_iter();
        assert!(
            confirm_in_terminal(true, "Choose", "Primary", Some("Backup"), |prompt| {
                assert_eq!(prompt, "Choose: (y) Primary / (n) Backup ");
                Ok(responses.next().unwrap().to_owned())
            })
            .unwrap()
        );
        assert!(responses.next().is_none());

        assert!(
            !confirm_in_terminal(true, "Continue?", "Yes", None, |prompt| {
                assert_eq!(prompt, "Continue?: (y) Yes / (n) No ");
                Ok("n".to_owned())
            })
            .unwrap()
        );
        assert!(matches!(
            confirm_in_terminal(true, "Continue?", "Yes", None, |_| Ok(String::new())),
            Err(pinentry::Error::Cancelled)
        ));
    }
}

/// Requests a secret from the user.
///
/// If the binary selected by `PINENTRY_PROGRAM` (default: `pinentry`) is available,
/// it is used to request the secret.
/// If not, we fall back to requesting directly in the CLI via a TTY.
///
/// This API does not take the secret directly from stdin, because it is specifically
/// intended to take the secret from a human.
///
/// # Parameters
///
/// - `description` is the primary information provided to the user about the secret
///   being requested. It is printed in all cases.
/// - `prompt` is a short phrase such as "Passphrase" or "PIN". It is printed in front of
///   the input field when `pinentry` is used.
/// - `confirm` is an optional short phrase such as "Confirm passphrase". Setting it
///   enables input confirmation.
/// - If `confirm.is_some()` then an empty secret is allowed.
pub fn read_secret(
    description: &str,
    prompt: &str,
    confirm: Option<&str>,
) -> pinentry::Result<SecretString> {
    if let Some(mut input) = PassphraseInput::with_binary(pinentry_program()) {
        // User-set or default pinentry binary is available!
        let mismatch_error = fl!("cli-secret-input-mismatch");
        let empty_error = fl!("cli-secret-input-required");
        input
            .with_description(description)
            .with_prompt(prompt)
            .with_timeout(30);
        if let Some(confirm_prompt) = confirm {
            input.with_confirmation(confirm_prompt, &mismatch_error);
        } else {
            input.required(&empty_error);
        }
        input.interact()
    } else {
        // Fall back to CLI interface.
        let passphrase = prompt_password(format!("{description}: ")).map(SecretString::from)?;
        if let Some(confirm_prompt) = confirm {
            let confirm_passphrase =
                prompt_password(format!("{confirm_prompt}: ")).map(SecretString::from)?;

            if !bool::from(
                passphrase
                    .expose_secret()
                    .as_bytes()
                    .ct_eq(confirm_passphrase.expose_secret().as_bytes()),
            ) {
                return Err(pinentry::Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    fl!("cli-secret-input-mismatch"),
                )));
            }
        } else if passphrase.expose_secret().is_empty() {
            return Err(pinentry::Error::Cancelled);
        }

        Ok(passphrase)
    }
}

/// Implementation of age callbacks that makes requests to the user via the UI.
#[derive(Clone, Copy)]
pub struct UiCallbacks;

impl Callbacks for UiCallbacks {
    fn display_message(&self, message: &str) {
        eprintln!("{message}");
    }

    fn confirm(&self, message: &str, yes_string: &str, no_string: Option<&str>) -> Option<bool> {
        confirm(message, yes_string, no_string).ok()
    }

    fn request_public_string(&self, description: &str) -> Option<String> {
        let term = console::Term::stderr();
        term.write_str(description).ok()?;
        term.read_line().ok().filter(|s| !s.is_empty())
    }

    fn request_passphrase(&self, description: &str) -> Option<SecretString> {
        read_secret(description, &fl!("cli-passphrase-prompt"), None).ok()
    }
}

/// A passphrase.
pub enum Passphrase {
    /// Typed by the user.
    Typed(SecretString),
    /// Generated.
    Generated(SecretString),
}

impl Passphrase {
    /// Generates a secure passphrase.
    pub fn random<R: CryptoRng>(mut rng: R) -> Self {
        let between = Uniform::try_from(0..2048).expect("valid");
        let new_passphrase = (0..10)
            .map(|_| {
                BIP39_WORDLIST
                    .lines()
                    .nth(between.sample(&mut rng))
                    .expect("index is in range")
            })
            .fold(String::new(), |acc, s| {
                if acc.is_empty() {
                    acc + s
                } else {
                    acc + "-" + s
                }
            });
        Passphrase::Generated(SecretString::from(new_passphrase))
    }
}

/// Reads a passphrase from stdin, or generates a secure one if none is provided.
pub fn read_or_generate_passphrase() -> pinentry::Result<Passphrase> {
    let res = read_secret(
        &fl!("cli-passphrase-desc"),
        &fl!("cli-passphrase-prompt"),
        Some(&fl!("cli-passphrase-confirm")),
    )?;

    if res.expose_secret().is_empty() {
        Ok(Passphrase::random(UnwrapErr(SysRng)))
    } else {
        Ok(Passphrase::Typed(res))
    }
}
