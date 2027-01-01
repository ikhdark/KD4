//! Content-keyed reqwest certificates and rustls configurations, including native roots.

use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use codex_utils_rustls_provider::ensure_rustls_crypto_provider;
use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls::crypto::CryptoProvider;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use sha2::Digest;
use sha2::Sha256;
use tracing::warn;

use super::BuildCustomCaTransportError;
use super::CaBundlePem;
use super::ConfiguredCaBundle;
use super::SSL_CERT_FILE_ENV;
use super::platform_fallback::server_verifier;

static NATIVE_ROOT_STORE: LazyLock<RootCertStore> = LazyLock::new(load_native_root_store);

fn load_native_root_store() -> RootCertStore {
    let rustls_native_certs::CertificateResult { certs, errors, .. } =
        rustls_native_certs::load_native_certs();
    native_root_store_from_certs(certs, errors.len())
}

fn load_native_root_store_from_pem(pem: &[u8]) -> RootCertStore {
    // Match the native file loader's reader, error recovery, and ordering.
    let mut certs = Vec::new();
    let mut error_count = 0;
    for result in CertificateDer::pem_reader_iter(pem) {
        match result {
            Ok(cert) => certs.push(cert),
            Err(_) => error_count += 1,
        }
    }
    certs.sort_unstable_by(|a, b| a.cmp(b));
    certs.dedup();
    native_root_store_from_certs(certs, error_count)
}

fn native_root_store_from_certs(
    certs: Vec<CertificateDer<'static>>,
    error_count: usize,
) -> RootCertStore {
    let mut root_store = RootCertStore::empty();
    if error_count != 0 {
        warn!(
            target: super::TRACE_TARGET,
            native_root_error_count = error_count,
            "encountered errors while loading native root certificates"
        );
    }
    let _ = root_store.add_parsable_certificates(certs);
    root_store
}

static RUSTLS_CLIENT_CONFIGS: LazyLock<Mutex<HashMap<CaBundleCacheKey, Arc<ClientConfig>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static REQWEST_CA_CERTIFICATES: LazyLock<
    Mutex<HashMap<CaBundleCacheKey, Arc<Vec<reqwest::Certificate>>>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CaBundleCacheKey {
    source_env: Option<&'static str>,
    path: Option<PathBuf>,
    pem_sha256: Option<[u8; 32]>,
    native_roots: NativeRootsCacheKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NativeRootsCacheKey {
    Platform,
    // The configured PEM digest also identifies the native input.
    ConfiguredBundle,
    LoadedRoots([u8; 32]),
}

impl CaBundleCacheKey {
    fn new(bundle: Option<&ConfiguredCaBundle>, pem_data: Option<&[u8]>) -> Self {
        Self {
            source_env: bundle.map(|bundle| bundle.source_env),
            path: bundle.map(|bundle| bundle.path.clone()),
            pem_sha256: pem_data.map(|pem_data| Sha256::digest(pem_data).into()),
            native_roots: NativeRootsCacheKey::Platform,
        }
    }
}

fn native_root_store() -> Cow<'static, RootCertStore> {
    // The native loader replaces OS roots with these mutable sources. Never put their
    // contents into the permanent platform snapshot; include the resulting roots in cache identity.
    if env::var_os(SSL_CERT_FILE_ENV).is_some() || env::var_os("SSL_CERT_DIR").is_some() {
        Cow::Owned(load_native_root_store())
    } else {
        Cow::Borrowed(&NATIVE_ROOT_STORE)
    }
}

pub(super) fn cached_rustls_client_config(
    bundle: Option<&ConfiguredCaBundle>,
) -> Result<Arc<ClientConfig>, BuildCustomCaTransportError> {
    let pem_data = bundle.map(ConfiguredCaBundle::read_pem_data).transpose()?;
    // With a single native file that is also the configured bundle, use one read
    // for both roles. The contents are still read on every call to observe rotation.
    let shared_native_pem = pem_data.as_deref().filter(|_| {
        bundle.is_some_and(|bundle| {
            env::var_os(SSL_CERT_FILE_ENV).as_deref() == Some(bundle.path.as_os_str())
                && env::var_os("SSL_CERT_DIR").is_none()
        })
    });
    let roots = shared_native_pem.is_none().then(native_root_store);
    let mut key = CaBundleCacheKey::new(bundle, pem_data.as_deref());
    if shared_native_pem.is_some() {
        key.native_roots = NativeRootsCacheKey::ConfiguredBundle;
    } else if let Some(Cow::Owned(roots)) = &roots {
        let mut hasher = Sha256::new();
        for root in &roots.roots {
            hasher.update([u8::from(root.name_constraints.is_some())]);
            for field in [
                root.subject.as_ref(),
                root.subject_public_key_info.as_ref(),
                root.name_constraints
                    .as_ref()
                    .map_or(&[][..], |value| value.as_ref()),
            ] {
                hasher.update(field.len().to_le_bytes());
                hasher.update(field);
            }
        }
        key.native_roots = NativeRootsCacheKey::LoadedRoots(hasher.finalize().into());
    }
    if let Some(config) = RUSTLS_CLIENT_CONFIGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return Ok(config);
    }

    // Parsing, configuration construction, and diagnostics must not block cache hits.
    let pem = pem_data.as_deref().map(CaBundlePem::new);
    let roots = match (roots, pem.as_ref()) {
        (Some(roots), _) => roots,
        (None, Some(pem)) => Cow::Owned(load_native_root_store_from_pem(&pem.contents)),
        (None, None) => unreachable!("a shared native bundle requires configured PEM data"),
    };
    // Roots from the SSL_CERT_* variables replace the Windows store, so Windows must not widen them.
    let trust = match key.native_roots {
        NativeRootsCacheKey::Platform => NativeTrust::WindowsStore,
        NativeRootsCacheKey::ConfiguredBundle | NativeRootsCacheKey::LoadedRoots(_) => {
            NativeTrust::Exclusive
        }
    };
    let config = build_rustls_client_config_from_pem_data(bundle, pem.as_ref(), &roots, trust)?;
    let mut configs = RUSTLS_CLIENT_CONFIGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = configs.get(&key) {
        return Ok(existing.clone());
    }
    configs.retain(|cached_key, _| cached_key.source_env != key.source_env);
    configs.insert(key, config.clone());
    Ok(config)
}

