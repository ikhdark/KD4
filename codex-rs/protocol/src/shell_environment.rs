//! Deriving the child environment from the shell environment policy.

mod windows_names;

#[cfg(windows)]
use std::collections::BTreeSet;
use std::collections::HashMap;
#[cfg(windows)]
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(windows)]
use std::sync::LazyLock;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use wildmatch::WildMatchPattern;
#[cfg(windows)]
pub use windows_names::WindowsEnvironmentKey;
pub use windows_names::apply_env_overlay;
pub use windows_names::env_name_eq_ignore_case;
#[cfg(windows)]
use windows_names::WindowsEnvironment;

pub const CODEX_THREAD_ID_ENV_VAR: &str = "CODEX_THREAD_ID";
const EXEC_SERVER_AUTH_TOKEN_ENV_VAR: &str = "CODEX_EXEC_SERVER_AUTH_TOKEN";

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
    #[cfg(windows)]
    let mut env_map = match policy.inherit {
        ShellEnvironmentPolicyInherit::All => WindowsEnvironment::from_layer(vars),
        ShellEnvironmentPolicyInherit::None => WindowsEnvironment::default(),
        ShellEnvironmentPolicyInherit::Core => {
            static CORE_KEYS: LazyLock<BTreeSet<WindowsEnvironmentKey>> = LazyLock::new(|| {
                WINDOWS_CORE_ENV_VARS
                    .iter()
                    .map(|&name| WindowsEnvironmentKey::new(OsStr::new(name)))
                    .collect()
            });
            WindowsEnvironment::from_filtered_layer(vars, |key| CORE_KEYS.contains(key))
        }
    };
    #[cfg(not(windows))]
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

    // A launcher may still have an executor credential in its process
    // environment. Removing executor support must not expose inherited secrets
    // to child commands. This does not read or select a runtime configuration.
    #[cfg(windows)]
    env_map.remove(EXEC_SERVER_AUTH_TOKEN_ENV_VAR);
    #[cfg(not(windows))]
    env_map.retain(|key, _| !key.eq_ignore_ascii_case(EXEC_SERVER_AUTH_TOKEN_ENV_VAR));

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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ShellEnvironmentPolicyInherit {
    /// "Core" environment variables for the platform. On UNIX, this would
    /// include HOME, LOGNAME, PATH, SHELL, and USER, among others.
    Core,

    /// Inherits the full environment from the parent process.
    #[default]
    All,

    /// Do not inherit any environment variables from the parent process.
    None,
}

pub type EnvironmentVariablePattern = WildMatchPattern<'*', '?'>;

/// Deriving the `env` based on this policy works as follows:
/// 1. Create an initial map based on `inherit`, excluding executor credentials
///    left in the parent process.
/// 2. If `ignore_default_excludes` is false, filter the map using the default
///    exclude pattern(s), which are: `"*KEY*"`, `"*SECRET*"`, and `"*TOKEN*"`.
/// 3. If `exclude` is not empty, filter the map using the provided patterns.
/// 4. Insert any entries from `r#set` into the map.
/// 5. If non-empty, filter the map using the `include_only` patterns.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellEnvironmentPolicy {
    /// Starting point when building the environment.
    pub inherit: ShellEnvironmentPolicyInherit,

    /// True to skip the check to exclude default environment variables that
    /// contain "KEY", "SECRET", or "TOKEN" in their name. Defaults to true.
    pub ignore_default_excludes: bool,

    /// Environment variable names to exclude from the environment.
    pub exclude: Vec<EnvironmentVariablePattern>,

    /// (key, value) pairs to insert in the environment.
    pub r#set: HashMap<String, String>,

    /// Environment variable names to retain in the environment.
    pub include_only: Vec<EnvironmentVariablePattern>,
}

impl Default for ShellEnvironmentPolicy {
    fn default() -> Self {
        Self {
            inherit: ShellEnvironmentPolicyInherit::All,
            ignore_default_excludes: true,
            exclude: Vec::new(),
            r#set: HashMap::new(),
            include_only: Vec::new(),
        }
    }
}
