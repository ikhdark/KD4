use super::WinChild;
use crate::cmdbuilder::CommandBuilder;
use crate::win::procthreadattr::ProcThreadAttributeList;
use anyhow::{ensure, Error};
use filedescriptor::{FileDescriptor, OwnedHandle};
use lazy_static::lazy_static;
use std::ffi::OsString;
use std::io::Error as IoError;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::{mem, ptr};
use winapi::shared::minwindef::{DWORD, HMODULE};
use winapi::shared::winerror::{HRESULT, S_OK};
use winapi::um::handleapi::*;
use winapi::um::libloaderapi::{
    FreeLibrary, GetModuleHandleW, GetProcAddress, LoadLibraryExW,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use winapi::um::processthreadsapi::*;
use winapi::um::winbase::{
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};
use winapi::um::wincon::COORD;
use winapi::um::winnt::HANDLE;

pub type HPCON = HANDLE;

pub const PSEUDOCONSOLE_RESIZE_QUIRK: DWORD = 0x2;
pub const PSEUDOCONSOLE_WIN32_INPUT_MODE: DWORD = 0x4;
#[allow(dead_code)]
pub const PSEUDOCONSOLE_PASSTHROUGH_MODE: DWORD = 0x8;

type CreatePseudoConsole =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, DWORD, *mut HPCON) -> HRESULT;
type ResizePseudoConsole = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsole = unsafe extern "system" fn(HPCON);

struct ConPtyFuncs {
    create: CreatePseudoConsole,
    resize: ResizePseudoConsole,
    close: ClosePseudoConsole,
}

impl ConPtyFuncs {
    fn from_module(module: HMODULE) -> Option<Self> {
        let create = unsafe { GetProcAddress(module, b"CreatePseudoConsole\0".as_ptr().cast()) };
        let resize = unsafe { GetProcAddress(module, b"ResizePseudoConsole\0".as_ptr().cast()) };
        let close = unsafe { GetProcAddress(module, b"ClosePseudoConsole\0".as_ptr().cast()) };
        if create.is_null() || resize.is_null() || close.is_null() {
            return None;
        }
        // These named exports match the WINAPI signatures; "system" is
        // required on 32-bit x86 even though it coincides with "C" on x64.
        Some(Self {
            create: unsafe { mem::transmute::<_, CreatePseudoConsole>(create) },
            resize: unsafe { mem::transmute::<_, ResizePseudoConsole>(resize) },
            close: unsafe { mem::transmute::<_, ClosePseudoConsole>(close) },
        })
    }
}

fn load_conpty() -> Option<ConPtyFuncs> {
    // Kernel32 is already loaded. Require system support even when a bundled
    // ConPTY is present, consistent with the backend's minimum Windows version.
    let kernel_name = std::ffi::OsStr::new("kernel32.dll")
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let kernel = unsafe { GetModuleHandleW(kernel_name.as_ptr()) };
    if kernel.is_null() {
        return None;
    }
    let kernel = ConPtyFuncs::from_module(kernel)?;

    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("conpty.dll");
        if sibling.is_absolute() {
            let dll = sibling
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            // The optional provider must come from the executable directory;
            // neither the working directory nor PATH is a dependency directory.
            let module = unsafe {
                LoadLibraryExW(
                    dll.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if !module.is_null() {
                if let Some(functions) = ConPtyFuncs::from_module(module) {
                    // The process-wide cache must keep this module loaded for
                    // as long as its exports (and any of its HPCONs) can be used.
                    return Some(functions);
                }
                unsafe { FreeLibrary(module) };
            }
        }
    }
    Some(kernel)
}

lazy_static! {
    static ref CONPTY: Option<ConPtyFuncs> = load_conpty();
}

pub struct PsuedoCon {
    con: HPCON,
    functions: &'static ConPtyFuncs,
}

unsafe impl Send for PsuedoCon {}
unsafe impl Sync for PsuedoCon {}

impl Drop for PsuedoCon {
    fn drop(&mut self) {
        unsafe { (self.functions.close)(self.con) };
    }
}

impl PsuedoCon {
    pub fn new(size: COORD, input: FileDescriptor, output: FileDescriptor) -> Result<Self, Error> {
        let functions = CONPTY.as_ref().ok_or_else(|| {
            IoError::new(
                std::io::ErrorKind::Unsupported,
                "ConPTY is unavailable; Windows 10 October 2018 or newer is required",
            )
        })?;
        let mut con: HPCON = INVALID_HANDLE_VALUE;
        let result = unsafe {
            (functions.create)(
                size,
                input.as_raw_handle() as _,
                output.as_raw_handle() as _,
                // The byte-stream interface does not implement the cursor
                // inheritance handshake, so do not request cursor inheritance.
                PSEUDOCONSOLE_RESIZE_QUIRK | PSEUDOCONSOLE_WIN32_INPUT_MODE,
                &mut con,
            )
        };
        ensure!(
            result == S_OK,
            "failed to create psuedo console: HRESULT {}",
            result
        );
        Ok(Self { con, functions })
    }

    pub fn resize(&self, size: COORD) -> Result<(), Error> {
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
        let mut si: STARTUPINFOEXW = unsafe { mem::zeroed() };
        si.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
        // Explicitly set the stdio handles as invalid handles otherwise
        // we can end up with a weird state where the spawned process can
        // inherit the explicitly redirected output handles from its parent.
        // For example, when daemonizing wezterm-mux-server, the stdio handles
        // are redirected to a log file and the spawned process would end up
        // writing its output there instead of to the pty we just created.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

        let mut attrs = ProcThreadAttributeList::with_capacity(1)?;
        attrs.set_pty(self.con)?;
        si.lpAttributeList = attrs.as_mut_ptr();

        let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };

        let crate::cmdbuilder::WindowsSpawn {
            exe,
            mut cmdline,
            cwd,
            mut environment,
        } = cmd.prepare_windows_spawn()?;

        let res = unsafe {
            CreateProcessW(
                exe.as_ptr(),
                cmdline.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_mut_ptr().cast(),
                cwd.as_ptr(),
                &mut si.StartupInfo,
                &mut pi,
            )
        };
        if res == 0 {
            let err = IoError::last_os_error();
            let context = format!(
                "CreateProcessW `{:?}` in cwd `{:?}` failed",
                // CreateProcessW may modify the command line. Use the
                // immutable executable path as the failure diagnostic.
                OsString::from_wide(exe.strip_suffix(&[0]).unwrap_or(&exe)),
                OsString::from_wide(cwd.strip_suffix(&[0]).unwrap_or(&cwd)),
            );
            log::error!("{context}: {err}");
            return Err(Error::new(err).context(context));
        }

        // Make sure we close out the thread handle so we don't leak it;
        // we do this simply by making it owned
        let _main_thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread as _) };
        let proc = unsafe { OwnedHandle::from_raw_handle(pi.hProcess as _) };

        Ok(WinChild::new(proc))
    }
}
