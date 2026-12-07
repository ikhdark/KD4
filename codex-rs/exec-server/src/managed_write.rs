//! Private Windows entrypoint for managed, non-interactive native launches.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::Component;
use std::path::Path;
use std::path::Prefix;
use std::ptr::null;
use std::ptr::null_mut;
use std::ptr::{self};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::FILE_CREATE;
use windows_sys::Wdk::Storage::FileSystem::FILE_DIRECTORY_FILE;
use windows_sys::Wdk::Storage::FileSystem::FILE_SYNCHRONOUS_IO_NONALERT;
use windows_sys::Wdk::Storage::FileSystem::NtCreateFile;
use windows_sys::Win32::Foundation::DUPLICATE_SAME_ACCESS;
use windows_sys::Win32::Foundation::DuplicateHandle;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;
use windows_sys::Win32::Foundation::OBJ_DONT_REPARSE;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::Authorization::SDDL_REVISION_1;
use windows_sys::Win32::Security::CreateRestrictedToken;
use windows_sys::Win32::Security::DISABLE_MAX_PRIVILEGE;
use windows_sys::Win32::Security::EqualSid;
use windows_sys::Win32::Security::GetLengthSid;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::IsTokenRestricted;
use windows_sys::Win32::Security::SID_AND_ATTRIBUTES;
use windows_sys::Win32::Security::SetTokenInformation;
use windows_sys::Win32::Security::TOKEN_ADJUST_DEFAULT;
use windows_sys::Win32::Security::TOKEN_ASSIGN_PRIMARY;
use windows_sys::Win32::Security::TOKEN_DUPLICATE;
use windows_sys::Win32::Security::TOKEN_GROUPS;
use windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS;
use windows_sys::Win32::Security::TOKEN_MANDATORY_LABEL;
use windows_sys::Win32::Security::TOKEN_MANDATORY_POLICY;
use windows_sys::Win32::Security::TOKEN_MANDATORY_POLICY_NO_WRITE_UP;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Security::TOKEN_USER;
use windows_sys::Win32::Security::TokenIntegrityLevel;
use windows_sys::Win32::Security::TokenMandatoryPolicy;
use windows_sys::Win32::Security::TokenRestrictedSids;
use windows_sys::Win32::Security::TokenUser;
use windows_sys::Win32::Security::WRITE_RESTRICTED;
use windows_sys::Win32::Storage::FileSystem::CreateFileW;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_PIPE;
use windows_sys::Win32::Storage::FileSystem::GetFileType;
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
use windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING;
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Console::GetStdHandle;
use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;
use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;
use windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE;
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_BREAKAWAY_OK;
use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
use windows_sys::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION;
use windows_sys::Win32::System::JobObjects::JobObjectExtendedLimitInformation;
use windows_sys::Win32::System::JobObjects::QueryInformationJobObject;
use windows_sys::Win32::System::Memory::LocalAlloc;
use windows_sys::Win32::System::Pipes::GetNamedPipeInfo;
use windows_sys::Win32::System::Pipes::PIPE_SERVER_END;
use windows_sys::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
use windows_sys::Win32::System::Threading::CreateProcessAsUserW;
use windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList;
use windows_sys::Win32::System::Threading::EXTENDED_STARTUPINFO_PRESENT;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::GetExitCodeProcess;
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::System::Threading::InitializeProcThreadAttributeList;
use windows_sys::Win32::System::Threading::OpenProcessToken;
use windows_sys::Win32::System::Threading::PROC_THREAD_ATTRIBUTE_HANDLE_LIST;
use windows_sys::Win32::System::Threading::PROCESS_INFORMATION;
use windows_sys::Win32::System::Threading::ResumeThread;
use windows_sys::Win32::System::Threading::STARTF_USESTDHANDLES;
use windows_sys::Win32::System::Threading::STARTUPINFOEXW;
use windows_sys::Win32::System::Threading::TerminateProcess;
use windows_sys::Win32::System::Threading::UpdateProcThreadAttribute;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// Run the arguments after the private managed-child marker. The caller must
/// be the trusted pipe launcher, already attached to its non-breakaway Job.
pub fn run(args: impl IntoIterator<Item = OsString>) -> i32 {
    match run_child(args.into_iter()) {
        Ok(code) => code as i32,
        Err(error) => {
            eprintln!("managed Windows child: {error}");
            1
        }
    }
}

