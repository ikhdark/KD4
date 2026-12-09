//! Shared by the bootstrap's commands: the canonical KDR root, a small JSON
//! reader, and a child process owned by a Windows job for KDR verification
//! captures. Compiles with plain rustc. Cargo admission is owned by the
//! sibling KD4 scripts/build/cargo_resources.py.
#![cfg_attr(
    not(any(kdr_runtime_verification, kdr_link_diagnostics)),
    allow(dead_code, unused_imports)
)]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::thread::sleep;
use std::time::{Duration, Instant};

const CLEANUP_GRACE: Duration = Duration::from_secs(15);
const CREATE_SUSPENDED: u32 = 0x4;
const CREATE_NO_WINDOW: u32 = 0x08000000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x80000;
const ATTR_HANDLE_LIST: usize = 0x00020002;
const ATTR_JOB_LIST: usize = 0x0002000d;
const JOB_BASIC_ACCOUNTING: i32 = 1;
const JOB_EXTENDED_LIMITS: i32 = 9;
const JOB_KILL_ON_CLOSE: u32 = 0x2000;
type Handle = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct Accounting {
    total_user: i64,
    total_kernel: i64,
    period_user: i64,
    period_kernel: i64,
    faults: u32,
    total: u32,
    active: u32,
    terminated: u32,
}

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    min_ws: usize,
    max_ws: usize,
    active_limit: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: [u64; 6],
    process_commit_limit: usize,
    job_commit_limit: usize,
    peak_process_commit: usize,
    peak_job_commit: usize,
}

#[repr(C)]
struct StartupInfo {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_chars: u32,
    y_chars: u32,
    fill_attribute: u32,
    flags: u32,
    show_window: u16,
    reserved_size: u16,
    reserved_bytes: *mut u8,
    stdin: Handle,
    stdout: Handle,
    stderr: Handle,
}

#[repr(C)]
struct StartupInfoEx {
    startup: StartupInfo,
    attributes: *mut c_void,
}

#[repr(C)]
#[derive(Default)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    pid: u32,
    tid: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateJobObjectW(security: Handle, name: *const u16) -> Handle;
    fn QueryInformationJobObject(
        job: Handle,
        kind: i32,
        dst: Handle,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn SetInformationJobObject(job: Handle, kind: i32, value: *const c_void, len: u32) -> i32;
    fn TerminateJobObject(job: Handle, status: u32) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn GetStdHandle(which: u32) -> Handle;
    fn GetConsoleCP() -> u32;
    fn SetLastError(error: u32);
    fn DuplicateHandle(
        from_process: Handle,
        src: Handle,
        to_process: Handle,
        dst: *mut Handle,
        rights: u32,
        inherit: i32,
        flags: u32,
    ) -> i32;
    fn InitializeProcThreadAttributeList(
        list: Handle,
        count: u32,
        flags: u32,
        len: *mut usize,
    ) -> i32;
    fn UpdateProcThreadAttribute(
        list: Handle,
        flags: u32,
        attr: usize,
        value: Handle,
        len: usize,
        previous: Handle,
        returned: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: Handle);
    fn CreateProcessW(
        program: *const u16,
        command_line: *mut u16,
        process_security: Handle,
        thread_security: Handle,
        inherit_handles: i32,
        flags: u32,
        environment: *const c_void,
        cwd: *const u16,
        startup: *const StartupInfo,
        process: *mut ProcessInformation,
    ) -> i32;
    fn ResumeThread(thread: Handle) -> u32;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn GetExitCodeProcess(handle: Handle, code: *mut u32) -> i32;
}


#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: Handle, output: *mut u8, size: u32, flags: u32) -> i32;
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message.into())
}

