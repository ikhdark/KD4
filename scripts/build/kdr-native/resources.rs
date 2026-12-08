//! Windows owner for the KDR/KD4 Cargo resource pool. Compiles with plain
//! rustc so that installing/building the Cargo application is not a prerequisite.
//! The shared schema, Windows accounting and admission rules come from the
//! sibling KD4 scripts/build/cargo_resources.py and scripts/common/process_owner.py.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PREFIX: &str = "CODEX_CARGO_BUILD_";
const JOB_PREFIX: &str = "Global\\CodexCargoResource-";
const COORDINATION_GRACE: Duration = Duration::from_secs(10);
const CLEANUP_GRACE: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(250);
const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x00200000;
const WAITER_ACTIVE_GRACE: Duration = COORDINATION_GRACE.saturating_add(Duration::from_secs(2));
const CREATE_SUSPENDED: u32 = 0x4;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
const CREATE_NO_WINDOW: u32 = 0x08000000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x80000;
const ATTR_HANDLE_LIST: usize = 0x00020002;
const ATTR_JOB_LIST: usize = 0x0002000d;
const JOB_BASIC_ACCOUNTING: i32 = 1;
const JOB_EXTENDED_LIMITS: i32 = 9;
const JOB_CPU_RATE: i32 = 15;
const JOB_MEMORY_USAGE: i32 = 28;
const JOB_LIMIT_PRIORITY_CLASS: u32 = 0x20;
const JOB_KILL_ON_CLOSE: u32 = 0x2000;
const JOB_CPU_HARD_CAP: u32 = 5;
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

#[repr(C)]
#[derive(Default)]
struct PerformanceInfo {
    cb: u32,
    commit: usize,
    commit_limit: usize,
    commit_peak: usize,
    physical: usize,
    physical_available: usize,
    cache: usize,
    kernel_total: usize,
    kernel_paged: usize,
    kernel_nonpaged: usize,
    page: usize,
    handles: u32,
    processes: u32,
    threads: u32,
}

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
#[derive(Default)]
struct SystemTimeUtc {
    year: u16,
    month: u16,
    weekday: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    millis: u16,
}

impl FileTime {
    fn ticks(&self) -> u64 {
        (u64::from(self.high) << 32) | u64::from(self.low)
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateJobObjectW(security: Handle, name: *const u16) -> Handle;
    fn OpenJobObjectW(access: u32, inherit: i32, name: *const u16) -> Handle;
    fn QueryInformationJobObject(
        job: Handle,
        kind: i32,
        dst: Handle,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn SetInformationJobObject(job: Handle, kind: i32, value: *const c_void, len: u32) -> i32;
    fn TerminateJobObject(job: Handle, status: u32) -> i32;
    fn IsProcessInJob(process: Handle, job: Handle, result: *mut i32) -> i32;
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
    fn GetProcessTimes(
        handle: Handle,
        created: *mut FileTime,
        exited: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn GetActiveProcessorCount(group: u16) -> u32;
    fn GetActiveProcessorGroupCount() -> u16;
    fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    fn GetSystemTime(utc: *mut SystemTimeUtc);
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: Handle, size: u32, returned: *mut u32) -> i32;
}

#[link(name = "psapi")]
unsafe extern "system" {
    fn GetPerformanceInfo(info: *mut PerformanceInfo, cb: u32) -> i32;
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

fn valid_token(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_directory(root: &Path) -> io::Result<()> {
    for path in root.ancestors() {
        if path.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_attributes() & REPARSE != 0 => {
                return Err(invalid(format!(
                    "resource state cannot use a reparse point: {}",
                    path.display()
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(invalid(format!(
                    "resource state must be in a directory: {}",
                    path.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    fs::create_dir_all(root)
}

fn verify_direct_file(file: &File, path: &Path) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err(invalid(format!("not a direct resource file: {}", path.display())));
    }
    Ok(())
}

fn exclusive(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => {
            verify_direct_file(&file, path)?;
            Ok(Some(file))
        }
        Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn boot_id() -> Option<&'static str> {
    // SystemBootEnvironmentInformation starts with the kernel boot GUID.
    // Unsupported/failed queries prove nothing and cannot release custody.
    static BOOT_ID: OnceLock<Option<String>> = OnceLock::new();
    BOOT_ID.get_or_init(|| {
        let mut information = [0u64; 8];
        let mut returned = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                90,
                information.as_mut_ptr().cast(),
                size_of::<[u64; 8]>() as u32,
                &mut returned,
            )
        };
        (status >= 0 && returned >= 16 && information[..2] != [0, 0])
            .then(|| format!("{:016x}{:016x}", information[0], information[1]))
    }).as_deref()
}

static CANCELLED: AtomicBool = AtomicBool::new(false);
static RUN_LOCK: Mutex<()> = Mutex::new(());
static CONTROL_HANDLER: OnceLock<Result<(), i32>> = OnceLock::new();

extern "system" fn console_control(kind: u32) -> i32 {
    if matches!(kind, 0 | 1) {
        CANCELLED.store(true, Ordering::Release);
        1
    } else {
        0 // Job kill-on-close also applies if the bootstrap itself is killed.
    }
}

fn check_cancel() -> io::Result<()> {
    if CANCELLED.load(Ordering::Acquire) {
        Err(io::Error::new(
            ErrorKind::Interrupted,
            "Cargo build cancelled",
        ))
    } else {
        Ok(())
    }
}

fn register_control_handler() -> io::Result<()> {
    match CONTROL_HANDLER.get_or_init(|| {
        win(unsafe { SetConsoleCtrlHandler(Some(console_control), 1) })
            .map_err(|e| e.raw_os_error().unwrap_or(1))
    }) {
        Ok(()) => Ok(()),
        Err(code) => Err(io::Error::from_raw_os_error(*code)),
    }
}

fn coordination(root: &Path, grace: Duration, cancellable: bool) -> io::Result<File> {
    let started = Instant::now();
    let mut delay = Duration::from_micros(18_000 + u64::from(std::process::id() % 17) * 250);
    let path = root.join("coordination.lock");
    loop {
        if cancellable {
            check_cancel()?;
        }
        if let Some(handle) = exclusive(&path)? {
            return Ok(handle);
        }
        let remaining = grace.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "build resource coordination lock did not become free",
            ));
        }
        sleep(delay.min(remaining));
        delay = (delay + delay / 2).min(Duration::from_millis(100));
    }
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

fn open_job(name: &str) -> io::Result<Option<OwnedHandle>> {
    let name = wide(OsStr::new(name))?;
    match OwnedHandle::from_win(unsafe { OpenJobObjectW(6, 0, name.as_ptr()) }) {
        Ok(handle) => Ok(Some(handle)),
        Err(e) if e.raw_os_error() == Some(2) => Ok(None),
        Err(e) => Err(e),
    }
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
            "owning Cargo job already exists",
        ));
    }
    let mut value = ExtendedLimits::default();
    value.basic.flags = JOB_KILL_ON_CLOSE;
    write_job(&job, JOB_EXTENDED_LIMITS, &value)?;
    Ok(job)
}

fn set_rate(job: &OwnedHandle, rate: u32) -> io::Result<()> {
    let needed = [JOB_CPU_HARD_CAP, rate];
    if read_job::<[u32; 2]>(job, JOB_CPU_RATE).ok() != Some(needed) {
        write_job(job, JOB_CPU_RATE, &needed)?;
    }
    Ok(())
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

    fn number(&self, key: &str) -> io::Result<u64> {
        self.raw(key)?
            .parse()
            .map_err(|_| invalid(format!("invalid resource field {key}")))
    }

    fn bool(&self, key: &str) -> io::Result<bool> {
        self.raw(key)?
            .parse()
            .map_err(|_| invalid(format!("invalid resource field {key}")))
    }
}

fn atomic_write(path: &Path, contents: &str, create_only: bool) -> io::Result<()> {
    let pending = path.with_file_name(format!(".resource-{}.tmp", token()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let written = (|| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    })();
    drop(file);
    let publish = written.and_then(|()| {
        if create_only {
            fs::hard_link(&pending, path)
        } else {
            for delay in [10, 20, 40, 80, 100, 0] {
                match fs::rename(&pending, path) {
                    Err(e) if delay > 0 && matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                        sleep(Duration::from_millis(delay))
                    }
                    result => return result,
                }
            }
            unreachable!()
        }
    });
    let _ = fs::remove_file(pending);
    publish
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

type Env = BTreeMap<String, OsString>;

fn environment(command: &Command) -> io::Result<Env> {
    let mut map = BTreeMap::new();
    for (name, value) in std::env::vars_os() {
        let name = name
            .to_str()
            .ok_or_else(|| invalid("invalid Unicode in Windows environment name"))?;
        map.insert(name.to_uppercase(), value);
    }
    for (name, value) in command.get_envs() {
        let name = name
            .to_str()
            .ok_or_else(|| invalid("invalid Unicode in Windows environment name"))?;
        let name = name.to_uppercase();
        if name.is_empty() || name.contains('=') {
            return Err(invalid(format!(
                "invalid Windows environment name {name:?}"
            )));
        }
        if let Some(value) = value {
            map.insert(name, value.to_owned());
        } else {
            map.remove(&name);
        }
    }
    Ok(map)
}

fn setting<'a>(env: &'a Env, suffix: &str) -> Option<&'a OsStr> {
    env.get(&format!("{PREFIX}{suffix}"))
        .map(OsString::as_os_str)
}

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

/// The checkout whose pool and settings a build in `repo` uses. Admission is
/// for the whole machine, so a linked Git worktree joins the checkout that owns
/// its repository: it has neither the untracked settings file nor a pool of
/// its own.
fn pool_owner(repo: &Path) -> PathBuf {
    let main = canonical_main_root(repo);
    let owner = || -> Option<PathBuf> {
        // An ordinary checkout has a .git directory and is its own owner.
        let pointer = fs::read_to_string(main.join(".git")).ok()?;
        let linked = main.join(pointer.strip_prefix("gitdir:")?.trim());
        let common = fs::read_to_string(linked.join("commondir")).ok()?;
        let common = std::path::absolute(linked.join(common.trim())).ok()?;
        if common.file_name()? != ".git" {
            return None;
        }
        common.parent().map(Path::to_path_buf)
    };
    owner().unwrap_or_else(|| main.to_path_buf())
}

fn resource_root(repo: &Path, env: &Env) -> io::Result<PathBuf> {
    if let Some(root) = setting(env, "RESOURCE_ROOT") {
        let root = Path::new(root);
        if !root.is_absolute() {
            return Err(invalid(format!(
                "{PREFIX}RESOURCE_ROOT must be an absolute path (got {})",
                root.display()
            )));
        }
        return std::path::absolute(root);
    }
    let main = pool_owner(repo);
    let current = main.join(".local/builds/resources");
    let previous = main.join(".builds/resources");
    let obsolete = main.join(".local/benchmarks/builds");
    if obsolete.try_exists()? {
        return Err(invalid(format!(
            "managed build storage must be moved from {} to {}; refusing a second resource pool",
            obsolete.display(),
            current.parent().expect("resource root has a parent").display()
        )));
    }
    if previous.try_exists()? {
        if !current.try_exists()? {
            return Ok(previous); // Existing pool remains authoritative until relocated.
        }
        if fs::canonicalize(&previous)? != fs::canonicalize(&current)? {
            return Err(invalid(
                "separate legacy and current Cargo resource pools exist; refusing split admission",
            ));
        }
    }
    Ok(current)
}

// The number applies only where no KD4 checkout supplies the shared file.
// Keep it equal to that file's value: admission applies the strictest policy
// among the active builds, so one build that falls back to a tighter number
// queues every other build with it.
const POLICY_KEYS: [(&str, &str, u64); 8] = [
    ("maxActive", "MAX_ACTIVE", 10),
    ("maxCold", "MAX_COLD", 10),
    ("cpuPercent", "CPU_PERCENT", 100),
    ("memoryPerJobBytes", "MEMORY_PER_JOB_MIB", 256),
    ("coldBaseBytes", "COLD_BASE_MIB", 4096),
    ("warmBaseBytes", "WARM_BASE_MIB", 2048),
    ("physicalReserveBytes", "PHYSICAL_RESERVE_MIB", 2048),
    ("commitReserveBytes", "COMMIT_RESERVE_MIB", 2048),
];

#[derive(Clone, Copy)]
struct Policy {
    max_active: u64,
    max_cold: u64,
    cpu_percent: u64,
    per_job: u64,
    cold_base: u64,
    warm_base: u64,
    physical_reserve: u64,
    commit_reserve: u64,
}

impl Policy {
    fn from_values(
        [
            max_active,
            max_cold,
            cpu_percent,
            per_job,
            cold_base,
            warm_base,
            physical_reserve,
            commit_reserve,
        ]: [u64; 8],
    ) -> io::Result<Self> {
        if cpu_percent > 100
            || [
                max_active,
                max_cold,
                cpu_percent,
                per_job,
                cold_base,
                warm_base,
                physical_reserve,
                commit_reserve,
            ]
            .contains(&0)
        {
            return Err(invalid("out-of-range Cargo resource policy"));
        }
        Ok(Self {
            max_active,
            max_cold,
            cpu_percent,
            per_job,
            cold_base,
            warm_base,
            physical_reserve,
            commit_reserve,
        })
    }

    fn read(raw: &str) -> io::Result<Self> {
        let fields = Fields::parse(raw)?;
        let mut values = [0; 8];
        for (slot, (name, _, _)) in values.iter_mut().zip(POLICY_KEYS) {
            *slot = fields.number(name)?;
        }
        Self::from_values(values)
    }

    fn load(repo: &Path, env: &Env) -> io::Result<Self> {
        let main = pool_owner(repo);
        let local = main.join("scripts/build/build-resources.toml");
        let legacy_local = main.join("codex-rs/rust-settings/build-resources.toml");
        let kd4 = main
            .parent()
            .ok_or_else(|| invalid("missing KD4 checkout parent"))?
            .join("KD4");
        let sibling = kd4.join("scripts/build/build-resources.toml");
        let legacy_sibling = kd4.join("codex-rs/rust-settings/build-resources.toml");
        let mut defaults = BTreeMap::new();
        let mut source = None;
        for path in [local, legacy_local, sibling, legacy_sibling] {
            match fs::read_to_string(&path) {
                Ok(toml) => {
                    // This particular shared settings document is a flat list of
                    // integer assignments; unsupported forms fail closed.
                    for line in toml.lines() {
                        let line = line.split('#').next().unwrap_or("").trim();
                        if line.is_empty() {
                            continue;
                        }
                        let (key, value) = line.split_once('=').ok_or_else(|| {
                            invalid(format!("invalid build policy in {}", path.display()))
                        })?;
                        let key = key.trim();
                        let raw = value.trim();
                        let digits = raw.strip_prefix('+').unwrap_or(raw);
                        if key.is_empty()
                            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                            || digits.is_empty()
                            || digits.len() > 1 && digits.starts_with('0')
                            || digits.split('_').any(|part| {
                                part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit())
                            })
                        {
                            return Err(invalid(format!(
                                "invalid build policy in {}",
                                path.display()
                            )));
                        }
                        let value: u64 = raw.replace('_', "").parse().map_err(|_| {
                            invalid(format!("invalid value for {key} in {}", path.display()))
                        })?;
                        if defaults.insert(key.to_owned(), value).is_some() {
                            return Err(invalid(format!(
                                "duplicate build policy {key} in {}",
                                path.display()
                            )));
                        }
                    }
                    source = Some(path);
                    break;
                }
                Err(e) => {
                    if e.kind() == ErrorKind::NotFound {
                        match fs::symlink_metadata(&path) {
                            Err(meta) if meta.kind() == ErrorKind::NotFound => continue,
                            _ => {}
                        }
                    }
                    return Err(io::Error::new(e.kind(), format!(
                        "cannot read Cargo resource policy {}: {e}",
                        path.display()
                    )));
                }
            }
        }
        let mut values = [0u64; 8];
        for (i, (_, name, default)) in POLICY_KEYS.into_iter().enumerate() {
            let fallback = if i == 1 { values[0] } else { default };
            let mut label = format!("{PREFIX}{name}");
            let value = match setting(env, name) {
                Some(raw) => raw.to_str().and_then(|s| s.trim().parse::<u64>().ok()),
                None => {
                    if let Some(value) = defaults.get(name) {
                        label = format!("{name} in {}", source.as_ref().unwrap().display());
                        Some(*value)
                    } else {
                        Some(fallback)
                    }
                }
            };
            values[i] = value
                .filter(|value| *value != 0 && (i != 2 || *value <= 100))
                .and_then(|value| {
                    if i >= 3 {
                        value.checked_mul(1024 * 1024)
                    } else {
                        Some(value)
                    }
                })
                .ok_or_else(|| invalid(format!("{label} is outside its supported range")))?;
        }
        Self::from_values(values)
    }

    fn json(self) -> String {
        let values = [
            self.max_active,
            self.max_cold,
            self.cpu_percent,
            self.per_job,
            self.cold_base,
            self.warm_base,
            self.physical_reserve,
            self.commit_reserve,
        ];
        let fields: Vec<_> = POLICY_KEYS
            .into_iter()
            .zip(values)
            .map(|((name, _, _), value)| format!("\"{name}\":{value}"))
            .collect();
        format!("{{{}}}", fields.join(","))
    }
}

#[derive(Clone, Copy)]
struct Request {
    cold: bool,
    policy: Policy,
}

impl Request {
    fn read(fields: &Fields<'_>) -> io::Result<Self> {
        if fields.number("schemaVersion")? != 1 {
            return Err(invalid("unrecognized build resource schema version"));
        }
        Ok(Self {
            cold: fields.bool("cold")?,
            policy: Policy::read(fields.raw("policy")?)?,
        })
    }