pub(super) fn cached_reqwest_certificates(
    bundle: &ConfiguredCaBundle,
) -> Result<Arc<Vec<reqwest::Certificate>>, BuildCustomCaTransportError> {
    let pem_data = bundle.read_pem_data()?;
    let key = CaBundleCacheKey::new(Some(bundle), Some(&pem_data));
    if let Some(certificates) = REQWEST_CA_CERTIFICATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return Ok(certificates);
    }

    // A cold or invalid bundle must not block hits for an existing bundle
    // while parsing, converting certificates or emitting diagnostic events.
    let certificates = bundle
        .load_certificates_from_pem_data(&CaBundlePem::new(&pem_data))?
        .into_iter()
        .enumerate()
        .map(|(idx, cert)| {
            reqwest::Certificate::from_der(cert.as_ref()).map_err(|source| {
                warn!(
                    target: super::TRACE_TARGET,
                    source_env = bundle.source_env,
                    ca_path = %bundle.path.display(),
                    certificate_index = idx + 1,
                    error = %source,
                    "failed to register CA certificate"
                );
                BuildCustomCaTransportError::RegisterCertificate {
                    source_env: bundle.source_env,
                    path: bundle.path.clone(),
                    certificate_index: idx + 1,
                    source,
                }
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let certificates = Arc::new(certificates);
    let mut cached = REQWEST_CA_CERTIFICATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = cached.get(&key) {
        return Ok(existing.clone());
    }
    cached.retain(|cached_key, _| cached_key.source_env != key.source_env);
    cached.insert(key, certificates.clone());
    Ok(certificates)
}

#[derive(Clone, Copy)]
enum NativeTrust {
    WindowsStore,
    Exclusive,
}

fn rustls_client_config(
    roots: RootCertStore,
    extra_roots: Vec<CertificateDer<'static>>,
    trust: NativeTrust,
) -> Result<Arc<ClientConfig>, BuildCustomCaTransportError> {
    ensure_rustls_crypto_provider();
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(BuildCustomCaTransportError::BuildRustlsConfig)?;
    let builder = match trust {
        NativeTrust::WindowsStore => builder.dangerous().with_custom_certificate_verifier(
            server_verifier(roots, extra_roots, provider)
                .map_err(BuildCustomCaTransportError::BuildRustlsConfig)?,
        ),
        NativeTrust::Exclusive => builder.with_root_certificates(roots),
    };
    Ok(Arc::new(builder.with_no_client_auth()))
}

fn build_rustls_client_config_from_pem_data(
    bundle: Option<&ConfiguredCaBundle>,
    pem_data: Option<&CaBundlePem<'_>>,
    roots: &RootCertStore,
    trust: NativeTrust,
) -> Result<Arc<ClientConfig>, BuildCustomCaTransportError> {
    let Some(bundle) = bundle else {
        return rustls_client_config(roots.clone(), Vec::new(), trust);
    };
    let Some(pem_data) = pem_data else {
        return Err(BuildCustomCaTransportError::InvalidCaFile {
            source_env: bundle.source_env,
            path: bundle.path.clone(),
            detail: "configured CA bundle PEM data was not loaded".to_string(),
        });
    };

    // Start from the platform roots so websocket callers keep the same baseline trust behavior
    // they would get from tungstenite's default rustls connector, then layer in the Codex custom
    // CA bundle on top when configured.
    let mut root_store = roots.clone();

    let certificates = bundle.load_certificates_from_pem_data(pem_data)?;
    for (idx, cert) in certificates.iter().cloned().enumerate() {
        if let Err(source) = root_store.add(cert) {
            warn!(
                target: super::TRACE_TARGET,
                source_env = bundle.source_env,
                ca_path = %bundle.path.display(),
                certificate_index = idx + 1,
                error = %source,
                "failed to register CA certificate in rustls root store"
            );
            return Err(BuildCustomCaTransportError::RegisterRustlsCertificate {
                source_env: bundle.source_env,
                path: bundle.path.clone(),
                certificate_index: idx + 1,
                source,
            });
        }
    }

    rustls_client_config(root_store, certificates, trust)
}
