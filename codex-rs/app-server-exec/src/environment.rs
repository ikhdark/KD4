#[cfg(windows)]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsStr;
use codex_app_server_protocol_types::JSONRPCErrorError;
#[cfg(windows)]
use codex_protocol::shell_environment::WindowsEnvironmentKey;
#[cfg(windows)]
use codex_app_server_rpc::error_code::invalid_params;

#[cfg(windows)]
type EnvironmentOverrideMap = BTreeMap<WindowsEnvironmentKey, (String, Option<String>)>;
#[cfg(not(windows))]
type EnvironmentOverrideMap = HashMap<String, Option<String>>;

/// Shared name identity, validation and precedence for both exec endpoints.
pub(super) struct EnvironmentOverrides(EnvironmentOverrideMap);

impl EnvironmentOverrides {
    pub(super) fn new(
        overrides: HashMap<String, Option<String>>,
        method_name: &str,
    ) -> Result<Self, JSONRPCErrorError> {
        #[cfg(windows)]
        let overrides = index_environment_overrides(overrides, method_name)?;
        #[cfg(not(windows))]
        let _ = method_name;
        Ok(Self(overrides))
    }

    pub(super) fn replaces(&self, key: &OsStr) -> bool {
        if self.0.is_empty() {
            return false;
        }
        #[cfg(windows)]
        {
            self.0.contains_key(&WindowsEnvironmentKey::new(key))
        }
        #[cfg(not(windows))]
        {
            key.to_str().is_some_and(|name| self.0.contains_key(name))
        }
    }

    pub(super) fn insert_replacements(self, env: &mut HashMap<String, String>) {
        #[cfg(windows)]
        let overrides = self.0.into_values();
        #[cfg(not(windows))]
        let overrides = self.0;
        env.extend(
            overrides
                .into_iter()
                .filter_map(|(name, value)| value.map(|value| (name, value))),
        );
    }

    pub(super) fn apply(self, env: &mut HashMap<String, String>) {
        #[cfg(windows)]
        {
            // Remove all inherited spellings before inserting replacements;
            // one pass covers both deletions and replacements.
            if !self.0.is_empty() {
                env.retain(|name, _| !self.replaces(name.as_ref()));
                self.insert_replacements(env);
            }
        }
        #[cfg(not(windows))]
        for (name, value) in self.0 {
            match value {
                Some(value) => {
                    env.insert(name, value);
                }
                None => {
                    env.remove(&name);
                }
            }
        }
    }
}

#[cfg(windows)]
fn index_environment_overrides(
    overrides: HashMap<String, Option<String>>,
    method_name: &str,
) -> Result<EnvironmentOverrideMap, JSONRPCErrorError> {
    use std::collections::btree_map::Entry;

    // Keep the native name-length check ahead of the duplicate-name check.
    let encoded = overrides
        .into_iter()
        .map(|(name, value)| {
            let key = WindowsEnvironmentKey::new(name.as_ref());
            if key.utf16_len() > 32767 {
                return Err(invalid_params(format!(
                    "{method_name} environment name is too long"
                )));
            }
            Ok((key, (name, value)))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut indexed = BTreeMap::new();
    for (key, (name, value)) in encoded {
        match indexed.entry(key) {
            Entry::Occupied(_) => {
                return Err(invalid_params(format!(
                    "{method_name} env contains conflicting case-insensitive key {name:?}"
                )));
            }
            Entry::Vacant(entry) => {
                entry.insert((name, value));
            }
        }
    }
    Ok(indexed)
}
