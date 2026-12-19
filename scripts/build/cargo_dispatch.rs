//! Standalone Windows Cargo launcher. Install as cargo.exe beside cargo-real.exe
//! (the source-built Cargo) and a mandatory rustup-path.txt. The locator is one
//! UTF-8 line (optional BOM and CRLF): use "caller-path" for a shared installation,
//! or a fully qualified local rustup.exe path for isolated staging only.
//! Keep the shared directory, its ancestors, and all three files administrator-
//! controlled. Never put one user's Rustup path in a machine-wide locator or
//! run this launcher under another identity with that user's environment.
//! "caller-path" searches only the caller's absolute local PATH entries, never
//! implicitly the current directory or the launcher directory. The Rustup
//! installation, settings, and home are still those of the calling process.
//! Recovery: remove the dispatcher directory from PATH or invoke the original
//! Rustup cargo.exe proxy by absolute path. Do not replace that proxy in place.

use std::env;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{self, Command, ExitStatus, Output, Stdio};

const LOCATOR: &str = "rustup-path.txt";
const BRIDGE: &str = "KD4_CARGO_DISPATCH_BRIDGE";
const BRIDGE_ARG: &str = "--kd4-cargo-dispatch-environment-v1";
const HEADER: &[u8] = b"KD4 cargo environment v1\0";
// Rustup's Windows environment changes, except toolchain provenance: the
// bridge's "rustup run" is explicit even when the caller's selection wasn't.
const TOOLCHAIN_ENV: [&str; 6] = [
    "RUSTUP_TOOLCHAIN",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "RUST_RECURSION_COUNT",
    "LD_LIBRARY_PATH",
    "PATH",
];

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[repr(C)]
#[derive(Default, PartialEq, Eq)]
struct FileId {
    volume: u64,
    id: [u8; 16],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandleEx(
        file: *mut c_void,
        class: i32,
        info: *mut c_void,
        size: u32,
    ) -> i32;
}

// Cargo's own job begins inside cargo-real.exe. It cannot detect termination
// of this waiting dispatcher. Cover the probes and the real launch from birth,
// and, like Cargo, let surviving descendants outlive a normal return.
mod dispatch_job {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::ptr;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    // JOBOBJECT_EXTENDED_LIMIT_INFORMATION in Windows SDK field order.
    #[repr(C)]
    #[derive(Default)]
    struct Limits {
        process_and_job_time: [i64; 2],
        flags: u32,
        working_set: [usize; 2],
        active_processes: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
        io_counters: [u64; 6],
        memory_limits_and_peaks: [usize; 4],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
        fn GetCurrentProcess() -> RawHandle;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
        fn SetInformationJobObject(
            job: RawHandle,
            class: i32,
            info: *const Limits,
            size: u32,
        ) -> i32;
    }

    fn set_limits(job: &OwnedHandle, flags: u32) -> bool {
        let info = Limits {
            flags,
            ..Limits::default()
        };
        // The kernel copies the live, class-specific buffer synchronously.
        unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &info,
                std::mem::size_of::<Limits>() as u32,
            ) != 0
        }
    }

    pub struct Job(OwnedHandle);

    pub fn attach() -> Option<Job> {
        // Null attributes create an unnamed, non-inheritable handle. Keep
        // Cargo's best-effort behavior if an outer job forbids nested jobs.
        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw.is_null() {
            return None;
        }
        // The non-null returned handle is ours alone.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        if !set_limits(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
            || unsafe { AssignProcessToJobObject(raw, GetCurrentProcess()) } == 0
        {
            return None;
        }
        Some(Job(job))
    }

    impl Job {
        pub fn disarm(&self) {
            set_limits(&self.0, 0);
        }
    }
}

fn file_id(path: &Path) -> io::Result<FileId> {
    let file = File::open(path)?;
    let mut id = FileId::default();
    // FileIdInfo (18) writes a FILE_ID_INFO into the live, correctly sized
    // buffer. Comparing IDs also catches hard links, unlike canonicalization.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            18,
            (&mut id as *mut FileId).cast(),
            std::mem::size_of::<FileId>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(id)
    }
}

fn local_absolute(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    ) && path.is_absolute()
        && path.components().all(|part| match part {
            Component::Normal(name) => !name.encode_wide().any(|unit| unit == u16::from(b':')),
            Component::ParentDir => false,
            _ => true,
        })
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name()
        .is_some_and(|leaf| leaf.eq_ignore_ascii_case(name))
}

fn local_file(path: &Path) -> Result<PathBuf> {
    let resolved = path
        .canonicalize()
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if !local_absolute(&resolved) || !resolved.is_file() {
        return Err(format!("expected a local, regular file: {}", path.display()).into());
    }
    Ok(resolved)
}

fn sibling(dir: &Path, name: &str) -> Result<PathBuf> {
    let path = local_file(&dir.join(name))?;
    if path.parent() != Some(dir) || !named(&path, name) {
        return Err(format!("{name} must resolve to an immediate sibling of cargo.exe").into());
    }
    Ok(path)
}

