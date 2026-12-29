//! Owns the handshake messages.

use serde::Deserialize;
use serde::Serialize;

use super::super::ProtocolVersion;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ClientHello {
    pub version: ProtocolVersion,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HostHello {
    pub version: ProtocolVersion,
}

/// Explains why the handshake was rejected before any session opened.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all_fields = "camelCase")]
pub enum HandshakeRejectReason {
    #[serde(rename = "versionMismatch")]
    VersionMismatch { host_version: ProtocolVersion },
    #[serde(rename = "invalidHello")]
    InvalidHello { message: String },
}
