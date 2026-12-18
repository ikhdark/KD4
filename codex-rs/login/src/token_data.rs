use base64::Engine;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::auth::PlanType;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as JsonValue;
use thiserror::Error;

#[derive(Deserialize, Serialize, Clone, PartialEq, Default)]
pub struct TokenData {
    /// Flat info parsed from the JWT in auth.json.
    #[serde(
        deserialize_with = "deserialize_id_token",
        serialize_with = "serialize_id_token"
    )]
    pub id_token: IdTokenInfo,

    /// This is a JWT.
    pub access_token: String,

    pub refresh_token: String,

    pub account_id: Option<String>,
}

/// Validates token presence without treating an expired access token as absent.
/// Only externally managed ChatGPT auth may omit the refresh token.
pub(crate) fn validate_chatgpt_tokens(
    access_token: &str,
    required_refresh_token: Option<&str>,
) -> std::io::Result<()> {
    if access_token.is_empty() || !access_token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ChatGPT credentials are missing a usable access token",
        ));
    }
    if required_refresh_token.is_some_and(|token| token.trim().is_empty()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Managed ChatGPT credentials are missing a refresh token",
        ));
    }
    Ok(())
}

impl std::fmt::Debug for TokenData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenData")
            .field("id_token", &self.id_token)
            .field("has_account_id", &self.account_id.is_some())
            .finish_non_exhaustive()
    }
}

/// Flat subset of useful claims in id_token from auth.json.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IdTokenInfo {
    pub email: Option<String>,
    /// The ChatGPT subscription plan type
    /// (e.g., "free", "plus", "pro", "business", "enterprise", "edu").
    /// (Note: values may vary by backend.)
    pub chatgpt_plan_type: Option<PlanType>,
    /// ChatGPT user identifier associated with the token, if present.
    pub chatgpt_user_id: Option<String>,
    /// Organization/workspace identifier associated with the token, if present.
    pub chatgpt_account_id: Option<String>,
    /// Whether the selected ChatGPT workspace must route through the FedRAMP edge.
    pub chatgpt_account_is_fedramp: bool,
    pub raw_jwt: String,
}

impl std::fmt::Debug for IdTokenInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdTokenInfo")
            .field("is_fedramp", &self.chatgpt_account_is_fedramp)
            .field("has_account_id", &self.chatgpt_account_id.is_some())
            .finish_non_exhaustive()
    }
}

impl IdTokenInfo {
    pub fn get_chatgpt_plan_type(&self) -> Option<String> {
        self.chatgpt_plan_type.as_ref().map(|t| match t {
            PlanType::Known(plan) => plan.display_name().to_string(),
            PlanType::Unknown(s) => s.clone(),
        })
    }

    pub fn get_chatgpt_plan_type_raw(&self) -> Option<String> {
        self.chatgpt_plan_type.as_ref().map(|t| match t {
            PlanType::Known(plan) => plan.raw_value().to_string(),
            PlanType::Unknown(s) => s.clone(),
        })
    }

    pub fn is_workspace_account(&self) -> bool {
        matches!(
            self.chatgpt_plan_type,
            Some(PlanType::Known(plan)) if plan.is_workspace_account()
        )
    }

    pub fn is_fedramp_account(&self) -> bool {
        self.chatgpt_account_is_fedramp
    }
}

#[derive(Deserialize)]
struct IdClaims {
    #[serde(default)]
    email: Option<String>,
    #[serde(rename = "https://api.openai.com/profile", default)]
    profile: Option<ProfileClaims>,
    #[serde(rename = "https://api.openai.com/auth", default)]
    auth: Option<AuthClaims>,
}

#[derive(Deserialize)]
struct ProfileClaims {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
struct AuthClaims {
    #[serde(default)]
    chatgpt_plan_type: Option<PlanType>,
    #[serde(default)]
    chatgpt_user_id: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    chatgpt_account_id: Option<String>,
    #[serde(default)]
    chatgpt_account_is_fedramp: bool,
}

#[derive(Deserialize)]
struct StandardJwtClaims {
    #[serde(default, deserialize_with = "deserialize_numeric_date")]
    exp: Option<serde_json::Number>,
}

fn deserialize_numeric_date<'de, D>(deserializer: D) -> Result<Option<serde_json::Number>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Number::deserialize(deserializer).map(Some)
}

#[derive(Debug, Error)]
pub enum IdTokenInfoError {
    #[error("invalid ID token format")]
    InvalidFormat,
    #[error("JWT expiration is outside the supported timestamp range")]
    ExpirationOutOfRange,
    #[error("JWT expiration has subnanosecond precision")]
    ExpirationPrecision,
    #[error(transparent)]
    Base64(#[from] base64::DecodeError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub(crate) fn decode_jwt_payload<T: DeserializeOwned>(jwt: &str) -> Result<T, IdTokenInfoError> {
    // Parse the compact JWS shape; this is not signature verification.
    let mut parts = jwt.split('.');
    let payload_b64 = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(p), Some(s), None) if !h.is_empty() && !p.is_empty() && !s.is_empty() => p,
        _ => return Err(IdTokenInfoError::InvalidFormat),
    };

    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64)?;
    let claims = serde_json::from_slice(&payload_bytes)?;
    Ok(claims)
}

