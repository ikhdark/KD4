#![allow(clippy::expect_used)]
#![allow(clippy::upper_case_acronyms)]

// This file is copied from https://github.com/wezterm/wezterm (MIT license).
// Copyright (c) 2018-Present Wez Furlong
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use super::WinChild;
use crate::win::job::JobObject;
use crate::win::procthreadattr::ProcThreadAttributeList;
use anyhow::Error;
use anyhow::bail;
use anyhow::ensure;
use filedescriptor::FileDescriptor;
use filedescriptor::OwnedHandle;
use portable_pty::cmdbuilder::CommandBuilder;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::Error as IoError;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use winapi::shared::minwindef::DWORD;
use winapi::shared::minwindef::FARPROC;
#[cfg(test)]
use winapi::shared::ntdef::NTSTATUS;
#[cfg(test)]
use winapi::shared::ntstatus::STATUS_SUCCESS;
use winapi::shared::winerror::HRESULT;
use winapi::shared::winerror::S_OK;
use winapi::um::handleapi::*;
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::libloaderapi::GetProcAddress;
use winapi::um::processthreadsapi::*;
use winapi::um::winbase::CREATE_UNICODE_ENVIRONMENT;
use winapi::um::winbase::EXTENDED_STARTUPINFO_PRESENT;
use winapi::um::winbase::STARTF_USESTDHANDLES;
use winapi::um::winbase::STARTUPINFOEXW;
use winapi::um::wincon::COORD;
use winapi::um::winnt::HANDLE;
#[cfg(test)]
use winapi::um::winnt::OSVERSIONINFOW;

pub type HPCON = HANDLE;

pub const PSEUDOCONSOLE_RESIZE_QUIRK: DWORD = 0x2;
// https://learn.microsoft.com/en-gb/windows/console/createpseudoconsole
// https://learn.microsoft.com/en-gb/windows/release-health/release-information
#[cfg(test)]
const MIN_CONPTY_BUILD: u32 = 17_763;

type CreatePseudoConsole =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, DWORD, *mut HPCON) -> HRESULT;
type ResizePseudoConsole = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsole = unsafe extern "system" fn(HPCON);
#[cfg(test)]
type RtlGetVersion = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> NTSTATUS;

struct ConPtyFuncs {
    create: CreatePseudoConsole,
    resize: ResizePseudoConsole,
    close: ClosePseudoConsole,
}

// Kernel32 and ntdll are process-lifetime modules. Resolve exports from the
// loaded system modules without performing a DLL search or loading a library.
fn system_export(module: &str, name: &'static std::ffi::CStr) -> Option<FARPROC> {
    let wide: Vec<u16> = module.encode_utf16().chain(Some(0)).collect();
    // SAFETY: wide is NUL-terminated and name is a C string.
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }
    let address = unsafe { GetProcAddress(module, name.as_ptr()) };
    (!address.is_null()).then_some(address)
}

static CONPTY: LazyLock<Result<ConPtyFuncs, String>> = LazyLock::new(|| {
    let load = || -> Option<ConPtyFuncs> {
        let create = system_export("kernel32.dll", c"CreatePseudoConsole")?;
        let resize = system_export("kernel32.dll", c"ResizePseudoConsole")?;
        let close = system_export("kernel32.dll", c"ClosePseudoConsole")?;
        // SAFETY: these named kernel32 exports have the WINAPI signatures
        // above; the loaded module outlives the cache.
        Some(unsafe {
            ConPtyFuncs {
                create: mem::transmute::<FARPROC, CreatePseudoConsole>(create),
                resize: mem::transmute::<FARPROC, ResizePseudoConsole>(resize),
                close: mem::transmute::<FARPROC, ClosePseudoConsole>(close),
            }
        })
    };
    load().ok_or_else(|| {
        "failed to load ConPTY; Windows 10 October 2018 or newer is required".to_owned()
    })
});

#[cfg(test)]
fn conpty_supported() -> bool {
    windows_build_number().is_some_and(|build| build >= MIN_CONPTY_BUILD)
}

#[cfg(test)]
fn windows_build_number() -> Option<u32> {
    let export = system_export("ntdll.dll", c"RtlGetVersion")?;
    // SAFETY: this is the named ntdll export with the declared NTAPI signature.
    let rtl_get_version = unsafe { mem::transmute::<FARPROC, RtlGetVersion>(export) };
    // SAFETY: OSVERSIONINFOW contains integer and fixed-array fields for which the zero
    // representation is valid.
    let mut info: OSVERSIONINFOW = unsafe { mem::zeroed() };
    info.dwOSVersionInfoSize = mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: info is writable OSVERSIONINFOW storage with its size initialized.
    let status = unsafe { rtl_get_version(&mut info) };
    if status == STATUS_SUCCESS {
        Some(info.dwBuildNumber)
    } else {
        None
    }
}