    fn base(self) -> u64 {
        if self.cold {
            self.policy.cold_base
        } else {
            self.policy.warm_base
        }
    }

    fn reservation(self, jobs: u64) -> u64 {
        self.base()
            .saturating_add(jobs.saturating_mul(self.policy.per_job))
    }
}

struct Row {
    token: String,
    request: Request,
    jobs: u64,
    reserved: u64,
    admitted: Option<f64>,
    quarantined: bool,
}

impl Row {
    fn read(path: &Path, token: &str) -> io::Result<Self> {
        Self::read_with_boot_id(path, token).map(|(row, _)| row)
    }

    fn read_with_boot_id(path: &Path, token: &str) -> io::Result<(Self, Option<String>)> {
        let file = OpenOptions::new().read(true).custom_flags(OPEN_REPARSE_POINT).open(path)?;
        verify_direct_file(&file, path)?;
        let mut raw = String::new();
        file.take(65_537).read_to_string(&mut raw)?;
        if raw.len() > 65_536 {
            return Err(invalid("oversized build resource lease"));
        }
        let fields = Fields::parse(&raw)?;
        let request = Request::read(&fields)?;
        let name = Json(fields.raw("jobName")?).string()?;
        let jobs = fields.number("jobs")?;
        let reserved = fields.number("reservedBytes")?;
        if name != format!("{JOB_PREFIX}{token}") || jobs == 0
            || reserved < request.reservation(jobs)
        {
            return Err(invalid("invalid build resource job or reservation"));
        }
        let boot = fields.0.get("bootId").and_then(|s| Json(s).string().ok())
            .filter(|id| valid_token(id));
        let row = Self {
            token: token.to_owned(),
            request,
            jobs,
            reserved,
            admitted: fields
                .0
                .get("admittedAt")
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|s| s.is_finite()),
            quarantined: match fields.0.get("quarantined").copied() {
                None | Some("false" | "null") => false,
                Some("true") => true,
                Some(_) => return Err(invalid("invalid build resource quarantine flag")),
            },
        };
        Ok((row, boot))
    }

    fn name(&self) -> String {
        format!("{JOB_PREFIX}{}", self.token)
    }

    fn for_accounting(mut self) -> Self {
        if self.quarantined {
            self.admitted = None; // Do not assume settlement of unused reservations.
        }
        self
    }

    fn json(&self) -> String {
        format!(
            "{{\"schemaVersion\":1,\"pid\":{},\"jobName\":{},\"cold\":{},\"jobs\":{},\"reservedBytes\":{},\"admittedAt\":{},\"quarantined\":{},\"policy\":{},\"bootId\":{}}}\n",
            std::process::id(),
            json_string(&self.name()),
            self.request.cold,
            self.jobs,
            self.reserved,
            self.admitted.unwrap_or(0.0),
            self.quarantined,
            self.request.policy.json(),
            boot_id().map(json_string).unwrap_or_else(|| "null".to_owned())
        )
    }
}

// Called with coordination held. Reconcile valid rows independently; unknown
// reservations block new admission and any rate change based on an incomplete pool.
fn active(root: &Path) -> io::Result<(Vec<Row>, bool)> {
    let mut paths = Vec::new();
    let mut issues = Vec::new();
    for entry in fs::read_dir(root)? {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(error) => issues.push(format!("{}: {error}", root.display())),
        }
    }
    paths.sort_unstable();
    let mut rows = Vec::new();
    let mut reclaimed = false;
    for path in paths {
        if path
            .extension()
            .is_none_or(|s| !s.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        match reconcile_row(&path) {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => reclaimed = true,
            Err(error) => issues.push(format!("{}: {error}", path.display())),
        }
    }
    if !issues.is_empty() {
        return Err(failure(format!(
            "unknown Cargo resource reservations; retained and refusing new admission: {}",
            issues.join("; ")
        )));
    }
    Ok((rows, reclaimed))
}

fn reconcile_row(path: &Path) -> io::Result<Option<Row>> {
    let token = path
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| valid_token(s))
        .ok_or_else(|| invalid("unrecognized Cargo resource lease filename"))?;
    let (row, _) = Row::read_with_boot_id(path, token)?;
    let lock = path.with_extension("lock");
    let Some(lease) = exclusive(&lock)? else {
        return Ok(Some(row.for_accounting()));
    };
    // The producer can atomically publish quarantine without coordination
    // while holding the lease. Only the locked reread can authorize recovery.
    let (row, recorded_boot) = Row::read_with_boot_id(path, token)?;
    match open_job(&row.name())? {
        Some(job) if read_job::<Accounting>(&job, JOB_BASIC_ACCOUNTING)?.active != 0 => {
            return Ok(Some(row.for_accounting()));
        }
        None if row.quarantined
            && !recorded_boot.as_deref().zip(boot_id()).is_some_and(|(old, now)| old != now) =>
        {
            // A vanished name after last-handle close does not prove an
            // unconfirmed process tree exited. Keep legacy/same-boot rows.
            return Ok(Some(row.for_accounting()));
        }
        _ => {}
    }
    remove(path)?;
    drop(lease);
    remove(&lock)?;
    Ok(None)
}

