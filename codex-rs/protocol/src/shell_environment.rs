use crate::config_types::EnvironmentVariablePattern;
use crate::config_types::ShellEnvironmentPolicy;
use crate::config_types::ShellEnvironmentPolicyInherit;
use std::collections::HashMap;
use std::ffi::OsString;

pub const CODEX_THREAD_ID_ENV_VAR: &str = "CODEX_THREAD_ID";
pub const EXEC_SERVER_AUTH_TOKEN_ENV_VAR: &str = "CODEX_EXEC_SERVER_AUTH_TOKEN";

/// Apply an explicit overlay after an earlier environment layer.
/// Windows names are ASCII case-insensitive. Within a layer, the
/// lexicographically last spelling wins; across layers, the overlay wins.
/// On other platforms, case-distinct names remain independent.
pub fn apply_env_overlay(env: &mut HashMap<String, String>, overlay: HashMap<String, String>) {
    #[cfg(windows)]
    {
        *env = WindowsEnvironment::from_layer(std::mem::take(env))
            .with_overlay(overlay)
            .into_map();
    }
    #[cfg(not(windows))]
    env.extend(overlay);
}

#[cfg(windows)]
struct WindowsEnvironment(HashMap<String, (String, String)>);

#[cfg(windows)]
impl WindowsEnvironment {
    fn from_layer(layer: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut indexed: HashMap<String, (String, String)> = HashMap::new();
        for (key, value) in layer {
            match indexed.entry(key.to_ascii_lowercase()) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if key >= entry.get().0 {
                        entry.insert((key, value));
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert((key, value));
                }
            }
        }
        Self(indexed)
    }

    fn with_overlay(mut self, overlay: impl IntoIterator<Item = (String, String)>) -> Self {
        self.0.extend(Self::from_layer(overlay).0);
        self
    }

    fn insert(&mut self, key: String, value: String) {
        self.0.insert(key.to_ascii_lowercase(), (key, value));
    }

    fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(&key.to_ascii_lowercase())
    }

    fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.0.retain(|_, (key, _)| keep(key));
    }

    fn into_map(self) -> HashMap<String, String> {
        self.0.into_values().collect()
    }
}

/// Construct a shell environment from the supplied process environment and
/// shell-environment policy.
pub fn create_env(
    policy: &ShellEnvironmentPolicy,
    thread_id: Option<&str>,
) -> HashMap<String, String> {
    create_env_from_os_vars(std::env::vars_os(), policy, thread_id)
}

fn create_env_from_os_vars<I>(
    vars: I,
    policy: &ShellEnvironmentPolicy,
    thread_id: Option<&str>,
) -> HashMap<String, String>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    create_env_from_vars(
        vars.into_iter()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
        policy,
        thread_id,
    )
}

pub fn create_env_from_vars<I>(
    vars: I,
    policy: &ShellEnvironmentPolicy,
    thread_id: Option<&str>,
) -> HashMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    // Step 1 - determine the starting set of variables based on the
    // `inherit` strategy.
    let mut env_map: HashMap<String, String> = match policy.inherit {
        ShellEnvironmentPolicyInherit::All => vars.into_iter().collect(),
        ShellEnvironmentPolicyInherit::None => HashMap::new(),
        ShellEnvironmentPolicyInherit::Core => vars
            .into_iter()
            .filter(|(k, _)| {
                WINDOWS_CORE_ENV_VARS
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(k))
            })
            .collect(),
    };

    // The loopback capability belongs to the launcher and authorized peers,
    // not commands spawned by those peers. Scope this to inheritance: a
    // launcher can still explicitly grant a fresh capability to its child.
    env_map.retain(|key, _| !key.eq_ignore_ascii_case(EXEC_SERVER_AUTH_TOKEN_ENV_VAR));
    #[cfg(windows)]
    let mut env_map = WindowsEnvironment::from_layer(env_map);

    // Windows command lookup needs PATHEXT, but the policy's explicit exclude
    // and include-only filters remain authoritative.
    #[cfg(windows)]
    let needs_pathext = !env_map.contains_key("PATHEXT");
    #[cfg(not(windows))]
    let needs_pathext = !env_map.keys().any(|k| k.eq_ignore_ascii_case("PATHEXT"));
    if needs_pathext {
        env_map.insert("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string());
    }

    let matches_any = |name: &str, patterns: &[EnvironmentVariablePattern]| -> bool {
        patterns.iter().any(|pattern| pattern.matches(name))
    };

    // Step 2 - Apply the default exclude if not disabled.
    if !policy.ignore_default_excludes {
        let default_excludes = vec![
            EnvironmentVariablePattern::new_case_insensitive("*KEY*"),
            EnvironmentVariablePattern::new_case_insensitive("*SECRET*"),
            EnvironmentVariablePattern::new_case_insensitive("*TOKEN*"),
        ];
        #[cfg(windows)]
        env_map.retain(|k| !matches_any(k, &default_excludes));
        #[cfg(not(windows))]
        env_map.retain(|k, _| !matches_any(k, &default_excludes));
    }

    // Step 3 - Apply custom excludes.
    if !policy.exclude.is_empty() {
        #[cfg(windows)]
        env_map.retain(|k| !matches_any(k, &policy.exclude));
        #[cfg(not(windows))]
        env_map.retain(|k, _| !matches_any(k, &policy.exclude));
    }

    // Step 4 - Apply user-provided overrides.
    #[cfg(windows)]
    let mut env_map = env_map.with_overlay(policy.r#set.clone());
    #[cfg(not(windows))]
    env_map.extend(policy.r#set.clone());

    // Step 5 - If include_only is non-empty, keep only the matching vars.
    if !policy.include_only.is_empty() {
        #[cfg(windows)]
        env_map.retain(|k| matches_any(k, &policy.include_only));
        #[cfg(not(windows))]
        env_map.retain(|k, _| matches_any(k, &policy.include_only));
    }

    // Step 6 - Populate the thread ID environment variable when provided.
    if let Some(thread_id) = thread_id {
        env_map.insert(CODEX_THREAD_ID_ENV_VAR.to_string(), thread_id.to_string());
    }

    #[cfg(windows)]
    let env_map = env_map.into_map();
    env_map
}

pub const WINDOWS_CORE_ENV_VARS: &[&str] = &[
    // Core path resolution
    "PATH",
    "PATHEXT",
    // Shell and system roots
    "SHELL",
    "COMSPEC",
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    // User context and profiles
    "USERNAME",
    "USERDOMAIN",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    // Program locations
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PROGRAMDATA",
    // App data and caches
    "LOCALAPPDATA",
    "APPDATA",
    // Temp locations
    "TEMP",
    "TMP",
    "TMPDIR",
    // Common shells/pwsh hints
    "POWERSHELL",
    "PWSH",
];

