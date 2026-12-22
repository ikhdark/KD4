//! Launch provenance, not a dependency snapshot or a shell-command trace.
use std::collections::BTreeMap;

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaunchEnvironment {
    pub environment_id: String,
    pub cwd: String,
    /// Lexically resolved operands, not proof that traversal or reads succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_roots: Option<Vec<SearchRoot>>,
    pub launcher_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellStartup>,
    pub selected_environment: BTreeMap<String, SelectedEnvironmentValue>,
    pub environment_source: String,
    pub dependency_capture: &'static str,
    pub reproducibility: &'static str,
    pub command_coverage: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchRoot {
    pub requested: String,
    pub resolved: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectedEnvironmentStatus {
    Unset,
    Redacted,
    Captured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelectedEnvironmentValue {
    pub value: Option<String>,
    pub status: SelectedEnvironmentStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutableResolution {
    CreatedProcessImage,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutableKind {
    ShellLauncher,
    Unknown,
}

/// Identity of the created image only. A shell or executable shim does not
/// establish the identity of the program it eventually invokes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutableIdentity {
    pub resolution: ExecutableResolution,
    pub kind: ExecutableKind,
    pub shim: &'static str,
    pub underlying_program: Option<String>,
}

impl ExecutableIdentity {
    pub(crate) fn observed(image: Option<&str>, environment: Option<&LaunchEnvironment>) -> Self {
        Self {
            resolution: if image.is_some() {
                ExecutableResolution::CreatedProcessImage
            } else {
                ExecutableResolution::Unknown
            },
            // Only the launch owner can establish shell provenance. Neither a
            // filename nor the command payload proves program/shim identity.
            kind: if image.is_some() && environment.is_some_and(|env| env.shell.is_some()) {
                ExecutableKind::ShellLauncher
            } else {
                ExecutableKind::Unknown
            },
            shim: "unknown",
            underlying_program: None,
        }
    }
}

/// Final prepared shell startup, excluding the command/script payload.
/// The created image is observed separately by ProcessStart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellStartup {
    pub executable: String,
    pub startup_flags: Vec<String>,
    /// PowerShell profile startup enabled; not a claim that a profile existed.
    pub profile_loading: bool,
}

/// Match the native launcher's environment-name lookup and collision winner.
pub fn prepared_environment_value<'a>(
    env: &'a std::collections::HashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    #[cfg(windows)]
    {
        crate::windows_environment::windows_environment_value(env, name)
    }
    #[cfg(not(windows))]
    {
        env.get(name).map(String::as_str)
    }
}

impl LaunchEnvironment {
    /// Only caller-selected entries are retained. Never enumerate ambient secrets.
    pub fn new(
        environment_id: String,
        cwd: String,
        launcher_kind: String,
        environment_source: String,
        selected: impl IntoIterator<Item = (String, Option<String>)>,
    ) -> Self {
        Self {
            environment_id,
            cwd,
            search_roots: None,
            launcher_kind,
            shell: None,
            environment_source,
            selected_environment: selected
                .into_iter()
                .map(|(name, value)| {
                    let sensitive_name = sensitive(&name);
                    let entry = match value {
                        None => SelectedEnvironmentValue {
                            value: None,
                            status: SelectedEnvironmentStatus::Unset,
                        },
                        Some(value) if sensitive_name || sensitive_value(&value) => {
                            SelectedEnvironmentValue {
                                value: None,
                                status: SelectedEnvironmentStatus::Redacted,
                            }
                        }
                        Some(value) => SelectedEnvironmentValue {
                            value: Some(value),
                            status: SelectedEnvironmentStatus::Captured,
                        },
                    };
                    (name, entry)
                })
                .collect(),
            dependency_capture: "not_captured",
            reproducibility: "partial",
            command_coverage: "created_root_only; shell_commands_and_descendants_not_captured",
        }
    }

    pub fn with_shell_command(mut self, command: &[String], shell_wrapper_is_owned: bool) -> Self {
        if !shell_wrapper_is_owned {
            return self;
        }
        let Some(executable) = command.first() else {
            return self;
        };
        let name = executable
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let powershell = matches!(
            name.as_str(),
            "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe"
        );
        let (startup_flags, profile_loading) = if powershell {
            let Some(startup) = powershell_startup(&command[1..]) else {
                return self;
            };
            startup
        } else if matches!(name.as_str(), "cmd" | "cmd.exe") {
            let args = &command[1..];
            let Some(boundary) = cmd_startup_boundary(args) else {
                return self;
            };
            (args[..=boundary].to_vec(), false)
        } else {
            return self;
        };
        self.shell = Some(ShellStartup {
            executable: executable.clone(),
            startup_flags,
            profile_loading,
        });
        self
    }
}

/// Recognize supported standalone CMD startup switches only up to the first
/// command boundary. Unrecognized or combined forms cannot establish a safe
/// payload boundary from an argument vector.
pub(crate) fn cmd_startup_boundary(args: &[impl AsRef<std::ffi::OsStr>]) -> Option<usize> {
    for (index, arg) in args.iter().enumerate() {
        let arg = arg.as_ref();
        if arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k") {
            return Some(index);
        }
        if ![
            "/a", "/d", "/e:on", "/e:off", "/f:on", "/f:off", "/q", "/s", "/u", "/v:on", "/v:off",
        ]
        .into_iter()
        .any(|flag| arg.eq_ignore_ascii_case(flag))
        {
            return None;
        }
    }
    None
}

fn powershell_startup(args: &[String]) -> Option<(Vec<String>, bool)> {
    let mut args = args.iter();
    let mut flags = Vec::new();
    let mut profile_loading = true;
    while let Some(arg) = args.next() {
        let arg = arg.as_str();
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        let prefix = trimmed.chars().next()?;
        let tail = &trimmed[prefix.len_utf8()..];
        let key = match prefix {
            '-' | '\u{2013}' | '\u{2014}' | '\u{2015}' => tail.strip_prefix(prefix).unwrap_or(tail),
            '/' => tail,
            // A bare operand starts the payload, not a prefix to a later switch.
            _ => return None,
        };
        // PowerShell accepts unambiguous prefixes of each switch, with
        // switch-specific minimum lengths (e.g. -c, -f, -nop, and -ec).
        let is = |full: &str, minimum: usize| {
            key.len() >= minimum
                && full
                    .get(..key.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(key))
        };
        if is("command", 1)
            || is("encodedcommand", 1)
            || is("ec", 2)
            || is("file", 1)
            || is("commandwithargs", 15)
            || is("cwa", 3)
        {
            flags.push(arg);
            return Some((flags.into_iter().map(str::to_owned).collect(), profile_loading));
        }

        if is("noprofile", 3) {
            profile_loading = false;
        } else if is("encodedarguments", 8) || is("ea", 2) {
            // This switch's value is script argument payload, not provenance.
            args.next()?;
        } else if [
            ("windowstyle", 1),
            ("executionpolicy", 2),
            ("ep", 2),
            ("workingdirectory", 2),
            ("wd", 2),
            ("inputformat", 3),
            ("if", 2),
            ("outputformat", 1),
            ("of", 2),
            ("configurationname", 6),
            ("configurationfile", 17),
            ("custompipename", 3),
            ("settingsfile", 8),
        ]
        .into_iter()
        .any(|(full, minimum)| is(full, minimum))
        {
            flags.push(arg);
            flags.push(args.next()?.as_str());
            continue;
        } else if ![
            ("nologo", 3),
            ("noexit", 3),
            ("noninteractive", 4),
            ("interactive", 1),
            ("login", 1),
            ("sta", 3),
            ("mta", 3),
            ("noprofileloadtime", 17),
        ]
        .into_iter()
        .any(|(full, minimum)| is(full, minimum))
        {
            // Unknown switches can start implicit File mode. Do not guess or
            // scan subsequent payload arguments for a recognizable switch.
            return None;
        }
        flags.push(arg);
    }
    None
}

fn sensitive(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "secret",
        "token",
        "password",
        "passwd",
        "credential",
        "auth",
        "cookie",
        "key",
        "connection",
        "proxy",
        "dsn",
        "certificate",
        "private",
    ]
    .iter()
    .any(|part| name.contains(part))
}

