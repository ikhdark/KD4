//! The age file format.

use std::io::{self, BufRead, Read, Write};

use age_core::format::{Stanza, grease_the_joint};

use crate::{
    EncryptError,
    error::DecryptError,
    primitives::{HmacKey, HmacWriter},
    scrypt,
};

#[cfg(feature = "async")]
use futures::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt};

const AGE_MAGIC: &[u8] = b"age-encryption.org/";
const V1_MAGIC: &[u8] = b"v1";
const MAC_TAG: &[u8] = b"---";
const ENCODED_MAC_LENGTH: usize = 43;

#[derive(Debug, PartialEq)]
pub(crate) struct HeaderV1 {
    pub(crate) recipients: Vec<Stanza>,
    pub(crate) mac: [u8; 32],
    /// Exact source bytes, including legacy spellings; the MAC covers them up to the last "---".
    encoded_bytes: Vec<u8>,
}

impl HeaderV1 {
    pub(crate) fn encode(
        recipients: Vec<Stanza>,
        mac_key: HmacKey,
    ) -> Result<Vec<u8>, EncryptError> {
        let mut recipients = recipients;
        if recipients
            .iter()
            .any(|r| r.tag == scrypt::SCRYPT_RECIPIENT_TAG)
        {
            if recipients.len() != 1 {
                return Err(EncryptError::MixedRecipientAndPassphrase);
            }
        } else {
            // Keep the joint well oiled!
            recipients.push(grease_the_joint());
        }

        let mut bytes = vec![];
        cookie_factory::r#gen(write::header_v1_minus_mac(&recipients), &mut bytes)
            .map_err(header_write_error)?;
        let mut mac = HmacWriter::new(mac_key);
        mac.write_all(&bytes).expect("HMAC writes cannot fail");
        let mac = mac.finalize().into_bytes();
        cookie_factory::r#gen(write::header_v1_mac(mac.as_ref()), &mut bytes)
            .map_err(header_write_error)?;

        Ok(bytes)
    }

    pub(crate) fn verify_mac(&self, mac_key: HmacKey) -> Result<(), hmac::digest::MacError> {
        let mut mac = HmacWriter::new(mac_key);
        // The MAC covers all bytes up to the end of the --- prefix.
        mac.write_all(&self.encoded_bytes[..self.encoded_bytes.len() - ENCODED_MAC_LENGTH - 2])
            .expect("HMAC writes cannot fail");
        mac.verify(&self.mac)
    }

    pub(crate) fn has_recipient_stanza_tag(&self, tag: &str) -> bool {
        self.recipients.iter().any(|r| r.tag == tag)
    }

    fn any_scrypt(&self) -> bool {
        self.has_recipient_stanza_tag(scrypt::SCRYPT_RECIPIENT_TAG)
    }

    /// Checks whether the header contains a single recipient of type `scrypt`.
    ///
    /// This can be used along with [`Self::no_scrypt`] to enforce the structural
    /// requirements on the v1 header.
    pub(crate) fn valid_scrypt(&self) -> bool {
        self.any_scrypt() && self.recipients.len() == 1
    }

    /// Checks whether the header contains no `scrypt` recipients.
    ///
    /// This can be used along with [`Self::valid_scrypt`] to enforce the structural
    /// requirements on the v1 header.
    pub(crate) fn no_scrypt(&self) -> bool {
        !self.any_scrypt()
    }

    /// Enforces structural requirements on the v1 header.
    pub(crate) fn is_valid(&self) -> bool {
        self.valid_scrypt() || self.no_scrypt()
    }
}

/// Maximum resources a v1 header can consume before its MAC has been verified.
///
/// Defaults apply to all decryptors: 16 MiB per header, 64 KiB per line, 1 MiB per
/// stanza, and 65,536 stanzas. Exceeding a limit returns
/// [`DecryptError::HeaderLimitExceeded`]. Applications with larger trusted inputs can
/// set their own limits when constructing a decryptor.
#[derive(Clone, Copy, Debug)]
pub struct HeaderLimits {
    /// Maximum encoded bytes in the entire header, including the version line and MAC.
    pub max_bytes: usize,
    /// Maximum bytes in a single header line, including the terminating newline.
    pub max_line_bytes: usize,
    /// Maximum encoded bytes in each recipient stanza, including line endings.
    pub max_stanza_bytes: usize,
    /// Maximum number of recipient stanzas, including grease.
    pub max_stanzas: usize,
}

