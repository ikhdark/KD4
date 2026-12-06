use anyhow::Context;
#[cfg(feature = "serde_support")]
use serde_derive::*;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Used to deal with Windows having case-insensitive environment variables.
#[derive(Clone, Debug, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde_support", derive(Serialize, Deserialize))]
struct EnvEntry {
    /// Whether or not this environment variable came from the base environment,
    /// as opposed to having been explicitly set by the caller.
    is_from_base_env: bool,

    /// For case-insensitive platforms, the environment variable key in its preferred casing.
    preferred_key: OsString,

    /// The environment variable value.
    value: OsString,
}

#[cfg(not(windows))]
type EnvKey = OsString;
#[cfg(not(windows))]
type EnvKeyRef = OsStr;

#[cfg(windows)]
#[derive(Clone, Debug)]
struct EnvKey(OsString);

#[cfg(windows)]
impl std::borrow::Borrow<EnvKeyRef> for EnvKey {
    fn borrow(&self) -> &EnvKeyRef {
        EnvKeyRef::new(&self.0)
    }
}

// Eq and Ord must agree for both owned and borrowed keys. Keep the spelling in
// EnvEntry, and compare names once under Windows' environment ordering rules.
#[cfg(windows)]
#[repr(transparent)]
struct EnvKeyRef(OsStr);

#[cfg(windows)]
impl EnvKeyRef {
    fn new(key: &OsStr) -> &Self {
        // SAFETY: This transparent wrapper has the layout and metadata of OsStr.
        unsafe { &*(key as *const OsStr as *const Self) }
    }
}

#[cfg(windows)]
impl PartialEq for EnvKeyRef {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

#[cfg(windows)]
impl Eq for EnvKeyRef {}

#[cfg(windows)]
impl PartialOrd for EnvKeyRef {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(windows)]
impl Ord for EnvKeyRef {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        use std::convert::TryFrom;

        let a = self.0.as_encoded_bytes();
        let b = other.0.as_encoded_bytes();
        if a.is_ascii() && b.is_ascii() {
            return a
                .iter()
                .map(u8::to_ascii_uppercase)
                .cmp(b.iter().map(u8::to_ascii_uppercase));
        }

        fn wide<'a>(key: &OsStr, buf: &'a mut [u16; 128]) -> std::borrow::Cow<'a, [u16]> {
            let mut len = 0;
            for unit in key.encode_wide() {
                if len == buf.len() {
                    return std::borrow::Cow::Owned(key.encode_wide().collect());
                }
                buf[len] = unit;
                len += 1;
            }
            std::borrow::Cow::Borrowed(&buf[..len])
        }

        let mut a_buf = [0; 128];
        let mut b_buf = [0; 128];
        let a = wide(&self.0, &mut a_buf);
        let b = wide(&other.0, &mut b_buf);
        if a.is_empty() || b.is_empty() {
            return a.len().cmp(&b.len());
        }

        match (i32::try_from(a.len()), i32::try_from(b.len())) {
            (Ok(a_len), Ok(b_len)) => {
                // SAFETY: Each length exactly describes its live UTF-16 buffer.
                match unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) } {
                    1 => Ordering::Less,
                    2 => Ordering::Equal,
                    3 => Ordering::Greater,
                    _ => a.cmp(&b),
                }
            }
            // Values too large for the Windows comparison API cannot be used
            // in a process environment. Still provide a total order for them.
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => a.cmp(&b),
        }
    }
}

#[cfg(windows)]
impl PartialEq for EnvKey {
    fn eq(&self, other: &Self) -> bool {
        EnvKeyRef::new(&self.0) == EnvKeyRef::new(&other.0)
    }
}

#[cfg(windows)]
impl Eq for EnvKey {}

#[cfg(windows)]
impl PartialOrd for EnvKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(windows)]
impl Ord for EnvKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        EnvKeyRef::new(&self.0).cmp(EnvKeyRef::new(&other.0))
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CompareStringOrdinal(
        first: *const u16,
        first_len: i32,
        second: *const u16,
        second_len: i32,
        ignore_case: i32,
    ) -> i32;
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
}

fn env_key(key: OsString) -> EnvKey {
    #[cfg(windows)]
    {
        EnvKey(key)
    }
    #[cfg(not(windows))]
    key
}

fn env_key_ref(key: &OsStr) -> &EnvKeyRef {
    #[cfg(windows)]
    {
        EnvKeyRef::new(key)
    }
    #[cfg(not(windows))]
    key
}

type EnvMap = BTreeMap<EnvKey, EnvEntry>;

#[cfg(all(windows, feature = "serde_support"))]
fn serialize_env<S: serde::Serializer>(env: &EnvMap, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;

    let mut map = serializer.serialize_map(Some(env.len()))?;
    for entry in env.values() {
        // Preserve legacy lowercase wire keys where that spelling denotes the
        // same Windows name. The preferred_key still holds the exact spelling.
        let key = &entry.preferred_key;
        let legacy = key.to_str().map(|s| OsString::from(s.to_lowercase()));
        let wire_key = legacy
            .as_deref()
            .filter(|legacy| env_key_ref(legacy) == env_key_ref(key))
            .unwrap_or(key);
        map.serialize_entry(wire_key, entry)?;
    }
    map.end()
}

