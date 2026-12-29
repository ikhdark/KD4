//! Owns what Windows knows of another process: its image, its command line, its folder, its parent,
//! and when it started and ended.

use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;
use windows_sys::Wdk::System::Threading::PROCESSINFOCLASS;
use windows_sys::Wdk::System::Threading::ProcessBasicInformation;
use windows_sys::Wdk::System::Threading::ProcessCommandLineInformation;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Threading::GetExitCodeProcess;
use windows_sys::Win32::System::Threading::GetProcessTimes;
use windows_sys::Win32::System::Threading::OpenProcess;
use windows_sys::Win32::System::Threading::PROCESS_BASIC_INFORMATION;
use windows_sys::Win32::System::Threading::PROCESS_NAME_WIN32;
use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
use windows_sys::Win32::System::Threading::PROCESS_VM_READ;
use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// Windows counts from 1601 in steps of 100 ns.
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
/// The longest command line with the header in front of it.
const COMMAND_LINE_WORDS: usize = (65_536 + 64) / size_of::<u64>();
const MAX_IMAGE_CHARS: usize = 32_768;

/// A process as it was started.
#[derive(Clone, Debug)]
pub struct ProcessDetails {
    pub id: u32,
    pub parent: u32,
    pub started: SystemTime,
    pub image: PathBuf,
    /// The first word is the name that it was called by.
    pub argv: Vec<String>,
    /// Where the relative names of its command line start.
    pub folder: PathBuf,
}

impl ProcessDetails {
    /// `None` for a process of another user, or one that has ended.
    pub fn of(id: u32) -> Option<Self> {
        ProcessView::open(id)?.details()
    }
}

/// Holding it keeps the id from being used again.
pub(super) struct ProcessView {
    id: u32,
    handle: OwnedHandle,
}