fn rustup_exe(dir: &Path, launcher_id: &FileId, cargo_id: &FileId) -> Result<PathBuf> {
    let mut bytes = Vec::new();
    File::open(sibling(dir, LOCATOR)?)?
        .take(131_073)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 131_072 {
        return Err("rustup-path.txt exceeds its size limit".into());
    }
    let text = std::str::from_utf8(&bytes)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let line = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if line.is_empty() || line.chars().any(char::is_control) {
        return Err("rustup-path.txt must contain exactly one locator line".into());
    }

    let path = if line == "caller-path" {
        let search = env::var_os("PATH").unwrap_or_default();
        let mut found = None;
        for entry in env::split_paths(&search).filter(|entry| local_absolute(entry)) {
            let candidate = entry.join("rustup.exe");
            match fs::symlink_metadata(&candidate) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
                Ok(_) => {}
            }
            if entry.canonicalize()? == dir {
                continue;
            }
            found = Some(local_file(&candidate)?);
            break;
        }
        found.ok_or("no original rustup.exe found on the caller's absolute local PATH")?
    } else {
        let path = Path::new(line);
        if !local_absolute(path) || !named(path, "rustup.exe") {
            return Err("rustup-path.txt must name an absolute local rustup.exe".into());
        }
        local_file(path)?
    };
    let id = file_id(&path)?;
    if path.parent() == Some(dir)
        || !named(&path, "rustup.exe")
        || &id == launcher_id
        || &id == cargo_id
    {
        return Err(
            "rustup locator resolves to the dispatcher installation or a recursive alias".into(),
        );
    }
    Ok(path)
}

fn rustup_command(rustup: &Path) -> Command {
    let mut cmd = Command::new(rustup);
    cmd.env("RUSTUP_AUTO_INSTALL", "0")
        .env_remove("RUSTUP_COMPLETE")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    cmd
}

fn rustup_output(mut cmd: Command) -> Result<std::result::Result<Vec<u8>, ExitStatus>> {
    let Output { status, stdout, .. } = cmd.output()?;
    if status.success() {
        Ok(Ok(stdout))
    } else {
        // Some Rustup CLI diagnostics use stdout even on errors.
        // A closed diagnostic stream must not replace Rustup's exit code.
        let _ = io::stderr().write_all(&stdout);
        Ok(Err(status))
    }
}

fn active_toolchain(stdout: &[u8]) -> Result<(&str, &'static str)> {
    let line = std::str::from_utf8(stdout)?
        .strip_suffix('\n')
        .ok_or("rustup reported no active toolchain")?;
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.chars().any(char::is_control) {
        return Err("unexpected multiline Rustup active-toolchain output".into());
    }
    // Rustup displays "<toolchain> (<reason>)". Names and absolute path-based
    // toolchains may contain spaces, so don't split on whitespace.
    let exact = [
        (" (default)", "default"),
        (" (overridden by environment variable RUSTUP_TOOLCHAIN)", "env"),
    ];
    let contextual = [
        (" (directory override for '", "path-override"),
        (" (overridden by '", "toolchain-file"),
    ];
    let mut matches = exact
        .iter()
        .filter_map(|&(reason, source)| line.strip_suffix(reason).map(|name| (name, source)))
        .chain(contextual.iter().flat_map(|&(reason, source)| {
            line.match_indices(reason)
                .filter_map(move |(at, _)| line.ends_with("')").then_some((&line[..at], source)))
        }));
    match (matches.next(), matches.next()) {
        (Some((name, source)), None) if !name.is_empty() => Ok((name, source)),
        _ => Err("could not unambiguously read the active toolchain from Rustup".into()),
    }
}

fn bridge_write() -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(HEADER)?;
    for name in TOOLCHAIN_ENV {
        match env::var_os(name) {
            Some(value) => {
                let wide: Vec<_> = value.encode_wide().collect();
                out.write_all(&(wide.len() as u32).to_le_bytes())?;
                for unit in wide {
                    out.write_all(&unit.to_le_bytes())?;
                }
            }
            None => out.write_all(&u32::MAX.to_le_bytes())?,
        }
    }
    out.flush()
}

fn bridge_read(bytes: &[u8]) -> Option<[Option<OsString>; TOOLCHAIN_ENV.len()]> {
    let mut bytes = bytes.strip_prefix(HEADER)?;
    let mut vars = std::array::from_fn(|_| None);
    for var in &mut vars {
        let (len, rest) = bytes.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len);
        bytes = rest;
        if len != u32::MAX {
            let size = (len as usize).checked_mul(2)?;
            let chunk = bytes.get(..size)?;
            let wide: Vec<_> = chunk
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            if wide.contains(&0) {
                return None;
            }
            *var = Some(OsString::from_wide(&wide));
            bytes = &bytes[size..];
        }
    }
    bytes.is_empty().then_some(vars)
}

