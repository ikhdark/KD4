//! Owns the originator identity from which the user agent is formatted.

use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;

use codex_terminal_detection::user_agent;
use http::HeaderValue;

/// Set this to add a suffix to the User-Agent string.
/// App-server initialization sets the first client's suffix together with its originator.
///
/// It is not ideal that we're using a global singleton for this.
/// This is primarily designed to differentiate MCP clients from each other.
/// Because there can only be one MCP server per process, it should be safe for this to be a global static.
/// However, future users of this should use this with caution as a result.
/// In addition, we want to be confident that this value is used for ALL clients and doing that requires a
/// lot of wiring and it's easy to miss code paths by doing so.
/// See https://github.com/openai/codex/pull/3388/files for an example of what that would look like.
/// Finally, we want to make sure this is set for ALL mcp clients without needing to know a special env var
/// or having to set data that they already specified in the mcp initialize request somewhere else.
///
/// A space is automatically added between the suffix and the rest of the User-Agent string.
/// The full user agent string is returned from the mcp initialize response.
/// Parenthesis will be added by Codex. This should only specify what goes inside of the parenthesis.
pub static USER_AGENT_SUFFIX: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

pub const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";

pub const CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR: &str = "CODEX_INTERNAL_ORIGINATOR_OVERRIDE";

#[derive(Debug, Clone)]
pub struct Originator {
    pub value: String,
    pub header_value: HeaderValue,
}

// The suffix remains directly mutable by public callers. An initializer that sets both
// values holds the suffix mutex until the originator has been published. Readers of the
// pair snapshot the originator under that same mutex.
static ORIGINATOR: OnceLock<Originator> = OnceLock::new();

static FALLBACK_ORIGINATOR: LazyLock<Originator> = LazyLock::new(|| Originator {
    value: DEFAULT_ORIGINATOR.to_string(),
    header_value: HeaderValue::from_static(DEFAULT_ORIGINATOR),
});

static PLATFORM_USER_AGENT: LazyLock<String> = LazyLock::new(|| {
    let os_info = os_info::get();
    format!(
        "{} {}; {}",
        os_info.os_type(),
        os_info.version(),
        os_info.architecture().unwrap_or("unknown")
    )
});

#[derive(Debug)]
pub enum SetOriginatorError {
    InvalidHeaderValue,
    AlreadyInitialized,
}

fn originator_from_value(value: String) -> Originator {
    match HeaderValue::from_str(&value) {
        Ok(header_value) => Originator {
            value,
            header_value,
        },
        Err(e) => {
            tracing::error!(target: super::LOG_TARGET, "Unable to turn originator override {value} into header value: {e}");
            FALLBACK_ORIGINATOR.clone()
        }
    }
}

pub fn set_default_originator(value: String) -> Result<(), SetOriginatorError> {
    set_default_client_identity(value, /*user_agent_suffix*/ None)
}

/// Set the first app-server client's identity. An environment-owned originator never
/// inherits a suffix from the initializing client.
pub fn set_default_originator_with_user_agent_suffix(
    value: String,
    user_agent_suffix: String,
) -> Result<(), SetOriginatorError> {
    set_default_client_identity(value, Some(user_agent_suffix))
}

fn set_default_client_identity(
    value: String,
    user_agent_suffix: Option<String>,
) -> Result<(), SetOriginatorError> {
    if HeaderValue::from_str(&value).is_err() {
        return Err(SetOriginatorError::InvalidHeaderValue);
    }
    let override_value = std::env::var_os(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR);
    let user_agent_suffix = user_agent_suffix.filter(|_| override_value.is_none());
    let originator = originator_from_value(
        override_value
            .and_then(|value| value.into_string().ok())
            .unwrap_or(value),
    );

    if let Some(user_agent_suffix) = user_agent_suffix
        && let Ok(mut suffix) = USER_AGENT_SUFFIX.lock()
    {
        let mut published = false;
        ORIGINATOR.get_or_init(|| {
            *suffix = Some(user_agent_suffix);
            published = true;
            originator
        });
        return if published {
            Ok(())
        } else {
            Err(SetOriginatorError::AlreadyInitialized)
        };
    }

    ORIGINATOR
        .set(originator)
        .map_err(|_| SetOriginatorError::AlreadyInitialized)
}

pub fn originator() -> Originator {
    current_originator().clone()
}

fn current_originator() -> &'static Originator {
    if let Some(originator) = ORIGINATOR.get() {
        return originator;
    }

    if let Ok(value) = std::env::var(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR) {
        let originator = originator_from_value(value);
        return ORIGINATOR.get_or_init(|| originator);
    }

    &FALLBACK_ORIGINATOR
}

pub(super) fn client_identity_snapshot() -> (&'static Originator, Option<String>) {
    // Resolve the environment (including any diagnostics) outside the suffix lock.
    let initial_originator = current_originator();
    if let Ok(suffix) = USER_AGENT_SUFFIX.lock() {
        // The first initializer could have published while we waited for the suffix lock.
        return (ORIGINATOR.get().unwrap_or(initial_originator), suffix.clone());
    }

    (initial_originator, None)
}

pub fn get_codex_user_agent() -> String {
    get_codex_user_agent_with_version(env!("CARGO_PKG_VERSION"))
}

/// Format a transport-specific version without changing the default client identity.
pub fn get_codex_user_agent_with_version(build_version: &str) -> String {
    let (originator, suffix) = client_identity_snapshot();
    format_user_agent(build_version, originator, suffix.as_deref())
}

pub(super) fn format_user_agent(build_version: &str, originator: &Originator, suffix: Option<&str>) -> String {
    let prefix = format!(
        "{}/{build_version} ({}) {}",
        originator.value.as_str(),
        platform_user_agent(),
        user_agent()
    );
    let suffix = suffix
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(String::new, |value| format!(" ({value})"));

    let candidate = format!("{prefix}{suffix}");
    sanitize_user_agent(candidate, &prefix, originator.value.as_str())
}

fn platform_user_agent() -> &'static str {
    PLATFORM_USER_AGENT.as_str()
}

/// Sanitize the user agent string.
///
/// Invalid characters are replaced with an underscore.
///
/// If the user agent fails to parse, it falls back to the base and then to the snapshot's originator.
fn sanitize_user_agent(candidate: String, fallback: &str, originator: &str) -> String {
    if HeaderValue::from_str(candidate.as_str()).is_ok() {
        return candidate;
    }

    let sanitized: String = candidate
        .chars()
        .map(|ch| if matches!(ch, ' '..='~') { ch } else { '_' })
        .collect();
    if !sanitized.is_empty() && HeaderValue::from_str(sanitized.as_str()).is_ok() {
        tracing::warn!(
            target: super::LOG_TARGET, "Sanitized Codex user agent because provided suffix contained invalid header characters"
        );
        sanitized
    } else if HeaderValue::from_str(fallback).is_ok() {
        tracing::warn!(
            target: super::LOG_TARGET, "Falling back to base Codex user agent because provided suffix could not be sanitized"
        );
        fallback.to_string()
    } else {
        tracing::warn!(
            target: super::LOG_TARGET, "Falling back to default Codex originator because base user agent string is invalid"
        );
        originator.to_string()
    }
}
