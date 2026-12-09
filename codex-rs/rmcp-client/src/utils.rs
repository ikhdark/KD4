use anyhow::Result;
use codex_config::types::McpServerEnvVar;
#[cfg(windows)]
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

fn merge_windows_env_layers(
    inherited: HashMap<OsString, OsString>,
    explicit: HashMap<OsString, OsString>,
) -> HashMap<OsString, OsString> {
    #[cfg(windows)]
    let key_for = WindowsEnvironmentKey::new;
    #[cfg(not(windows))]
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

pub(crate) const DEFAULT_ENV_VARS: &[&str] =
    codex_protocol::shell_environment::WINDOWS_CORE_ENV_VARS;