fn failure(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn win(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct OwnedHandle(Handle);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl OwnedHandle {
    fn from_win(handle: Handle) -> io::Result<Self> {
        if handle.is_null() || handle as isize == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut buf: Vec<_> = value.encode_wide().collect();
    if buf.contains(&0) {
        return Err(invalid("interior NUL in Windows process or file argument"));
    }
    buf.push(0);
    Ok(buf)
}

pub(crate) fn token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    let status = unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), 16, 2) };
    if status != 0 {
        return Err(failure(format!("BCryptGenRandom failed: {status:#x}")));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn read_job<T: Default>(job: &OwnedHandle, kind: i32) -> io::Result<T> {
    let mut value = T::default();
    win(unsafe {
        QueryInformationJobObject(
            job.0,
            kind,
            (&mut value as *mut T).cast(),
            size_of::<T>() as u32,
            null_mut(),
        )
    })?;
    Ok(value)
}

fn write_job<T>(job: &OwnedHandle, kind: i32, value: &T) -> io::Result<()> {
    win(unsafe {
        SetInformationJobObject(
            job.0,
            kind,
            (value as *const T).cast(),
            size_of::<T>() as u32,
        )
    })
}

fn create_job(name: Option<&str>) -> io::Result<OwnedHandle> {
    let name = name.map(|name| wide(OsStr::new(name))).transpose()?;
    unsafe { SetLastError(0) };
    let raw = unsafe { CreateJobObjectW(null_mut(), name.as_ref().map_or(null(), |n| n.as_ptr())) };
    let error = io::Error::last_os_error();
    let job = OwnedHandle::from_win(raw)?;
    if error.raw_os_error() == Some(183) {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "owning job already exists",
        ));
    }
    let mut value = ExtendedLimits::default();
    value.basic.flags = JOB_KILL_ON_CLOSE;
    write_job(&job, JOB_EXTENDED_LIMITS, &value)?;
    Ok(job)
}

pub(crate) fn json_string(s: &str) -> String {
    let mut r = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => r.push_str("\\\""),
            '\\' => r.push_str("\\\\"),
            '\0'..='\u{1f}' => r.push_str(&format!("\\u{:04x}", c as u32)),
            _ => r.push(c),
        }
    }
    r.push('"');
    r
}

// Read only the schema fields the pool owns, without linking a JSON dependency
// into its pre-Cargo bootstrap. Unknown values still have to be valid JSON.
struct Json<'a>(&'a str);

impl<'a> Json<'a> {
    fn space(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn take(&mut self, c: char) -> bool {
        self.space();
        if let Some(rest) = self.0.strip_prefix(c) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: char) -> io::Result<()> {
        if self.take(c) {
            Ok(())
        } else {
            Err(invalid(format!("expected JSON {c}")))
        }
    }

    fn string(&mut self) -> io::Result<String> {
        self.expect('"')?;
        let mut result = String::new();
        while let Some(c) = self.0.chars().next() {
            self.0 = &self.0[c.len_utf8()..];
            match c {
                '"' => return Ok(result),
                '\0'..='\u{1f}' => break,
                '\\' => {
                    let escaped = self
                        .0
                        .bytes()
                        .next()
                        .ok_or_else(|| invalid("incomplete JSON escape"))?;
                    if !escaped.is_ascii() {
                        break;
                    }
                    self.0 = &self.0[1..];
                    result.push(match escaped {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex()?;
                            let point = if (0xd800..=0xdbff).contains(&hi) {
                                self.0 = self
                                    .0
                                    .strip_prefix("\\u")
                                    .ok_or_else(|| invalid("invalid JSON surrogate pair"))?;
                                let lo = self.hex()?;
                                if !(0xdc00..=0xdfff).contains(&lo) {
                                    return Err(invalid("invalid JSON surrogate pair"));
                                }
                                0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                            } else {
                                hi
                            };
                            char::from_u32(point)
                                .ok_or_else(|| invalid("invalid JSON codepoint"))?
                        }
                        _ => break,
                    });
                }
                _ => result.push(c),
            }
        }
        Err(invalid("invalid JSON string"))
    }