impl Default for HeaderLimits {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_line_bytes: 64 * 1024,
            max_stanza_bytes: 1024 * 1024,
            max_stanzas: 65_536,
        }
    }
}

/// Collects the exact encoded bytes for MAC verification, but parses each stanza only once.
struct HeaderParser {
    limits: HeaderLimits,
    bytes: Vec<u8>,
    line_start: usize,
    stanza_start: Option<usize>,
    recipients: Vec<Stanza>,
}

impl HeaderParser {
    fn new(limits: HeaderLimits) -> Result<Self, DecryptError> {
        if limits.max_bytes.min(limits.max_line_bytes) <= AGE_MAGIC.len() {
            return Err(DecryptError::HeaderLimitExceeded);
        }
        Ok(Self {
            limits,
            bytes: vec![],
            line_start: 0,
            stanza_start: None,
            recipients: vec![],
        })
    }

    fn set_magic(&mut self, magic: &[u8]) -> Result<(), DecryptError> {
        if magic != AGE_MAGIC {
            return Err(DecryptError::InvalidHeader);
        }
        self.bytes.extend_from_slice(magic);
        Ok(())
    }

    fn line_budget(&self, limit: usize) -> usize {
        limit - (self.bytes.len() - self.line_start)
    }

    fn line_limit(&self) -> Result<usize, DecryptError> {
        let limit = self
            .limits
            .max_bytes
            .saturating_sub(self.line_start)
            .min(self.limits.max_line_bytes);
        if limit == 0 {
            Err(DecryptError::HeaderLimitExceeded)
        } else {
            Ok(limit)
        }
    }

    fn line_complete(&mut self, limit: usize) -> Result<Option<Header>, DecryptError> {
        use crate::util::read::base64_arg;
        use age_core::format::read::legacy_age_stanza;

        let line = &self.bytes[self.line_start..];
        let Some(content) = line.strip_suffix(b"\n") else {
            return if line.len() == limit {
                Err(DecryptError::HeaderLimitExceeded)
            } else {
                Err(DecryptError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Incomplete header",
                )))
            };
        };
        let start = self.line_start;
        self.line_start = self.bytes.len();
        if start == 0 {
            let version = content
                .strip_prefix(AGE_MAGIC)
                .ok_or(DecryptError::InvalidHeader)?;
            if version == V1_MAGIC {
                return Ok(None);
            }
            if version.is_empty() || !version.iter().all(|b| (33..=126).contains(b)) {
                return Err(DecryptError::InvalidHeader);
            }
            let version = std::str::from_utf8(version).expect("validated ASCII");
            return Ok(Some(Header::Unknown(version.to_owned())));
        }

        let stanza_header = content.starts_with(b"-> ");
        let mac_line = content.starts_with(MAC_TAG);
        if let Some(stanza_start) = self.stanza_start {
            if stanza_header || mac_line {
                // Include lookahead so age-core also recognizes legacy empty/full bodies.
                let (remaining, stanza) = legacy_age_stanza(&self.bytes[stanza_start..])
                    .map_err(|_| DecryptError::InvalidHeader)?;
                if remaining.len() != line.len() {
                    return Err(DecryptError::InvalidHeader);
                }
                self.recipients.push(stanza.into());
            } else {
                if self.bytes.len() - stanza_start > self.limits.max_stanza_bytes {
                    return Err(DecryptError::HeaderLimitExceeded);
                }
                return Ok(None);
            }
        }

        if stanza_header {
            if self.recipients.len() == self.limits.max_stanzas
                || line.len() > self.limits.max_stanza_bytes
            {
                return Err(DecryptError::HeaderLimitExceeded);
            }
            self.stanza_start = Some(start);
            Ok(None)
        } else if mac_line && !self.recipients.is_empty() {
            let mac = content
                .strip_prefix(b"--- ")
                .filter(|tag| tag.len() == ENCODED_MAC_LENGTH)
                .and_then(|tag| base64_arg::<_, 32, 33>(&tag))
                .ok_or(DecryptError::InvalidHeader)?;
            Ok(Some(Header::V1(HeaderV1 {
                recipients: std::mem::take(&mut self.recipients),
                mac,
                encoded_bytes: std::mem::take(&mut self.bytes),
            })))
        } else {
            Err(DecryptError::InvalidHeader)
        }
    }
}