#[cfg(all(windows, feature = "serde_support"))]
fn deserialize_env<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<EnvMap, D::Error> {
    let legacy = <BTreeMap<OsString, EnvEntry> as serde::Deserialize>::deserialize(deserializer)?;
    let mut map = EnvMap::new();
    for entry in legacy.into_values() {
        let key = env_key(entry.preferred_key.clone());
        if map
            .get(&key)
            .is_none_or(|existing| existing.is_from_base_env || !entry.is_from_base_env)
        {
            map.insert(key, entry);
        }
    }
    Ok(map)
}

#[cfg(unix)]
fn passwd_field(field: impl FnOnce(libc::passwd) -> *const libc::c_char) -> Option<OsString> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    let mut buf = vec![0u8; 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // SAFETY: Both output pointers and the sized caller-owned buffer are
        // live for the lookup. No pointer into passwd storage escapes this function.
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                entry.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE {
            let len = buf.len();
            buf.try_reserve_exact(len).ok()?;
            buf.resize(len.checked_mul(2)?, 0);
        } else {
            if status != 0 || result.is_null() {
                return None;
            }
            // SAFETY: Successful getpwuid_r with a non-null result initialized
            // entry and put its NUL-terminated strings in buf.
            let ptr = field(unsafe { entry.assume_init() });
            if ptr.is_null() {
                return None;
            }
            return Some(OsStr::from_bytes(unsafe { CStr::from_ptr(ptr) }.to_bytes()).to_owned());
        }
    }
}

#[cfg(unix)]
fn is_executable_shell(shell: &Path) -> bool {
    use nix::unistd::{access, AccessFlags};
    shell.is_file() && access(shell, AccessFlags::X_OK).is_ok()
}

#[cfg(unix)]
fn passwd_shell(cwd: &Path) -> OsString {
    if let Some(shell) = passwd_field(|entry| entry.pw_shell) {
        let path = cwd.join(&shell);
        if is_executable_shell(&path) {
            return path.into_os_string();
        }
        log::warn!("passwd database shell={shell:?} is not executable; falling back to /bin/sh");
    }
    "/bin/sh".into()
}

fn get_base_env() -> EnvMap {
    // Capture the parent environment at construction time, exactly as inherited
    // by ordinary subprocesses. On Windows registry templates are not the
    // process environment: reloading them would discard session-local overrides.
    let env: EnvMap = std::env::vars_os()
        .map(|(key, value)| {
            (
                env_key(key.clone()),
                EnvEntry {
                    is_from_base_env: true,
                    preferred_key: key,
                    value,
                },
            )
        })
        .collect();

    #[cfg(unix)]
    let env = {
        let mut env = env;
        env.entry(env_key("SHELL".into()))
            .or_insert_with(|| EnvEntry {
                is_from_base_env: true,
                preferred_key: "SHELL".into(),
                value: passwd_shell(Path::new("")),
            });
        env
    };

    env
}

/// `CommandBuilder` is used to prepare a command to be spawned into a pty.
/// The interface is intentionally similar to that of `std::process::Command`.
/// The environment is captured when the builder is created; explicit changes
/// to the builder then apply independently of the parent process.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde_support", derive(Serialize, Deserialize))]
pub struct CommandBuilder {
    args: Vec<OsString>,
    #[cfg_attr(
        all(windows, feature = "serde_support"),
        serde(serialize_with = "serialize_env", deserialize_with = "deserialize_env")
    )]
    envs: EnvMap,
    cwd: Option<OsString>,
    #[cfg(unix)]
    pub(crate) umask: Option<libc::mode_t>,
    controlling_tty: bool,
}