    fn hex(&mut self) -> io::Result<u32> {
        let raw = self
            .0
            .get(..4)
            .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| invalid("invalid JSON unicode escape"))?;
        self.0 = &self.0[4..];
        Ok(u32::from_str_radix(raw, 16).unwrap())
    }

    fn digits(&mut self) -> usize {
        let len = self.0.bytes().take_while(u8::is_ascii_digit).count();
        self.0 = &self.0[len..];
        len
    }

    fn value(&mut self, depth: u8) -> io::Result<&'a str> {
        if depth == 32 {
            return Err(invalid("resource JSON exceeds nesting limit"));
        }
        self.space();
        let start = self.0;
        if start.starts_with('"') {
            self.string()?;
        } else if self.take('{') {
            if !self.take('}') {
                loop {
                    self.string()?;
                    self.expect(':')?;
                    self.value(depth + 1)?;
                    if self.take('}') {
                        break;
                    }
                    self.expect(',')?;
                }
            }
        } else if self.take('[') {
            if !self.take(']') {
                loop {
                    self.value(depth + 1)?;
                    if self.take(']') {
                        break;
                    }
                    self.expect(',')?;
                }
            }
        } else if let Some(literal) = ["true", "false", "null"]
            .into_iter()
            .find(|s| start.starts_with(s))
        {
            self.0 = &start[literal.len()..];
        } else {
            if let Some(rest) = self.0.strip_prefix('-') {
                self.0 = rest;
            }
            if let Some(rest) = self.0.strip_prefix('0') {
                self.0 = rest;
            } else if self.digits() == 0 {
                return Err(invalid("invalid JSON value"));
            }
            if let Some(rest) = self.0.strip_prefix('.') {
                self.0 = rest;
                if self.digits() == 0 {
                    return Err(invalid("invalid JSON decimal"));
                }
            }
            if let Some(rest) = self.0.strip_prefix(['e', 'E']) {
                self.0 = rest.strip_prefix(['+', '-']).unwrap_or(rest);
                if self.digits() == 0 {
                    return Err(invalid("invalid JSON exponent"));
                }
            }
        }
        Ok(&start[..start.len() - self.0.len()])
    }
}

#[cfg(kdr_runtime_verification)]
pub(crate) fn json_text(raw: &str) -> io::Result<String> {
    let mut input = Json(raw);
    let value = input.string()?;
    input.space();
    if !input.0.is_empty() {
        return Err(invalid("trailing JSON string data"));
    }
    Ok(value)
}

#[cfg(any(kdr_runtime_verification, kdr_request_census))]
pub(crate) fn json_array(raw: &str) -> io::Result<Vec<&str>> {
    let mut input = Json(raw);
    let mut values = Vec::new();
    input.expect('[')?;
    if !input.take(']') {
        loop {
            values.push(input.value(0)?);
            if input.take(']') {
                break;
            }
            input.expect(',')?;
        }
    }
    input.space();
    if !input.0.is_empty() {
        return Err(invalid("trailing JSON array data"));
    }
    Ok(values)
}

pub(crate) struct Fields<'a>(BTreeMap<String, &'a str>);

impl<'a> Fields<'a> {
    pub(crate) fn parse(raw: &'a str) -> io::Result<Self> {
        let mut input = Json(raw);
        let mut fields = BTreeMap::new();
        input.expect('{')?;
        if !input.take('}') {
            loop {
                let key = input.string()?;
                input.expect(':')?;
                if fields.insert(key, input.value(0)?).is_some() {
                    return Err(invalid("duplicate resource JSON field"));
                }
                if input.take('}') {
                    break;
                }
                input.expect(',')?;
            }
        }
        input.space();
        if !input.0.is_empty() {
            return Err(invalid("trailing resource JSON data"));
        }
        Ok(Self(fields))
    }

    pub(crate) fn raw(&self, key: &str) -> io::Result<&'a str> {
        self.0
            .get(key)
            .copied()
            .ok_or_else(|| invalid(format!("missing resource field {key}")))
    }
}

type Env = BTreeMap<String, OsString>;

pub(crate) fn canonical_main_root(repo: &Path) -> &Path {
    let named = |path: &Path, expected: &str| {
        path.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(expected))
    };
    if let Some(workspaces) = repo.parent().filter(|p| named(p, "workspaces"))
        && let Some(builds) = workspaces.parent()
        && let Some(parent) = builds.parent()
    {
        let main = if named(builds, ".builds") {
            Some(parent)
        } else if named(builds, "builds") && named(parent, ".local") {
            parent.parent()
        } else {
            None
        };
        if let Some(main) = main.filter(|p| named(p, "kdr")) {
            return main;
        }
    }
    repo
}

struct Attributes {
    // Use native alignment and do not move the backing allocation while the
    // attribute list contains pointers into it.
    storage: Vec<usize>,
}

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut length = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut length) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; length.div_ceil(size_of::<usize>())];
        win(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &mut length)
        })?;
        Ok(Self { storage })
    }

    fn ptr(&mut self) -> Handle {
        self.storage.as_mut_ptr().cast()
    }

    fn set(&mut self, key: usize, handles: &mut [Handle]) -> io::Result<()> {
        win(unsafe {
            UpdateProcThreadAttribute(
                self.ptr(),
                0,
                key,
                handles.as_mut_ptr().cast(),
                std::mem::size_of_val(handles),
                null_mut(),
                null_mut(),
            )
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.ptr()) };
    }
}