pub struct PsuedoCon {
    con: HPCON,
    functions: &'static ConPtyFuncs,
    // Keep creation handles until a child is attached, then release our copies
    // so the external reader can observe a broken channel during teardown.
    creation_pipes: Mutex<Option<(FileDescriptor, FileDescriptor)>>,
}

// SAFETY: The pseudoconsole and its pipe handles are process-owned resources with no creator-
// thread affinity; moving this sole owner preserves their lifetime and exclusive cleanup.
unsafe impl Send for PsuedoCon {}
// SAFETY: Shared methods only read the owned handle and issue Win32 resize or process-creation
// requests. Pipe ownership is protected by a mutex, and exclusive Drop prevents closing the
// pseudoconsole while borrowed.
unsafe impl Sync for PsuedoCon {}

impl Drop for PsuedoCon {
    fn drop(&mut self) {
        // SAFETY: self owns the successfully created pseudoconsole. Callers must keep
        // draining its output (or close their reader) until teardown completes.
        unsafe { (self.functions.close)(self.con) };
    }
}

impl PsuedoCon {
    pub fn raw_handle(&self) -> HPCON {
        self.con
    }

    pub fn new(size: COORD, input: FileDescriptor, output: FileDescriptor) -> Result<Self, Error> {
        let functions = CONPTY.as_ref().map_err(|err| anyhow::anyhow!("{err}"))?;
        let mut con: HPCON = INVALID_HANDLE_VALUE;
        // SAFETY: input and output own live pipe handles; con is writable HPCON storage, and
        // both pipes are retained in Self on success.
        let result = unsafe {
            (functions.create)(
                size,
                input.as_raw_handle() as _,
                output.as_raw_handle() as _,
                PSEUDOCONSOLE_RESIZE_QUIRK,
                &mut con,
            )
        };
        ensure!(
            result == S_OK,
            "failed to create psuedo console: HRESULT {result}"
        );
        Ok(Self {
            con,
            functions,
            creation_pipes: Mutex::new(Some((input, output))),
        })
    }

    pub fn resize(&self, size: COORD) -> Result<(), Error> {
        // SAFETY: self owns the live pseudoconsole for this call; dimensions are scalar values
        // validated by Windows.
        let result = unsafe { (self.functions.resize)(self.con, size) };
        ensure!(
            result == S_OK,
            "failed to resize console to {}x{}: HRESULT: {}",
            size.X,
            size.Y,
            result
        );
        Ok(())
    }

    pub fn spawn_command(&self, cmd: CommandBuilder) -> anyhow::Result<WinChild> {
        let command = PreparedConPtyCommand::from_builder(&cmd)?;
        let job = Arc::new(JobObject::create_contained()?);
        self.spawn_native(command, job, None).map(|(child, _initial_thread)| child)
    }

    pub(crate) fn prepare_managed_command(
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
    ) -> anyhow::Result<PreparedConPtyCommand> {
        PreparedConPtyCommand::new(program, args, cwd, env)
    }

    pub(crate) fn spawn_managed_command(
        &self,
        command: PreparedConPtyCommand,
        managed: &Arc<crate::ManagedRootProcess>,
        launch: &crate::managed_process::WindowsOperation,
    ) -> anyhow::Result<WinChild> {
        let (child, initial_thread) = self.spawn_native(command, managed.conpty_job(), Some(launch))?;
        managed.mark_conpty_contained();
        let resume = launch.check().and_then(|()| {
            // SAFETY: this is the owned primary thread of the suspended process.
            let resumed = unsafe { ResumeThread(initial_thread.as_raw_handle().cast()) };
            if resumed == u32::MAX {
                Err(IoError::last_os_error())
            } else {
                Ok(())
            }
        });
        if let Err(error) = resume {
            // The cutoff can pass inside CreateProcessW. The child is already
            // contained and still suspended; transfer native custody, not just
            // its Job, until the suspended root and tree are both gone.
            managed.reconcile_unstarted_conpty(child);
            return Err(error.into());
        }
        Ok(child)
    }

