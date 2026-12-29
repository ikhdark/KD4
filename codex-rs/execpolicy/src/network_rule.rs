//! Owns checking the arguments of a `network_rule` declaration.

use std::net::Ipv6Addr;

use crate::error::Error;
use crate::error::Result;

const EMPTY_HOST: &str = "network_rule host cannot be empty";

pub(crate) fn check_network_rule_protocol(raw: &str) -> Result<()> {
    match raw {
        "http" | "https" | "https_connect" | "http-connect" | "socks5_tcp" | "socks5_udp" => Ok(()),
        other => Err(Error::InvalidRule(format!(
            "network_rule protocol must be one of http, https, socks5_tcp, socks5_udp (got {other})"
        ))),
    }
}

pub(crate) fn check_network_rule_host(raw: &str) -> Result<()> {
    let mut host = raw.trim();
    if host.is_empty() {
        return Err(Error::InvalidRule(
            EMPTY_HOST.to_string(),
        ));
    }
    if host.contains("://") || host.contains('/') || host.contains('?') || host.contains('#') {
        return Err(Error::InvalidRule(
            "network_rule host must be a hostname or IP literal (without scheme or path)"
                .to_string(),
        ));
    }

    let bracketed = host.starts_with('[');
    if let Some(stripped) = host.strip_prefix('[') {
        let Some((inside, rest)) = stripped.split_once(']') else {
            return Err(Error::InvalidRule(
                "network_rule host has an invalid bracketed IPv6 literal".to_string(),
            ));
        };
        let port_ok = rest.strip_prefix(':').is_some_and(|port| {
            port.parse::<u16>().is_ok() && port.bytes().all(|c| c.is_ascii_digit())
        });
        if !rest.is_empty() && !port_ok {
            return Err(Error::InvalidRule(format!(
                "network_rule host contains an unsupported suffix: {raw}"
            )));
        }
        host = inside;
    } else if let Some((candidate, port)) = host.rsplit_once(':')
        && !candidate.contains(':')
    {
        if candidate.is_empty()
            || port.parse::<u16>().is_err()
            || !port.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(Error::InvalidRule(
                "network_rule host has an invalid port".to_string(),
            ));
        }
        host = candidate;
    }

    let normalized = if bracketed || host.contains(':') {
        host
    } else {
        host.trim_end_matches('.')
    };
    if normalized.is_empty() {
        return Err(Error::InvalidRule(
            EMPTY_HOST.to_string(),
        ));
    }
    if normalized.contains('*') {
        return Err(Error::InvalidRule(
            "network_rule host must be a specific host; wildcards are not allowed".to_string(),
        ));
    }
    if normalized.chars().any(char::is_whitespace) {
        return Err(Error::InvalidRule(
            "network_rule host cannot contain whitespace".to_string(),
        ));
    }
    if normalized.contains(['[', ']', '@', '\\']) {
        return Err(Error::InvalidRule(
            "network_rule host contains invalid syntax".to_string(),
        ));
    }
    if bracketed || normalized.contains(':') {
        // Bracketed URI input may escape the delimiter. Canonical policy hosts
        // are unbracketed and use a raw delimiter, including numeric 25 scopes.
        let scoped = if bracketed {
            normalized
                .split_once("%25")
                .or_else(|| normalized.split_once('%'))
        } else {
            normalized.split_once('%')
        };
        let literal = match scoped {
            Some((literal, scope)) if !scope.is_empty() && !scope.contains('%') => literal,
            Some(_) => {
                return Err(Error::InvalidRule(
                    "network_rule host has an invalid IPv6 scope".to_string(),
                ));
            }
            None => normalized,
        };
        literal.parse::<Ipv6Addr>().map_err(|_| {
            Error::InvalidRule("network_rule host has an invalid IPv6 literal".to_string())
        })?;
    }

    Ok(())
}