impl CommandBuilder {
    /// Create a new builder instance with argv\[0\] set to the specified
    /// program.
    pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
        Self {
            args: vec![program.as_ref().to_owned()],
            envs: get_base_env(),
            cwd: None,
            #[cfg(unix)]
            umask: None,
            controlling_tty: true,
        }
    }

    /// Create a new builder instance from a pre-built argument vector
    pub fn from_argv(args: Vec<OsString>) -> Self {
        Self {
            args,
            envs: get_base_env(),
            cwd: None,
            #[cfg(unix)]
            umask: None,
            controlling_tty: true,
        }
    }

    /// Set whether we should set the pty as the controlling terminal.
    /// The default is true, which is usually what you want, but you
    /// may need to set this to false if you are crossing container
    /// boundaries (eg: flatpak) to workaround issues like:
    /// <https://github.com/flatpak/flatpak/issues/3697>
    /// <https://github.com/flatpak/flatpak/issues/3285>
    pub fn set_controlling_tty(&mut self, controlling_tty: bool) {
        self.controlling_tty = controlling_tty;
    }

    pub fn get_controlling_tty(&self) -> bool {
        self.controlling_tty
    }

    /// Create a new builder instance that will run some idea of a default
    /// program.  Such a builder will panic if `arg` is called on it.
    pub fn new_default_prog() -> Self {
        Self {
            args: vec![],
            envs: get_base_env(),
            cwd: None,
            #[cfg(unix)]
            umask: None,
            controlling_tty: true,
        }
    }

    /// Returns true if this builder was created via `new_default_prog`
    pub fn is_default_prog(&self) -> bool {
        self.args.is_empty()
    }

    /// Append an argument to the current command line.
    /// Will panic if called on a builder created via `new_default_prog`.
    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) {
        if self.is_default_prog() {
            panic!("attempted to add args to a default_prog builder");
        }
        self.args.push(arg.as_ref().to_owned());
    }

    /// Append a sequence of arguments to the current command line
    pub fn args<I, S>(&mut self, args: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.arg(arg);
        }
    }

    pub fn get_argv(&self) -> &Vec<OsString> {
        &self.args
    }

    pub fn get_argv_mut(&mut self) -> &mut Vec<OsString> {
        &mut self.args
    }

    /// Override the value of an environmental variable
    pub fn env<K, V>(&mut self, key: K, value: V)
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let key: OsString = key.as_ref().into();
        let value: OsString = value.as_ref().into();
        self.envs.insert(
            env_key(key.clone()),
            EnvEntry {
                is_from_base_env: false,
                preferred_key: key,
                value: value,
            },
        );
    }

    pub fn env_remove<K>(&mut self, key: K)
    where
        K: AsRef<OsStr>,
    {
        self.envs.remove(env_key_ref(key.as_ref()));
    }

    pub fn env_clear(&mut self) {
        self.envs.clear();
    }

    pub fn get_env<K>(&self, key: K) -> Option<&OsStr>
    where
        K: AsRef<OsStr>,
    {
        self.envs
            .get(env_key_ref(key.as_ref()))
            .map(|entry| entry.value.as_os_str())
    }

    pub fn cwd<D>(&mut self, dir: D)
    where
        D: AsRef<OsStr>,
    {
        self.cwd = Some(dir.as_ref().to_owned());
    }

    pub fn clear_cwd(&mut self) {
        self.cwd.take();
    }

    pub fn get_cwd(&self) -> Option<&OsString> {
        self.cwd.as_ref()
    }

    /// Iterate over the configured environment. Only includes environment
    /// variables set by the caller via `env`, not variables set in the base
    /// environment.
    pub fn iter_extra_env_as_str(&self) -> impl Iterator<Item = (&str, &str)> {
        self.envs.values().filter_map(
            |EnvEntry {
                 is_from_base_env,
                 preferred_key,
                 value,
             }| {
                if *is_from_base_env {
                    None
                } else {
                    let key = preferred_key.to_str()?;
                    let value = value.to_str()?;
                    Some((key, value))
                }
            },
        )
    }

    pub fn iter_full_env_as_str(&self) -> impl Iterator<Item = (&str, &str)> {
        self.envs.values().filter_map(
            |EnvEntry {
                 preferred_key,
                 value,
                 ..
             }| {
                let key = preferred_key.to_str()?;
                let value = value.to_str()?;
                Some((key, value))
            },
        )
    }

    /// Return the configured command and arguments as a single string,
    /// quoted per the unix shell conventions.
    pub fn as_unix_command_line(&self) -> anyhow::Result<String> {
        let mut strs = vec![];
        for arg in &self.args {
            let s = arg
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("argument cannot be represented as utf8"))?;
            strs.push(s);
        }
        Ok(shell_words::join(strs))
    }
}

#[cfg(unix)]
impl CommandBuilder {
    pub fn umask(&mut self, mask: Option<libc::mode_t>) {
        self.umask = mask;
    }

    fn resolve_path(&self) -> Option<&OsStr> {
        self.get_env("PATH")
    }

    fn search_path(&self, exe: &OsStr, cwd: &OsStr) -> anyhow::Result<OsString> {
        use nix::unistd::{access, AccessFlags};

        let exe_path: &Path = exe.as_ref();
        if exe_path.is_relative() {
            let cwd: &Path = cwd.as_ref();
            let mut errors = vec![];

            // If the requested executable is explicitly relative to cwd,
            // then check only there.
            if is_unix_pathname(exe) {
                let abs_path = cwd.join(exe_path);

                if abs_path.is_dir() {
                    anyhow::bail!(
                        "Unable to spawn {} because it is a directory",
                        abs_path.display()
                    );
                } else if access(&abs_path, AccessFlags::X_OK).is_ok() {
                    return Ok(abs_path.into_os_string());
                } else if access(&abs_path, AccessFlags::F_OK).is_ok() {
                    anyhow::bail!(
                        "Unable to spawn {} because it is not executable",
                        abs_path.display()
                    );
                }

                anyhow::bail!(
                    "Unable to spawn {} because it does not exist",
                    abs_path.display()
                );
            }

            if let Some(path) = self.resolve_path() {
                for path in std::env::split_paths(&path) {
                    let candidate = cwd.join(path).join(exe);

                    if candidate.is_dir() {
                        errors.push(format!("{} exists but is a directory", candidate.display()));
                    } else if access(&candidate, AccessFlags::X_OK).is_ok() {
                        return Ok(candidate.into_os_string());
                    } else if access(&candidate, AccessFlags::F_OK).is_ok() {
                        errors.push(format!(
                            "{} exists but is not executable",
                            candidate.display()
                        ));
                    }
                }
                errors.push(format!("No viable candidates found in PATH {path:?}"));
            } else {
                errors.push("Unable to resolve the PATH".to_string());
            }
            anyhow::bail!(
                "Unable to spawn {} because:\n{}",
                exe_path.display(),
                errors.join(".\n")
            );
        } else if exe_path.is_dir() {
            anyhow::bail!(
                "Unable to spawn {} because it is a directory",
                exe_path.display()
            );
        } else {
            if let Err(err) = access(exe_path, AccessFlags::X_OK) {
                if access(exe_path, AccessFlags::F_OK).is_ok() {
                    anyhow::bail!(
                        "Unable to spawn {} because it is not executable ({err:#})",
                        exe_path.display()
                    );
                } else {
                    anyhow::bail!(
                        "Unable to spawn {} because it doesn't exist on the filesystem ({err:#})",
                        exe_path.display()
                    );
                }
            }

            Ok(exe.to_owned())
        }
    }