    fn spawn_native(
        &self,
        command: PreparedConPtyCommand,
        job: Arc<JobObject>,
        launch: Option<&crate::managed_process::WindowsOperation>,
    ) -> anyhow::Result<(WinChild, OwnedHandle)> {
        // SAFETY: STARTUPINFOEXW is an integer-and-pointer Windows structure with a valid all-
        // zero initial representation.
        let mut si: STARTUPINFOEXW = unsafe { mem::zeroed() };
        si.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

        let mut attrs = ProcThreadAttributeList::with_capacity(/*num_attributes*/ 2)?;
        attrs.set_pty(self.con)?;
        attrs.set_job(job.as_raw_handle().cast())?;
        si.lpAttributeList = attrs.as_mut_ptr();

        // SAFETY: PROCESS_INFORMATION contains integer and handle fields for which the zero
        // initial representation is valid.
        let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };

        let PreparedConPtyCommand {
            exe,
            mut cmdline,
            cwd,
            mut env_block,
        } = command;
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
        let flags = if let Some(launch) = launch {
            launch.check()?;
            flags | crate::WINDOWS_CREATE_SUSPENDED
        } else {
            flags
        };

        // SAFETY: exe, cmdline, cwd, and env_block are terminated buffers retained for the
        // call; si and pi are initialized writable structures and attrs retains the console/job
        // attributes.
        let res = unsafe {
            CreateProcessW(
                exe.as_ptr(),
                cmdline.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                flags,
                env_block.as_mut_ptr() as *mut _,
                cwd.as_ref().map_or(ptr::null(), std::vec::Vec::as_ptr),
                &mut si.StartupInfo,
                &mut pi,
            )
        };
        if res == 0 {
            let err = IoError::last_os_error();
            let exe = OsString::from_wide(&exe[..exe.len() - 1]);
            let cwd = cwd
                .as_ref()
                .map(|dir| OsString::from_wide(&dir[..dir.len() - 1]));
            let context = format!("CreateProcessW failed for executable {exe:?} in cwd {cwd:?}");
            log::error!("{context}: {err}");
            return Err(Error::new(crate::pty::ConPtySpawnError(err)).context(context));
        }

        let observation = crate::process_observation::observe_process_start(
            "unified_conpty",
            crate::process_observation::ProcessRole::RequestedRoot,
            Some(pi.dwProcessId),
            None,
        );
        job.bind_contained_root(&observation);
        // SAFETY: Successful CreateProcessW returned this new thread handle, whose sole
        // ownership is transferred to OwnedHandle.
        let initial_thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread as _) };
        // SAFETY: Successful CreateProcessW returned this new process handle, whose sole
        // ownership is transferred to OwnedHandle.
        let proc = unsafe { OwnedHandle::from_raw_handle(pi.hProcess as _) };

        // CreateProcessW has attached the child; ConPTY now owns its pipe copies.
        self.creation_pipes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Ok((WinChild::new(proc, job), initial_thread))
    }
}

/// Exact input for CreateProcessW, independent of console and Job resources.
pub(crate) struct PreparedConPtyCommand {
    exe: Vec<u16>,
    cmdline: Vec<u16>,
    cwd: Option<Vec<u16>>,
    env_block: Vec<u16>,
}

impl PreparedConPtyCommand {
    pub(crate) fn new(
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        Self::prepare(
            OsStr::new(program),
            args,
            Some(cwd.as_os_str()),
            |key| crate::pipe::windows_environment_value(env, key).map(OsStr::new),
            || build_environment_block(crate::pipe::normalized_windows_environment(env)),
        )
    }

    fn from_builder(cmd: &CommandBuilder) -> anyhow::Result<Self> {
        let argv = cmd.get_argv();
        let program = if cmd.is_default_prog() {
            cmd.get_env("ComSpec").unwrap_or(OsStr::new("cmd.exe"))
        } else {
            argv.first().ok_or_else(|| anyhow::anyhow!("missing program name"))?
        };
        Self::prepare(
            program,
            argv.get(1..).unwrap_or_default(),
            cmd.get_cwd().map(OsString::as_os_str),
            |key| cmd.get_env(key),
            || cmd.windows_environment_block(),
        )
    }

