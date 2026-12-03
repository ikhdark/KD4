use anyhow::Result;
use anyhow::anyhow;
use codex_config::types::McpServerEnvVar;
#[cfg(windows)]
use codex_protocol::shell_environment::WindowsEnvironmentKey;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;

pub(crate) fn create_env_for_mcp_server(
    extra_env: Option<HashMap<OsString, OsString>>,
    env_vars: &[McpServerEnvVar],
) -> Result<HashMap<OsString, OsString>> {
    let additional_env_vars = local_stdio_env_var_names(env_vars)?;
    let inherited = DEFAULT_ENV_VARS
        .iter()
        .copied()
        .chain(additional_env_vars)
        .filter_map(|var| env::var_os(var).map(|value| (OsString::from(var), value)));
    let mut inherited = inherited.collect::<HashMap<_, _>>();
    let explicit = extra_env.unwrap_or_default();
    if cfg!(windows) {
        return Ok(merge_windows_env_layers(inherited, explicit));
    }
    inherited.extend(explicit);
    Ok(inherited)
}

pub(crate) fn local_env_keys_equal(left: &OsStr, right: &OsStr) -> bool {
    #[cfg(windows)]
    {
        WindowsEnvironmentKey::new(left) == WindowsEnvironmentKey::new(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub(crate) fn create_env_overlay_for_remote_mcp_server(
    extra_env: Option<HashMap<OsString, OsString>>,
    env_vars: &[McpServerEnvVar],
) -> HashMap<OsString, OsString> {
    // Remote stdio should inherit PATH/HOME/etc. from the executor side, not
    // from the orchestrator process. Only forward variables explicitly named
    // by the MCP config plus literal env overrides from that config.
    let forwarded = env_vars
        .iter()
        .filter(|var| !var.is_remote_source())
        .filter_map(|var| env::var_os(var.name()).map(|value| (OsString::from(var.name()), value)));
    // Connected remote executors are validated as Windows before a start. The
    // wire format has one overlay, so decide precedence before serialization.
    merge_windows_env_layers(forwarded.collect(), extra_env.unwrap_or_default())
}

fn merge_windows_env_layers(
    inherited: HashMap<OsString, OsString>,
    explicit: HashMap<OsString, OsString>,
) -> HashMap<OsString, OsString> {
    #[cfg(windows)]
    let key_for = WindowsEnvironmentKey::new;
    #[cfg(not(windows))]
    // Keep the existing ASCII overlay semantics when Windows key comparison
    // is unavailable on the orchestrator.
    let key_for = |name: &OsStr| name.as_encoded_bytes().to_ascii_lowercase();

    let mut winners = index_env_layer(inherited, &key_for);
    winners.extend(index_env_layer(explicit, key_for));
    winners.into_values().collect()
}

fn index_env_layer<K: Ord>(
    layer: HashMap<OsString, OsString>,
    key_for: impl Fn(&OsStr) -> K,
) -> BTreeMap<K, (OsString, OsString)> {
    use std::collections::btree_map::Entry;

    let mut indexed: BTreeMap<K, (OsString, OsString)> = BTreeMap::new();
    for (key, value) in layer {
        match indexed.entry(key_for(&key)) {
            // Match the original deterministic same-layer tie break: the
            // lexicographically last spelling wins, regardless of iteration order.
            Entry::Occupied(mut entry) if key > entry.get().0 => {
                entry.insert((key, value));
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(entry) => {
                entry.insert((key, value));
            }
        }
    }
    indexed
}

pub(crate) fn remote_mcp_env_var_names(env_vars: &[McpServerEnvVar]) -> Result<Vec<String>> {
    env_vars
        .iter()
        .filter(|var| var.is_remote_source())
        .map(|var| {
            let name = var.name();
            if name.is_empty() || name.chars().any(|ch| matches!(ch, '*' | '?' | '=' | '\0')) {
                return Err(anyhow!("remote MCP environment variable name {name:?} must be a literal nonempty name without *, ?, =, or NUL"));
            }
            Ok(name.to_string())
        })
        .collect()
}

fn local_stdio_env_var_names(env_vars: &[McpServerEnvVar]) -> Result<impl Iterator<Item = &str>> {
    if let Some(remote_var) = env_vars.iter().find(|var| var.is_remote_source()) {
        return Err(anyhow!(
            "env_vars entry `{}` uses source `remote`, which requires remote MCP stdio",
            remote_var.name()
        ));
    }
    Ok(env_vars.iter().map(McpServerEnvVar::name))
}

pub(crate) fn build_default_headers(
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
) -> Result<HeaderMap> {
    let static_headers = normalize_header_layer(http_headers, "http_headers")?;
    let env_headers = normalize_header_layer(env_http_headers, "env_http_headers")?;
    let mut headers = HeaderMap::new();

    for (name, value) in static_headers {
        let mut value = HeaderValue::from_str(&value).map_err(|error| {
            anyhow!("invalid value for HTTP header `{name}` in http_headers: {error}")
        })?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }

    // Environment bindings are optional when missing or blank. A present
    // malformed value is a local error, not a reason to silently change auth.
    for (name, env_var) in env_headers {
        if env_var.is_empty() || env_var.contains(['=', '\0']) {
            return Err(anyhow!(
                "invalid environment variable name {env_var:?} for HTTP header `{name}` in env_http_headers"
            ));
        }
        let value = match env::var(&env_var) {
            Ok(value) if !value.trim().is_empty() => value,
            Ok(_) | Err(env::VarError::NotPresent) => continue,
            Err(env::VarError::NotUnicode(_)) => {
                return Err(anyhow!(
                    "environment variable {env_var:?} for HTTP header `{name}` is not valid Unicode"
                ));
            }
        };
        let mut value = HeaderValue::from_str(&value).map_err(|error| {
            anyhow!(
                "invalid value from environment variable {env_var:?} for HTTP header `{name}`: {error}"
            )
        })?;
        value.set_sensitive(true);
        // Environment-derived fields intentionally replace equal static names.
        headers.insert(name, value);
    }

    Ok(headers)
}

fn normalize_header_layer(
    headers: Option<HashMap<String, String>>,
    layer: &str,
) -> Result<Vec<(HeaderName, String)>> {
    let mut entries: Vec<_> = headers.unwrap_or_default().into_iter().collect();
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut seen = HashSet::with_capacity(entries.len());
    entries
        .into_iter()
        .map(|(name, value)| {
            let normalized = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| anyhow!("invalid HTTP header name {name:?} in {layer}: {error}"))?;
            if !seen.insert(normalized.clone()) {
                return Err(anyhow!("duplicate HTTP header name `{normalized}` in {layer}"));
            }
            Ok((normalized, value))
        })
        .collect()
}

pub(crate) const DEFAULT_ENV_VARS: &[&str] =
    codex_protocol::shell_environment::WINDOWS_CORE_ENV_VARS;