    /// Convert the CommandBuilder to a `std::process::Command` instance.
    pub(crate) fn as_command(&self) -> anyhow::Result<std::process::Command> {
        use std::os::unix::process::CommandExt;

        let requested_dir = self.cwd.clone().unwrap_or_else(|| self.get_home_dir());
        let dir = std::path::absolute(Path::new(&requested_dir))
            .with_context(|| format!("failed to resolve working directory {requested_dir:?}"))?;
        anyhow::ensure!(dir.is_dir(), "working directory {dir:?} is not a directory");

        let mut cmd = if self.is_default_prog() {
            let shell = self.shell_in(&dir);
            let mut cmd = std::process::Command::new(&shell);

            // Preserve non-UTF-8 shell basenames when constructing login argv0.
            let basename = Path::new(&shell).file_name().unwrap_or(&shell);
            let mut login_name = OsString::from("-");
            login_name.push(basename);
            cmd.arg0(login_name);
            cmd
        } else {
            let resolved = self.search_path(&self.args[0], dir.as_os_str())?;
            let mut cmd = std::process::Command::new(&resolved);
            cmd.arg0(&self.args[0]);
            cmd.args(&self.args[1..]);
            cmd
        };

        cmd.current_dir(dir);
        cmd.env_clear();
        cmd.envs(
            self.envs
                .values()
                .map(|entry| (&entry.preferred_key, &entry.value)),
        );

        Ok(cmd)
    }

    fn shell_in(&self, cwd: &Path) -> OsString {
        if let Some(shell) = self.get_env("SHELL") {
            let path = cwd.join(shell);
            if is_executable_shell(&path) {
                return path.into_os_string();
            }
            log::warn!("$SHELL -> {shell:?} is not executable; falling back to password db lookup");
        }

        passwd_shell(cwd)
    }

    /// Determine which shell to run, represented lossily for display.
    /// Use the configured SHELL first, then the password database.
    pub fn get_shell(&self) -> String {
        self.shell_in(Path::new("")).to_string_lossy().into_owned()
    }

    fn get_home_dir(&self) -> OsString {
        self.get_env("HOME")
            .map(OsStr::to_owned)
            .or_else(|| passwd_field(|entry| entry.pw_dir))
            .unwrap_or_else(|| "/".into())
    }
}

#[cfg(unix)]
/// POSIX PATH lookup applies only when the executable contains no slash.
fn is_unix_pathname(exe: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    exe.as_bytes().contains(&b'/')
}

#[cfg(windows)]
pub(crate) struct WindowsSpawn {
    pub(crate) exe: Vec<u16>,
    pub(crate) cmdline: Vec<u16>,
    pub(crate) cwd: Vec<u16>,
    pub(crate) environment: Vec<u16>,
}

#[cfg(windows)]
fn windows_system_shell() -> anyhow::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: The buffer is writable for the supplied number of code units.
        let size = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if size == 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to find Windows system directory");
        }
        let size = size as usize;
        if size < buffer.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..size])).join("cmd.exe"));
        }
        buffer.resize(
            size.checked_add(1)
                .context("system directory path too long")?,
            0,
        );
    }
}

#[cfg(windows)]
fn windows_path_from(cwd: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    use std::path::{Component, Prefix};

    // C:program is relative to drive C. If that is the execution drive, use its
    // chosen directory rather than the process's current directory on C.
    let mut components = path.components();
    if !path.has_root() {
        if let Some(Component::Prefix(prefix)) = components.next() {
            let base = cwd.components().next();
            if let Prefix::Disk(drive) = prefix.kind() {
                if matches!(base, Some(Component::Prefix(p))
                    if matches!(p.kind(), Prefix::Disk(d) | Prefix::VerbatimDisk(d) if d == drive))
                {
                    return Ok(std::path::absolute(cwd.join(components.as_path()))?);
                }
            }
        }
    }
    // Path::join retains the base drive for \rooted names, uses fully
    // qualified paths unchanged, and preserves alternate drive-relative names
    // for Windows' per-drive GetFullPathName resolution.
    Ok(std::path::absolute(cwd.join(path))?)
}

#[cfg(windows)]
fn is_batch_path(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let mut wide = name.as_encoded_bytes();
    while let Some((b'.' | b' ', rest)) = wide.split_last() {
        wide = rest;
    }
    wide.get(wide.len().saturating_sub(4)..)
        .is_some_and(|suffix| {
            suffix.eq_ignore_ascii_case(b".cmd") || suffix.eq_ignore_ascii_case(b".bat")
        })
}