fn pool_rate(rows: &[Row]) -> u32 {
    cpu_rate(
        rows.iter()
            .map(|r| r.request.policy.cpu_percent)
            .min()
            .unwrap_or(100),
        rows.len(),
    )
}

fn cpu_rate(percent: u64, builds: usize) -> u32 {
    if percent >= 100 {
        10_000
    } else {
        (percent * 100 / builds.max(1) as u64).max(1) as u32
    }
}

fn rebalance(rows: &[Row]) -> io::Result<()> {
    let rate = pool_rate(rows);
    for row in rows {
        if let Some(job) = open_job(&row.name())? {
            set_rate(&job, rate)?;
        }
    }
    Ok(())
}

struct Memory {
    commit: u64,
    limit: u64,
    physical: u64,
    available: u64,
}

impl Memory {
    fn sample() -> io::Result<Self> {
        let mut info = PerformanceInfo {
            cb: size_of::<PerformanceInfo>() as u32,
            ..Default::default()
        };
        win(unsafe { GetPerformanceInfo(&mut info, size_of::<PerformanceInfo>() as u32) })?;
        let bytes = |n: usize| (n as u64).saturating_mul(info.page as u64);
        Ok(Self {
            commit: bytes(info.commit),
            limit: bytes(info.commit_limit),
            physical: bytes(info.physical),
            available: bytes(info.physical_available),
        })
    }

    fn json(&self) -> String {
        format!(
            "{{\"commitBytes\":{},\"commitLimitBytes\":{},\"physicalBytes\":{},\"availablePhysicalBytes\":{}}}",
            self.commit, self.limit, self.physical, self.available
        )
    }
}

fn host_count() -> u64 {
    u64::from(unsafe { GetActiveProcessorCount(0xffff) }).max(1)
}

fn system_times() -> Option<(u64, u64)> {
    // GetSystemTimes on a multigroup host covers only this thread's group.
    // Do not scale that reading to host capacity as if it covered all groups.
    if unsafe { GetActiveProcessorGroupCount() } != 1 {
        return None;
    }
    let [mut idle, mut kernel, mut user] = [
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    ];
    win(unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) }).ok()?;
    Some((idle.ticks(), kernel.ticks().saturating_add(user.ticks())))
}

fn idle_processors(
    before: Option<(u64, u64)>,
    after: Option<(u64, u64)>,
    logical: u64,
) -> Option<u64> {
    let (a, b) = before?;
    let (x, y) = after?;
    let total = y.checked_sub(b).filter(|&n| n != 0)?;
    Some((logical.saturating_mul(x.saturating_sub(a)) / total).min(logical))
}

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn pending_claim(rows: &[Row], wall: f64) -> io::Result<(u64, u64)> {
    let mut future = 0u64;
    let mut settled = 0u64;
    for row in rows {
        let used = if let Some(job) = open_job(&row.name())? {
            read_job::<[u64; 2]>(&job, JOB_MEMORY_USAGE)?[0]
        } else {
            0
        };
        let unused = row.reserved.saturating_sub(used);
        future = future.saturating_add(unused);
        if let Some(admitted) = row.admitted {
            settled = settled.saturating_add(
                (unused as f64 * ((wall - admitted) / 180.0).clamp(0.0, 1.0)) as u64,
            );
        }
    }
    Ok((future, settled))
}

struct Capacity<'a> {
    memory: &'a Memory,
    future: u64,
    settled: u64,
    logical: u64,
    idle: Option<u64>,
}

impl Capacity<'_> {
    fn admit(
        &self,
        own: Request,
        rows: &[Request],
        ahead_reserved: u64,
    ) -> Result<u64, &'static str> {
        let mut physical_reserve = own.policy.physical_reserve;
        let mut commit_reserve = own.policy.commit_reserve;
        let mut cpu_percent = own.policy.cpu_percent;
        let mut max_active = own.policy.max_active;
        let mut max_cold = own.policy.max_cold;
        let mut cold = 0;
        for row in rows {
            physical_reserve = physical_reserve.max(row.policy.physical_reserve);
            commit_reserve = commit_reserve.max(row.policy.commit_reserve);
            cpu_percent = cpu_percent.min(row.policy.cpu_percent);
            max_active = max_active.min(row.policy.max_active);
            max_cold = max_cold.min(row.policy.max_cold);
            cold += u64::from(row.cold);
        }
        if rows.len() as u64 >= max_active {
            return Err("active_build_limit");
        }
        if own.cold && cold >= max_cold {
            return Err("cold_build_limit");
        }
        let physical = i128::from(self.memory.available) - i128::from(physical_reserve)
            + i128::from(self.settled);
        let commit = i128::from(self.memory.limit)
            - i128::from(self.memory.commit)
            - i128::from(commit_reserve);
        let available = physical.min(commit) - i128::from(self.future) - i128::from(ahead_reserved);
        let share = self.logical * cpu_percent / 100;
        let mut jobs = (share / (rows.len() as u64 + 1)).max(1);
        if let Some(idle) = self.idle.filter(|_| cpu_percent >= 100) {
            jobs = jobs.max(idle.min(share / 2));
        }
        let memory_jobs = (available - i128::from(own.base())) / i128::from(own.policy.per_job);
        if memory_jobs < 1 {
            return Err("physical_or_commit_headroom");
        }
        Ok(jobs.min(memory_jobs.min(i128::from(u64::MAX)) as u64))
    }
}

fn ticket_sequence(name: &str) -> Option<u128> {
    let digits = name.get(..20)?;
    let token = name.get(21..53)?;
    if name.get(20..21) != Some("-")
        || name.get(53..) != Some(".json")
        || !valid_token(token)
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    digits.parse().ok()
}

