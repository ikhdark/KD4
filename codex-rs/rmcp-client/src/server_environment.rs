use anyhow::Result;
use codex_config::types::McpServerEnvVar;
use codex_protocol::shell_environment::WindowsEnvironmentKey;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;

pub(crate) fn create_env_for_mcp_server(
    extra_env: Option<HashMap<OsString, OsString>>,
    env_vars: &[McpServerEnvVar],
) -> Result<HashMap<OsString, OsString>> {
    for var in env_vars {
        var.validate_source()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    }
    let additional_env_vars = env_vars.iter().map(McpServerEnvVar::name);
    let inherited = DEFAULT_ENV_VARS
        .iter()
        .copied()
        .chain(additional_env_vars)
        .filter_map(|var| env::var_os(var).map(|value| (OsString::from(var), value)));
    Ok(merge_env_layers(
        inherited.collect(),
        extra_env.unwrap_or_default(),
    ))
}

pub(crate) fn local_env_keys_equal(left: &OsStr, right: &OsStr) -> bool {
    WindowsEnvironmentKey::new(left) == WindowsEnvironmentKey::new(right)
}

fn merge_env_layers(
    inherited: HashMap<OsString, OsString>,
    explicit: HashMap<OsString, OsString>,
) -> HashMap<OsString, OsString> {
    let mut winners = index_env_layer(inherited);
    winners.extend(index_env_layer(explicit));
    winners.into_values().collect()
}

fn index_env_layer(
    layer: HashMap<OsString, OsString>,
) -> BTreeMap<WindowsEnvironmentKey, (OsString, OsString)> {
    use std::collections::btree_map::Entry;

    let mut indexed: BTreeMap<_, (OsString, OsString)> = BTreeMap::new();
    for (key, value) in layer {
        match indexed.entry(WindowsEnvironmentKey::new(&key)) {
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

pub(crate) const DEFAULT_ENV_VARS: &[&str] =
    codex_protocol::shell_environment::WINDOWS_CORE_ENV_VARS;

