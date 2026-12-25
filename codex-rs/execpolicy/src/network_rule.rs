//! Owns rules about network hosts.

use std::net::IpAddr;
use std::net::Ipv6Addr;

use crate::decision::Decision;
use crate::error::Error;
use crate::error::Result;

const EMPTY_HOST: &str = "network_rule host cannot be empty";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkRuleProtocol {
    Http,
    Https,
    Socks5Tcp,
    Socks5Udp,
}

impl NetworkRuleProtocol {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "http" => Ok(Self::Http),
            "https" | "https_connect" | "http-connect" => Ok(Self::Https),
            "socks5_tcp" => Ok(Self::Socks5Tcp),
            "socks5_udp" => Ok(Self::Socks5Udp),
            other => Err(Error::InvalidRule(format!(
                "network_rule protocol must be one of http, https, socks5_tcp, socks5_udp (got {other})"
            ))),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkRule {
    pub host: String,
    pub protocol: NetworkRuleProtocol,
    pub decision: Decision,
    pub justification: Option<String>,
}

pub(crate) fn normalize_network_rule_host(raw: &str) -> Result<String> {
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
        let (literal, scope) = match scoped {
            Some((literal, scope)) if !scope.is_empty() && !scope.contains('%') => {
                (literal, Some(scope))
            }
            Some(_) => {
                return Err(Error::InvalidRule(
                    "network_rule host has an invalid IPv6 scope".to_string(),
                ));
            }
            None => (normalized, None),
        };
        let ip = literal.parse::<Ipv6Addr>().map_err(|_| {
            Error::InvalidRule("network_rule host has an invalid IPv6 literal".to_string())
        })?;
        return Ok(match scope {
            Some(scope) => format!("{ip}%{scope}"),
            None => ip.to_string(),
        });
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }

    Ok(normalized.to_ascii_lowercase())
}
