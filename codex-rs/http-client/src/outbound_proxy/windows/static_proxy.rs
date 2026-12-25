//! Owns interpreting the static Windows proxy setting with its bypass list.

use super::super::RequestOrigin;
use super::super::RouteFailureClass;
use super::super::SystemProxyDecision;
use super::super::native_proxy_decision;

pub(super) fn proxy_bypass_matches_origin(proxy_bypass: &str, origin: &RequestOrigin) -> bool {
    proxy_bypass
        .split(|ch: char| ch == ';' || ch == ',' || ch.is_whitespace())
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            if entry.eq_ignore_ascii_case("<local>") {
                return !origin.host.trim_end_matches('.').contains(['.', ':']);
            }

            // ProxyOverride literals match a single host. Only an explicit
            // wildcard may match additional names; NO_PROXY suffix and CIDR
            // semantics do not apply to static Windows exceptions.
            let entry = entry
                .strip_prefix("http://")
                .or_else(|| entry.strip_prefix("https://"))
                .unwrap_or(entry);
            let (pattern, port) = if let Some(bracketed) = entry.strip_prefix('[') {
                let Some((host, suffix)) = bracketed.split_once(']') else {
                    return false;
                };
                if suffix.is_empty() {
                    (host, None)
                } else if let Some(port) =
                    suffix.strip_prefix(':').and_then(|p| p.parse::<u16>().ok())
                {
                    (host, Some(port))
                } else {
                    return false;
                }
            } else if let Some((host, port)) =
                entry.rsplit_once(':').filter(|(host, _)| !host.contains(':'))
            {
                let Ok(port) = port.parse::<u16>() else {
                    return false;
                };
                (host, Some(port))
            } else {
                (entry, None)
            };
            if port.is_some_and(|port| port != origin.port) {
                return false;
            }
            let host = origin.host.trim_end_matches('.');
            let pattern = pattern.trim_end_matches('.');
            if pattern.contains('*') {
                wildcard_host_match(&pattern.to_ascii_lowercase(), host)
            } else if let (Ok(expected), Ok(actual)) =
                (pattern.parse::<std::net::IpAddr>(), host.parse::<std::net::IpAddr>())
            {
                expected == actual
            } else {
                pattern.eq_ignore_ascii_case(host)
            }
        })
}

fn wildcard_host_match(pattern: &str, host: &str) -> bool {
    let mut remaining = host;
    let mut first = true;
    let mut parts = pattern.split('*').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        if first && !pattern.starts_with('*') {
            let Some(stripped) = remaining.strip_prefix(part) else {
                return false;
            };
            remaining = stripped;
        } else if parts.peek().is_none() {
            return remaining.ends_with(part);
        } else {
            let Some(index) = remaining.find(part) else {
                return false;
            };
            remaining = &remaining[index + part.len()..];
        }
        first = false;
    }
    pattern.ends_with('*') || remaining.is_empty()
}

pub(super) fn parse_static_proxy_list(input: &str, target_scheme: &str) -> SystemProxyDecision {
    // A scheme-specific mapping takes precedence over an unqualified entry.
    // A nonempty proxy setting that supplies no route for this scheme is inconclusive.
    let mut default = None;
    for token in input.split(|ch: char| ch == ';' || ch.is_whitespace())
        .filter(|token| !token.is_empty())
    {
        if let Some((scheme, authority)) = token.split_once('=') {
            if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "ftp" | "socks") {
                return SystemProxyDecision::Unavailable { failure: RouteFailureClass::InvalidProxyConfig };
            }
            if scheme.eq_ignore_ascii_case(target_scheme) {
                return static_proxy_decision(authority);
            }
        } else {
            default.get_or_insert(token);
        }
    }
    match default {
        Some(authority) => static_proxy_decision(authority),
        None => SystemProxyDecision::Unavailable { failure: RouteFailureClass::InvalidProxyConfig },
    }
}

fn static_proxy_decision(authority: &str) -> SystemProxyDecision {
    let url = if authority.contains("://") {
        authority.to_owned()
    } else {
        format!("http://{authority}")
    };
    native_proxy_decision(url)
}
