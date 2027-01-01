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

// Local modifications:
// - Create each child suspended, in the Job that owns its tree.
// - Hold concrete types instead of portable-pty's traits.

use super::NativeExport;
use super::WinChild;
use super::is_batch_extension;
use super::system_export;
use crate::win::job::JobObject;
use crate::win::procthreadattr::ProcThreadAttributeList;
use anyhow::Error;
use anyhow::bail;
use anyhow::ensure;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::Error as IoError;
use std::io::PipeReader;
use std::io::PipeWriter;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::S_OK;
use windows_sys::Win32::System::Console::COORD;
use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::Threading::CREATE_UNICODE_ENVIRONMENT;
use windows_sys::Win32::System::Threading::CreateProcessW;
use windows_sys::Win32::System::Threading::EXTENDED_STARTUPINFO_PRESENT;
use windows_sys::Win32::System::Threading::PROCESS_INFORMATION;
use windows_sys::Win32::System::Threading::ResumeThread;
use windows_sys::Win32::System::Threading::STARTF_USESTDHANDLES;
use windows_sys::Win32::System::Threading::STARTUPINFOEXW;
use windows_sys::core::HRESULT;

// Windows honours this flag, but its metadata does not name it.
const PSEUDOCONSOLE_RESIZE_QUIRK: u32 = 0x2;

type CreatePseudoConsole =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizePseudoConsole = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsole = unsafe extern "system" fn(HPCON);

struct ConPtyFuncs {
    create: CreatePseudoConsole,
    resize: ResizePseudoConsole,
    close: ClosePseudoConsole,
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
                create: mem::transmute::<NativeExport, CreatePseudoConsole>(create),
                resize: mem::transmute::<NativeExport, ResizePseudoConsole>(resize),
                close: mem::transmute::<NativeExport, ClosePseudoConsole>(close),
            }
        })
    };
    load().ok_or_else(|| {
        "failed to load ConPTY; Windows 10 October 2018 or newer is required".to_owned()
    })
});

pub(crate) struct PsuedoCon {
    con: HPCON,
    functions: &'static ConPtyFuncs,
    // Keep creation handles until a child is attached, then release our copies
    // so the external reader can observe a broken channel during teardown.
    creation_pipes: Mutex<Option<(PipeReader, PipeWriter)>>,
}

impl Drop for PsuedoCon {
    fn drop(&mut self) {
        // SAFETY: self owns the successfully created pseudoconsole. Callers must keep
        // draining its output (or close their reader) until teardown completes.
        unsafe { (self.functions.close)(self.con) };
    }
}

impl PsuedoCon {
    pub(crate) fn new(size: COORD, input: PipeReader, output: PipeWriter) -> Result<Self, Error> {
        let functions = CONPTY.as_ref().map_err(|err| anyhow::anyhow!("{err}"))?;
        let mut con: HPCON = 0;
        // SAFETY: input and output own live pipe handles; con is writable HPCON storage, and
        // both pipes are retained in Self on success.
        let result = unsafe {
            (functions.create)(
                size,
                input.as_raw_handle(),
                output.as_raw_handle(),
                PSEUDOCONSOLE_RESIZE_QUIRK,
                &mut con,
            )
        };
        ensure!(
            result == S_OK,
            "failed to create pseudo console: HRESULT {result}"
        );
        Ok(Self {
            con,
            functions,
            creation_pipes: Mutex::new(Some((input, output))),
        })
    }

