use anyhow::Result;
use anyhow::anyhow;
use codex_config::types::McpServerEnvVar;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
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
    Ok(merge_env_layers(
        inherited,
        extra_env,
        /*fold_ascii_case*/ cfg!(windows),
    ))
}

pub(crate) fn local_env_keys_equal(left: &OsStr, right: &OsStr) -> bool {
    if cfg!(windows) {
        env_keys_equal_ignore_ascii_case(left, right)
    } else {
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
    // Connected remote executors are validated as Windows before a start.
    // Fold for that target, not for the orchestrator host; the wire format
    // has one overlay, so preserve explicit-over-forwarded precedence here.
    merge_env_layers(forwarded, extra_env, /*fold_ascii_case*/ true)
}

fn merge_env_layers(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    extra_env: Option<HashMap<OsString, OsString>>,
    fold_ascii_case: bool,
) -> HashMap<OsString, OsString> {
    let mut env: HashMap<OsString, OsString> = inherited.into_iter().collect();
    let explicit = extra_env.unwrap_or_default();
    if !fold_ascii_case {
        env.extend(explicit);
        return env;
    }

    // Normalize each case-insensitive layer before applying the next, preserving
    // explicit-over-inherited precedence even when their spellings differ.
    let inherited = std::mem::take(&mut env);
    for layer in [inherited, explicit] {
        let mut entries = layer.into_iter().collect::<Vec<_>>();
        entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for (key, value) in entries {
            env.retain(|existing, _| !env_keys_equal_ignore_ascii_case(existing, &key));
            env.insert(key, value);
        }
    }
    env
}

fn env_keys_equal_ignore_ascii_case(left: &OsStr, right: &OsStr) -> bool {
    left.as_encoded_bytes()
        .eq_ignore_ascii_case(right.as_encoded_bytes())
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

