//! HTTP Request and response header handling.
use headers::Error;

mod sec_websocket_extensions;
#[allow(unused)]
pub(crate) use sec_websocket_extensions::{
    SecWebsocketExtensions, WebsocketExtensionParam, WebsocketProtocolExtension,
};

pub(crate) fn is_token(value: &[u8]) -> bool {
    !value.is_empty()
        && value.iter().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
}

fn trim_ows(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

fn split_quoted(value: &str, delimiter: char) -> impl Iterator<Item = &str> {
    let mut in_quotes = false;
    let mut escaped = false;
    value.split(move |c| {
        if escaped {
            escaped = false;
        } else if in_quotes && c == '\\' {
            escaped = true;
        } else if c == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && c == delimiter {
            return true;
        }
        false
    })
}

fn parse_parameter_value(value: &str) -> Result<String, Error> {
    if !value.starts_with('"') {
        return is_token(value.as_bytes()).then(|| value.to_owned()).ok_or_else(Error::invalid);
    }

    // RFC 6455 §9.1: the unescaped quoted string must itself be a token.
    let quoted =
        value.strip_prefix('"').and_then(|s| s.strip_suffix('"')).ok_or_else(Error::invalid)?;
    let mut decoded = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.bytes();
    while let Some(b) = bytes.next() {
        decoded.push(if b == b'\\' { bytes.next().ok_or_else(Error::invalid)? } else { b });
    }
    if !is_token(&decoded) {
        return Err(Error::invalid());
    }
    Ok(String::from_utf8(decoded).expect("token is ASCII"))
}