impl ProcessView {
    pub(super) fn open(id: u32) -> Option<Self> {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ | PROCESS_SYNCHRONIZE;
        // SAFETY: only numbers go in, and the result is checked before anything owns it.
        let handle = unsafe {
            let handle = OpenProcess(access, 0, id);
            (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle.cast()))?
        };
        Some(Self { id, handle })
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle().cast()
    }

    pub(super) fn details(&self) -> Option<ProcessDetails> {
        let basic = self.basic()?;
        Some(ProcessDetails {
            id: self.id,
            parent: u32::try_from(basic.InheritedFromUniqueProcessId).unwrap_or_default(),
            started: self.times()?.0,
            image: self.image()?,
            argv: words(&self.command_line()?),
            folder: self.folder(&basic)?,
        })
    }

    /// When it ended and with which exit code, once it has.
    pub(super) fn end(&self) -> Option<(SystemTime, i32)> {
        let mut code = 0;
        // SAFETY: the handle is open and the place for the code can be written.
        let has_ended = unsafe {
            WaitForSingleObject(self.raw(), 0) == WAIT_OBJECT_0 && GetExitCodeProcess(self.raw(), &mut code) != 0
        };
        has_ended.then(|| Some((self.times()?.1, code.cast_signed())))?
    }

    fn times(&self) -> Option<(SystemTime, SystemTime)> {
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: the handle is open and all four places can be written.
        let is_known = unsafe { GetProcessTimes(self.raw(), &mut created, &mut exited, &mut kernel, &mut user) };
        let time = |time: FILETIME| {
            let ticks = u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
            SystemTime::UNIX_EPOCH + Duration::from_nanos(ticks.saturating_sub(UNIX_EPOCH_TICKS) * 100)
        };
        (is_known != 0).then(|| (time(created), time(exited)))
    }

    fn image(&self) -> Option<PathBuf> {
        let mut name = vec![0_u16; MAX_IMAGE_CHARS];
        let mut length = name.len() as u32;
        // SAFETY: Windows writes at most `length` characters and says how many it wrote.
        let is_known = unsafe {
            QueryFullProcessImageNameW(self.raw(), PROCESS_NAME_WIN32, name.as_mut_ptr(), &mut length)
        };
        (is_known != 0).then(|| PathBuf::from(String::from_utf16_lossy(&name[..length as usize])))
    }

    fn command_line(&self) -> Option<String> {
        let mut buffer = vec![0_u64; COMMAND_LINE_WORDS];
        self.query(ProcessCommandLineInformation, &mut buffer)?;
        // SAFETY: on success the buffer starts with a string whose text lies behind it in the same
        // buffer, and the buffer is aligned for both.
        unsafe {
            let text = &*buffer.as_ptr().cast::<UNICODE_STRING>();
            let characters = usize::from(text.Length) / size_of::<u16>();
            (!text.Buffer.is_null() && characters > 0)
                .then(|| String::from_utf16_lossy(std::slice::from_raw_parts(text.Buffer, characters)))
        }
    }

    fn basic(&self) -> Option<PROCESS_BASIC_INFORMATION> {
        let mut buffer = vec![0_u64; size_of::<PROCESS_BASIC_INFORMATION>() / size_of::<u64>()];
        self.query(ProcessBasicInformation, &mut buffer)?;
        // SAFETY: the buffer has the size and the alignment of the structure that Windows wrote.
        Some(unsafe { buffer.as_ptr().cast::<PROCESS_BASIC_INFORMATION>().read() })
    }

    fn query(&self, class: PROCESSINFOCLASS, buffer: &mut [u64]) -> Option<()> {
        let bytes = u32::try_from(size_of_val(buffer)).ok()?;
        // SAFETY: Windows writes at most `bytes` bytes.
        let status = unsafe {
            NtQueryInformationProcess(self.raw(), class, buffer.as_mut_ptr().cast(), bytes, std::ptr::null_mut())
        };
        (status == 0).then_some(())
    }

    /// The process keeps it in its own memory, at places that are the same in every 64-bit Windows.
    fn folder(&self, basic: &PROCESS_BASIC_INFORMATION) -> Option<PathBuf> {
        const PARAMETERS: usize = 0x20;
        const CURRENT_FOLDER: usize = 0x38;
        let parameters = self.memory(basic.PebBaseAddress as usize + PARAMETERS, size_of::<u64>())?;
        // The length in bytes and, after some room, the place of the text.
        let text = self.memory(address(&parameters)? + CURRENT_FOLDER, 2 * size_of::<u64>())?;
        let bytes = usize::from(u16::from_le_bytes(text[..2].try_into().ok()?));
        let text = self.memory(address(&text[size_of::<u64>()..])?, bytes)?;
        let text = text.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]])).collect::<Vec<_>>();
        Some(PathBuf::from(String::from_utf16(&text).ok()?))
    }

    fn memory(&self, place: usize, bytes: usize) -> Option<Vec<u8>> {
        let mut buffer = vec![0; bytes];
        // SAFETY: Windows writes at most `bytes` bytes, and it checks the place in the other process.
        let is_read = unsafe {
            ReadProcessMemory(self.raw(), place as *const _, buffer.as_mut_ptr().cast(), bytes, std::ptr::null_mut())
        };
        (is_read != 0).then_some(buffer)
    }
}

fn address(bytes: &[u8]) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(bytes.get(..size_of::<u64>())?.try_into().ok()?)).ok()
}

/// Quotes keep a word together, and a backslash before one makes it a part of the word.
fn words(line: &str) -> Vec<String> {
    let (mut words, mut word, mut is_quoted, mut is_open) = (Vec::new(), String::new(), false, false);
    let mut chars = line.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\\' => {
                let mut slashes = 1;
                while chars.next_if_eq(&'\\').is_some() {
                    slashes += 1;
                }
                // Only in front of a quote two of them stand for one.
                let is_before_quote = chars.peek() == Some(&'"');
                let kept = if is_before_quote { slashes / 2 } else { slashes };
                word.extend(std::iter::repeat_n('\\', kept));
                if is_before_quote && slashes % 2 == 1 {
                    word.extend(chars.next());
                }
                is_open = true;
            }
            '"' if is_quoted && chars.peek() == Some(&'"') => word.extend(chars.next()),
            '"' => (is_quoted, is_open) = (!is_quoted, true),
            char if char.is_whitespace() && !is_quoted => {
                if is_open {
                    words.push(std::mem::take(&mut word));
                    is_open = false;
                }
            }
            char => {
                word.push(char);
                is_open = true;
            }
        }
    }
    words.extend(is_open.then_some(word));
    words
}