#[cfg(windows)]
impl CommandBuilder {
    fn search_path(&self, cwd: &Path, exe: &OsStr) -> anyhow::Result<PathBuf> {
        let path = Path::new(exe);
        anyhow::ensure!(!exe.is_empty(), "Windows program name is empty");
        anyhow::ensure!(
            !exe.encode_wide().any(|c| c == 0),
            "Windows program name contains a NUL"
        );
        anyhow::ensure!(
            !is_batch_path(path),
            "batch files cannot be started directly; invoke cmd.exe explicitly"
        );

        let pathext = self.get_env("PATHEXT").unwrap_or(OsStr::new(".EXE"));
        let extensions = std::env::split_paths(pathext)
            .filter(|ext| {
                let Some(ext) = ext.as_os_str().to_str() else {
                    return false;
                };
                let Some(suffix) = ext.strip_prefix('.') else {
                    return false;
                };
                !suffix.is_empty()
                    && !ext.eq_ignore_ascii_case(".bat")
                    && !ext.eq_ignore_ascii_case(".cmd")
                    && suffix.chars().all(|c| {
                        !c.is_control()
                            && !matches!(
                                c,
                                '.' | ' ' | '/' | '\\' | ':' | '"' | '<' | '>' | '|' | '?' | '*'
                            )
                    })
            })
            .collect::<Vec<_>>();

        let probe = |path: PathBuf| -> Option<PathBuf> {
            if path.is_file() {
                return Some(path);
            }
            // Append to the complete spelling: tool.v1 may name either
            // that exact file or tool.v1.EXE, never tool.EXE.
            for ext in &extensions {
                let mut appended = path.as_os_str().to_owned();
                appended.push(ext);
                let appended = PathBuf::from(appended);
                if appended.is_file() {
                    return Some(appended);
                }
            }
            None
        };
        let qualified = path.file_name().is_none()
            || path.components().count() != 1
            || exe
                .as_encoded_bytes()
                .iter()
                .any(|b| matches!(b, b'/' | b'\\'));

        if qualified {
            return probe(windows_path_from(cwd, path)?)
                .with_context(|| format!("Windows executable {exe:?} not found in {cwd:?}"));
        }

        // Keep the builder's PATH order. Relative and empty entries use the
        // effective child directory, not the ambient parent cwd.
        if let Some(search_path) = self.get_env("PATH") {
            for dir in std::env::split_paths(search_path) {
                if let Ok(dir) = windows_path_from(cwd, &dir) {
                    if let Some(candidate) = probe(dir.join(path)) {
                        return Ok(candidate);
                    }
                }
            }
        }
        probe(cwd.join(path))
            .with_context(|| format!("Windows executable {exe:?} not found in PATH or {cwd:?}"))
    }

    fn current_directory(&self) -> anyhow::Result<PathBuf> {
        if let Some(dir) = self.cwd.as_deref() {
            anyhow::ensure!(!dir.is_empty(), "Windows working directory is empty");
            anyhow::ensure!(
                !dir.encode_wide().any(|c| c == 0),
                "Windows working directory contains a NUL"
            );
            let dir = std::path::absolute(Path::new(dir))
                .context("failed to resolve Windows working directory")?;
            anyhow::ensure!(
                dir.is_dir(),
                "Windows working directory {dir:?} is not a directory"
            );
            return Ok(dir);
        }
        if let Some(home) = self.get_env("USERPROFILE") {
            if let Ok(dir) = std::path::absolute(Path::new(home)) {
                if dir.is_dir() {
                    return Ok(dir);
                }
            }
        }
        std::env::current_dir().context("failed to resolve Windows working directory")
    }