fn run_child(mut args: impl Iterator<Item = OsString>) -> io::Result<u32> {
    let output = match args.next().as_deref() {
        Some(mode) if mode == "--read-only" => None,
        Some(mode) if mode == "--output" => {
            Some(args.next().ok_or_else(|| invalid("missing output path"))?)
        }
        _ => return Err(invalid("expected --read-only or --output <directory>")),
    };
    if !args.next().is_some_and(|arg| arg == "--") {
        return Err(invalid("expected -- before the native executable"));
    }
    let exe = args
        .next()
        .ok_or_else(|| invalid("missing native executable"))?;
    if !Path::new(&exe).is_absolute()
        || Path::new(&exe)
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("exe") && !ext.eq_ignore_ascii_case("com"))
    {
        return Err(invalid("expected an absolute .exe or .com path"));
    }
    let app = wide_z(&exe)?;
    let mut command = native_command_line(&exe, &args.collect::<Vec<_>>())?;
    require_contained_job()?;

    let parent_token = current_token()?;
    // A second restriction can silently intersect SID lists. Reject an
    // already restricted launcher instead of using it as a fresh authority.
    // SAFETY: parent_token owns a live TOKEN_QUERY handle.
    if unsafe { IsTokenRestricted(parent_token.as_raw_handle()) } != 0 {
        return Err(io::Error::other("launcher token is already restricted"));
    }
    let value = uuid::Uuid::new_v4().as_u128();
    let sid = format!(
        "S-1-5-21-{}-{}-{}-{}",
        value as u32,
        (value >> 32) as u32,
        (value >> 64) as u32,
        (value >> 96) as u32
    );
    let token = restricted_token(&parent_token, &sid)?;

    // No token, process, directory, or preexisting file handle is inherited.
    let stdin = stdin_handle()?;
    let stdout = client_pipe(std_handle(STD_OUTPUT_HANDLE), "stdout")?;
    let stderr = client_pipe(std_handle(STD_ERROR_HANDLE), "stderr")?;
    let handles = [
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    let attributes = HandleList::new(&handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.as_ptr();

    // Bind the optional grant atomically to a newly created directory. Keep
    // the pins until the child exits; do not remove or reuse output on error.
    let _output = output
        .as_deref()
        .map(|path| create_output(Path::new(path), &parent_token, &sid))
        .transpose()?;

    let mut child = PROCESS_INFORMATION::default();
    // SAFETY: the live token, UTF-16 strings, startup data and handles have
    // their documented layouts. Null environment and cwd preserve the
    // prepared launcher's environment and cwd. Never retry with another token.
    win("CreateProcessAsUserW", unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            app.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT,
            null(),
            null(),
            &startup.StartupInfo,
            &mut child,
        )
    })?;
    // SAFETY: successful process creation transfers both handles.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(child.hProcess),
            OwnedHandle::from_raw_handle(child.hThread),
        )
    };
    drop(attributes);
    drop((stdin, stdout, stderr));
    let outcome = wait_child(&process, &thread);
    if outcome.is_err() {
        // SAFETY: this can only terminate the child process created above.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    }
    outcome
}

fn require_contained_job() -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: NULL selects the caller's job; limits is a writable native structure.
    win("QueryInformationJobObject", unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            ptr::from_mut(&mut limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    })?;
    if limits.BasicLimitInformation.LimitFlags
        & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)
        != 0
    {
        return Err(io::Error::other(
            "managed child requires a non-breakaway job",
        ));
    }
    Ok(())
}

fn wait_child(process: &OwnedHandle, thread: &OwnedHandle) -> io::Result<u32> {
    let mut in_job = 0;
    // SAFETY: process owns the suspended child and in_job is writable.
    win("IsProcessInJob", unsafe {
        IsProcessInJob(process.as_raw_handle(), null_mut(), &mut in_job)
    })?;
    if in_job == 0 {
        return Err(io::Error::other("child did not inherit the managing job"));
    }
    // SAFETY: thread owns the valid suspended primary thread handle.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(last_error("ResumeThread"));
    }
    // SAFETY: process owns the waitable handle for this child.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(last_error("WaitForSingleObject"));
    }
    let mut code = 0;
    // SAFETY: process remains open and code is writable.
    win("GetExitCodeProcess", unsafe {
        GetExitCodeProcess(process.as_raw_handle(), &mut code)
    })?;
    Ok(code)
}