fn duplicate(handle: Handle) -> io::Result<OwnedHandle> {
    let mut result = null_mut();
    let current = unsafe { GetCurrentProcess() };
    win(unsafe { DuplicateHandle(current, handle, current, &mut result, 0, 1, 2) })?;
    Ok(OwnedHandle(result))
}

fn output_handle(which: u32, supplied: Option<&File>) -> io::Result<OwnedHandle> {
    if let Some(file) = supplied {
        return duplicate(file.as_raw_handle());
    }
    let handle = unsafe { GetStdHandle(which) };
    if handle.is_null() || handle as isize == -1 {
        let sink = OpenOptions::new().write(true).open("NUL")?;
        duplicate(sink.as_raw_handle())
    } else {
        duplicate(handle)
    }
}

fn quote_argument(out: &mut Vec<u16>, argument: &OsStr, always_quote: bool) -> io::Result<()> {
    let input = wide(argument)?;
    let input = &input[..input.len() - 1];
    let quoted = always_quote || input.is_empty() || input.iter().any(|&c| matches!(c, 32 | 9));
    if quoted {
        out.push(34);
    }
    let mut backslashes = 0;
    for &c in input {
        match c {
            92 => backslashes += 1,
            34 => {
                out.extend(std::iter::repeat_n(92, backslashes * 2 + 1));
                out.push(c);
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n(92, backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n(
        92,
        if quoted { backslashes * 2 } else { backslashes },
    ));
    if quoted {
        out.push(34);
    }
    Ok(())
}

fn resolve_program(program: &OsStr, cwd: Option<&Path>, env: &Env) -> io::Result<PathBuf> {
    let mut path = PathBuf::from(program);
    if path.extension().is_none() {
        path.set_extension("exe");
    }
    if path.is_absolute() {
        return Ok(path);
    }
    if path.components().count() > 1 {
        return std::path::absolute(cwd.unwrap_or(Path::new(".")).join(path));
    }
    if let Some(paths) = env.get("PATH") {
        for directory in std::env::split_paths(paths) {
            let candidate = directory.join(&path);
            if candidate.is_file() {
                return std::path::absolute(candidate);
            }
        }
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        format!("{} was not found in PATH", path.display()),
    ))
}

struct Child {
    process: OwnedHandle,
    thread: OwnedHandle,
    pid: u32,
}


impl Child {
    fn spawn_with_stderr(
        job: &OwnedHandle,
        program: &OsStr,
        args: &[OsString],
        cwd: Option<&Path>,
        env: &Env,
        stdout: Option<&File>,
        stderr: Option<&File>,
    ) -> io::Result<Self> {
        let exe = resolve_program(program, cwd, env)?;
        let exe = wide(exe.as_os_str())?;
        let cwd = cwd.map(|cwd| wide(cwd.as_os_str())).transpose()?;
        let mut line = Vec::new();
        quote_argument(&mut line, program, true)?;
        for arg in args {
            line.push(32);
            quote_argument(&mut line, arg, false)?;
        }
        line.push(0);
        let mut environment = Vec::new();
        for (name, value) in env {
            environment.extend(name.encode_utf16());
            environment.push(61);
            environment.extend(wide(value)?);
        }
        if environment.is_empty() {
            environment.push(0);
        }
        environment.push(0);

        let input = File::open("NUL")?;
        let stdin = duplicate(input.as_raw_handle())?;
        let stdout = output_handle((-11i32) as u32, stdout)?;
        let stderr = output_handle((-12i32) as u32, stderr)?;
        let mut handles = [stdin.0, stdout.0, stderr.0];
        let mut jobs = [job.0];
        // Associate at CreateProcess, not after spawn: abrupt bootstrap death
        // cannot strand an unowned suspended process.
        let mut attrs = Attributes::new(2)?;
        attrs.set(ATTR_HANDLE_LIST, &mut handles)?;
        attrs.set(ATTR_JOB_LIST, &mut jobs)?;
        let mut startup: StartupInfoEx = unsafe { zeroed() };
        startup.startup.cb = size_of::<StartupInfoEx>() as u32;
        startup.startup.flags = 0x100; // STARTF_USESTDHANDLES
        startup.startup.stdin = stdin.0;
        startup.startup.stdout = stdout.0;
        startup.startup.stderr = stderr.0;
        startup.attributes = attrs.ptr();
        let mut info = ProcessInformation::default();
        // Keep an attached console usable for stdout/err, but the separate
        // group disables Ctrl-C for the child. Only the owner handles cancellation.
        let console_flags = if unsafe { GetConsoleCP() } == 0 {
            CREATE_NO_WINDOW
        } else {
            CREATE_NEW_PROCESS_GROUP
        };
        win(unsafe {
            CreateProcessW(
                exe.as_ptr(),
                line.as_mut_ptr(),
                null_mut(),
                null_mut(),
                1,
                CREATE_SUSPENDED
                    | console_flags
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                cwd.as_ref().map_or(null(), |v| v.as_ptr()),
                &startup.startup,
                &mut info,
            )
        })?;
        Ok(Self {
            process: OwnedHandle(info.process),
            thread: OwnedHandle(info.thread),
            pid: info.pid,
        })
    }

    fn resume(&self) -> io::Result<()> {
        if unsafe { ResumeThread(self.thread.0) } == u32::MAX {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn wait(&self, interval: Duration) -> io::Result<Option<u32>> {
        match unsafe { WaitForSingleObject(self.process.0, interval.as_millis() as u32) } {
            0 => {
                let mut code = 0;
                win(unsafe { GetExitCodeProcess(self.process.0, &mut code) })?;
                Ok(Some(code))
            }
            258 => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

fn stop(job: &OwnedHandle, child: &Child) -> io::Result<()> {
    let start = Instant::now();
    let terminated = win(unsafe { TerminateJobObject(job.0, 1) });
    loop {
        let active = read_job::<Accounting>(job, JOB_BASIC_ACCOUNTING)?.active;
        if active == 0 && child.wait(Duration::ZERO)?.is_some() {
            return Ok(());
        }
        if start.elapsed() >= CLEANUP_GRACE {
            return Err(failure(format!(
                "owned job still has active processes (root pid {})",
                child.pid
            )));
        }
        if let Err(e) = terminated {
            return Err(e);
        }
        sleep(Duration::from_millis(20));
    }
}

#[cfg(any(kdr_runtime_verification, kdr_link_diagnostics))]
pub(crate) fn capture_verification(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    settings: &[(&str, OsString)],
    logs: [&File; 2],
    timeout: Duration,
    limit: u64,
) -> io::Result<u32> {
    let env = settings
        .iter()
        .map(|(key, value)| (key.to_ascii_uppercase(), value.clone()))
        .collect();
    let job = create_job(None)?;
    let child = Child::spawn_with_stderr(
        &job,
        program.as_os_str(),
        args,
        Some(cwd),
        &env,
        Some(logs[0]),
        Some(logs[1]),
    )?;
    let mut code = None;
    let mut settled = false;
    let result = (|| -> io::Result<u32> {
        child.resume()?;
        let start = Instant::now();
        loop {
            settled = code.is_some()
                && read_job::<Accounting>(&job, JOB_BASIC_ACCOUNTING)?.active == 0;
            // Sample after checking settlement so the final writes cannot race
            // this measurement and escape the capture limit.
            if logs[0].metadata()?.len() > limit || logs[1].metadata()?.len() > limit {
                return Err(invalid("KDR verification output limit exceeded"));
            }
            if let Some(exit) = code {
                if settled {
                    return Ok(exit);
                }
                sleep(Duration::from_millis(20));
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "KDR verification command exceeded its deadline",
                ));
            }
            if code.is_none() {
                code = child.wait(remaining.min(Duration::from_millis(20)))?;
            }
        }
    })();
    result.map_err(|primary| {
        // A termination-induced exit is not the original child outcome.
        let exit = code.or_else(|| child.wait(Duration::ZERO).ok().flatten());
        let cleanup = if settled { Ok(()) } else { stop(&job, &child) };
        let exit = exit.map(|code| format!("; child exited with code {code} before cleanup"));
        match (cleanup, exit) {
            (Err(cleanup), exit) => io::Error::new(
                cleanup.kind(),
                format!(
                    "KDR verification cleanup unconfirmed: {cleanup}; capture failure: {primary}{}",
                    exit.as_deref().unwrap_or_default()
                ),
            ),
            (Ok(()), Some(exit)) => io::Error::new(primary.kind(), format!("{primary}{exit}")),
            (Ok(()), None) => primary,
        }
    })
}