    pub(crate) fn resize(&self, size: COORD) -> Result<(), Error> {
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

    pub(crate) fn spawn_managed_command(
        &self,
        command: PreparedConPtyCommand,
        managed: &Arc<crate::ManagedRootProcess>,
        launch: &crate::managed_process::WindowsOperation,
    ) -> anyhow::Result<WinChild> {
        let (child, initial_thread) = self.spawn_suspended(command, managed.conpty_job(), launch)?;
        managed.mark_conpty_contained();
        let resume = launch.check().and_then(|()| {
            // SAFETY: this is the owned primary thread of the suspended process.
            let resumed = unsafe { ResumeThread(initial_thread.as_raw_handle()) };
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

    fn spawn_suspended(
        &self,
        command: PreparedConPtyCommand,
        job: Arc<JobObject>,
        launch: &crate::managed_process::WindowsOperation,
    ) -> anyhow::Result<(WinChild, OwnedHandle)> {
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

        let mut attrs = ProcThreadAttributeList::with_capacity(/*num_attributes*/ 2)?;
        attrs.set_pty(self.con)?;
        attrs.set_job(job.as_raw_handle())?;
        si.lpAttributeList = attrs.as_mut_ptr();

        let mut pi = PROCESS_INFORMATION::default();

        let PreparedConPtyCommand {
            exe,
            mut cmdline,
            cwd,
            env_block,
        } = command;
        let flags =
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | crate::WINDOWS_CREATE_SUSPENDED;
        launch.check()?;

        // SAFETY: exe, cmdline, cwd, and env_block are terminated buffers retained for the
        // call; si and pi are initialized structures, pi is writable, and attrs retains the console/job
        // attributes.
        let res = unsafe {
            CreateProcessW(
                exe.as_ptr(),
                cmdline.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags,
                env_block.as_ptr().cast(),
                cwd.as_ptr(),
                (&raw const si).cast(),
                &mut pi,
            )
        };
        if res == 0 {
            let err = IoError::last_os_error();
            let exe = OsString::from_wide(&exe[..exe.len() - 1]);
            let cwd = OsString::from_wide(&cwd[..cwd.len() - 1]);
            // RPC callers display only the outer message. Keep the typed
            // cause as well, so launch refusal never depends on parsing text.
            let context = format!("CreateProcessW failed for executable {exe:?} in cwd {cwd:?}: {err}");
            return Err(Error::new(crate::pty::ConPtySpawnError(err)).context(context));
        }

        let observation = crate::process_observation::observe_process_start(
            "unified_conpty",
            crate::process_observation::ProcessRole::RequestedRoot,
            Some(pi.dwProcessId),
        );
        job.bind_contained_root(&observation);
        // SAFETY: Successful CreateProcessW returned this new thread handle, whose sole
        // ownership is transferred to OwnedHandle.
        let initial_thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread) };
        // SAFETY: Successful CreateProcessW returned this new process handle, whose sole
        // ownership is transferred to OwnedHandle.
        let proc = unsafe { OwnedHandle::from_raw_handle(pi.hProcess) };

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
    cwd: Vec<u16>,
    env_block: Vec<u16>,
}

impl PreparedConPtyCommand {
    pub(crate) fn new(
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        let program = OsStr::new(program);
        let lookup = |key| crate::windows_environment::windows_environment_value(env, key).map(OsStr::new);
        ensure!(
            !program.encode_wide().any(|c| c == 0),
            "program name contains a null character"
        );
        let cwd = resolve_current_directory(cwd)?;
        let exe_os = search_path(&cwd, lookup("PATH"), lookup("PATHEXT"), program)?;
        let cmdline = build_cmdline(&exe_os, args)?;
        let exe = exe_os.encode_wide().chain([0]).collect();
        let cwd = cwd.as_os_str().encode_wide().chain([0]).collect();
        let env_block =
            build_environment_block(crate::windows_environment::normalized_windows_environment(env))?;
        Ok(Self { exe, cmdline, cwd, env_block })
    }
}

fn resolve_current_directory(dir: &Path) -> anyhow::Result<std::path::PathBuf> {
    ensure!(!dir.as_os_str().is_empty(), "current directory is empty");
    ensure!(
        !dir.as_os_str().encode_wide().any(|c| c == 0),
        "current directory contains a null character"
    );
    // Resolve drive-relative and rooted paths using Windows' path rules.
    // An explicitly supplied cwd must never fall back to the host directory.
    Ok(std::path::absolute(dir)?)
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

fn build_cmdline(exe_os: &OsStr, args: &[String]) -> anyhow::Result<Vec<u16>> {
    // Batch argv needs CMD-specific escaping, not the native argv encoder below.
    // Refuse before dispatch instead of launching an invalid image or interpolating
    // caller arguments into an unsafe shell script.
    ensure!(
        !Path::new(exe_os).extension().is_some_and(is_batch_extension),
        "ConPTY {}", super::BATCH_ARGV_REFUSED
    );
    let cmd_payload_index = crate::windows_cmd_payload_index(exe_os, args);
    let mut cmdline = Vec::new();
    append_quoted(exe_os, &mut cmdline);
    for (index, arg) in args.iter().enumerate() {
        let arg = OsStr::new(arg);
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
                && !is_batch_extension(OsStr::new(suffix))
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