fn current_token() -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: the current-process pseudo-handle is valid and token is writable.
    win("OpenProcessToken", unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            &mut token,
        )
    })?;
    // SAFETY: successful OpenProcessToken transferred the token handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn restricted_token(parent: &OwnedHandle, sid: &str) -> io::Result<OwnedHandle> {
    let sid = LocalMemory::sid(sid)?;
    let low = LocalMemory::sid("S-1-16-4096")?;
    let restrict = SID_AND_ATTRIBUTES {
        Sid: sid.0,
        Attributes: 0,
    };
    let mut raw = null_mut();
    // SAFETY: restrict contains one live SID; unused arrays have zero length.
    win("CreateRestrictedToken", unsafe {
        CreateRestrictedToken(
            parent.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
            0,
            null(),
            0,
            null(),
            1,
            &restrict,
            &mut raw,
        )
    })?;
    // SAFETY: successful CreateRestrictedToken transferred this handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low.0,
            Attributes: SE_GROUP_INTEGRITY as u32,
        },
    };
    // SAFETY: low is a parsed, live SID; this information class requires a
    // length including both the label structure and its pointed-to SID.
    win("SetTokenInformation(TokenIntegrityLevel)", unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            ptr::from_ref(&label).cast(),
            size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(low.0),
        )
    })?;

    let restrictions = token_information::<TOKEN_GROUPS>(&token, TokenRestrictedSids)?;
    let integrity = token_information::<TOKEN_MANDATORY_LABEL>(&token, TokenIntegrityLevel)?;
    let policy = token_information::<TOKEN_MANDATORY_POLICY>(&token, TokenMandatoryPolicy)?;
    // SAFETY: Successful queries produced validated minimum-size aligned buffers
    // of these native types. The group and label SIDs live in their buffers.
    let constrained = unsafe {
        let groups = &*restrictions.as_ptr().cast::<TOKEN_GROUPS>();
        let label = &*integrity.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let policy = &*policy.as_ptr().cast::<TOKEN_MANDATORY_POLICY>();
        groups.GroupCount == 1
            && EqualSid(groups.Groups[0].Sid, sid.0) != 0
            && EqualSid(label.Label.Sid, low.0) != 0
            && policy.Policy & TOKEN_MANDATORY_POLICY_NO_WRITE_UP != 0
    };
    if !constrained {
        return Err(io::Error::other(
            "could not confirm the managed token restrictions",
        ));
    }
    Ok(token)
}

fn token_information<T>(
    token: &OwnedHandle,
    class: TOKEN_INFORMATION_CLASS,
) -> io::Result<Vec<usize>> {
    let mut bytes = 0;
    // SAFETY: the documented zero-buffer query writes the required size.
    unsafe { GetTokenInformation(token.as_raw_handle(), class, null_mut(), 0, &mut bytes) };
    if (bytes as usize) < size_of::<T>() {
        return Err(io::Error::other(
            "no complete managed token information buffer",
        ));
    }
    let mut data = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: data has native pointer alignment and covers the requested bytes.
    win("GetTokenInformation", unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            data.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    })?;
    if (bytes as usize) < size_of::<T>() {
        return Err(io::Error::other("truncated managed token information"));
    }
    Ok(data)
}

