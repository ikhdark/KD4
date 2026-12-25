//! Owns which remote-control backend addresses are allowed.

use std::io::ErrorKind;
use std::io;

use url::Host;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::transport::remote_control) struct RemoteControlTarget {
    pub(in crate::transport::remote_control) websocket_url: String,
    pub(in crate::transport::remote_control) enroll_url: String,
    pub(in crate::transport::remote_control) refresh_url: String,
    pub(in crate::transport::remote_control) pair_url: String,
    pub(in crate::transport::remote_control) pair_status_url: String,
}

fn is_allowed_remote_control_chatgpt_host(host: &Option<Host<&str>>) -> bool {
    let Some(Host::Domain(host)) = *host else {
        return false;
    };
    host == "chatgpt.com"
        || host == "chatgpt-staging.com"
        || host.ends_with(".chatgpt.com")
        || host.ends_with(".chatgpt-staging.com")
}

fn is_localhost(host: &Option<Host<&str>>) -> bool {
    match host {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn invalid_remote_control_url(err: &impl std::fmt::Display) -> String {
    format!("invalid remote control URL (details withheld): {err}")
}

pub(in crate::transport::remote_control) fn normalize_remote_control_url(
    remote_control_url: &str,
) -> io::Result<RemoteControlTarget> {
    let remote_control_url = normalize_remote_control_base_url(remote_control_url)?;
    let map_url_parse_error = |err: url::ParseError| -> io::Error {
        io::Error::new(
            ErrorKind::InvalidInput,
            invalid_remote_control_url(&err),
        )
    };

    let enroll_url = remote_control_url
        .join("wham/remote/control/server/enroll")
        .map_err(map_url_parse_error)?;
    let refresh_url = remote_control_url
        .join("wham/remote/control/server/refresh")
        .map_err(map_url_parse_error)?;
    let pair_url = remote_control_url
        .join("wham/remote/control/server/pair")
        .map_err(map_url_parse_error)?;
    let pair_status_url = remote_control_url
        .join("wham/remote/control/server/pair/status")
        .map_err(map_url_parse_error)?;
    let mut websocket_url = remote_control_url
        .join("wham/remote/control/server")
        .map_err(map_url_parse_error)?;
    websocket_url
        .set_scheme(if enroll_url.scheme() == "https" {
            "wss"
        } else {
            "ws"
        })
        .map_err(|()| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "invalid remote control WebSocket scheme",
            )
        })?;

    Ok(RemoteControlTarget {
        websocket_url: websocket_url.to_string(),
        enroll_url: enroll_url.to_string(),
        refresh_url: refresh_url.to_string(),
        pair_url: pair_url.to_string(),
        pair_status_url: pair_status_url.to_string(),
    })
}

pub(in crate::transport::remote_control) fn normalize_remote_control_base_url(remote_control_url: &str) -> io::Result<Url> {
    let map_url_parse_error = |err: url::ParseError| -> io::Error {
        io::Error::new(
            ErrorKind::InvalidInput,
            invalid_remote_control_url(&err),
        )
    };
    let map_scheme_error = |_: ()| -> io::Error {
        io::Error::new(
            ErrorKind::InvalidInput,
            "invalid remote control URL; expected HTTPS URL for chatgpt.com or chatgpt-staging.com, or HTTP/HTTPS URL for localhost",
        )
    };

    let mut remote_control_url = Url::parse(remote_control_url).map_err(map_url_parse_error)?;
    if !remote_control_url.path().ends_with('/') {
        let normalized_path = format!("{}/", remote_control_url.path());
        remote_control_url.set_path(&normalized_path);
    }

    let host = remote_control_url.host();
    match remote_control_url.scheme() {
        "https" if is_localhost(&host) || is_allowed_remote_control_chatgpt_host(&host) => {}
        "http" if is_localhost(&host) => {}
        _ => return Err(map_scheme_error(())),
    }

    Ok(remote_control_url)
}
