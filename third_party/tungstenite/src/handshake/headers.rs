// KD4: production-only 4fffad30 vendor; test/doc examples omitted, handshake log redacted.
//! HTTP Request and response header handling.

use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use httparse::Status;

use super::machine::TryParse;
use crate::{
    error::{ProtocolError, Result},
    extensions::headers::is_token,
};

pub(crate) fn invalid_header(name: HeaderName) -> ProtocolError {
    ProtocolError::InvalidHeader(name.into())
}

pub(crate) fn singleton<'a>(
    headers: &'a HeaderMap,
    name: HeaderName,
) -> Result<Option<&'a HeaderValue>> {
    let all = headers.get_all(&name);
    let mut values = all.iter();
    let value = values.next();
    if values.next().is_some() {
        return Err(invalid_header(name).into());
    }
    Ok(value)
}

pub(crate) fn trim_ows(value: &[u8]) -> &[u8] {
    let is_ows = |b| matches!(b, b' ' | b'\t');
    let start = value.iter().position(|&b| !is_ows(b)).unwrap_or(value.len());
    let end = value.iter().rposition(|&b| !is_ows(b)).map_or(start, |i| i + 1);
    &value[start..end]
}

pub(crate) fn contains_list_item(headers: &HeaderMap, name: HeaderName, item: &str) -> bool {
    let versioned = name == header::UPGRADE;
    let mut found = false;
    for field in headers.get_all(name) {
        for value in field.as_bytes().split(|&b| b == b',').map(trim_ows) {
            if value.is_empty() {
                continue;
            }
            if !is_token(value) {
                let mut parts = value.splitn(2, |&b| b == b'/');
                let protocol = parts.next().expect("non-empty list member");
                if !(versioned && is_token(protocol) && parts.next().is_some_and(is_token)) {
                    return false;
                }
            }
            found |= value.eq_ignore_ascii_case(item.as_bytes());
        }
    }
    found
}

pub(crate) fn validate_host(headers: &HeaderMap) -> Result<()> {
    let valid = singleton(headers, header::HOST)?
        .and_then(|value| std::str::from_utf8(trim_ows(value.as_bytes())).ok())
        .is_some_and(valid_host);
    if !valid {
        return Err(invalid_header(header::HOST).into());
    }
    Ok(())
}

fn valid_host(authority: &str) -> bool {
    // RFC 9110 Host = uri-host [ ":" port ]; userinfo isn't allowed.
    let (host_valid, suffix) = if let Some(literal) = authority.strip_prefix('[') {
        let Some((literal, suffix)) = literal.split_once(']') else {
            return false;
        };
        let valid = match literal.as_bytes().first() {
            Some(b'v' | b'V') => literal[1..].split_once('.').is_some_and(|(version, addr)| {
                !version.is_empty()
                    && version.bytes().all(|b| b.is_ascii_hexdigit())
                    && !addr.is_empty()
                    && addr.bytes().all(|b| reg_name_char(b) || b == b':')
            }),
            _ => match literal.split_once("%25") {
                Some((addr, zone)) => {
                    addr.parse::<std::net::Ipv6Addr>().is_ok()
                        && !zone.is_empty()
                        && valid_encoded_name(zone, unreserved)
                }
                None => literal.parse::<std::net::Ipv6Addr>().is_ok(),
            },
        };
        (valid, suffix)
    } else {
        let (host, suffix) = authority.find(':').map_or((authority, ""), |i| authority.split_at(i));
        (!host.is_empty() && valid_encoded_name(host, reg_name_char), suffix)
    };
    host_valid
        && (suffix.is_empty()
            || suffix
                .strip_prefix(':')
                .is_some_and(|port| port.bytes().all(|b| b.is_ascii_digit())))
}

fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}

fn reg_name_char(b: u8) -> bool {
    unreserved(b) || b"!$&'()*+,;=".contains(&b)
}

fn valid_encoded_name(name: &str, allowed: fn(u8) -> bool) -> bool {
    let mut bytes = name.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            if !(0..2).all(|_| bytes.next().is_some_and(|digit| digit.is_ascii_hexdigit())) {
                return false;
            }
        } else if !allowed(b) {
            return false;
        }
    }
    true
}

pub(crate) fn websocket_key(headers: &HeaderMap) -> Result<Option<&str>> {
    let Some(value) = singleton(headers, header::SEC_WEBSOCKET_KEY)? else {
        return Ok(None);
    };
    let value = trim_ows(value.as_bytes());
    // decode_mut needs room for the unpadded upper bound for 24 base64 bytes.
    let mut decoded = [0; 18];
    if value.len() == 24 && data_encoding::BASE64.decode_mut(value, &mut decoded).ok() == Some(16) {
        // Successful base64 decoding guarantees ASCII.
        Ok(Some(std::str::from_utf8(value).expect("base64 input is ASCII")))
    } else {
        Err(invalid_header(header::SEC_WEBSOCKET_KEY).into())
    }
}

/// Limit for the number of header lines.
pub const MAX_HEADERS: usize = 124;

/// Trait to convert raw objects into HTTP parseables.
pub(crate) trait FromHttparse<T>: Sized {
    /// Convert raw object into parsed HTTP headers.
    fn from_httparse(raw: T) -> Result<Self>;
}

impl<'b: 'h, 'h> FromHttparse<&'b [httparse::Header<'h>]> for HeaderMap {
    fn from_httparse(raw: &'b [httparse::Header<'h>]) -> Result<Self> {
        let mut headers = HeaderMap::new();
        for h in raw {
            headers.append(
                HeaderName::from_bytes(h.name.as_bytes())?,
                HeaderValue::from_bytes(h.value)?,
            );
        }

        Ok(headers)
    }
}
impl TryParse for HeaderMap {
    fn try_parse(buf: &[u8]) -> Result<Option<(usize, Self)>> {
        let mut hbuffer = [httparse::EMPTY_HEADER; MAX_HEADERS];
        Ok(match httparse::parse_headers(buf, &mut hbuffer)? {
            Status::Partial => None,
            Status::Complete((size, hdr)) => Some((size, HeaderMap::from_httparse(hdr)?)),
        })
    }
}