fn stdin_handle() -> io::Result<OwnedHandle> {
    let stdin = std_handle(STD_INPUT_HANDLE);
    if is_pipe(stdin) {
        return client_pipe(stdin, "stdin");
    }
    // For non-piped stdin use a fresh read-only NUL, not an arbitrary inherited device.
    // SAFETY: NUL is a terminated device name; optional inputs are null.
    let raw = unsafe {
        CreateFileW(
            windows_sys::core::w!("\\\\.\\NUL"),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(last_error("open managed NUL stdin"));
    }
    // SAFETY: successful CreateFileW transferred this handle.
    let nul = unsafe { OwnedHandle::from_raw_handle(raw) };
    inherit_duplicate(nul.as_raw_handle())
}

fn std_handle(slot: u32) -> HANDLE {
    // SAFETY: slot is a standard handle ID and the result is borrowed.
    unsafe { GetStdHandle(slot) }
}

fn is_pipe(handle: HANDLE) -> bool {
    // SAFETY: the standard handle is borrowed; reject missing values before use.
    !handle.is_null()
        && handle != INVALID_HANDLE_VALUE
        && unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
}

fn client_pipe(handle: HANDLE, stream: &str) -> io::Result<OwnedHandle> {
    if !is_pipe(handle) {
        return Err(io::Error::other(format!(
            "managed {stream} is not a capture pipe"
        )));
    }
    let mut flags = 0;
    // SAFETY: handle is a borrowed pipe, flags is writable and the rest are optional.
    win("GetNamedPipeInfo", unsafe {
        GetNamedPipeInfo(handle, &mut flags, null_mut(), null_mut(), null_mut())
    })?;
    // A server end could permit the restricted process to impersonate the host client.
    if flags & PIPE_SERVER_END != 0 {
        return Err(io::Error::other(format!(
            "managed {stream} is not a pipe client"
        )));
    }
    inherit_duplicate(handle)
}

fn inherit_duplicate(handle: HANDLE) -> io::Result<OwnedHandle> {
    let mut duplicate = null_mut();
    // SAFETY: both processes are this process; source is borrowed and duplicate is writable.
    win("DuplicateHandle", unsafe {
        let current = GetCurrentProcess();
        DuplicateHandle(
            current,
            handle,
            current,
            &mut duplicate,
            0, // Ignored when duplicating with the same access rights.
            1, // The managed child explicitly inherits this handle.
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    // SAFETY: successful DuplicateHandle transferred the duplicate.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

struct LocalMemory(*mut c_void);

impl LocalMemory {
    fn sid(text: &str) -> io::Result<Self> {
        let text = wide_z(OsStr::new(text))?;
        let mut sid = null_mut();
        // SAFETY: text is terminated and sid is writable.
        win("ConvertStringSidToSidW", unsafe {
            ConvertStringSidToSidW(text.as_ptr(), &mut sid)
        })?;
        Ok(Self(sid))
    }
}

impl Drop for LocalMemory {
    fn drop(&mut self) {
        // SAFETY: the pointer originated from a LocalFree-compatible API.
        unsafe { LocalFree(self.0) };
    }
}

struct HandleList<'a> {
    storage: LocalMemory,
    // Keep all handle values borrowed and live through DeleteProcThreadAttributeList.
    _handles: &'a [HANDLE],
}

impl<'a> HandleList<'a> {
    fn new(handles: &'a [HANDLE]) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: the documented zero-buffer call requests the required size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(last_error("InitializeProcThreadAttributeList size"));
        }
        // SAFETY: LocalAlloc supplies alignment for the native attribute list.
        let storage = LocalMemory(unsafe { LocalAlloc(0, bytes) });
        if storage.0.is_null() {
            return Err(last_error("LocalAlloc"));
        }
        // SAFETY: storage covers the reported capacity and bytes is writable.
        win("InitializeProcThreadAttributeList", unsafe {
            InitializeProcThreadAttributeList(storage.0, 1, 0, &mut bytes)
        })?;
        let list = Self {
            storage,
            _handles: handles,
        };
        // SAFETY: list is initialized and handles lives through its last use.
        win("UpdateProcThreadAttribute(handle list)", unsafe {
            UpdateProcThreadAttribute(
                list.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                null_mut(),
                null(),
            )
        })?;
        Ok(list)
    }

    fn as_ptr(&self) -> *mut c_void {
        self.storage.0
    }
}

impl Drop for HandleList<'_> {
    fn drop(&mut self) {
        // SAFETY: this destructor only runs for initialized lists and storage is still live.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

fn token_user_sid(token: &OwnedHandle) -> io::Result<String> {
    let user = token_information::<TOKEN_USER>(token, TokenUser)?;
    let mut text = null_mut();
    // SAFETY: the query initialized TOKEN_USER and its in-buffer SID; text is writable.
    win("ConvertSidToStringSidW", unsafe {
        ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text)
    })?;
    let _text_owner = LocalMemory(text.cast());
    // SAFETY: Windows returns a NUL-terminated string owned by _text_owner.
    let wide = unsafe {
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(text, len)
    };
    String::from_utf16(wide).map_err(|_| invalid("invalid token user SID"))
}

fn create_output(
    path: &Path,
    parent_token: &OwnedHandle,
    restrict_sid: &str,
) -> io::Result<Vec<File>> {
    if !path.is_absolute()
        || !matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    {
        return Err(invalid(
            "managed output requires an absolute local drive path",
        ));
    }
    let mut name = path
        .file_name()
        .ok_or_else(|| invalid("missing output directory name"))?
        .encode_wide()
        .collect::<Vec<_>>();
    if name
        .iter()
        .any(|unit| matches!(*unit, 0 | 0x2f | 0x3a | 0x5c))
        || matches!(name.last(), Some(0x20 | 0x2e))
    {
        return Err(invalid("invalid output directory name"));
    }
    let length = u16::try_from(name.len() * size_of::<u16>())
        .map_err(|_| invalid("output directory name is too long"))?;
    let mut chain = codex_file_system::lock_directory_chain(
        path.parent()
            .ok_or_else(|| invalid("missing output parent"))?,
    )?;
    let parent = chain
        .last()
        .ok_or_else(|| invalid("missing pinned output parent"))?;
    let mut filesystem = [0u16; 32];
    // SAFETY: parent is live, filesystem writable, and the other outputs are optional.
    win("GetVolumeInformationByHandleW", unsafe {
        GetVolumeInformationByHandleW(
            parent.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    })?;
    if filesystem[..5] != [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0] {
        return Err(io::Error::other("managed output security requires NTFS"));
    }

    let user = token_user_sid(parent_token)?;
    // Apply a protected DACL and inheritable low label, with only our unique
    // restricting SID granting the restricted write check. OW replaces
    // implicit owner WRITE_DAC with RC; SYSTEM and the launcher user can
    // recover the output. Grant DELETE only below the immediate root.
    let descriptor = wide_z(OsStr::new(&format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{user})(A;OICI;RC;;;OW)\
         (A;;0x001201bf;;;{restrict_sid})(A;OICIIO;0x001301bf;;;{restrict_sid})S:(ML;OICI;NW;;;LW)"
    )))?;
    let mut security = null_mut();
    // SAFETY: descriptor is terminated and security is writable.
    win(
        "ConvertStringSecurityDescriptorToSecurityDescriptorW",
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                descriptor.as_ptr(),
                SDDL_REVISION_1,
                &mut security,
                null_mut(),
            )
        },
    )?;
    let security = LocalMemory(security);
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: security.0.cast(),
        SecurityQualityOfService: null(),
    };
    let mut status_block = IO_STATUS_BLOCK::default();
    let mut directory = null_mut();
    // SAFETY: All inputs live and outputs are writable through the synchronous
    // create. The name is relative to a pinned directory and FILE_CREATE
    // cannot relabel, open, or modify an existing directory.
    let status = unsafe {
        NtCreateFile(
            &mut directory,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status_block,
            null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: The conversion accepts any NTSTATUS.
        let error = io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) as i32 });
        return Err(io::Error::new(
            error.kind(),
            format!("create managed output: {error}"),
        ));
    }
    // SAFETY: successful NtCreateFile transferred the new directory handle.
    chain.push(unsafe { File::from_raw_handle(directory) });
    Ok(chain)
}

