//! Owns normalizing PEM bundles into certificate sections.

use std::borrow::Cow;
use std::path::Path;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::pem::SectionKind;
use rustls_pki_types::pem;
use tracing::info;

const TRUSTED_CERTIFICATE_BEGIN: &str = "-----BEGIN TRUSTED CERTIFICATE-----";

type PemSection = (SectionKind, Vec<u8>);

/// Filter CRLs before either PEM decoder sees their payload.
pub(super) struct CaBundlePem<'a> {
    pub(super) contents: Cow<'a, [u8]>,
    pub(super) ignored_crls: bool,
}

impl<'a> CaBundlePem<'a> {
    pub(super) fn new(pem: &'a [u8]) -> Self {
        let mut filtered = Vec::new();
        let mut retained_from = 0;
        let mut offset = 0;
        let mut in_crl = false;
        let mut ignored_crls = false;
        for line in pem.split_inclusive(|byte| matches!(*byte, b'\n' | b'\r')) {
            let line_end = offset + line.len();
            if line.starts_with(b"-----BEGIN ") {
                // A new block ends even an unterminated CRL.
                if in_crl {
                    retained_from = offset;
                }
                in_crl = line.trim_ascii_end() == b"-----BEGIN X509 CRL-----";
                if in_crl {
                    filtered.extend_from_slice(&pem[retained_from..offset]);
                    // Preserve a section boundary without asking the PEM parser
                    // to decode anything. This must not join two fragments of a certificate.
                    filtered.extend_from_slice(
                        b"-----BEGIN OMITTED CRL-----\n-----END OMITTED CRL-----\n",
                    );
                    ignored_crls = true;
                }
            }
            if in_crl {
                retained_from = line_end;
                if line.starts_with(b"-----END X509 CRL-----") {
                    in_crl = false;
                }
            }
            offset = line_end;
        }
        let contents = if ignored_crls {
            filtered.extend_from_slice(&pem[retained_from..]);
            Cow::Owned(filtered)
        } else {
            Cow::Borrowed(pem)
        };
        Self {
            contents,
            ignored_crls,
        }
    }
}

/// PEM blocks retain their original label so auxiliary data is trimmed only for trusted certs.
pub(super) struct NormalizedPem {
    blocks: Vec<(bool, String)>,
}

impl NormalizedPem {
    pub(super) fn from_pem_data(source_env: &'static str, path: &Path, pem_data: &[u8]) -> Self {
        let pem = String::from_utf8_lossy(pem_data);
        let mut blocks = Vec::new();
        let mut contents = String::new();
        let mut trusted = false;
        for line in pem.lines() {
            if line.starts_with("-----BEGIN ") {
                if !contents.is_empty() {
                    blocks.push((trusted, std::mem::take(&mut contents)));
                }
                trusted = line.trim_end() == TRUSTED_CERTIFICATE_BEGIN;
            }
            let line = if trusted {
                match line.trim_end() {
                    TRUSTED_CERTIFICATE_BEGIN => "-----BEGIN CERTIFICATE-----",
                    "-----END TRUSTED CERTIFICATE-----" => "-----END CERTIFICATE-----",
                    _ => line,
                }
            } else {
                line
            };
            contents.push_str(line);
            contents.push('\n');
        }
        if !contents.is_empty() {
            blocks.push((trusted, contents));
        }
        if blocks.iter().any(|(trusted, _)| *trusted) {
            info!(target: super::TRACE_TARGET, source_env, ca_path = %path.display(),
                "normalizing OpenSSL TRUSTED CERTIFICATE labels in custom CA bundle");
        }
        Self { blocks }
    }

    pub(super) fn sections(
        &self,
    ) -> impl Iterator<Item = Result<(SectionKind, Vec<u8>, bool), pem::Error>> + '_ {
        self.blocks.iter().flat_map(|(trusted, contents)| {
            PemSection::pem_slice_iter(contents.as_bytes())
                .map(move |section| section.map(|(kind, der)| (kind, der, *trusted)))
        })
    }
}