    fn prepare<'a>(
        program: &OsStr,
        args: &[impl AsRef<OsStr>],
        cwd: Option<&OsStr>,
        lookup: impl Fn(&str) -> Option<&'a OsStr>,
        build_environment: impl FnOnce() -> anyhow::Result<Vec<u16>>,
    ) -> anyhow::Result<Self> {
        ensure!(
            !program.encode_wide().any(|c| c == 0),
            "program name contains a null character"
        );
        let cwd = resolve_current_directory(cwd, lookup("USERPROFILE"))?;
        let search_cwd = match &cwd {
            Some(cwd) => cwd.clone(),
            None => env::current_dir()?,
        };
        let exe_os = search_path(&search_cwd, lookup("PATH"), lookup("PATHEXT"), program)?;
        let cmdline = build_cmdline(&exe_os, args)?;
        let exe = exe_os.encode_wide().chain([0]).collect();
        let cwd = cwd.map(|cwd| cwd.as_os_str().encode_wide().chain([0]).collect());
        let env_block = build_environment()?;
        Ok(Self { exe, cmdline, cwd, env_block })
    }
}

fn resolve_current_directory(
    cwd: Option<&OsStr>,
    user_profile: Option<&OsStr>,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    let Some(dir) = cwd.or_else(|| user_profile.filter(|path| Path::new(path).is_dir())) else {
        return Ok(None);
    };
    let dir = if Path::new(dir).is_relative() {
        env::current_dir()?.join(dir)
    } else {
        dir.into()
    };
    ensure!(
        !dir.as_os_str().encode_wide().any(|c| c == 0),
        "current directory contains a null character"
    );
    Ok(Some(dir))
}

fn build_environment_block<'a>(
    environment: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> anyhow::Result<Vec<u16>> {
    let mut block = Vec::new();
    for (key, value) in environment {
        ensure!(
            !key.contains('\0') && !value.contains('\0'),
            "environment contains a null character"
        );
        // Windows uses =X: entries to carry the current directory for drive X.
        let drive_directory = matches!(
            key.as_bytes(),
            [b'=', drive, b':'] if drive.is_ascii_alphabetic()
        );
        ensure!(
            !key.is_empty() && (!key.contains('=') || drive_directory),
            "invalid ConPTY environment variable name"
        );
        block.extend(OsStr::new(key).encode_wide());
        block.push(b'=' as u16);
        block.extend(OsStr::new(value).encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn build_cmdline(exe_os: &OsStr, args: &[impl AsRef<OsStr>]) -> anyhow::Result<Vec<u16>> {
    // Batch argv needs CMD-specific escaping, not the native argv encoder below.
    // Refuse before dispatch instead of launching an invalid image or interpolating
    // caller arguments into an unsafe shell script.
    ensure!(
        !Path::new(&exe_os).extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
        }),
        "ConPTY cannot execute batch argv directly; invoke cmd.exe /d /c with an explicit shell script"
    );
    let cmd_payload_index = crate::windows_cmd_payload_index(exe_os, args);
    let mut cmdline = Vec::new();
    append_quoted(exe_os, &mut cmdline);
    for (index, arg) in args.iter().enumerate() {
        let arg = arg.as_ref();
        cmdline.push(' ' as u16);
        ensure!(
            !arg.encode_wide().any(|c| c == 0),
            "ConPTY argument {} for executable {exe_os:?} contains a null character",
            index + 1
        );
        if Some(index) == cmd_payload_index {
            cmdline.push('"' as u16);
            cmdline.extend(arg.encode_wide());
            cmdline.push('"' as u16);
        } else {
            append_quoted(arg, &mut cmdline);
        }
    }
    cmdline.push(0);

    Ok(cmdline)
}

fn search_path(
    cwd: &Path,
    path: Option<&OsStr>,
    extensions: Option<&OsStr>,
    exe: &OsStr,
) -> anyhow::Result<OsString> {
    let host_extensions = env::var_os("PATHEXT");
    let extensions = extensions
        .or(host_extensions.as_deref())
        .unwrap_or(OsStr::new(".EXE"));
    let extensions = env::split_paths(extensions)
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
                && suffix.chars().all(|ch| {
                    !ch.is_control()
                        && !matches!(ch, '.' | ' ' | '/' | '\\' | ':' | '"' | '<' | '>' | '|' | '?' | '*')
                })
        })
        .collect::<Vec<_>>();
    let probe = |path: std::path::PathBuf| {
        if path.is_file() {
            return Some(path.into_os_string());
        }
        // Append a native extension to the whole spelling, including any suffix
        // the caller supplied. Never replace that suffix with a different one.
        // An explicitly requested batch path still reaches build_cmdline's
        // rejection; PATHEXT must not select one ahead of a native image.
        for ext in &extensions {
            let mut candidate = path.as_os_str().to_owned();
            candidate.push(ext);
            if Path::new(&candidate).is_file() {
                return Some(candidate);
            }
        }
        None
    };
    let qualified = Path::new(exe).components().count() != 1
        || Path::new(exe).file_name().is_none()
        || exe
            .encode_wide()
            .any(|ch| ch == u16::from(b'/') || ch == u16::from(b'\\'));
    if qualified {
        // GetFullPathName semantics resolve drive-relative and root-relative
        // spellings without changing process-global cwd.
        let candidate = std::path::absolute(cwd.join(exe))?;
        return probe(candidate).ok_or_else(|| {
            anyhow::anyhow!("program {exe:?} not found relative to execution directory {cwd:?}")
        });
    }
    let host_path = env::var_os("PATH");
    if let Some(path) = path.or(host_path.as_deref()) {
        for path in env::split_paths(path) {
            if let Some(candidate) = probe(std::path::absolute(cwd.join(path).join(exe))?) {
                return Ok(candidate);
            }
        }
    }
    // The execution directory is only a last resort for a bare name: a file
    // planted in the workspace must not shadow the same program on PATH.
    if let Some(candidate) = probe(cwd.join(exe)) {
        return Ok(candidate);
    }

    bail!("program {exe:?} not found in the execution directory or PATH")
}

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


