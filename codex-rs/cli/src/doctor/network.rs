//! Checking that the certificate files named in the environment are readable.

mod provider;
mod websocket;

use std::env;
use std::path::PathBuf;

use super::CheckStatus;
use super::DoctorCheck;
use super::read_probe_file;
pub(super) use provider::provider_reachability_check;
pub(super) use websocket::CONNECT_TIMEOUT_LABEL;
pub(super) use websocket::HANDSHAKE_RESULT_LABEL;
pub(super) use websocket::websocket_reachability_check;

pub(super) fn network_check() -> DoctorCheck {
    let mut details = Vec::new();

    let mut status = CheckStatus::Ok;
    let mut summary = "network-related environment looks readable".to_string();
    for name in ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE"] {
        if let Some(raw) = env::var_os(name) {
            let path = PathBuf::from(raw);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if let Err(err) = read_probe_file(&path) {
                        status = CheckStatus::Warning;
                        summary = "custom CA env var points at an unreadable file".to_string();
                        details.push(format!("{name}: {} ({err})", path.display()));
                    } else {
                        details.push(format!("{name}: readable file {}", path.display()));
                    }
                }
                Ok(_) => {
                    status = CheckStatus::Warning;
                    summary = "custom CA env var does not point at a file".to_string();
                    details.push(format!("{name}: not a file {}", path.display()));
                }
                Err(err) => {
                    status = CheckStatus::Warning;
                    summary = "custom CA env var points at an unreadable path".to_string();
                    details.push(format!("{name}: {} ({err})", path.display()));
                }
            }
        }
    }

    details.push("outbound routing: system proxy settings (not proxy environment variables)".to_string());
    DoctorCheck::new("network.env", "network", status, summary).details(details)
}
