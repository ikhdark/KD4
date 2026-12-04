use std::io::{self, Read, Write};
use std::iter;

use crate::{
    Decryptor, Encryptor, Identity, Recipient,
    error::{DecryptError, EncryptError},
};

#[cfg(feature = "armor")]
use crate::{
    armor::{
        ARMORED_BEGIN_MARKER, ARMORED_COLUMNS_PER_LINE, ARMORED_END_MARKER, ArmoredReader,
        ArmoredWriter, Format,
    },
    util::LINE_ENDING,
};

fn ciphertext_buffer(len: Option<usize>) -> io::Result<Vec<u8>> {
    let len = len.ok_or_else(|| io::Error::other("encrypted output length exceeds usize"))?;
    let mut ciphertext = vec![];
    ciphertext
        .try_reserve_exact(len)
        .map_err(io::Error::other)?;
    Ok(ciphertext)
}

#[cfg(feature = "armor")]
fn armor_len(binary: usize) -> Option<usize> {
    let encoded = binary.div_ceil(3).checked_mul(4)?;
    let lines = encoded.div_ceil(ARMORED_COLUMNS_PER_LINE).max(1);
    let line_endings = lines.checked_add(2)?.checked_mul(LINE_ENDING.len())?;
    encoded
        .checked_add(line_endings)?
        .checked_add(ARMORED_BEGIN_MARKER.len() + ARMORED_END_MARKER.len())
}

/// Encrypts the given plaintext to the given recipient.
///
/// To encrypt to more than one recipient, use [`Encryptor::with_recipients`].
///
/// This function returns binary ciphertext. To obtain an ASCII-armored text string, use
/// [`encrypt_and_armor`].
///
#[cfg_attr(
    not(feature = "armor"),
    doc = "[`encrypt_and_armor`]: https://docs.rs/age/latest/age/fn.encrypt_and_armor.html"
)]
pub fn encrypt(recipient: &impl Recipient, plaintext: &[u8]) -> Result<Vec<u8>, EncryptError> {
    let encryptor = Encryptor::with_recipients(iter::once(recipient as _))?;

    let mut ciphertext = ciphertext_buffer(encryptor.ciphertext_len(plaintext.len()))?;
    let mut writer = encryptor.wrap_output(&mut ciphertext)?;
    writer.write_all(plaintext)?;
    writer.finish()?;

    Ok(ciphertext)
}

/// Encrypts the given plaintext to the given recipient, and wraps the ciphertext in ASCII
/// armor.
///
/// To encrypt to more than one recipient, use [`Encryptor::with_recipients`] along with
/// [`ArmoredWriter`].
#[cfg(feature = "armor")]
#[cfg_attr(docsrs, doc(cfg(feature = "armor")))]
pub fn encrypt_and_armor(
    recipient: &impl Recipient,
    plaintext: &[u8],
) -> Result<String, EncryptError> {
    let encryptor = Encryptor::with_recipients(iter::once(recipient as _))?;

    let mut ciphertext = ciphertext_buffer(
        encryptor
            .ciphertext_len(plaintext.len())
            .and_then(armor_len),
    )?;
    let mut writer = encryptor.wrap_output(ArmoredWriter::wrap_output(
        &mut ciphertext,
        Format::AsciiArmor,
    )?)?;
    writer.write_all(plaintext)?;
    writer.finish()?.finish()?;

    Ok(String::from_utf8(ciphertext).expect("is armored"))
}

/// Decrypts the given ciphertext with the given identity.
///
/// If the `armor` feature flag is enabled, this will also handle armored age ciphertexts.
///
/// To attempt decryption with more than one identity, use [`Decryptor`] (as well as
/// [`ArmoredReader`] if the `armor` feature flag is enabled).
///
#[cfg_attr(
    not(feature = "armor"),
    doc = "[`ArmoredReader`]: https://docs.rs/age/latest/age/armor/struct.ArmoredReader.html"
)]
pub fn decrypt(identity: &impl Identity, ciphertext: &[u8]) -> Result<Vec<u8>, DecryptError> {
    #[cfg(feature = "armor")]
    let decryptor = Decryptor::new_buffered(ArmoredReader::new(ciphertext))?;

    #[cfg(not(feature = "armor"))]
    let decryptor = Decryptor::new_buffered(ciphertext)?;

    let mut plaintext = vec![];
    let mut reader = decryptor.decrypt(iter::once(identity as _))?;
    reader.read_to_end(&mut plaintext)?;

    Ok(plaintext)
}

#[cfg(test)]
#[allow(deprecated)] // Cover the classic-key compatibility APIs.
mod tests {
    use super::{decrypt, encrypt};
    use crate::pq;
    #[cfg(feature = "legacy")]
    use crate::x25519;

    #[cfg(feature = "armor")]
    use super::encrypt_and_armor;

