//! Asks Windows about issuers missing from the loaded root snapshot.
//!
//! Windows fetches trusted roots on demand, so its store can lack a root that it would accept.
//! Reqwest clients verify through Windows and get that behavior already.

use std::sync::Arc;
use std::sync::OnceLock;

use rustls::CertificateError;
use rustls::DigitallySignedStruct;
use rustls::Error;
use rustls::RootCertStore;
use rustls::SignatureScheme;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::client::danger::ServerCertVerified;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::CryptoProvider;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::ServerName;
use rustls_pki_types::UnixTime;
use rustls_platform_verifier::Verifier;

/// Trusts `roots`, then whatever Windows trusts together with `extra_roots`.
///
/// Only for roots that came from the Windows store. Roots that replace the store are exclusive.
pub(super) fn server_verifier(
    roots: RootCertStore,
    extra_roots: Vec<CertificateDer<'static>>,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, Error> {
    // The webpki verifier rejects an empty store when it is built.
    if roots.is_empty() {
        return Ok(Arc::new(platform_verifier(extra_roots, provider)?));
    }
    let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|error| Error::General(error.to_string()))?;
    Ok(Arc::new(PlatformFallbackVerifier {
        webpki,
        extra_roots,
        provider,
        platform: OnceLock::new(),
    }))
}

fn platform_verifier(
    extra_roots: Vec<CertificateDer<'static>>,
    provider: Arc<CryptoProvider>,
) -> Result<Verifier, Error> {
    if extra_roots.is_empty() {
        Verifier::new(provider)
    } else {
        Verifier::new_with_extra_roots(extra_roots, provider)
    }
}

#[derive(Debug)]
struct PlatformFallbackVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    extra_roots: Vec<CertificateDer<'static>>,
    provider: Arc<CryptoProvider>,
    // Built on first need, so handshakes that the snapshot can settle never pay for it.
    platform: OnceLock<Result<Verifier, Error>>,
}

impl ServerCertVerifier for PlatformFallbackVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let unknown_issuer = match self.webpki.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Err(error @ Error::InvalidCertificate(CertificateError::UnknownIssuer)) => error,
            result => return result,
        };
        // The issuer is checked before the name, so the platform verifier must run the full check.
        let Ok(platform) = self
            .platform
            .get_or_init(|| platform_verifier(self.extra_roots.clone(), self.provider.clone()))
        else {
            return Err(unknown_issuer);
        };
        platform
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|error| match error {
                Error::InvalidCertificate(_) => error,
                // Windows could not check. Callers must still see a permanent certificate failure.
                _ => unknown_issuer,
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}