#[cfg(test)]
mod tests {
    use super::build_cmdline;
    use super::search_path;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn conpty_system_exports_query_create_resize_and_close() {
        use crate::win::conpty::RawConPty;
        use winapi::um::wincon::COORD;

        assert!(super::conpty_supported());
        let (con, input, output) = RawConPty::new(80, 24).unwrap().into_handles();
        con.resize(COORD { X: 100, Y: 40 }).unwrap();
        drop((input, output));
        drop(con);
    }

    #[test]
    fn conpty_child_waits_for_actual_exit_259() {
        use crate::win::conpty::RawConPty;
        use portable_pty::Child;
        use portable_pty::cmdbuilder::CommandBuilder;
        use std::time::Duration;
        use std::time::Instant;

        const RELEASE: &str = "KD4_CONPTY_WAIT_TEST_RELEASE";
        if let Some(gate) = std::env::var_os(RELEASE) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let expected = std::os::windows::ffi::OsStringExt::from_wide(&[0x61, 0xd800, 0x62]);
            if std::env::var_os("KD4_CONPTY_WAIT_TEST_WTF16") != Some(expected) {
                std::process::exit(3);
            }
            while !Path::new(&gate).exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::process::exit(if Path::new(&gate).exists() { 259 } else { 2 });
        }

        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for blocking in [true, false] {
            let gate = temp.path().join(if blocking { "wait" } else { "future" });
            let (console, input, output) = RawConPty::new(80, 24).unwrap().into_handles();
            let mut command = CommandBuilder::new(std::env::current_exe().unwrap());
            command.args([
                "--exact",
                "win::psuedocon::tests::conpty_child_waits_for_actual_exit_259",
            ]);
            command.env(RELEASE, &gate);
            command.env(
                "KD4_CONPTY_WAIT_TEST_WTF16",
                <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[
                    0x61, 0xd800, 0x62,
                ]),
            );
            let mut child = console.spawn_command(command).unwrap();
            assert!(child.try_wait().unwrap().is_none());

            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                std::fs::write(gate, []).unwrap();
            });
            let exit = if blocking {
                child.wait().unwrap()
            } else {
                runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(6), &mut child)
                        .await
                        .unwrap()
                        .unwrap()
                })
            };
            release.join().unwrap();
            assert_eq!(exit.exit_code(), 259);
            assert_eq!(child.try_wait().unwrap().unwrap().exit_code(), 259);
            drop((input, output));
            drop(console);
        }
    }

    #[test]
    fn conpty_pathext_preserves_suffix_and_skips_batch_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        for name in ["tool.EXE", "tool.v1.EXE", "tool.v1.cmd", "script.cmd"] {
            std::fs::write(cwd.join(name), []).unwrap();
        }
        let extensions = Some(OsStr::new(".CMD;.invalid/separator;.EXE"));
        let search = |exe| search_path(cwd, Some(cwd.as_os_str()), extensions, OsStr::new(exe));
        let selected = search("tool.v1").unwrap();
        assert_eq!(Path::new(&selected), cwd.join("tool.v1.EXE"));
        assert!(search("script").is_err());
        let batch = search("script.cmd").unwrap();
        assert!(build_cmdline(&batch, &[] as &[&OsStr]).is_err());
    }
}