fn allocate_ticket(folder: &Path, token: &str) -> io::Result<PathBuf> {
    safe_directory(folder)?;
    let sequence = folder.join("sequence");
    let mut previous = match fs::read_to_string(&sequence) {
        Ok(raw) => raw
            .trim()
            .parse::<u128>()
            .map_err(|_| invalid("invalid Cargo waiter sequence"))?,
        Err(e) if e.kind() == ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    // KD4's older writer uses wall-time filenames, not sequence. Include
    // those filenames even after a new participant installed a sequence.
    for entry in fs::read_dir(folder)? {
        if let Some(number) = entry?.file_name().to_str().and_then(ticket_sequence) {
            previous = previous.max(number);
        }
    }
    if previous >= 10_u128.pow(20) - 1 {
        return Err(invalid("invalid Cargo waiter sequence"));
    }
    let order = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .max(previous + 1);
    atomic_write(&sequence, &format!("{order}\n"), false)?;
    Ok(folder.join(format!("{order:020}-{token}.json")))
}

fn older_waiters(
    own: &Path,
    prune_newer: bool,
    clock: impl FnOnce() -> SystemTime,
) -> io::Result<Vec<(Request, u64)>> {
    let mut paths = fs::read_dir(own.parent().expect("ticket parent"))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort_unstable();
    let now = clock();
    let mut older = Vec::new();
    for path in paths {
        if path == own
            || (!prune_newer && path > own)
            || path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(ticket_sequence)
                .is_none()
        {
            continue;
        }
        let Ok(modified) = fs::metadata(&path).and_then(|info| info.modified()) else {
            continue;
        };
        let age = now
            .duration_since(modified)
            .or_else(|_| modified.duration_since(now))
            .unwrap_or_default();
        if age > Duration::from_secs(60) {
            let _ = remove(&path);
        } else if path < own && age <= WAITER_ACTIVE_GRACE {
            let verdict = fs::read_to_string(&path).and_then(|raw| {
                let fields = Fields::parse(&raw)?;
                if age > Duration::from_secs(1)
                    && fields.0.get("coordinationWaiter").copied() != Some("true")
                {
                    // Unmarked foreign tickets can be lane-blocked even if
                    // their process still exists; preserve their short window.
                    return Err(invalid("inactive foreign Cargo resource waiter"));
                }
                let limit = if fields.0.contains_key("jobLimit") {
                    fields.number("jobLimit")?
                } else {
                    u64::MAX
                };
                if limit == 0 {
                    return Err(invalid("invalid waiter job limit"));
                }
                Ok((Request::read(&fields)?, limit))
            });
            if let Ok(waiter) = verdict {
                older.push(waiter);
            }
        }
    }
    Ok(older)
}

fn jobs_value(raw: &OsStr, logical: u64) -> io::Result<u64> {
    if raw == "default" {
        return Ok(logical);
    }
    match raw.to_str().and_then(|s| s.trim().parse::<i64>().ok()) {
        Some(n) if n > 0 => Ok(n as u64),
        Some(n) if n < 0 => Ok(logical.saturating_sub(n.unsigned_abs()).max(1)),
        _ => Err(invalid(format!("invalid Cargo job count {raw:?}"))),
    }
}

fn job_limit(env: &Env, logical: u64) -> io::Result<u64> {
    match setting(env, "MAX_JOBS").filter(|n| !n.is_empty()) {
        Some(raw) => jobs_value(raw, logical),
        None => Ok(logical),
    }
}

fn subcommand(args: &[OsString]) -> io::Result<Option<usize>> {
    let mut i = 0;
    if args
        .first()
        .is_some_and(|part| part.to_string_lossy().starts_with('+'))
    {
        i += 1;
    }
    while i < args.len() {
        let token = args[i].to_string_lossy();
        if token == "--" {
            if i + 1 < args.len() {
                return Err(invalid(
                    "managed Cargo cannot bound a command after a leading --",
                ));
            }
            return Ok(None);
        }
        if !token.starts_with('-') {
            return Ok(Some(i));
        }
        let short_value = token.strip_prefix('-').and_then(|short| {
            let option = short.trim_start_matches(['q', 'v', 'h', 'V']);
            matches!(option, "C" | "Z").then_some(option)
        });
        if matches!(token.as_ref(), "--color" | "--config") || short_value.is_some() {
            i += 1;
            if i == args.len() {
                return Err(invalid(format!(
                    "Cargo global option {token} requires a value"
                )));
            }
        }
        i += 1;
    }
    Ok(None)
}

fn budget(
    program: &OsStr,
    args: &[OsString],
    jobs: u64,
    logical: u64,
) -> io::Result<Vec<OsString>> {
    budget_with_count(program, args, jobs, logical).map(|(argv, _)| argv)
}

fn budget_with_count(
    program: &OsStr,
    args: &[OsString],
    mut jobs: u64,
    logical: u64,
) -> io::Result<(Vec<OsString>, u64)> {
    let stem = Path::new(program)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let offset = if stem.eq_ignore_ascii_case("rustup") && args.first().is_some_and(|s| s == "run")
    {
        let off = if args.get(1).is_some_and(|s| s == "--install") {
            4
        } else {
            3
        };
        if args
            .get(off - 1)
            .and_then(|a| Path::new(a).file_stem())
            .is_none_or(|s| !s.eq_ignore_ascii_case("cargo"))
        {
            return Err(invalid(
                "managed resources require rustup run TOOLCHAIN cargo",
            ));
        }
        off
    } else if stem.eq_ignore_ascii_case("cargo") {
        0
    } else {
        return Err(invalid(
            "managed resources require a direct Cargo or rustup run TOOLCHAIN cargo command",
        ));
    };
    if Path::new(program)
        .extension()
        .is_some_and(|ext| !ext.eq_ignore_ascii_case("exe"))
    {
        return Err(invalid(
            "managed resources require a native .exe, not a shell script",
        ));
    }
    let Some(index) = subcommand(&args[offset..])? else {
        return Ok((args.to_vec(), jobs));
    };
    let index = offset + index;
    let cmd = args[index].to_string_lossy();
    let command = match cmd.as_ref() {
        "b" | "c" | "d" | "r" | "t" | "rm" => {
            return Err(invalid(format!(
                "managed native Cargo cannot authenticate alias {cmd:?}; use the full built-in command"
            )));
        }
        other => other,
    };
    let mut adjusted = args[..index].to_vec();
    adjusted.push(command.into());
    match command {
        "add" | "clean" | "fetch" | "generate-lockfile" | "help" | "info" | "init"
        | "locate-project" | "login" | "logout" | "metadata" | "new" | "owner"
        | "read-manifest" | "remove" | "report" | "search" | "tree" | "uninstall" | "update"
        | "vendor" | "verify-project" | "version" | "yank" => {
            adjusted.extend_from_slice(&args[index + 1..]);
            return Ok((adjusted, jobs));
        }
        "build" | "check" | "rustc" | "rustdoc" | "fix" | "doc" | "run" | "test" | "bench"
        | "package" | "install" | "publish" => {}
        // Unlike built-in commands, these names can be overridden by Cargo
        // aliases. Do not hand them unchecked arguments at this boundary.
        _ => {
            return Err(invalid(format!(
                "managed Cargo resources cannot bound cargo {command:?}"
            )));
        }
    }
    adjusted.push("--jobs".into());
    adjusted.push(OsString::new());
    let mut i = index + 1;
    while i < args.len() {
        let arg = &args[i];
        let text = arg.to_string_lossy();
        if text == "--" {
            adjusted.extend_from_slice(&args[i..]);
            break;
        }
        if matches!(
            text.as_ref(),
            "--config"
                | "--target-dir"
                | "--manifest-path"
                | "--target"
                | "--profile"
                | "--cargo-profile"
                | "-p"
                | "--package"
                | "-F"
                | "--features"
                | "--bin"
                | "--example"
                | "--test"
                | "--bench"
                | "--exclude"
                | "--color"
                | "-Z"
        ) {
            // These options consume a value, even if it looks like a job flag.
            let value = args
                .get(i + 1)
                .ok_or_else(|| invalid(format!("{text} requires a value")))?;
            adjusted.push(arg.clone());
            adjusted.push(value.clone());
            i += 2;
            continue;
        }
        if text == "--jobs" || text == "-j" {
            i += 1;
            jobs = jobs.min(jobs_value(
                args.get(i)
                    .ok_or_else(|| invalid(format!("{text} requires a Cargo job count")))?,
                logical,
            )?);
        } else if let Some(count) = text.strip_prefix("--jobs=") {
            jobs = jobs.min(jobs_value(OsStr::new(count), logical)?);
        } else if let Some(short) = text.strip_prefix('-') {
            let prefix = short
                .bytes()
                .take_while(|b| matches!(b, b'q' | b'v' | b'r' | b'h' | b'V' | b'l' | b'n'))
                .count();
            if let Some(count) = short[prefix..].strip_prefix('j') {
                if prefix > 0 {
                    adjusted.push(format!("-{}", &short[..prefix]).into());
                }
                if count.is_empty() {
                    i += 1;
                    jobs = jobs.min(jobs_value(
                        args.get(i)
                            .ok_or_else(|| invalid(format!("{text} requires a Cargo job count")))?,
                        logical,
                    )?);
                } else {
                    jobs = jobs.min(jobs_value(
                        OsStr::new(count.strip_prefix('=').unwrap_or(count)),
                        logical,
                    )?);
                }
            } else {
                adjusted.push(arg.clone());
            }
        } else {
            adjusted.push(arg.clone());
        }
        i += 1;
    }
    adjusted[index + 2] = jobs.to_string().into();
    Ok((adjusted, jobs))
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

enum Launch {
    Cargo,
    #[cfg(any(kdr_runtime_verification, kdr_link_diagnostics))]
    KdrVerification,
    #[cfg(test)]
    Fixture { hidden_console: bool },
}

impl Child {
    #[cfg(test)]
    fn spawn(
        job: &OwnedHandle,
        program: &OsStr,
        args: &[OsString],
        cwd: Option<&Path>,
        env: &Env,
        stdout: Option<&File>,
    ) -> io::Result<Self> {
        Self::spawn_into(job, program, args, cwd, env, stdout, false)
    }

    #[cfg(test)]
    fn spawn_into(
        job: &OwnedHandle,
        program: &OsStr,
        args: &[OsString],
        cwd: Option<&Path>,
        env: &Env,
        stdout: Option<&File>,
        hidden_console: bool,
    ) -> io::Result<Self> {
        Self::spawn_in_job(
            job,
            program,
            args,
            cwd,
            env,
            stdout,
            Launch::Fixture { hidden_console },
        )
    }

    fn spawn_in_job(
        job: &OwnedHandle,
        program: &OsStr,
        args: &[OsString],
        cwd: Option<&Path>,
        env: &Env,
        stdout: Option<&File>,
        launch: Launch,
    ) -> io::Result<Self> {
        Self::spawn_with_stderr(job, program, args, cwd, env, stdout, None, launch)
    }

    fn spawn_with_stderr(
        job: &OwnedHandle,
        program: &OsStr,
        args: &[OsString],
        cwd: Option<&Path>,
        env: &Env,
        stdout: Option<&File>,
        stderr: Option<&File>,
        launch: Launch,
    ) -> io::Result<Self> {
        let (priority_class, hidden_test_console) = match launch {
            Launch::Cargo => (BELOW_NORMAL_PRIORITY_CLASS, false),
            #[cfg(any(kdr_runtime_verification, kdr_link_diagnostics))]
            Launch::KdrVerification => (0, false),
            #[cfg(test)]
            Launch::Fixture { hidden_console } => (0, hidden_console),
        };
        if priority_class != 0 {
            // A toolchain shim may start another image with its own default.
            let mut limits: ExtendedLimits = read_job(job, JOB_EXTENDED_LIMITS)?;
            limits.basic.flags |= JOB_LIMIT_PRIORITY_CLASS;
            limits.basic.priority = priority_class;
            write_job(job, JOB_EXTENDED_LIMITS, &limits)?;
        }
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
        // cannot strand an unowned suspended Cargo process.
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
        // group disables Ctrl-C for Cargo. Only the owner handles cancellation.
        let console_flags = if hidden_test_console {
            startup.startup.flags |= 1; // STARTF_USESHOWWINDOW
            startup.startup.show_window = 0; // SW_HIDE
            0x10 // CREATE_NEW_CONSOLE: never signal the caller's console in a fixture.
        } else if unsafe { GetConsoleCP() } == 0 {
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
                    | priority_class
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

    fn creation(&self) -> io::Result<u64> {
        let [mut creation, mut exit, mut kernel, mut user] = [
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        ];
        win(unsafe {
            GetProcessTimes(
                self.process.0,
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        })?;
        Ok(creation.ticks())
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

fn require_member(process: Handle, job: &OwnedHandle) -> io::Result<()> {
    let mut member = 0;
    win(unsafe { IsProcessInJob(process, job.0, &mut member) })?;
    if member == 0 {
        Err(invalid(
            "inherited Cargo resource lease does not own this process",
        ))
    } else {
        Ok(())
    }
}

fn inherited(root: &Path, env: &Env) -> io::Result<Option<Row>> {
    let Some(raw) = setting(env, "LEASE").filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let token = raw
        .to_str()
        .filter(|s| valid_token(s))
        .ok_or_else(|| invalid("invalid inherited Cargo resource lease"))?;
    let row = Row::read(&root.join(format!("{token}.json")), token)?;
    if row.quarantined {
        return Err(invalid("inherited Cargo resource lease is quarantined"));
    }
    let job = open_job(&row.name())?
        .ok_or_else(|| invalid("inherited Cargo resource job does not exist"))?;
    require_member(unsafe { GetCurrentProcess() }, &job)?;
    Ok(Some(row))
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
                "owned Cargo job still has active processes (root pid {})",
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
        Launch::KdrVerification,
    )?;
    child.resume()?;
    let start = Instant::now();
    let mut code = None;
    loop {
        let settled = code.is_some() && read_job::<Accounting>(&job, JOB_BASIC_ACCOUNTING)?.active == 0;
        // Sample after checking settlement so the final writes cannot race
        // this measurement and escape the capture limit.
        if logs[0].metadata()?.len() > limit || logs[1].metadata()?.len() > limit {
            if !settled {
                stop(&job, &child)?;
            }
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
            stop(&job, &child)?;
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "KDR verification command exceeded its deadline",
            ));
        }
        if code.is_none() {
            code = child.wait(remaining.min(Duration::from_millis(20)))?;
        }
    }
}

struct Lease {
    root: PathBuf,
    token: String,
    ticket: Option<PathBuf>,
    prune_at: Option<Instant>,
    lock: Option<File>,
    row: Option<Row>,
}

impl Lease {
    fn path(&self) -> PathBuf {
        self.root.join(format!("{}.json", self.token))
    }

    fn acquire(
        &mut self,
        own: Request,
        logical: u64,
        limit: u64,
        ordered: bool,
        record: &mut Record,
    ) -> io::Result<OwnedHandle> {
        let started = Instant::now();
        let mut last_progress = started;
        let mut before = system_times();
        sleep(Duration::from_millis(100));
        loop {
            check_cancel()?;
            let guard = match coordination(&self.root, COORDINATION_GRACE, true) {
                Ok(lock) => lock,
                Err(e) if e.kind() == ErrorKind::TimedOut => {
                    record.wait("coordination_lock_busy", started, &mut last_progress);
                    sleep(TICK);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let (mut rows, reclaimed) = active(&self.root)?;
            record.quarantines(&self.root, &rows);
            let wall = unix_seconds();
            let memory = Memory::sample()?;
            let after = system_times();
            let idle = idle_processors(before, after, logical);
            before = after;
            let (future, settled) = pending_claim(&rows, wall)?;
            let capacity = Capacity {
                memory: &memory,
                future,
                settled,
                logical,
                idle,
            };
            let mut requests: Vec<_> = rows.iter().map(|row| row.request).collect();
            let mut verdict = capacity.admit(own, &requests, 0);

            if ordered && self.ticket.is_none() {
                match allocate_ticket(&self.root.join("waiters"), &self.token) {
                    Ok(path) => self.ticket = Some(path),
                    Err(e) => record.note("waiterError", &e),
                }
            }
            let prune = self
                .prune_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
            if let Some(path) = self.ticket.as_ref().filter(|_| verdict.is_ok() || prune) {
                if prune {
                    self.prune_at = Some(Instant::now());
                }
                match older_waiters(path, prune, SystemTime::now) {
                    Ok(waiters) if verdict.is_ok() => {
                        let mut reserved = 0u64;
                        for (older, older_limit) in waiters {
                            if let Ok(jobs) = capacity.admit(older, &requests, reserved) {
                                requests.push(older);
                                reserved = reserved
                                    .saturating_add(older.reservation(jobs.min(older_limit)));
                            }
                        }
                        if requests.len() > rows.len() {
                            verdict = capacity
                                .admit(own, &requests, reserved)
                                .map_err(|_| "earlier_waiter");
                        }
                    }
                    Ok(_) => {}
                    Err(e) => record.note("waiterError", &e),
                }
            }
            if let Ok(jobs) = verdict {
                let jobs = jobs.min(limit);
                let row = Row {
                    token: self.token.clone(),
                    request: own,
                    jobs,
                    reserved: own.reservation(jobs),
                    admitted: Some(wall),
                    quarantined: false,
                };
                let path = self.path();
                self.lock = Some(
                    exclusive(&path.with_extension("lock"))?
                        .ok_or_else(|| failure("new resource lease unexpectedly exists"))?,
                );
                let job = create_job(Some(&row.name()))?;
                atomic_write(&path, &row.json(), true)?;
                self.row = Some(row);
                self.dequeue(record);
                rows.push(Row {
                    token: self.token.clone(),
                    request: own,
                    jobs,
                    reserved: own.reservation(jobs),
                    admitted: Some(wall),
                    quarantined: false,
                });
                rebalance(&rows)?;
                record.field("admissionMemory", memory.json());
                record.field("activeAtAdmission", rows.len());
                record.field("resourceWaitMs", started.elapsed().as_secs_f64() * 1000.0);
                return Ok(job);
            }
            if reclaimed {
                rebalance(&rows)?;
            }
            if let Some(path) = &self.ticket {
                let payload = format!(
                    "{{\"schemaVersion\":1,\"pid\":{},\"cold\":{},\"policy\":{},\"jobLimit\":{limit},\"coordinationWaiter\":true}}\n",
                    std::process::id(),
                    own.cold,
                    own.policy.json()
                );
                let refreshed = match OpenOptions::new().write(true).open(path) {
                    Ok(file) => file.set_modified(SystemTime::now()),
                    Err(e) if e.kind() == ErrorKind::NotFound => atomic_write(path, &payload, true),
                    Err(e) => Err(e),
                };
                if let Err(e) = refreshed {
                    record.note("waiterError", &e);
                }
            }
            record.wait(verdict.unwrap_err(), started, &mut last_progress);
            drop(guard); // Never hold coordination while waiting on another tree.
            wait_for_retry(&self.root, &rows)?;
        }
    }

    fn dequeue(&mut self, record: &mut Record) {
        if let Some(path) = self.ticket.take() {
            if let Err(e) = remove(&path) {
                record.note("waiterError", &e);
            }
        }
    }

    fn finish(&mut self, quarantine: bool, record: &mut Record) -> io::Result<()> {
        let path = self.path();
        if self.row.is_none() && self.lock.is_none() && self.ticket.is_none() {
            return Ok(());
        }
        match coordination(&self.root, COORDINATION_GRACE, false) {
            Ok(_guard) => {
                self.dequeue(record);
                if quarantine {
                    let row = self
                        .row
                        .as_mut()
                        .expect("only an owned tree can require quarantine");
                    row.quarantined = true;
                    atomic_write(&path, &row.json(), false)?;
                } else if self.row.is_some() {
                    remove(&path)?;
                }
                if self.lock.take().is_some() && !quarantine {
                    remove(&path.with_extension("lock"))?;
                    // Our tree and lease are settled. Another row's damage
                    // cannot retroactively invalidate that confirmed release.
                    if let Err(error) = active(&self.root).and_then(|(rows, _)| {
                        record.quarantines(&self.root, &rows);
                        rebalance(&rows)
                    }) {
                        record.observation_error(&error);
                    }
                }
            }
            Err(e) => {
                self.dequeue(record); // A stale heartbeat also expires without cleanup.
                if quarantine {
                    let row = self
                        .row
                        .as_mut()
                        .expect("only an owned tree can require quarantine");
                    row.quarantined = true;
                    // The lease's exclusive handle is still held, and this
                    // update is atomic even without the coordination handle.
                    atomic_write(&path, &row.json(), false)?;
                    record.field("quarantineWrittenWithoutCoordination", true);
                } else if e.kind() != ErrorKind::TimedOut {
                    return Err(e);
                } else {
                    record.field("releaseDeferred", true);
                }
            }
        }
        self.lock.take();
        Ok(())
    }
}

fn wait_for_retry(root: &Path, rows: &[Row]) -> io::Result<()> {
    if rows.is_empty() {
        sleep(TICK);
        return Ok(());
    }
    let paths: Vec<_> = rows
        .iter()
        .map(|row| root.join(format!("{}.json", row.token)))
        .collect();
    let started = Instant::now();
    loop {
        check_cancel()?;
        // The rows are only wake hints. Availability is re-evaluated under
        // coordination regardless of why the wait ended.
        if paths
            .iter()
            .any(|path| matches!(fs::metadata(path), Err(e) if e.kind() == ErrorKind::NotFound))
        {
            return Ok(());
        }
        let remaining = TICK.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        sleep(Duration::from_millis(20).min(remaining));
    }
}

#[derive(Default)]
struct Record {
    fields: BTreeMap<&'static str, String>,
    reasons: BTreeSet<&'static str>,
    first: Option<String>,
    cap_violation: Option<(usize, String)>,
    samples: VecDeque<String>,
    count: usize,
    peak: Option<u64>,
    minimum: Option<u64>,
    coordination_skips: u64,
    previous_observation: Option<(f64, f64, Option<(u64, u64)>)>,
}

impl Record {
    fn field(&mut self, name: &'static str, value: impl ToString) {
        self.fields.insert(name, value.to_string());
    }

    fn note(&mut self, name: &'static str, error: &io::Error) {
        self.field(name, json_string(&error.to_string()));
    }

    fn observation_error(&mut self, error: &io::Error) {
        let message = json_string(&error.to_string());
        if self.fields.get("measurementError") != Some(&message) {
            eprintln!("Cargo resource observation degraded: {error}");
            self.field("measurementError", message);
        }
    }

    fn quarantines(&mut self, root: &Path, rows: &[Row]) {
        let paths: Vec<_> = rows.iter().filter(|row| row.quarantined).map(|row| {
            json_string(&root.join(format!("{}.json", row.token)).to_string_lossy())
        }).collect();
        if !paths.is_empty() {
            let reserved = format!("[{}]", paths.join(","));
            if self.fields.get("quarantinedLeases") != Some(&reserved) {
                eprintln!("retaining unconfirmed Cargo resource reservations: {reserved}");
                self.field("quarantinedLeases", reserved);
            }
        }
    }

    fn wait(&mut self, reason: &'static str, started: Instant, progress: &mut Instant) {
        if self.reasons.insert(reason) || progress.elapsed() >= Duration::from_secs(60) {
            eprintln!(
                "waiting for global Cargo resources: {reason} after {}s",
                started.elapsed().as_secs()
            );
            *progress = Instant::now();
        }
        self.field("resourceWaitMs", started.elapsed().as_secs_f64() * 1000.0);
    }

    fn sample(
        &mut self,
        root: &Path,
        job: &OwnedHandle,
        started: Instant,
        terminal: bool,
    ) -> io::Result<()> {
        let (rows, rate) = {
            let _guard = match coordination(root, Duration::ZERO, false) {
                Ok(handle) => handle,
                Err(e) if e.kind() == ErrorKind::TimedOut => {
                    self.coordination_skips += 1;
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let (rows, reclaimed) = active(root)?;
            self.quarantines(root, &rows);
            let expected = pool_rate(&rows);
            let mut rate = read_job::<[u32; 2]>(job, JOB_CPU_RATE)?;
            if reclaimed || rate != [JOB_CPU_HARD_CAP, expected] {
                rebalance(&rows)?;
                rate = read_job(job, JOB_CPU_RATE)?;
            }
            (rows, rate)
        };
        let (stats, cpu) = job_stats(job)?;
        let at = started.elapsed().as_secs_f64();
        let memory = Memory::sample()?;
        let rate = if rate[0] == JOB_CPU_HARD_CAP {
            rate[1]
        } else {
            0
        };
        let current_times = system_times();
        let (system_percent, build_percent) =
            self.previous_observation
                .map_or((None, None), |(last_at, last_cpu, times)| {
                    let system = times.zip(current_times).and_then(
                        |((old_idle, old_total), (idle, total))| {
                            let delta = total.checked_sub(old_total).filter(|&n| n != 0)?;
                            Some(
                                100.0
                                    * (1.0 - idle.saturating_sub(old_idle) as f64 / delta as f64)
                                        .clamp(0.0, 1.0),
                            )
                        },
                    );
                    (
                        system,
                        if at > last_at {
                            Some(100.0 * (cpu - last_cpu) / ((at - last_at) * host_count() as f64))
                        } else {
                            None
                        },
                    )
                });
        self.previous_observation = Some((at, cpu, current_times));
        let sample = format!(
            "{{\"elapsedSeconds\":{at},\"activeBuilds\":{},\"cpuRate\":{rate},\"job\":{stats},\"system\":{},\"systemCpuPercent\":{},\"buildCpuPercentOfHost\":{},\"terminal\":{terminal}}}",
            rows.len(),
            memory.json(),
            optional_percent(system_percent),
            optional_percent(build_percent)
        );
        self.peak = Some(self.peak.unwrap_or(0).max(memory.commit));
        self.minimum = Some(self.minimum.unwrap_or(u64::MAX).min(memory.available));
        if self.count == 0 {
            self.first = Some(sample.clone());
        }
        if !rows.is_empty() && rate > pool_rate(&rows) && self.cap_violation.is_none() {
            self.cap_violation = Some((self.count, sample.clone()));
        }
        if self.samples.len() == 600 {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        self.count += 1;
        Ok(())
    }

    fn publish(mut self, path: &Path) -> io::Result<()> {
        let first_recent = self.count - self.samples.len();
        let mut samples = Vec::new();
        if first_recent > 0 {
            if let Some(first) = self.first.take() {
                samples.push(first);
            }
            if let Some((_, witness)) = self
                .cap_violation
                .take()
                .filter(|(i, _)| (1..first_recent).contains(i))
            {
                samples.push(witness);
            }
        }
        samples.extend(std::mem::take(&mut self.samples));
        self.field("samplesOmitted", self.count - samples.len());
        self.field("sampleCount", self.count);
        self.field("samples", format!("[{}]", samples.join(",")));
        self.field("coordinationSkips", self.coordination_skips);
        let reasons: Vec<_> = self.reasons.iter().map(|s| json_string(s)).collect();
        self.field("waitReasons", format!("[{}]", reasons.join(",")));
        if let Some(peak) = self.peak {
            self.field("sampledPeakSystemCommitBytes", peak);
        }
        if let Some(minimum) = self.minimum {
            self.field("sampledMinimumAvailablePhysicalBytes", minimum);
        }
        self.field("measurementScope", r#"{"jobPeaks":"kernel lifetime commit peaks, not resident memory","systemMemory":"0.5s samples with peaks over all observations","samples":"recent samples plus first and first cap violation if observed","systemCpu":"one-group host times; unavailable on multigroup hosts","jobCpu":"job CPU time divided by wall time and native active host CPU count","paging":"not collected by bootstrap","resourceWait":"elapsed resource admission interval"}"#);
        let fields: Vec<_> = self
            .fields
            .into_iter()
            .map(|(key, value)| format!("\"{key}\":{value}"))
            .collect();
        atomic_write(path, &format!("{{{}}}\n", fields.join(",")), true)
    }
}

fn optional_percent(value: Option<f64>) -> String {
    value
        .filter(|n| n.is_finite())
        .map_or_else(|| "null".into(), |n| n.to_string())
}

fn job_stats(job: &OwnedHandle) -> io::Result<(String, f64)> {
    let acct: Accounting = read_job(job, JOB_BASIC_ACCOUNTING)?;
    let peaks: ExtendedLimits = read_job(job, JOB_EXTENDED_LIMITS)?;
    let mem: [u64; 2] = read_job(job, JOB_MEMORY_USAGE)?;
    let cpu = (acct.total_user as f64 + acct.total_kernel as f64) / 10_000_000.0;
    Ok((
        format!(
            "{{\"source\":\"QueryInformationJobObject/basic accounting+extended limits\",\"totalCpuSeconds\":{cpu},\"peakJobCommitBytes\":{},\"peakProcessCommitBytes\":{},\"currentJobCommitBytes\":{},\"pageFaults\":{},\"totalProcesses\":{},\"activeProcesses\":{}}}",
            peaks.peak_job_commit,
            peaks.peak_process_commit,
            mem[0],
            acct.faults,
            acct.total,
            acct.active
        ),
        cpu,
    ))
}

fn utc() -> String {
    let mut time = SystemTimeUtc::default();
    unsafe { GetSystemTime(&mut time) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        time.year, time.month, time.day, time.hour, time.minute, time.second
    )
}

fn cmd_json(program: &OsStr, args: &[OsString]) -> String {
    let words: Vec<_> = std::iter::once(program)
        .chain(args.iter().map(OsString::as_os_str))
        .map(|word| json_string(&word.to_string_lossy()))
        .collect();
    format!("[{}]", words.join(","))
}

struct Operation<'a> {
    command: &'a Command,
    args: &'a [OsString],
    env: &'a Env,
    stdout: Option<&'a File>,
}

impl Operation<'_> {
    fn execute(
        self,
        job: &OwnedHandle,
        mut telemetry: Option<(&Path, &str, &mut Record)>,
    ) -> (io::Result<u32>, bool) {
        let started = Instant::now();
        let child = check_cancel().and_then(|()| {
            Child::spawn_in_job(
                job,
                self.command.get_program(),
                self.args,
                self.command.get_current_dir(),
                self.env,
                self.stdout,
                Launch::Cargo,
            )
        });
        let child = match child {
            Ok(child) => child,
            Err(e) => return (Err(e), false),
        };
        let result = (|| {
            require_member(child.process.0, job)?;
            let creation = child.creation()?;
            if let Some((root, name, record)) = &mut telemetry {
                record.field(
                    "processIdentity",
                    format!(
                        "{{\"pid\":{},\"creation_time_100ns\":\"{creation}\"}}",
                        child.pid
                    ),
                );
                // KD4 requires the suspended process to receive its current
                // pool cap before it can execute. A disappeared lease or a
                // stalled coordination owner is not a reason to skip this.
                let _guard = coordination(root, COORDINATION_GRACE, true)?;
                let rows = active(root)?.0;
                if !rows.iter().any(|row| row.name() == *name && !row.quarantined) {
                    return Err(failure(
                        "admitted Cargo resource lease disappeared before job resume",
                    ));
                }
                rebalance(&rows)?;
                set_rate(job, pool_rate(&rows))?;
            }
            check_cancel()?;
            child.resume()?;
            let mut sampled = None;
            loop {
                check_cancel()?;
                if let Some((root, _, record)) = &mut telemetry {
                    if sampled.is_none_or(|at: Instant| at.elapsed() >= Duration::from_millis(500))
                    {
                        if let Err(error) = record.sample(root, job, started, false) {
                            // A shared observation failure is not evidence
                            // that this already-owned process tree must stop.
                            record.observation_error(&error);
                        }
                        sampled = Some(Instant::now());
                    }
                }
                if let Some(code) = child.wait(TICK)? {
                    check_cancel()?;
                    return Ok(code);
                }
            }
        })();
        let cleanup = stop(job, &child);
        if let Some((root, _, record)) = &mut telemetry {
            let elapsed = started.elapsed().as_secs_f64();
            record.field("compileTreeMs", elapsed * 1000.0);
            record.field(
                "cleanup",
                json_string(if cleanup.is_ok() {
                    "confirmed"
                } else {
                    "failed"
                }),
            );
            match job_stats(job) {
                Ok((terminal, cpu)) => {
                    record.field("terminal", terminal);
                    record.field(
                        "averageCpuPercentOfHost",
                        optional_percent(
                            (elapsed > 0.0).then(|| 100.0 * cpu / (elapsed * host_count() as f64)),
                        ),
                    );
                }
                Err(e) => record.note("measurementError", &e),
            }
            if let Err(e) = record.sample(root, job, started, true) {
                record.observation_error(&e);
            }
        }
        match cleanup {
            Ok(()) => (result, false),
            Err(e) => (
                Err(failure(format!(
                    "owned Cargo cleanup failed for pid {}: {e}",
                    child.pid
                ))),
                true,
            ),
        }
    }
}

/// Run direct Cargo in the interoperable Windows resource pool. The command's
/// cwd, arguments, and explicit environment additions/removals are honored;
/// stdin is NUL, stdout optionally goes to the supplied file, stderr inherits.
/// Cargo starts Below Normal. Do not use env_clear or configure stdio/creation flags.
/// No Cargo invocation or Python runtime is needed to build this module.
pub fn run(
    repo_root: &Path,
    command: &mut Command,
    cold: bool,
    stdout: Option<&File>,
) -> io::Result<u32> {
    run_with_settlement(repo_root, command, cold, stdout).0
}

/// Separately reports whether no process started or the owned tree settled.
/// An interrupted execution can release disposable input only after confirmation.
pub fn run_with_settlement(
    repo_root: &Path,
    command: &mut Command,
    cold: bool,
    stdout: Option<&File>,
) -> (io::Result<u32>, bool) {
    // No target user exists yet. Each owned spawn path replaces this with
    // the observed process-custody result, including unconfirmed cleanup.
    let mut settled = true;
    let outcome = run_inner(repo_root, command, cold, stdout, &mut settled);
    (outcome, settled)
}

fn run_inner(
    repo_root: &Path,
    command: &mut Command,
    cold: bool,
    stdout: Option<&File>,
    settled: &mut bool,
) -> io::Result<u32> {
    let _serial = RUN_LOCK
        .lock()
        .map_err(|_| failure("Cargo resource owner failed in this process"))?;
    register_control_handler()?;
    check_cancel()?;
    let repo = std::path::absolute(repo_root)?;
    let mut env = environment(command)?;
    let root = resource_root(&repo, &env)?;
    env.insert(format!("{PREFIX}RESOURCE_ROOT"), root.as_os_str().to_owned());
    let args: Vec<_> = command.get_args().map(OsStr::to_owned).collect();
    let logical = host_count();
    let limit = job_limit(&env, logical)?;
    let (_, limit) = budget_with_count(command.get_program(), &args, limit, logical)?;
    if let Some(parent) = inherited(&root, &env)? {
        let jobs = parent.jobs.min(limit);
        let args = budget(command.get_program(), &args, jobs, logical)?;
        env.insert("CARGO_BUILD_JOBS".into(), jobs.to_string().into());
        let job = create_job(None)?;
        let (result, quarantined) = Operation {
            command,
            args: &args,
            env: &env,
            stdout,
        }
        .execute(&job, None);
        *settled = !quarantined;
        return result;
    }

    let policy = Policy::load(&repo, &env)?;
    safe_directory(&root)?;
    let receipts = root.join("receipts");
    safe_directory(&receipts)?;
    let token = token()?;
    let receipt_path = receipts.join(format!("{token}.json"));
    let mut lease = Lease {
        root,
        token,
        ticket: None,
        prune_at: None,
        lock: None,
        row: None,
    };
    let mut record = Record::default();
    record.field("schemaVersion", 1);
    record.field("command", cmd_json(command.get_program(), &args));
    record.field("laneWaitMs", 0);
    record.field("cold", cold);
    record.field("policy", policy.json());
    record.field("startedUtc", json_string(&utc()));
    record.field("receiptPath", json_string(&receipt_path.to_string_lossy()));
    record.field("hostLogicalProcessorCount", logical);
    let ordered = !setting(&env, "FIFO")
        .and_then(OsStr::to_str)
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        });
    let mut quarantine = false;
    let mut owner = None;
    let outcome = (|| {
        owner = Some(lease.acquire(
            Request { cold, policy },
            logical,
            limit,
            ordered,
            &mut record,
        )?);
        let row = lease
            .row
            .as_ref()
            .expect("successful admission publishes a lease");
        let args = budget(command.get_program(), &args, row.jobs, logical)?;
        env.insert("CARGO_BUILD_JOBS".into(), row.jobs.to_string().into());
        env.insert(format!("{PREFIX}LEASE"), row.token.clone().into());
        let name = row.name();
        record.field("jobName", json_string(&name));
        record.field("jobs", row.jobs);
        record.field("reservedBytes", row.reserved);
        record.field("executedCommand", cmd_json(command.get_program(), &args));
        eprintln!(
            "Cargo resource budget: jobs={}, cold={cold}; {}",
            row.jobs,
            receipt_path.display()
        );
        let execution = Operation {
            command,
            args: &args,
            env: &env,
            stdout,
        };
        let (result, failed_cleanup) = execution.execute(
            owner.as_ref().unwrap(),
            Some((&lease.root, &name, &mut record)),
        );
        quarantine = failed_cleanup;
        result
    })();
    let release = lease.finish(quarantine, &mut record);
    drop(owner);
    if let Err(e) = &release {
        record.note("finalizationError", e);
    }
    match &outcome {
        Ok(code) => {
            record.field(
                "status",
                json_string(if *code == 0 { "complete" } else { "failed" }),
            );
            record.field("exitCode", code);
        }
        Err(e) => {
            record.field("status", json_string("failed"));
            record.note("error", e);
        }
    }
    let receipt = record.publish(&receipt_path);
    // Setup and publication failure are not evidence of a live process.
    // Only the owning Job's cleanup can leave the target unconfirmed.
    *settled = !quarantine;
    match outcome {
        Ok(code) => {
            release?;
            receipt?;
            Ok(code)
        }
        Err(primary) if release.is_err() || receipt.is_err() => Err(io::Error::new(
            primary.kind(),
            format!("{primary}; resource finalization: {release:?}; receipt: {receipt:?}"),
        )),
        Err(primary) => Err(primary),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn TerminateProcess(process: Handle, code: u32) -> i32;
        fn GenerateConsoleCtrlEvent(event: u32, process_group: u32) -> i32;
        fn GetConsoleProcessList(processes: *mut u32, capacity: u32) -> u32;
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("kdr-build-resources-test-{}", token().unwrap()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap_or_else(|e| {
                if !std::thread::panicking() {
                    panic!("could not remove {}: {e}", self.0.display());
                }
            });
        }
    }

    fn request(cold: bool) -> Request {
        Request {
            cold,
            policy: Policy::from_values([3, 1, 80, 10, 50, 25, 25, 50]).unwrap(),
        }
    }

    fn sample_row(token: String) -> Row {
        let request = request(true);
        Row {
            token,
            request,
            jobs: 2,
            reserved: request.reservation(2),
            admitted: Some(unix_seconds()),
            quarantined: false,
        }
    }

    #[test]
    fn cap_is_not_overridden_by_cargo_flags_or_compiler_tail() {
        let words = [
            "+stable",
            "--offline",
            "--config",
            "a config",
            "t",
            "-qvj=64",
            "--jobs=32",
            "--jobs",
            "-1",
            "-j",
            "default",
            "--",
            "--jobs",
            "9",
        ];
        let args = words.map(OsString::from);
        let rewritten = budget(OsStr::new("C:\\Rust Path\\cargo.exe"), &args, 3, 32).unwrap();
        assert_eq!(
            rewritten,
            [
                "+stable",
                "--offline",
                "--config",
                "a config",
                "test",
                "--jobs",
                "3",
                "-qv",
                "--",
                "--jobs",
                "9"
            ]
        );
        let bad = ["build", "--jobs=0"].map(OsString::from);
        assert!(budget(OsStr::new("cargo"), &bad, 3, 32).is_err());
        let unknown = ["aliased-external"].map(OsString::from);
        assert!(budget(OsStr::new("cargo"), &unknown, 3, 32).is_err());
        let wrapped = ["run", "stable", "cargo.exe", "build", "-j100"].map(OsString::from);
        assert_eq!(
            budget(OsStr::new("rustup.exe"), &wrapped, 4, 32).unwrap(),
            ["run", "stable", "cargo.exe", "build", "--jobs", "4"]
        );
        let opaque_value = ["build", "--config", "-jliteral", "-lnj99"].map(OsString::from);
        assert_eq!(
            budget(OsStr::new("cargo"), &opaque_value, 4, 32).unwrap(),
            ["build", "--jobs", "4", "--config", "-jliteral", "-ln"]
        );
    }

    #[test]
    fn policy_and_admission_account_for_both_memory_limits_and_other_builds() {
        let disk = Scratch::new();
        let main = disk.0.join("KDR");
        let defaults = disk.0.join("KD4/codex-rs/rust-settings");
        fs::create_dir_all(&defaults).unwrap();
        fs::write(
            defaults.join("build-resources.toml"),
            "# fixture\nMAX_ACTIVE = 9\nMEMORY_PER_JOB_MIB = 2_048\n",
        )
        .unwrap();
        let env = BTreeMap::from([(format!("{PREFIX}MAX_ACTIVE"), "7".into())]);
        let policy = Policy::load(&main, &env).unwrap();
        assert_eq!(
            (policy.max_active, policy.max_cold, policy.per_job),
            (7, 7, 2048 * 1024 * 1024)
        );
        for prefix in [".builds", ".local/builds"] {
            let snapshot = main.join(prefix).join("workspaces/snapshot");
            assert_eq!(canonical_main_root(&snapshot), main);
            assert_eq!(
                resource_root(&snapshot, &env).unwrap(),
                main.join(".local/builds/resources")
            );
        }
        let previous = main.join(".builds/resources");
        let current = main.join(".local/builds/resources");
        fs::create_dir_all(&previous).unwrap();
        assert_eq!(resource_root(&main, &env).unwrap(), previous);
        fs::create_dir_all(&current).unwrap();
        assert!(resource_root(&main, &env).is_err());
        let explicit = disk.0.join("separate-disposable-pool");
        let env = BTreeMap::from([(
            format!("{PREFIX}RESOURCE_ROOT"),
            explicit.as_os_str().to_owned(),
        )]);
        assert_eq!(resource_root(&main, &env).unwrap(), explicit);
        // A linked worktree builds in the pool of the checkout that owns it,
        // under that checkout's settings.
        let owner = disk.0.join("owner/KDR");
        let linked = owner.join(".git/worktrees/audit");
        let worktree = disk.0.join("worktrees/audit/KDR");
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(linked.join("commondir"), "../..\n").unwrap();
        let pointer = linked.to_str().unwrap().replace('\\', "/");
        fs::write(worktree.join(".git"), format!("gitdir: {pointer}\n")).unwrap();
        let settings = disk.0.join("owner/KD4/codex-rs/rust-settings");
        fs::create_dir_all(&settings).unwrap();
        fs::write(settings.join("build-resources.toml"), "MAX_ACTIVE = 3\n").unwrap();
        let env = Env::new();
        assert_eq!(
            resource_root(&worktree, &env).unwrap(),
            owner.join(".local/builds/resources")
        );
        assert_eq!(Policy::load(&worktree, &env).unwrap().max_active, 3);
        assert_eq!(pool_owner(&owner), owner);
        let memory = Memory {
            available: 155,
            commit: 500,
            limit: 670,
            physical: 1000,
        };
        let capacity = Capacity {
            memory: &memory,
            future: 50,
            settled: 20,
            logical: 16,
            idle: Some(15),
        };
        assert_eq!(
            capacity.admit(request(true), &[request(true)], 0),
            Err("cold_build_limit")
        );
        assert_eq!(capacity.admit(request(false), &[request(true)], 0), Ok(4));
        assert_eq!(
            capacity.admit(request(false), &[], 40),
            Err("physical_or_commit_headroom")
        );
        assert_eq!(
            capacity.admit(request(false), &[request(false); 3], 0),
            Err("active_build_limit")
        );
        assert_eq!(cpu_rate(80, 3), 2666);
        assert_eq!(cpu_rate(100, 3), 10000);
        assert_eq!(idle_processors(Some((4, 10)), Some((13, 25)), 10), Some(6));
    }

    #[test]
    fn queue_preserves_foreign_sequence_validates_fields_and_prunes_expired_tickets() {
        let disk = Scratch::new();
        let folder = disk.0.join("waiters");
        safe_directory(&folder).unwrap();
        let foreign = folder.join(format!("09999999999999999999-{}.json", token().unwrap()));
        let raw = format!(
            "{{\"schemaVersion\":1,\"pid\":42,\"policy\":{},\"cold\":true,\"jobLimit\":2}}",
            request(true).policy.json()
        );
        fs::write(&foreign, raw).unwrap();
        let ours = allocate_ticket(&folder, &token().unwrap()).unwrap();
        assert!(ours > foreign);
        let seen = fs::metadata(&foreign).unwrap().modified().unwrap();
        let waiters = older_waiters(&ours, true, || seen).unwrap();
        assert_eq!(waiters.len(), 1);
        assert!(waiters[0].0.cold);
        assert_eq!(waiters[0].1, 2);
        assert!(older_waiters(&ours, true, || seen + Duration::from_secs(2)).unwrap().is_empty());
        assert!(foreign.exists());
        assert!(older_waiters(&ours, true, || seen + Duration::from_secs(62)).unwrap().is_empty());
        assert!(!foreign.exists());
    }

    #[test]
    fn active_rows_follow_leases_and_quarantine_is_fail_closed() {
        let disk = Scratch::new();
        let _coordinator = coordination(&disk.0, Duration::ZERO, false).unwrap();
        assert_eq!(
            coordination(&disk.0, Duration::ZERO, false)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::TimedOut
        );
        let mut row = sample_row(token().unwrap());
        let path = disk.0.join(format!("{}.json", row.token));
        let lock_path = path.with_extension("lock");
        let lease = exclusive(&lock_path).unwrap().unwrap();
        let plain = row.json().replace(",\"quarantined\":false", "");
        atomic_write(&path, &plain, true).unwrap();
        assert!(atomic_write(&path, "null", true).is_err());
        assert_eq!(active(&disk.0).unwrap().0[0].name(), row.name());
        let job = create_job(Some(&row.name())).unwrap();
        rebalance(&[sample_row(row.token.clone())]).unwrap();
        assert_eq!(read_job::<[u32; 2]>(&job, JOB_CPU_RATE).unwrap(), [5, 8000]);
        row.quarantined = true;
        atomic_write(&path, &row.json(), false).unwrap();
        assert!(
            active(&disk.0)
                .err()
                .unwrap()
                .to_string()
                .contains("unconfirmed build cleanup")
        );
        atomic_write(&path, &plain, false).unwrap();
        drop(lease);
        let (rows, reclaimed) = active(&disk.0).unwrap();
        assert!(rows.is_empty() && reclaimed && !path.exists() && !lock_path.exists());
    }

    fn fixture_args(test: &str) -> Vec<OsString> {
        let module = module_path!().split_once("::").unwrap().1;
        ["--exact".to_owned(), format!("{module}::{test}")]
            .map(OsString::from)
            .to_vec()
    }

    #[test]
    fn fixture_leaf() {
        let Some(marker) = std::env::var_os("KDR_DISPOSABLE_LEAF") else {
            return;
        };
        fs::write(marker, format!("{}", std::process::id())).unwrap();
        sleep(Duration::from_secs(8));
    }

    #[test]
    fn fixture_parent() {
        let Some(marker) = std::env::var_os("KDR_DISPOSABLE_LEAF") else {
            return;
        };
        let mut env = environment(&Command::new("unused")).unwrap();
        let root = Path::new(env.get(&format!("{PREFIX}RESOURCE_ROOT")).unwrap());
        let parent = inherited(root, &env).unwrap().unwrap();
        assert_eq!(parent.jobs, 2);
        let job = create_job(None).unwrap();
        env.insert("KDR_DISPOSABLE_LEAF".into(), marker);
        let exe = std::env::current_exe().unwrap();
        let leaf = Child::spawn(
            &job,
            exe.as_os_str(),
            &fixture_args("fixture_leaf"),
            None,
            &env,
            None,
        )
        .unwrap();
        let outer = open_job(&parent.name()).unwrap().unwrap();
        require_member(leaf.process.0, &outer).unwrap();
        leaf.resume().unwrap();
        assert_eq!(leaf.wait(Duration::from_secs(10)).unwrap(), Some(0));
    }

    #[test]
    fn fixture_cancel_owner() {
        let Some(marker) = std::env::var_os("KDR_DISPOSABLE_CANCEL_MARKER") else {
            return;
        };
        let mut members = [0; 8];
        assert_eq!(unsafe { GetConsoleProcessList(members.as_mut_ptr(), 8) }, 1);
        assert_eq!(
            members[0],
            std::process::id(),
            "the signal fixture requires a private console"
        );
        // Cargo can place the test tree in a new process group, whose
        // ignore-Ctrl-C bit is inherited even by this private-console child.
        // Re-enable Ctrl-C only after proving this fixture owns the console.
        win(unsafe { SetConsoleCtrlHandler(None, 0) }).unwrap();
        register_control_handler().unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut env = environment(&Command::new(&exe)).unwrap();
        env.insert("KDR_DISPOSABLE_LEAF".into(), marker.clone());
        let trigger = std::thread::spawn(move || {
            let start = Instant::now();
            let leaf = loop {
                if let Some(pid) = fs::read_to_string(&marker)
                    .ok()
                    .and_then(|raw| raw.parse::<u32>().ok())
                {
                    break pid;
                }
                assert!(start.elapsed() < Duration::from_secs(5), "leaf did not run");
                sleep(Duration::from_millis(10));
            };
            let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), 8) } as usize;
            assert!(count > 0 && count <= 2);
            assert!(
                members[..count]
                    .iter()
                    .all(|pid| *pid == leaf || *pid == std::process::id())
            );
            win(unsafe { GenerateConsoleCtrlEvent(0, 0) }).unwrap(); // CTRL_C_EVENT, private console only.
        });
        let job = create_job(None).unwrap();
        let cmd = Command::new(exe);
        let args = fixture_args("fixture_leaf");
        let (result, quarantine) = Operation {
            command: &cmd,
            args: &args,
            env: &env,
            stdout: None,
        }
        .execute(&job, None);
        trigger.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        assert!(!quarantine);
        assert_eq!(
            read_job::<Accounting>(&job, JOB_BASIC_ACCOUNTING)
                .unwrap()
                .active,
            0
        );
    }

    #[test]
    fn fixture_crash_owner() {
        let Some(root) = std::env::var_os("KDR_DISPOSABLE_CRASH_ROOT") else {
            return;
        };
        let root = Path::new(&root);
        let token = std::env::var("KDR_DISPOSABLE_CRASH_TOKEN").unwrap();
        let row = sample_row(token);
        let path = root.join(format!("{}.json", row.token));
        let _lease = exclusive(&path.with_extension("lock")).unwrap().unwrap();
        let job = create_job(Some(&row.name())).unwrap();
        atomic_write(&path, &row.json(), true).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut env = environment(&Command::new(&exe)).unwrap();
        env.insert(
            "KDR_DISPOSABLE_LEAF".into(),
            root.join("crash-leaf.pid").into_os_string(),
        );
        let child = Child::spawn(
            &job,
            exe.as_os_str(),
            &fixture_args("fixture_leaf"),
            None,
            &env,
            None,
        )
        .unwrap();
        child.resume().unwrap();
        child.wait(Duration::from_secs(10)).unwrap(); // Parent deliberately kills this owner while the leaf is running.
    }

    fn await_fixture_marker(path: &Path, child: &Child) -> u32 {
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = fs::read_to_string(path)
                .ok()
                .and_then(|raw| raw.parse::<u32>().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < limit,
                "fixture did not create {}",
                path.display()
            );
            assert!(
                child.wait(Duration::from_millis(20)).unwrap().is_none(),
                "fixture exited before creating {}",
                path.display()
            );
        }
    }

    #[test]
    fn cancellation_handler_stops_and_confirms_the_owned_leaf() {
        let disk = Scratch::new();
        let marker = disk.0.join("cancel-leaf.pid");
        let guard = create_job(None).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut env = environment(&Command::new(&exe)).unwrap();
        env.insert(
            "KDR_DISPOSABLE_CANCEL_MARKER".into(),
            marker.clone().into_os_string(),
        );
        let child = Child::spawn_into(
            &guard,
            exe.as_os_str(),
            &fixture_args("fixture_cancel_owner"),
            None,
            &env,
            None,
            true,
        )
        .unwrap();
        child.resume().unwrap();
        assert_eq!(child.wait(Duration::from_secs(8)).unwrap(), Some(0));
        assert!(marker.exists());
        // The process handle can signal just before job accounting reflects
        // process exit. Observe eventual emptiness without terminating again.
        let until = Instant::now() + Duration::from_secs(2);
        while read_job::<Accounting>(&guard, JOB_BASIC_ACCOUNTING)
            .unwrap()
            .active
            != 0
        {
            assert!(
                Instant::now() < until,
                "private console fixture did not drain"
            );
            sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn owner_process_crash_kills_live_tree_and_next_admission_reclaims_row() {
        const SYNCHRONIZE_QUERY: u32 = 0x00101000;
        let disk = Scratch::new();
        let guard = create_job(None).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut env = environment(&Command::new(&exe)).unwrap();
        let token = token().unwrap();
        env.insert("KDR_DISPOSABLE_CRASH_TOKEN".into(), token.clone().into());
        env.insert(
            "KDR_DISPOSABLE_CRASH_ROOT".into(),
            disk.0.clone().into_os_string(),
        );
        let owner = Child::spawn(
            &guard,
            exe.as_os_str(),
            &fixture_args("fixture_crash_owner"),
            None,
            &env,
            None,
        )
        .unwrap();
        owner.resume().unwrap();
        let leaf_pid = await_fixture_marker(&disk.0.join("crash-leaf.pid"), &owner);
        let leaf =
            OwnedHandle::from_win(unsafe { OpenProcess(SYNCHRONIZE_QUERY, 0, leaf_pid) }).unwrap();
        require_member(leaf.0, &guard).unwrap();
        {
            let named = open_job(&format!("{JOB_PREFIX}{token}")).unwrap().unwrap();
            require_member(leaf.0, &named).unwrap();
        } // Do not hold an extra handle to the tested kill-on-close job.
        win(unsafe { TerminateProcess(owner.process.0, 123) }).unwrap();
        assert_eq!(owner.wait(Duration::from_secs(5)).unwrap(), Some(123));
        assert_eq!(unsafe { WaitForSingleObject(leaf.0, 5000) }, 0);
        let _coordinator = coordination(&disk.0, Duration::ZERO, false).unwrap();
        let (rows, reclaimed) = active(&disk.0).unwrap();
        assert!(rows.is_empty() && reclaimed);
        assert!(!disk.0.join(format!("{token}.json")).exists());
    }

    #[test]
    fn owned_tree_begins_contained_and_nested_lease_proves_membership() {
        let disk = Scratch::new();
        let marker = disk.0.join("nested leaf.pid");
        let row = sample_row(token().unwrap());
        let root = &disk.0;
        let row_path = root.join(format!("{}.json", row.token));
        let lease = exclusive(&row_path.with_extension("lock"))
            .unwrap()
            .unwrap();
        atomic_write(&row_path, &row.json(), true).unwrap();
        let job = create_job(Some(&row.name())).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut env = environment(&Command::new(&exe)).unwrap();
        env.insert(format!("{PREFIX}LEASE"), row.token.into());
        env.insert(
            format!("{PREFIX}RESOURCE_ROOT"),
            root.as_os_str().to_owned(),
        );
        env.insert("KDR_DISPOSABLE_LEAF".into(), marker.as_os_str().to_owned());
        assert!(
            inherited(root, &env)
                .err()
                .unwrap()
                .to_string()
                .contains("does not own")
        );
        let log = File::create(root.join("fixture stdout.txt")).unwrap();
        let child = Child::spawn(
            &job,
            exe.as_os_str(),
            &fixture_args("fixture_parent"),
            None,
            &env,
            Some(&log),
        )
        .unwrap();
        require_member(child.process.0, &job).unwrap();
        assert!(child.creation().unwrap() > 0);
        assert!(!marker.exists(), "work ran before resume");
        child.resume().unwrap();
        let ready = Instant::now();
        while !marker.exists() {
            if let Some(exit) = child.wait(Duration::from_millis(20)).unwrap() {
                panic!(
                    "nested fixture exited {exit}: {}",
                    fs::read_to_string(root.join("fixture stdout.txt")).unwrap()
                );
            }
            assert!(
                ready.elapsed() < Duration::from_secs(5),
                "nested fixture failed to start"
            );
        }
        assert_eq!(
            read_job::<Accounting>(&job, JOB_BASIC_ACCOUNTING)
                .unwrap()
                .active,
            2
        );
        drop(lease); // An unowned lock is not enough to reclaim a live tree.
        assert_eq!(active(root).unwrap().0.len(), 1);
        stop(&job, &child).unwrap();
        assert_eq!(
            read_job::<Accounting>(&job, JOB_BASIC_ACCOUNTING)
                .unwrap()
                .active,
            0
        );
        assert!(child.wait(Duration::ZERO).unwrap().is_some());
        assert!(active(root).unwrap().1);
    }

    fn isolated_cargo(repo: &Path, exe: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new(exe);
        cmd.current_dir(repo)
            .env_remove(format!("{PREFIX}LEASE"))
            .env(format!("{PREFIX}RESOURCE_ROOT"), repo.join("pool"))
            .env(format!("{PREFIX}MAX_ACTIVE"), "1")
            .env(format!("{PREFIX}MAX_COLD"), "1")
            .env(format!("{PREFIX}MAX_JOBS"), "1")
            .env(format!("{PREFIX}CPU_PERCENT"), "100")
            .env(format!("{PREFIX}FIFO"), "on")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("CARGO_BUILD_JOBS", "999");
        for key in [
            "MEMORY_PER_JOB_MIB",
            "COLD_BASE_MIB",
            "WARM_BASE_MIB",
            "PHYSICAL_RESERVE_MIB",
            "COMMIT_RESERVE_MIB",
        ] {
            cmd.env(format!("{PREFIX}{key}"), "1");
        }
        cmd
    }

    fn one_receipt(pool: &Path) -> String {
        let mut reports = fs::read_dir(pool.join("receipts")).unwrap();
        let path = reports.next().unwrap().unwrap().path();
        assert!(reports.next().is_none());
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn actual_cargo_waits_on_foreign_lease_then_receives_native_custody() {
        let disk = Scratch::new();
        let root = disk.0.join("pool");
        safe_directory(&root).unwrap();
        let mut foreign = sample_row(token().unwrap());
        foreign.request.policy.max_active = 1;
        let path = root.join(format!("{}.json", foreign.token));
        let lock_path = path.with_extension("lock");
        let lease = exclusive(&lock_path).unwrap().unwrap();
        atomic_write(&path, &foreign.json(), true).unwrap();
        let output = disk.0.join("cargo version.txt");
        let mut cargo = isolated_cargo(&disk.0, "cargo.exe");
        cargo.arg("--version");
        let file = File::create(&output).unwrap();

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| run(&disk.0, &mut cargo, false, Some(&file)));
            let started = Instant::now();
            let found = loop {
                if let Ok(files) = fs::read_dir(root.join("waiters")) {
                    if files
                        .filter_map(Result::ok)
                        .any(|f| f.file_name().to_str().and_then(ticket_sequence).is_some())
                    {
                        break true;
                    }
                }
                if started.elapsed() >= Duration::from_secs(5) || waiting.is_finished() {
                    break false;
                }
                sleep(Duration::from_millis(20));
            };
            {
                let _coordinator = coordination(&root, COORDINATION_GRACE, false).unwrap();
                remove(&path).unwrap();
                drop(lease);
                remove(&lock_path).unwrap();
            }
            let exit = waiting.join().unwrap().unwrap();
            assert!(found, "the Cargo request never created a FIFO ticket");
            assert_eq!(exit, 0);
        });
        assert!(fs::read_to_string(output).unwrap().starts_with("cargo "));
        let report = one_receipt(&root);
        let fields = Fields::parse(&report).unwrap();
        let terminal = Fields::parse(fields.raw("terminal").unwrap()).unwrap();
        assert!(terminal.number("totalProcesses").unwrap() >= 1);
        assert_eq!(terminal.number("activeProcesses").unwrap(), 0);
        assert_eq!(fields.raw("cleanup").unwrap(), "\"confirmed\"");
        assert!(
            fields
                .raw("processIdentity")
                .unwrap()
                .contains("\"creation_time_100ns\"")
        );
        assert_eq!(
            fields.raw("waitReasons").unwrap(),
            "[\"active_build_limit\"]"
        );
        assert!(active(&root).unwrap().0.is_empty());
        assert!(
            fs::read_dir(root.join("waiters"))
                .unwrap()
                .filter_map(Result::ok)
                .all(|f| f.file_name().to_str().and_then(ticket_sequence).is_none())
        );
    }

    #[test]
    fn failed_launch_releases_native_lease_and_publishes_terminal_receipt() {
        let disk = Scratch::new();
        let mut cmd = isolated_cargo(&disk.0, disk.0.join("missing/cargo.exe"));
        cmd.args(["build", "-j200"]);
        let root = disk.0.join("pool");
        let error = run(&disk.0, &mut cmd, false, None).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(3), "{error}");
        assert!(active(&root).unwrap().0.is_empty());
        let data = one_receipt(&root);
        let fields = Fields::parse(&data).unwrap();
        assert_eq!(fields.raw("status").unwrap(), "\"failed\"");
        assert_eq!(fields.number("jobs").unwrap(), 1);
        assert!(
            fields
                .raw("executedCommand")
                .unwrap()
                .contains("\"--jobs\",\"1\"")
        );
    }
}