fn sensitive_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    // URLs can embed credentials in their authority, query, or fragment. Do not
    // try to redact just one component or emit hashes of low-entropy secrets.
    lower.contains("://")
        || lower.contains("bearer ")
        || lower.contains("-----begin")
        || lower.contains("sk-")
        || value.contains("AKIA")
        || lower.split(['=', ':']).next().is_some_and(sensitive)
}

/// Observe the created image, not a fresh PATH lookup or a parsed shell payload.
#[cfg(windows)]
pub(crate) fn executable_for_pid(pid: u32) -> Option<String> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use winapi::shared::winerror::ERROR_INSUFFICIENT_BUFFER;
    use winapi::um::processthreadsapi::OpenProcess;
    use winapi::um::winbase::QueryFullProcessImageNameW;
    use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;

    // SAFETY: OpenProcess returns an owned handle or null; no process mutation.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: Ownership of the successful OpenProcess result is transferred once.
    let process = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw.cast()) };
    let query = |buffer: &mut [u16]| {
        let mut length = buffer.len() as u32;
        // SAFETY: The handle is live and buffer has the advertised writable capacity.
        if unsafe {
            QueryFullProcessImageNameW(
                process.as_raw_handle().cast(),
                0,
                buffer.as_mut_ptr(),
                &mut length,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(std::ffi::OsString::from_wide(&buffer[..length as usize]))
    };

    // Most paths need only the stack buffer. Keep long-path support without
    // allocating the maximum-sized buffer for each started root.
    let mut buffer = [0; 512];
    let image = match query(&mut buffer) {
        Err(error) if error.raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER as i32) => {
            query(&mut vec![0; 32768])
        }
        result => result,
    };
    image.ok()?.into_string().ok()
}

#[cfg(not(windows))]
pub(crate) fn executable_for_pid(_pid: u32) -> Option<String> {
    None
}
