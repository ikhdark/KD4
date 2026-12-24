use crate::config_types::EnvironmentVariablePattern;
use crate::config_types::ShellEnvironmentPolicy;
use crate::config_types::ShellEnvironmentPolicyInherit;
#[cfg(windows)]
use std::cmp::Ordering;
#[cfg(windows)]
use std::collections::BTreeMap;
#[cfg(windows)]
use std::collections::BTreeSet;
use std::collections::HashMap;
#[cfg(windows)]
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::sync::LazyLock;

pub const CODEX_THREAD_ID_ENV_VAR: &str = "CODEX_THREAD_ID";
const EXEC_SERVER_AUTH_TOKEN_ENV_VAR: &str = "CODEX_EXEC_SERVER_AUTH_TOKEN";

/// Apply an explicit overlay after an earlier environment layer.
/// Windows names use ordinal case-insensitive identity. Within a layer, the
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

/// Runtime defaults and reserved names are case-insensitive. Match native
/// Windows identity even when a caller supplies a non-ASCII spelling.
pub fn env_name_eq_ignore_case(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    if !left.is_ascii() || !right.is_ascii() {
        return WindowsEnvironmentKey::new(left.as_ref()) == WindowsEnvironmentKey::new(right.as_ref());
    }
    left.eq_ignore_ascii_case(right)
}

/// The identity of a Windows environment name, with its UTF-16 representation
/// prepared once for ordered lookups.
#[cfg(windows)]
pub struct WindowsEnvironmentKey(Vec<u16>);

#[cfg(windows)]
impl WindowsEnvironmentKey {
    pub fn new(name: &OsStr) -> Self {
        Self(name.encode_wide().collect())
    }

    pub fn utf16_len(&self) -> usize {
        self.0.len()
    }
}

#[cfg(windows)]
impl Ord for WindowsEnvironmentKey {
    fn cmp(&self, other: &Self) -> Ordering {
        let (left, right) = (&self.0, &other.0);
        if left.is_empty() || right.is_empty() {
            return left.cmp(right);
        }
        let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
        else {
            // Names this long cannot enter a Windows environment block.
            return left.cmp(right);
        };
        // SAFETY: Both UTF-16 buffers remain live and are passed with their exact lengths.
        let order = unsafe {
            windows_sys::Win32::Globalization::CompareStringOrdinal(
                left.as_ptr(),
                left_len,
                right.as_ptr(),
                right_len,
                1,
            )
        };
        match order {
            1 => Ordering::Less,
            2 => Ordering::Equal,
            3 => Ordering::Greater,
            _ => left.cmp(right),
        }
    }
}

#[cfg(windows)]
impl PartialOrd for WindowsEnvironmentKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(windows)]
impl PartialEq for WindowsEnvironmentKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

#[cfg(windows)]
impl Eq for WindowsEnvironmentKey {}

#[cfg(windows)]
#[derive(Default)]
struct WindowsEnvironment(BTreeMap<WindowsEnvironmentKey, (String, String)>);

#[cfg(windows)]
impl WindowsEnvironment {
    fn from_layer(layer: impl IntoIterator<Item = (String, String)>) -> Self {
        Self::from_filtered_layer(layer, |_| true)
    }

    fn from_filtered_layer(
        layer: impl IntoIterator<Item = (String, String)>,
        mut keep: impl FnMut(&WindowsEnvironmentKey) -> bool,
    ) -> Self {
        let mut indexed: BTreeMap<WindowsEnvironmentKey, (String, String)> = BTreeMap::new();
        for (key, value) in layer {
            let identity = WindowsEnvironmentKey::new(key.as_ref());
            if !keep(&identity) {
                continue;
            }
            match indexed.entry(identity) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    if key >= entry.get().0 {
                        entry.insert((key, value));
                    }
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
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
        self.0
            .insert(WindowsEnvironmentKey::new(key.as_ref()), (key, value));
    }

    fn contains_key(&self, key: &str) -> bool {
        self.0
            .contains_key(&WindowsEnvironmentKey::new(key.as_ref()))
    }

    fn remove(&mut self, key: &str) {
        self.0.remove(&WindowsEnvironmentKey::new(key.as_ref()));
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