pub(crate) fn jwt_auth_claims(jwt: &str) -> serde_json::Map<String, serde_json::Value> {
    match decode_jwt_payload::<serde_json::Map<String, JsonValue>>(jwt) {
        Ok(mut claims) => {
            if let Some(JsonValue::Object(auth)) = claims.remove("https://api.openai.com/auth") {
                return auth;
            }
            eprintln!("JWT payload missing expected 'https://api.openai.com/auth' object");
        }
        Err(error) => eprintln!("Failed to decode JWT claims: {error}"),
    }
    serde_json::Map::new()
}

pub(crate) fn access_token_expiration(
    token: &str,
) -> Result<Option<DateTime<Utc>>, IdTokenInfoError> {
    // Opaque legacy tokens have no JWT claims; reject malformed compact tokens.
    if !token.contains('.') {
        return Ok(None);
    }
    parse_jwt_expiration(token)
}

pub fn parse_jwt_expiration(jwt: &str) -> Result<Option<DateTime<Utc>>, IdTokenInfoError> {
    let claims: StandardJwtClaims = decode_jwt_payload(jwt)?;
    claims.exp.as_ref().map(parse_numeric_date).transpose()
}

fn parse_numeric_date(exp: &serde_json::Number) -> Result<DateTime<Utc>, IdTokenInfoError> {
    use IdTokenInfoError::ExpirationOutOfRange;
    use IdTokenInfoError::ExpirationPrecision;

    if let Some(seconds) = exp.as_i64() {
        return DateTime::from_timestamp(seconds, 0).ok_or(ExpirationOutOfRange);
    }

    // serde_json's arbitrary_precision keeps the original decimal; converting through
    // f64 would round present-day fractional timestamps before we saw their digits.
    let decimal = exp.to_string();
    let negative = decimal.starts_with('-');
    let unsigned = decimal.strip_prefix('-').unwrap_or(&decimal);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let whole_digits = mantissa.find('.').unwrap_or(mantissa.len());
    let digits: Vec<u8> = mantissa.bytes().filter(|byte| *byte != b'.').collect();
    let Some(first) = digits.iter().position(|digit| *digit != b'0') else {
        return DateTime::from_timestamp(0, 0).ok_or(ExpirationOutOfRange);
    };
    let exponent: i64 = exponent.parse().map_err(|_| {
        if exponent.starts_with('-') {
            ExpirationPrecision
        } else {
            ExpirationOutOfRange
        }
    })?;
    let point = (whole_digits as i64 - first as i64).saturating_add(exponent);
    if point > 19 {
        return Err(ExpirationOutOfRange);
    }
    if point < -8 {
        return Err(ExpirationPrecision);
    }
    let digits = &digits[first..];
    let digit = |index: i64| {
        usize::try_from(index)
            .ok()
            .and_then(|index| digits.get(index))
            .map_or(0, |byte| byte - b'0')
    };
    let mut seconds = 0_i64;
    for index in 0..point {
        seconds = seconds
            .checked_mul(10)
            .and_then(|seconds| seconds.checked_add(i64::from(digit(index))))
            .ok_or(ExpirationOutOfRange)?;
    }
    let mut nanos = 0_u32;
    for index in point..point + 9 {
        nanos = nanos * 10 + u32::from(digit(index));
    }
    if digits.get((point + 9) as usize..).is_some_and(|tail| tail.iter().any(|d| *d != b'0')) {
        return Err(ExpirationPrecision);
    }
    if negative {
        seconds = -seconds;
        if nanos != 0 {
            seconds -= 1;
            nanos = 1_000_000_000 - nanos;
        }
    }
    DateTime::from_timestamp(seconds, nanos).ok_or(ExpirationOutOfRange)
}

pub fn parse_chatgpt_jwt_claims(jwt: &str) -> Result<IdTokenInfo, IdTokenInfoError> {
    let claims: IdClaims = decode_jwt_payload(jwt)?;
    let email = claims
        .email
        .or_else(|| claims.profile.and_then(|profile| profile.email));

    match claims.auth {
        Some(auth) => Ok(IdTokenInfo {
            email,
            raw_jwt: jwt.to_string(),
            chatgpt_plan_type: auth.chatgpt_plan_type,
            chatgpt_user_id: auth.chatgpt_user_id.or(auth.user_id),
            chatgpt_account_id: auth.chatgpt_account_id,
            chatgpt_account_is_fedramp: auth.chatgpt_account_is_fedramp,
        }),
        None => Ok(IdTokenInfo {
            email,
            raw_jwt: jwt.to_string(),
            chatgpt_plan_type: None,
            chatgpt_user_id: None,
            chatgpt_account_id: None,
            chatgpt_account_is_fedramp: false,
        }),
    }
}

fn deserialize_id_token<'de, D>(deserializer: D) -> Result<IdTokenInfo, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    parse_chatgpt_jwt_claims(&s).map_err(serde::de::Error::custom)
}

fn serialize_id_token<S>(id_token: &IdTokenInfo, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&id_token.raw_jwt)
}