fn dispatch(job: &mut Option<dispatch_job::Job>) -> Result<i32> {
    let mut args = env::args_os().skip(1).peekable();
    let invoked = env::current_exe()?;
    if !named(&invoked, "cargo.exe") {
        return Err("the dispatcher executable must be named cargo.exe".into());
    }
    if let Some(mode) = env::var_os(BRIDGE) {
        if mode == "1"
            && args.next().as_deref() == Some(OsStr::new(BRIDGE_ARG))
            && args.next().is_none()
        {
            bridge_write()?;
            return Ok(0);
        }
        return Err("recursive dispatcher invocation or reserved environment variable".into());
    }

    let explicit = match args.next_if(|arg| arg.encode_wide().next() == Some(u16::from(b'+'))) {
        Some(arg) => {
            let text = arg
                .into_string()
                .map_err(|_| "the explicit +toolchain is not valid Unicode")?;
            if text.len() == 1 {
                return Err("expected a toolchain name after '+'".into());
            }
            Some(text)
        }
        None => None,
    };
    let launcher = local_file(&invoked)?;
    let dir = launcher
        .parent()
        .ok_or("cargo.exe has no installation directory")?;
    let cargo = sibling(dir, "cargo-real.exe")?;
    let launcher_id = file_id(&launcher)?;
    let cargo_id = file_id(&cargo)?;
    if launcher_id == cargo_id {
        return Err("cargo-real.exe is a recursive alias of cargo.exe".into());
    }
    let rustup = rustup_exe(dir, &launcher_id, &cargo_id)?;

    *job = dispatch_job::attach();
    let reported;
    let (toolchain, source) = if let Some(flag) = &explicit {
        (&flag[1..], "cli")
    } else {
        let mut cmd = rustup_command(&rustup);
        // A forwarding rustup.exe can re-enter cargo without being a file
        // alias. Unlike "run", "show" must never invoke even the bridge.
        cmd.env(BRIDGE, "probe").args(["show", "active-toolchain"]);
        reported = match rustup_output(cmd)? {
            Ok(bytes) => bytes,
            Err(status) => return Ok(exit_code(status)),
        };
        active_toolchain(&reported)?
    };

    // Rustup's "run" command takes UTF-8 arguments and prepends its proxy
    // directory to PATH. Probe only the native environment through Rustup,
    // then launch the real Cargo directly with the original UTF-16 arguments
    // and with this dispatcher ahead of the stock Cargo proxy for children.
    if launcher.to_str().is_none() {
        return Err("the launcher path must be valid Unicode for rustup run".into());
    }
    let mut probe = rustup_command(&rustup);
    if explicit.is_some() {
        probe.env_remove("RUSTUP_TOOLCHAIN");
    }
    // '--' prevents even an explicit toolchain string like "--install" from
    // ever becoming a Rustup option.
    probe
        .env(BRIDGE, "1")
        .args(["run", "--", toolchain])
        .arg(&launcher)
        .arg(BRIDGE_ARG);
    let bytes = match rustup_output(probe)? {
        Ok(bytes) => bytes,
        Err(status) => return Ok(exit_code(status)),
    };
    let vars = bridge_read(&bytes).ok_or("rustup run did not return the dispatcher environment")?;
    if vars[0].as_ref().is_none_or(|name| name.is_empty()) {
        return Err("rustup run did not set the selected toolchain".into());
    }

    let mut real = Command::new(&cargo);
    // Cargo install distinguishes implicit overrides from +toolchain. Do
    // not inherit a stale parent reason or report the bridge as the caller.
    real.env("RUSTUP_TOOLCHAIN_SOURCE", source);
    for (name, value) in TOOLCHAIN_ENV.iter().zip(vars) {
        if *name == "PATH" {
            let value = value.ok_or("rustup run did not set PATH")?;
            let paths = std::iter::once(dir.to_owned())
                .chain(env::split_paths(&value).filter(|entry| entry != dir));
            real.env(name, env::join_paths(paths)?);
        } else if let Some(value) = value {
            real.env(name, value);
        } else {
            real.env_remove(name);
        }
    }
    // Cargo forwards CARGO to build scripts and external subcommands. Use
    // this launcher by default so CARGO +toolchain continues to work, but
    // leave deliberate CARGO, RUSTC, RUSTDOC, and wrapper overrides alone.
    if env::var_os("CARGO").is_none() {
        real.env("CARGO", &launcher);
    }
    Ok(exit_code(real.args(args).status()?))
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

fn main() {
    // A pipe read or child wait can fail while the child is still alive.
    // Keep the job armed on those errors, through diagnostics and ExitProcess.
    // Closing an armed job here would also terminate the dispatcher itself.
    let mut job = None;
    match dispatch(&mut job) {
        Ok(code) => {
            if let Some(job) = &job {
                job.disarm();
            }
            process::exit(code);
        }
        Err(err) => {
            let _ = writeln!(io::stderr(), "cargo dispatcher: {err}");
            process::exit(1);
        }
    }
}