impl Header {
    pub(crate) fn read<R: Read>(mut input: R, limits: HeaderLimits) -> Result<Self, DecryptError> {
        let mut parser = HeaderParser::new(limits)?;
        let mut magic = [0; AGE_MAGIC.len()];
        input.read_exact(&mut magic)?;
        parser.set_magic(&magic)?;
        loop {
            let limit = parser.line_limit()?;
            for _ in 0..parser.line_budget(limit) {
                // A plain Read offers no way to return excess bytes to the caller.
                let mut byte = [0];
                input.read_exact(&mut byte)?;
                parser.bytes.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            if let Some(header) = parser.line_complete(limit)? {
                return Ok(header);
            }
        }
    }

    pub(crate) fn read_buffered<R: BufRead>(
        mut input: R,
        limits: HeaderLimits,
    ) -> Result<Self, DecryptError> {
        let mut parser = HeaderParser::new(limits)?;
        let mut magic = [0; AGE_MAGIC.len()];
        input.read_exact(&mut magic)?;
        parser.set_magic(&magic)?;
        loop {
            let limit = parser.line_limit()?;
            (&mut input)
                .take(parser.line_budget(limit) as u64)
                .read_until(b'\n', &mut parser.bytes)?;
            if let Some(header) = parser.line_complete(limit)? {
                return Ok(header);
            }
        }
    }

    #[cfg(feature = "async")]
    pub(crate) async fn read_async<R: AsyncRead + Unpin>(
        mut input: R,
        limits: HeaderLimits,
    ) -> Result<Self, DecryptError> {
        let mut parser = HeaderParser::new(limits)?;
        let mut magic = [0; AGE_MAGIC.len()];
        input.read_exact(&mut magic).await?;
        parser.set_magic(&magic)?;
        loop {
            let limit = parser.line_limit()?;
            for _ in 0..parser.line_budget(limit) {
                let mut byte = [0];
                input.read_exact(&mut byte).await?;
                parser.bytes.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            if let Some(header) = parser.line_complete(limit)? {
                return Ok(header);
            }
        }
    }

    #[cfg(feature = "async")]
    pub(crate) async fn read_async_buffered<R: AsyncBufRead + Unpin>(
        mut input: R,
        limits: HeaderLimits,
    ) -> Result<Self, DecryptError> {
        let mut parser = HeaderParser::new(limits)?;
        let mut magic = [0; AGE_MAGIC.len()];
        input.read_exact(&mut magic).await?;
        parser.set_magic(&magic)?;
        loop {
            let limit = parser.line_limit()?;
            (&mut input)
                .take(parser.line_budget(limit) as u64)
                .read_until(b'\n', &mut parser.bytes)
                .await?;
            if let Some(header) = parser.line_complete(limit)? {
                return Ok(header);
            }
        }
    }

    #[cfg(any(test, fuzzing))]
    fn write_canonical<W: Write>(&self, output: W) -> io::Result<()> {
        cookie_factory::r#gen(write::header(self), output)
            .map(|_| ())
            .map_err(header_write_error)
    }
}

fn header_write_error(e: cookie_factory::GenError) -> io::Error {
    match e {
        cookie_factory::GenError::IoError(e) => e,
        other => io::Error::other(format!("failed to write header: {other}")),
    }
}

#[cfg(any(test, fuzzing))]
pub(crate) fn check_header_round_trip(data: &[u8]) {
    let limits = HeaderLimits::default();
    if let Ok(original) = Header::read(data, limits) {
        let mut canonical = vec![];
        original
            .write_canonical(&mut canonical)
            .expect("can serialize header");
        // Canonicalization can add a terminating newline to every stanza with a legacy
        // body. The input was already bounded; allow for that known additional output.
        let mut canonical_limits = limits;
        canonical_limits.max_stanza_bytes += 1;
        canonical_limits.max_bytes += limits.max_stanzas;
        let mut input = canonical.as_slice();
        let round_trip =
            Header::read(&mut input, canonical_limits).expect("valid canonical header");
        assert!(input.is_empty());
        match (original, round_trip) {
            (Header::V1(a), Header::V1(b)) => {
                assert_eq!(a.recipients, b.recipients);
                assert_eq!(a.mac, b.mac);
            }
            (Header::Unknown(a), Header::Unknown(b)) => assert_eq!(a, b),
            _ => panic!("canonicalization changed the header version"),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Header {
    V1(HeaderV1),
    Unknown(String),
}

mod write {
    use age_core::format::write::age_stanza;
    use cookie_factory::{
        SerializeFn, WriteContext,
        combinator::{slice, string},
        multi::all,
        sequence::tuple,
    };
    use std::io::Write;

    use super::*;
    use crate::util::write::encoded_data;

    fn recipient_stanza<'a, W: 'a + Write>(r: &'a Stanza) -> impl SerializeFn<W> + 'a {
        move |w: WriteContext<W>| {
            let writer = age_stanza(&r.tag, &r.args, &r.body);
            writer(w)
        }
    }

    pub(super) fn header_v1_minus_mac<'a, W: 'a + Write>(
        recipients: &'a [Stanza],
    ) -> impl SerializeFn<W> + 'a {
        tuple((
            slice(AGE_MAGIC),
            slice(V1_MAGIC),
            string("\n"),
            all(recipients.iter().map(move |r| recipient_stanza(r))),
            slice(MAC_TAG),
        ))
    }

    pub(super) fn header_v1_mac<'a, W: 'a + Write>(mac: &'a [u8]) -> impl SerializeFn<W> + 'a {
        tuple((string(" "), encoded_data(mac), string("\n")))
    }

    #[cfg(any(test, fuzzing))]
    pub(super) fn header<'a, W: 'a + Write>(h: &'a Header) -> impl SerializeFn<W> + 'a {
        move |w: WriteContext<W>| match h {
            Header::V1(v1) => {
                tuple((header_v1_minus_mac(&v1.recipients), header_v1_mac(&v1.mac)))(w)
            }
            Header::Unknown(version) => tuple((slice(AGE_MAGIC), slice(version), string("\n")))(w),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Header, HeaderLimits};
    use crate::{DecryptError, Decryptor};

    const TEST_HEADER: &[u8] =
        b"age-encryption.org/v1\n-> demo\nAA\n--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";

    fn header_limit_cases() -> [(HeaderLimits, bool); 5] {
        let exact = HeaderLimits {
            max_bytes: TEST_HEADER.len(),
            max_line_bytes: 48,
            max_stanza_bytes: b"-> demo\nAA\n".len(),
            max_stanzas: 1,
        };
        [
            (exact, true),
            (
                HeaderLimits {
                    max_bytes: exact.max_bytes - 1,
                    ..exact
                },
                false,
            ),
            (
                HeaderLimits {
                    max_line_bytes: exact.max_line_bytes - 1,
                    ..exact
                },
                false,
            ),
            (
                HeaderLimits {
                    max_stanza_bytes: exact.max_stanza_bytes - 1,
                    ..exact
                },
                false,
            ),
            (
                HeaderLimits {
                    max_stanzas: 0,
                    ..exact
                },
                false,
            ),
        ]
    }

    #[test]
    fn sync_header_limits_and_payload_boundary() {
        let mut data = TEST_HEADER.to_vec();
        data.extend(b"payload bytes");
        for (limits, expected_ok) in header_limit_cases() {
            let mut plain = data.as_slice();
            let mut buffered = data.as_slice();
            for result in [
                Header::read(&mut plain, limits),
                Header::read_buffered(&mut buffered, limits),
            ] {
                if expected_ok {
                    assert!(matches!(result, Ok(Header::V1(_))));
                } else {
                    assert!(matches!(result, Err(DecryptError::HeaderLimitExceeded)));
                }
            }
            if expected_ok {
                assert_eq!(plain, b"payload bytes");
                assert_eq!(buffered, plain);
            }
        }
    }

    #[cfg(feature = "async")]
    #[futures_test::test]
    async fn async_header_limits_and_payload_boundary() {
        use futures::io::{AsyncReadExt, Cursor};

        let mut data = TEST_HEADER.to_vec();
        data.extend(b"payload bytes");
        for (limits, expected_ok) in header_limit_cases() {
            let mut plain = Cursor::new(data.as_slice());
            let mut buffered = Cursor::new(data.as_slice());
            for result in [
                Header::read_async(&mut plain, limits).await,
                Header::read_async_buffered(&mut buffered, limits).await,
            ] {
                if expected_ok {
                    assert!(matches!(result, Ok(Header::V1(_))));
                } else {
                    assert!(matches!(result, Err(DecryptError::HeaderLimitExceeded)));
                }
            }
            if expected_ok {
                let mut tail = [0; b"payload bytes".len()];
                plain.read_exact(&mut tail).await.unwrap();
                assert_eq!(&tail, b"payload bytes");
                buffered.read_exact(&mut tail).await.unwrap();
                assert_eq!(&tail, b"payload bytes");
            }
        }
    }

    #[test]
    fn version_diagnostics() {
        let bad_v1 = b"age-encryption.org/v1\n-> demo\nAA\n--- invalid-mac\n";
        assert!(matches!(
            Decryptor::new(&bad_v1[..]),
            Err(DecryptError::InvalidHeader)
        ));
        assert!(matches!(
            Decryptor::new_buffered(&bad_v1[..]),
            Err(DecryptError::InvalidHeader)
        ));
        let v2 = b"age-encryption.org/v2\nanything";
        assert!(matches!(
            Decryptor::new(&v2[..]),
            Err(DecryptError::UnknownFormat)
        ));
        assert!(matches!(
            Decryptor::new_buffered(&v2[..]),
            Err(DecryptError::UnknownFormat)
        ));
    }

    #[test]
    fn legacy_mac_authenticates_original_bytes() {
        use super::{HmacKey, HmacWriter, write};
        use age_core::secrecy::SecretBox;
        use std::io::Write;

        let key = || HmacKey(SecretBox::new(Box::new([4; 32])));
        let mut data = b"age-encryption.org/v1\n-> demo\n---".to_vec();
        let mut mac = HmacWriter::new(key());
        mac.write_all(&data).unwrap();
        let tag = mac.finalize().into_bytes();
        cookie_factory::r#gen(write::header_v1_mac(tag.as_ref()), &mut data).unwrap();

        let original = Header::read(&data[..], HeaderLimits::default()).unwrap();
        let mut canonical = vec![];
        original.write_canonical(&mut canonical).unwrap();
        let Header::V1(original) = original else {
            panic!("wrong version")
        };
        assert!(original.verify_mac(key()).is_ok());
        let Header::V1(canonical) = Header::read(&canonical[..], HeaderLimits::default()).unwrap()
        else {
            panic!("wrong version");
        };
        assert!(canonical.verify_mac(key()).is_err());
    }

    #[test]
    fn parse_header() {
        let test_header = "age-encryption.org/v1
-> X25519 CJM36AHmTbdHSuOQL+NESqyVQE75f2e610iRdLPEN20
C3ZAeY64NXS4QFrksLm3EGz+uPRyI0eQsWw7LWbbYig
-> X25519 ytazqsbmUnPwVWMVx0c1X9iUtGdY4yAB08UQTY2hNCI
N3pgrXkbIn/RrVt0T0G3sQr1wGWuclqKxTSWHSqGdkc
-> scrypt bBjlhJVYZeE4aqUdmtRHfw 15
ZV/AhotwSGqaPCU43cepl4WYUouAa17a3xpu4G2yi5k
-> ssh-rsa mhir0Q
xD7o4VEOu1t7KZQ1gDgq2FPzBEeSRqbnqvQEXdLRYy143BxR6oFxsUUJCRB0ErXA
mgmZq7tIm5ZyY89OmqZztOgG2tEB1TZvX3Q8oXESBuFjBBQkKaMLkaqh5GjcGRrZ
e5MmTXRdEyNPRl8qpystNZR1q2rEDUHSEJInVLW8OtvQRG8P303VpjnOUU53FSBw
yXxDtzxKxeloceFubn/HWGcR0mHU+1e9l39myQEUZjIoqFIELXvh9o6RUgYzaAI+
m/uPLMQdlIkiOOdbsrE6tFesRLZNHAYspeRKI9MJ++Xg9i7rutU34ZM+1BL6KgZf
J9FSm+GFHiVWpr1MfYCo/w
-> ssh-ed25519 BjH7FA RO+wV4kbbl4NtSmp56lQcfRdRp3dEFpdQmWkaoiw6lY
51eEu5Oo2JYAG7OU4oamH03FDRP18/GnzeCrY7Z+sa8
-> some-empty-body-recipient BjH7FA 37 mhir0Q

-> some-full-body-recipient BjH7FA 37 mhir0Q
xD7o4VEOu1t7KZQ1gDgq2FPzBEeSRqbnqvQEXdLRYy143BxR6oFxsUUJCRB0ErXA

-> some-other-recipient mhir0Q BjH7FA 37
m/uPLMQdlIkiOOdbsrE6tFesRLZNHAYspeRKI9MJ++Xg9i7rutU34ZM+1BL6KgZf
J9FSm+GFHiVWpr1MfYCo/w
--- fgMiVLJHMlg9fW7CVG/hPS5EAU4Zeg19LyCP7SoH5nA
";
        let h = Header::read(test_header.as_bytes(), super::HeaderLimits::default()).unwrap();
        let mut data = vec![];
        h.write_canonical(&mut data).unwrap();
        assert_eq!(std::str::from_utf8(&data), Ok(test_header));
    }

    #[test]
    fn parse_legacy_header() {
        let test_header = "age-encryption.org/v1
-> X25519 CJM36AHmTbdHSuOQL+NESqyVQE75f2e610iRdLPEN20
C3ZAeY64NXS4QFrksLm3EGz+uPRyI0eQsWw7LWbbYig
-> some-empty-body-recipient BjH7FA 37 mhir0Q

-> some-full-body-recipient BjH7FA 37 mhir0Q
xD7o4VEOu1t7KZQ1gDgq2FPzBEeSRqbnqvQEXdLRYy143BxR6oFxsUUJCRB0ErXA

-> some-other-recipient mhir0Q BjH7FA 37
m/uPLMQdlIkiOOdbsrE6tFesRLZNHAYspeRKI9MJ++Xg9i7rutU34ZM+1BL6KgZf
J9FSm+GFHiVWpr1MfYCo/w
--- fgMiVLJHMlg9fW7CVG/hPS5EAU4Zeg19LyCP7SoH5nA
";
        let test_legacy_header = "age-encryption.org/v1
-> X25519 CJM36AHmTbdHSuOQL+NESqyVQE75f2e610iRdLPEN20
C3ZAeY64NXS4QFrksLm3EGz+uPRyI0eQsWw7LWbbYig
-> some-empty-body-recipient BjH7FA 37 mhir0Q
-> some-full-body-recipient BjH7FA 37 mhir0Q
xD7o4VEOu1t7KZQ1gDgq2FPzBEeSRqbnqvQEXdLRYy143BxR6oFxsUUJCRB0ErXA
-> some-other-recipient mhir0Q BjH7FA 37
m/uPLMQdlIkiOOdbsrE6tFesRLZNHAYspeRKI9MJ++Xg9i7rutU34ZM+1BL6KgZf
J9FSm+GFHiVWpr1MfYCo/w
--- fgMiVLJHMlg9fW7CVG/hPS5EAU4Zeg19LyCP7SoH5nA
";
        let h = Header::read(test_header.as_bytes(), super::HeaderLimits::default()).unwrap();
        let legacy = Header::read(
            test_legacy_header.as_bytes(),
            super::HeaderLimits::default(),
        )
        .unwrap();
        let (Header::V1(h), Header::V1(legacy)) = (h, legacy) else {
            unreachable!();
        };
        assert_ne!(h.encoded_bytes, legacy.encoded_bytes);
        assert_eq!(h.recipients, legacy.recipients);
        assert_eq!(h.mac, legacy.mac);
        super::check_header_round_trip(test_legacy_header.as_bytes());
    }
}