fn wide_z(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide = text.encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(invalid("embedded NUL in Windows path or argument"));
    }
    wide.push(0);
    Ok(wide)
}

fn native_command_line(exe: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut line = vec![QUOTE];
    for unit in exe.encode_wide() {
        // The first MSVCRT token (argv[0]) doesn't decode backslash escapes.
        if matches!(unit, 0 | QUOTE) {
            return Err(invalid("invalid Windows executable spelling"));
        }
        line.push(unit);
    }
    line.push(QUOTE);
    let cmd_payload = codex_utils_pty::windows_cmd_payload_index(exe, args);
    for (index, arg) in args.iter().enumerate() {
        line.extend([b' ' as u16, QUOTE]);
        let mut slashes = 0;
        for unit in arg.encode_wide() {
            if unit == 0 {
                return Err(invalid("embedded NUL in Windows argument"));
            }
            if cmd_payload == Some(index) {
                // Preserve KD4's explicit CMD /c or /k script convention.
                line.push(unit);
            } else if unit == SLASH {
                slashes += 1;
            } else {
                let count = if unit == QUOTE {
                    slashes * 2 + 1
                } else {
                    slashes
                };
                line.extend(std::iter::repeat_n(SLASH, count));
                slashes = 0;
                line.push(unit);
            }
        }
        line.extend(std::iter::repeat_n(SLASH, slashes * 2));
        line.push(QUOTE);
    }
    line.push(0);
    if line.len() > 32_767 {
        return Err(invalid("Windows command line exceeds 32,767 UTF-16 units"));
    }
    Ok(line)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn last_error(operation: &str) -> io::Error {
    let error = io::Error::last_os_error();
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

fn win(operation: &str, result: i32) -> io::Result<()> {
    if result == 0 {
        Err(last_error(operation))
    } else {
        Ok(())
    }
}