    #[test]
    fn recipient_errors_are_returned() {
        use age_core::format::{FileKey, Stanza};
        use std::collections::HashSet;

        struct TestRecipient(Option<crate::EncryptError>);

        impl crate::Recipient for TestRecipient {
            fn wrap_file_key(
                &self,
                _: &FileKey,
            ) -> Result<(Vec<Stanza>, HashSet<String>), crate::EncryptError> {
                match &self.0 {
                    Some(e) => Err(e.clone()),
                    None => Ok((vec![], HashSet::new())),
                }
            }
        }

        let failing = TestRecipient(Some(crate::EncryptError::LegacyEncryptionDisabled));
        let empty = TestRecipient(None);
        assert!(matches!(
            encrypt(&failing, b""),
            Err(crate::EncryptError::LegacyEncryptionDisabled)
        ));
        assert!(matches!(
            encrypt(&empty, b""),
            Err(crate::EncryptError::MissingRecipients)
        ));
        #[cfg(feature = "armor")]
        {
            assert!(matches!(
                encrypt_and_armor(&failing, b""),
                Err(crate::EncryptError::LegacyEncryptionDisabled)
            ));
            assert!(matches!(
                encrypt_and_armor(&empty, b""),
                Err(crate::EncryptError::MissingRecipients)
            ));
        }
    }

    #[test]
    #[cfg(feature = "legacy")]
    fn x25519_round_trip() {
        let sk: x25519::Identity = crate::x25519::tests::TEST_SK.parse().unwrap();
        let pk: x25519::Recipient = crate::x25519::tests::TEST_PK.parse().unwrap();
        let test_msg = b"This is a test message. For testing.";

        let encrypted = encrypt(&pk, test_msg).unwrap();
        let decrypted = decrypt(&sk, &encrypted).unwrap();
        assert_eq!(&decrypted[..], &test_msg[..]);
    }

    #[cfg(feature = "armor")]
    #[test]
    #[cfg(feature = "legacy")]
    fn x25519_round_trip_armor() {
        let sk: x25519::Identity = crate::x25519::tests::TEST_SK.parse().unwrap();
        let pk: x25519::Recipient = crate::x25519::tests::TEST_PK.parse().unwrap();
        let test_msg = b"This is a test message. For testing.";

        let encrypted = encrypt_and_armor(&pk, test_msg).unwrap();
        assert!(encrypted.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));

        let decrypted = decrypt(&sk, encrypted.as_bytes()).unwrap();
        assert_eq!(&decrypted[..], &test_msg[..]);
    }

    #[test]
    fn encryption_output_reservations_cover_chunk_boundaries() {
        use crate::{Encryptor, primitives::stream::CHUNK_SIZE};
        use std::{io::Write, iter};

        let pk: pq::Recipient = crate::pq::tests::TEST_RECIPIENT.parse().unwrap();
        for len in [
            0,
            1,
            CHUNK_SIZE - 1,
            CHUNK_SIZE,
            CHUNK_SIZE + 1,
            3 * CHUNK_SIZE,
        ] {
            let plaintext = vec![0; len];
            let encryptor = Encryptor::with_recipients(iter::once(&pk as _)).unwrap();
            let expected = encryptor.ciphertext_len(len).unwrap();
            assert!(expected > len);
            assert!(encryptor.ciphertext_len(usize::MAX).is_none());
            let mut actual = super::ciphertext_buffer(Some(expected)).unwrap();
            let capacity = actual.capacity();
            let mut writer = encryptor.wrap_output(&mut actual).unwrap();
            writer.write_all(&plaintext).unwrap();
            writer.finish().unwrap();
            assert_eq!(actual.len(), expected);
            assert_eq!(actual.capacity(), capacity);

            #[cfg(feature = "armor")]
            {
                use crate::armor::{ArmoredWriter, Format};
                let expected = super::armor_len(actual.len()).unwrap();
                let mut armored = super::ciphertext_buffer(Some(expected)).unwrap();
                let capacity = armored.capacity();
                let mut writer =
                    ArmoredWriter::wrap_output(&mut armored, Format::AsciiArmor).unwrap();
                writer.write_all(&actual).unwrap();
                writer.finish().unwrap();
                assert_eq!(armored.len(), expected);
                assert_eq!(armored.capacity(), capacity);
            }
        }
    }

    #[test]
    fn pq_round_trip() {
        let sk: pq::Identity = crate::pq::tests::TEST_IDENTITY.parse().unwrap();
        let pk: pq::Recipient = crate::pq::tests::TEST_RECIPIENT.parse().unwrap();
        let test_msg = b"This is a test message. For testing.";

        let encrypted = encrypt(&pk, test_msg).unwrap();
        let decrypted = decrypt(&sk, &encrypted).unwrap();
        assert_eq!(&decrypted[..], &test_msg[..]);
    }

    #[cfg(feature = "armor")]
    #[test]
    fn pq_round_trip_armor() {
        let sk: pq::Identity = crate::pq::tests::TEST_IDENTITY.parse().unwrap();
        let pk: pq::Recipient = crate::pq::tests::TEST_RECIPIENT.parse().unwrap();
        let test_msg = b"This is a test message. For testing.";

        let encrypted = encrypt_and_armor(&pk, test_msg).unwrap();
        assert!(encrypted.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));

        let decrypted = decrypt(&sk, encrypted.as_bytes()).unwrap();
        assert_eq!(&decrypted[..], &test_msg[..]);
    }
}
