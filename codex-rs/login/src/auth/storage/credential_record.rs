//! Owns the stored credential record with its redacted parsing.

use std::collections::HashMap;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::auth::AuthMode;
use serde::Deserialize;
use serde::Serialize;

use crate::token_data::TokenData;

/// Expected structure for $CODEX_HOME/auth.json.
#[derive(Deserialize, Serialize, Clone, PartialEq)]
pub struct AuthDotJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_context: Option<OAuthContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for AuthDotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthDotJson")
            .field("auth_mode", &self.auth_mode)
            .field("has_oauth_context", &self.oauth_context.is_some())
            .field("last_refresh", &self.last_refresh)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

/// The issuer and client of a sign-in that did not use the default ones. A
/// record without this belongs to the default issuer and client.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct OAuthContext {
    pub issuer: String,
    pub client_id: String,
}

impl OAuthContext {
    pub fn endpoint(&self, path: &str) -> std::io::Result<String> {
        let issuer = url::Url::parse(&self.issuer).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid stored OAuth issuer",
            )
        })?;
        if !matches!(issuer.scheme(), "https" | "http")
            || issuer.host_str().is_none()
            || !issuer.username().is_empty()
            || issuer.password().is_some()
            || issuer.query().is_some()
            || issuer.fragment().is_some()
            || self.client_id.trim().is_empty()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid stored OAuth context",
            ));
        }
        Ok(format!("{}{path}", self.issuer.trim_end_matches('/')))
    }
}

pub(super) fn credential_json_error(error: &serde_json::Error) -> std::io::Error {
    // Parser messages and their source chains can contain rejected credentials.
    // Retain only the category and location, never the original error payload.
    let kind = error.io_error_kind().unwrap_or(if error.is_eof() {
        std::io::ErrorKind::UnexpectedEof
    } else {
        std::io::ErrorKind::InvalidData
    });
    std::io::Error::new(
        kind,
        format!(
            "unsupported or malformed auth.json (the file was left unchanged; run `codex login` to replace it): invalid credential JSON ({:?} at line {} column {})",
            error.classify(),
            error.line(),
            error.column(),
        ),
    )
}

pub(super) fn decode_auth_json(contents: &str) -> serde_json::Result<AuthDotJson> {
    #[derive(Deserialize)]
    struct CredentialRecord {
        #[serde(flatten)]
        auth: AuthDotJson,
        // An absent key can be written as null. Allow that for names not known
        // here, but reject unknown credential data without naming the field.
        #[serde(flatten)]
        _empty_extensions: HashMap<String, ()>,
    }

    serde_json::from_str::<CredentialRecord>(contents).map(|record| record.auth)
}