    /// Serialize the configured Win32 environment in ordinal UTF-16 order.
    ///
    /// The returned block is double-NUL terminated, even when empty, and
    /// preserves entries that cannot be represented as Rust UTF-8 strings.
    /// Invalid names or embedded NULs return an error.
    pub fn windows_environment_block(&self) -> anyhow::Result<Vec<u16>> {
        let mut block = Vec::new();

        for entry in self.envs.values() {
            let key = &entry.preferred_key;
            let value = &entry.value;
            // A leading '=' marks a hidden variable. cmd.exe passes `=C:`, `=ExitCode` and
            // `=::` to its children, so an inherited environment has them. Any other '='
            // would end the name early.
            let mut name = key.encode_wide().peekable();
            name.next_if_eq(&(b'=' as u16));
            anyhow::ensure!(
                name.peek().is_some() && name.all(|c| c != 0 && c != b'=' as u16),
                "invalid Windows environment variable name {key:?}"
            );
            anyhow::ensure!(
                !value.encode_wide().any(|c| c == 0),
                "Windows environment variable {key:?} contains a NUL"
            );
            block.extend(key.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }

        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    pub fn get_shell(&self) -> String {
        self.get_env("ComSpec")
            .unwrap_or(OsStr::new("cmd.exe"))
            .to_os_string()
            .into_string()
            .unwrap_or_else(|_| "%CompSpec%".to_string())
    }

    pub(crate) fn prepare_windows_spawn(&self) -> anyhow::Result<WindowsSpawn> {
        let environment = self.windows_environment_block()?;
        let cwd = self.current_directory()?;
        let exe = if self.is_default_prog() {
            match self.get_env("ComSpec") {
                Some(shell) => self.search_path(&cwd, shell)?,
                None => windows_system_shell()?,
            }
        } else {
            self.search_path(&cwd, &self.args[0])?
        };
        let exe = exe.as_os_str();
        anyhow::ensure!(
            !exe.encode_wide().any(|c| c == 0),
            "resolved Windows executable contains a NUL"
        );

        let mut cmdline = Vec::new();
        Self::append_quoted(exe, &mut cmdline);
        for arg in self.args.iter().skip(1) {
            anyhow::ensure!(
                !arg.encode_wide().any(|c| c == 0),
                "invalid encoding for command line argument {arg:?}"
            );
            cmdline.push(b' ' as u16);
            Self::append_quoted(arg, &mut cmdline);
        }
        cmdline.push(0);

        Ok(WindowsSpawn {
            exe: exe.encode_wide().chain([0]).collect(),
            cmdline,
            cwd: cwd.as_os_str().encode_wide().chain([0]).collect(),
            environment,
        })
    }

    // Borrowed from https://github.com/hniksic/rust-subprocess/blob/873dfed165173e52907beb87118b2c0c05d8b8a1/src/popen.rs#L1117
    // which in turn was translated from ArgvQuote at http://tinyurl.com/zmgtnls
    fn append_quoted(arg: &OsStr, cmdline: &mut Vec<u16>) {
        if !arg.is_empty()
            && !arg.encode_wide().any(|c| {
                c == ' ' as u16
                    || c == '\t' as u16
                    || c == '\n' as u16
                    || c == '\x0b' as u16
                    || c == '\"' as u16
            })
        {
            cmdline.extend(arg.encode_wide());
            return;
        }
        cmdline.push('"' as u16);

        let arg: Vec<_> = arg.encode_wide().collect();
        let mut i = 0;
        while i < arg.len() {
            let mut num_backslashes = 0;
            while i < arg.len() && arg[i] == '\\' as u16 {
                i += 1;
                num_backslashes += 1;
            }

            if i == arg.len() {
                for _ in 0..num_backslashes * 2 {
                    cmdline.push('\\' as u16);
                }
                break;
            } else if arg[i] == b'"' as u16 {
                for _ in 0..num_backslashes * 2 + 1 {
                    cmdline.push('\\' as u16);
                }
                cmdline.push(arg[i]);
            } else {
                for _ in 0..num_backslashes {
                    cmdline.push('\\' as u16);
                }
                cmdline.push(arg[i]);
            }
            i += 1;
        }
        cmdline.push('"' as u16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn test_unix_pathname() {
        for name in ["./foo", "../foo", "dir/foo", "/foo", "foo/"] {
            assert!(is_unix_pathname(OsStr::new(name)));
        }
        assert!(!is_unix_pathname(OsStr::new("foo")));
    }

    #[test]
    fn test_env() {
        let mut cmd = CommandBuilder::new("dummy");
        let package_authors = cmd.get_env("CARGO_PKG_AUTHORS");
        println!("package_authors: {:?}", package_authors);
        assert!(package_authors == Some(OsStr::new("Wez Furlong")));

        cmd.env("foo key", "foo value");
        cmd.env("bar key", "bar value");

        let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
        println!("iterated_envs: {:?}", iterated_envs);
        assert!(iterated_envs == vec![("bar key", "bar value"), ("foo key", "foo value")]);

        {
            let mut cmd = cmd.clone();
            cmd.env_remove("foo key");

            let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
            println!("iterated_envs: {:?}", iterated_envs);
            assert!(iterated_envs == vec![("bar key", "bar value")]);
        }

        {
            let mut cmd = cmd.clone();
            cmd.env_remove("bar key");

            let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
            println!("iterated_envs: {:?}", iterated_envs);
            assert!(iterated_envs == vec![("foo key", "foo value")]);
        }

        {
            let mut cmd = cmd.clone();
            cmd.env_clear();

            let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
            println!("iterated_envs: {:?}", iterated_envs);
            assert!(iterated_envs.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_env_case_insensitive_override() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env("Cargo_Pkg_Authors", "Not Wez");
        assert!(cmd.get_env("cargo_pkg_authors") == Some(OsStr::new("Not Wez")));

        cmd.env_remove("cARGO_pKG_aUTHORS");
        assert!(cmd.get_env("CARGO_PKG_AUTHORS").is_none());
    }

    #[cfg(windows)]
    mod windows {
        use super::*;
        use std::io;
        use std::os::windows::ffi::OsStringExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Scratch(PathBuf);

        impl Scratch {
            fn new() -> Self {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                loop {
                    let path = std::env::temp_dir().join(format!(
                        "portable-pty-command-{}-{}",
                        std::process::id(),
                        NEXT.fetch_add(1, Ordering::Relaxed)
                    ));
                    match std::fs::create_dir(&path) {
                        Ok(()) => return Self(path),
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(err) => {
                            panic!("cannot create disposable directory {:?}: {}", path, err)
                        }
                    }
                }
            }

            fn file(&self, relative: &str) -> PathBuf {
                let path = self.0.join(relative);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, []).unwrap();
                path
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn exe(command: &CommandBuilder) -> PathBuf {
            let spawn = command.prepare_windows_spawn().unwrap();
            assert_eq!(spawn.exe.last(), Some(&0));
            assert_eq!(spawn.cwd.last(), Some(&0));
            assert_eq!(spawn.cmdline.last(), Some(&0));
            OsString::from_wide(&spawn.exe[..spawn.exe.len() - 1]).into()
        }

        #[test]
        fn windows_qualified_path_uses_child_cwd_not_path() {
            let root = Scratch::new();
            let expected = root.file("cwd/tools/probe.EXE");
            root.file("decoy/tools/probe.EXE");
            let mut cmd = CommandBuilder::new(r".\tools\probe");
            cmd.env_clear();
            cmd.cwd(root.0.join("cwd"));
            cmd.env("PATH", root.0.join("decoy"));
            assert_eq!(exe(&cmd), expected);

            let mut cmd = CommandBuilder::new(expected.as_os_str());
            cmd.cwd(root.0.join("cwd"));
            assert_eq!(exe(&cmd), expected);
            cmd.cwd(root.0.join("missing"));
            assert!(cmd.prepare_windows_spawn().is_err());
            cmd.cwd(&expected);
            assert!(cmd.prepare_windows_spawn().is_err());
        }

        #[test]
        fn windows_pathext_skips_invalid_entries_directories_and_batch_files() {
            let root = Scratch::new();
            let decoy = root.file("first/tool.EXE");
            root.file("first/tool.v1.CMD");
            std::fs::create_dir_all(root.0.join("first/tool.v1")).unwrap();
            std::fs::create_dir_all(root.0.join("first/tool.v1.EXE")).unwrap();
            let expected = root.file("second/tool.v1.EXE");
            let cwd = root.0.join("cwd");
            std::fs::create_dir(&cwd).unwrap();

            let mut cmd = CommandBuilder::new("tool.v1");
            cmd.env_clear();
            cmd.cwd(&cwd);
            cmd.env("PATH", r"..\first;..\second");
            let mut malformed: Vec<_> = OsStr::new(";EXE;ö;.CMD;;.").encode_wide().collect();
            malformed.push(0xD800);
            malformed.extend(OsStr::new(";.EXE;").encode_wide());
            cmd.env("PATHEXT", OsString::from_wide(&malformed));
            assert_eq!(exe(&cmd), expected);
            cmd.get_argv_mut()[0] = decoy.into_os_string();
            assert!(exe(&cmd).ends_with("first/tool.EXE"));
            cmd.get_argv_mut()[0] = root.0.join("first/tool.v1.CMD").into_os_string();
            assert!(cmd.prepare_windows_spawn().is_err());
        }

        #[test]
        fn windows_env_block_validates_and_uses_native_order() {
            let mut cmd = CommandBuilder::new("unused");
            cmd.env_clear();
            assert_eq!(cmd.windows_environment_block().unwrap(), [0, 0]);

            let surrogate_upper = OsString::from_wide(&[0xD800, b'X' as u16]);
            let surrogate_lower = OsString::from_wide(&[0xD800, b'x' as u16]);
            for (key, value) in [
                (OsStr::new("Z"), "first"),
                (OsStr::new("_KEY"), "underscore"),
                (OsStr::new("z"), "overridden"),
                (OsStr::new("É"), "accented"),
                (surrogate_upper.as_os_str(), "wide"),
                (OsStr::new("=C:"), "C:\\test"),
            ] {
                cmd.env(key, value);
            }
            assert_eq!(cmd.get_env("Z"), Some(OsStr::new("overridden")));
            assert_eq!(cmd.get_env("é"), Some(OsStr::new("accented")));
            assert_eq!(cmd.get_env(&surrogate_lower), Some(OsStr::new("wide")));

            let block = cmd.windows_environment_block().unwrap();
            let entries: Vec<_> = block.split(|c| *c == 0).take(5).collect();
            let name = |entry: &[u16]| {
                let i = entry
                    .iter()
                    .skip(1)
                    .position(|c| *c == b'=' as u16)
                    .unwrap()
                    + 1;
                i
            };
            assert_eq!(
                entries[0],
                &"=C:=C:\\test".encode_utf16().collect::<Vec<_>>()
            );
            assert_eq!(
                entries[1],
                &"z=overridden".encode_utf16().collect::<Vec<_>>()
            );
            assert_eq!(
                entries[2],
                &"_KEY=underscore".encode_utf16().collect::<Vec<_>>()
            );
            for pair in entries.windows(2) {
                // SAFETY: Explicit lengths bound each comparison to the initialized key.
                assert_eq!(
                    unsafe {
                        CompareStringOrdinal(
                            pair[0].as_ptr(),
                            name(pair[0]) as i32,
                            pair[1].as_ptr(),
                            name(pair[1]) as i32,
                            1,
                        )
                    },
                    1
                );
            }
            cmd.env_remove(&surrogate_lower);
            assert!(cmd.get_env(&surrogate_upper).is_none());

            for name in ["", "=", "==", "=A=B", "BAD=KEY", "BAD\0KEY", "=BAD\0KEY"] {
                let mut bad = cmd.clone();
                bad.env(name, "value");
                assert!(bad.windows_environment_block().is_err(), "{:?}", name);
            }
            cmd.env("STRING", "a\0b");
            assert!(cmd.windows_environment_block().is_err());

            // The process-side comparison must also handle arbitrary OsString
            // input when lookup happens before spawn validation.
            assert_eq!(cmd.get_env(""), None);
        }

        #[test]
        fn windows_env_block_accepts_hidden_variables_inherited_from_cmd() {
            let mut cmd = CommandBuilder::new("unused");
            cmd.env_clear();
            for (key, value) in [
                ("A", "1"),
                ("=ExitCode", "00000000"),
                ("=ExitCodeAscii", "0"),
                ("=C:", "C:\\w"),
                ("=::", "::\\"),
            ] {
                cmd.env(key, value);
            }
            let block = cmd.windows_environment_block().unwrap();
            let mut entries: Vec<String> = block
                .split(|c| *c == 0)
                .take(5)
                .map(String::from_utf16_lossy)
                .collect();
            entries.sort();
            assert_eq!(
                entries,
                [
                    "=::=::\\",
                    "=C:=C:\\w",
                    "=ExitCode=00000000",
                    "=ExitCodeAscii=0",
                    "A=1"
                ]
            );
            assert_eq!(&block[block.len() - 2..], [0, 0]);
        }

        #[test]
        fn windows_rejects_nuls_in_program_shell_argument_and_directory() {
            let mut cmd = CommandBuilder::new("cmd.exe\0unused");
            cmd.env_clear();
            assert!(cmd.prepare_windows_spawn().is_err());
            let mut cmd = CommandBuilder::new_default_prog();
            cmd.env_clear();
            assert_eq!(exe(&cmd), windows_system_shell().unwrap());
            cmd.env("ComSpec", "cmd.exe\0unused");
            assert!(cmd.prepare_windows_spawn().is_err());
            cmd.env_remove("ComSpec");
            cmd.get_argv_mut()
                .push(windows_system_shell().unwrap().into_os_string());
            cmd.arg("a\0b");
            assert!(cmd.prepare_windows_spawn().is_err());
            cmd.get_argv_mut().pop();
            cmd.cwd("C:\\\0unused");
            assert!(cmd.prepare_windows_spawn().is_err());
        }

        #[test]
        fn windows_snapshot_retains_inherited_values() {
            let cmd = CommandBuilder::new("unused");
            for key in ["PATH", "USERNAME", "ComSpec"] {
                assert_eq!(cmd.get_env(key), std::env::var_os(key).as_deref(), "{key}");
            }
        }

        #[test]
        fn windows_launches_with_explicitly_empty_environment() {
            use std::mem::zeroed;
            use std::ptr::null_mut;
            use winapi::um::handleapi::CloseHandle;
            use winapi::um::processthreadsapi::{
                CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION, STARTUPINFOW,
            };
            use winapi::um::synchapi::WaitForSingleObject;
            use winapi::um::winbase::{CREATE_UNICODE_ENVIRONMENT, WAIT_OBJECT_0};

            let root = Scratch::new();
            let mut cmd = CommandBuilder::new(windows_system_shell().unwrap());
            cmd.env_clear();
            cmd.cwd(&root.0);
            cmd.args([
                "/d",
                "/c",
                "if defined CARGO_PKG_AUTHORS (exit /b 13) else exit /b 37",
            ]);
            let mut spawn = cmd.prepare_windows_spawn().unwrap();
            // SAFETY: All-zero is a valid initial state for the two Win32 structs.
            let mut startup: STARTUPINFOW = unsafe { zeroed() };
            startup.cb = std::mem::size_of_val(&startup) as u32;
            let mut process: PROCESS_INFORMATION = unsafe { zeroed() };

            // SAFETY: All wide buffers are terminated and retained until the call returns.
            let created = unsafe {
                CreateProcessW(
                    spawn.exe.as_ptr(),
                    spawn.cmdline.as_mut_ptr(),
                    null_mut(),
                    null_mut(),
                    0,
                    CREATE_UNICODE_ENVIRONMENT,
                    spawn.environment.as_mut_ptr().cast(),
                    spawn.cwd.as_ptr(),
                    &mut startup,
                    &mut process,
                )
            };
            assert_ne!(created, 0, "{}", io::Error::last_os_error());
            let mut status = 0u32;
            // SAFETY: The child and thread handles belong only to this disposable test.
            let (wait, got_status) = unsafe {
                CloseHandle(process.hThread);
                let wait = WaitForSingleObject(process.hProcess, 10_000);
                if wait != WAIT_OBJECT_0 {
                    winapi::um::processthreadsapi::TerminateProcess(process.hProcess, 100);
                    WaitForSingleObject(process.hProcess, 10_000);
                }
                let got_status = GetExitCodeProcess(process.hProcess, &mut status);
                CloseHandle(process.hProcess);
                (wait, got_status)
            };
            assert_eq!(wait, WAIT_OBJECT_0);
            assert_ne!(got_status, 0);
            assert_eq!(status, 37);
        }
    }
}
