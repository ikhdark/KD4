use std::collections::HashSet;
use std::io;
use std::mem::offset_of;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr;
use std::ptr::NonNull;
use std::slice;

use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::LUID;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::AdjustTokenPrivileges;
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::CreateRestrictedToken;
use windows_sys::Win32::Security::DISABLE_MAX_PRIVILEGE;
use windows_sys::Win32::Security::GetLengthSid;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::IsValidSid;
use windows_sys::Win32::Security::LUA_TOKEN;
use windows_sys::Win32::Security::LUID_AND_ATTRIBUTES;
use windows_sys::Win32::Security::LookupPrivilegeValueW;
use windows_sys::Win32::Security::PSID;
use windows_sys::Win32::Security::SE_CHANGE_NOTIFY_NAME;
use windows_sys::Win32::Security::SE_PRIVILEGE_ENABLED;
use windows_sys::Win32::Security::SID;
use windows_sys::Win32::Security::SID_AND_ATTRIBUTES;
use windows_sys::Win32::Security::TOKEN_ADJUST_PRIVILEGES;
use windows_sys::Win32::Security::TOKEN_ASSIGN_PRIMARY;
use windows_sys::Win32::Security::TOKEN_DUPLICATE;
use windows_sys::Win32::Security::TOKEN_GROUPS;
use windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS;
use windows_sys::Win32::Security::TOKEN_LINKED_TOKEN;
use windows_sys::Win32::Security::TOKEN_PRIVILEGES;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Security::TokenGroups;
use windows_sys::Win32::Security::TokenLinkedToken;
use windows_sys::Win32::Security::TokenRestrictedSids;
use windows_sys::Win32::Security::WRITE_RESTRICTED;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::OpenProcessToken;

const SE_GROUP_LOGON_ID: u32 = 0xc000_0000;
const SID_HEADER_BYTES: usize = offset_of!(SID, SubAuthority);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ManagedWriteTokenError {
    #[error("a nonempty set of managed-write capability SIDs is required")]
    NoCapabilities,
    #[error("too many managed-write capability SIDs")]
    TooManyCapabilities,
    #[error("cannot allocate the token group buffer: {0}")]
    TokenGroupAllocation(#[from] std::collections::TryReserveError),
    #[error("unsupported managed-write capability SID at index {0}")]
    InvalidCapability(usize),
    #[error("{operation}: {source}")]
    Native {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{0}")]
    InvalidNative(&'static str),
}

impl ManagedWriteTokenError {
    fn last_os_error(operation: &'static str) -> Self {
        Self::Native {
            operation,
            source: io::Error::last_os_error(),
        }
    }
}

/// Construct the legacy workspace-write token from this process's primary token and
/// trusted, policy-scoped capability SIDs supplied by the caller. This is not the
/// dedicated-account variant that adds its base user SID to the restricting list.
///
/// The caller must establish SID provenance, the correct broker identity, and native
/// admission/launch prerequisites independently. This function changes no DACLs
/// (including the new token's default DACL) and does not admit or launch a process.
/// The returned handle does not establish that the host enforces the required write checks.
pub(crate) fn capture_managed_write_token(
    capability_sids: &[&str],
) -> Result<OwnedHandle, ManagedWriteTokenError> {
    if capability_sids.is_empty() {
        return Err(ManagedWriteTokenError::NoCapabilities);
    }
    let count = capability_sids
        .len()
        .checked_add(2)
        .and_then(|count| u32::try_from(count).ok())
        .ok_or(ManagedWriteTokenError::TooManyCapabilities)?;
    let capabilities = capability_sids
        .iter()
        .enumerate()
        .map(|(index, sid)| {
            // Match the legacy policy-scoped S-1-5-21-{a}-{b}-{c}-{d} capability shape.
            // Arbitrary well-known SIDs and SDDL aliases are not capabilities.
            let Some(components) = sid.strip_prefix("S-1-5-21-") else {
                return Err(ManagedWriteTokenError::InvalidCapability(index));
            };
            let mut parts = components.split('-');
            if !(0..4).all(|_| {
                parts.next().is_some_and(|part| {
                    !part.is_empty()
                        && part.bytes().all(|byte| byte.is_ascii_digit())
                        && part.parse::<u32>().is_ok()
                })
            }) || parts.next().is_some()
            {
                return Err(ManagedWriteTokenError::InvalidCapability(index));
            }
            LocalSid::parse(sid)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut base = ptr::null_mut();
    // SAFETY: The process pseudo-handle is valid and base is a writable output slot.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_PRIVILEGES,
            &mut base,
        )
    } == 0
    {
        return Err(ManagedWriteTokenError::last_os_error("OpenProcessToken"));
    }
    // SAFETY: OpenProcessToken succeeded and transfers its returned handle.
    let base = unsafe { own_token(base)? };

    let (logon_groups, logon_index) = find_logon_sid(&base)?;
    let logon = logon_groups.entries()[logon_index].Sid;
    let everyone = LocalSid::parse("S-1-1-0")?;
    let entries: Vec<_> = capabilities
        .iter()
        .map(LocalSid::as_ptr)
        .chain([logon, everyone.as_ptr()])
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: 0,
        })
        .collect();

    let mut token = ptr::null_mut();
    // SAFETY: All restricting SIDs and the base token are owned for the duration
    // of the call; the disabled and deleted arrays are empty, and token is writable.
    if unsafe {
        CreateRestrictedToken(
            base.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE | LUA_TOKEN | WRITE_RESTRICTED,
            0,
            ptr::null(),
            0,
            ptr::null(),
            count,
            entries.as_ptr(),
            &mut token,
        )
    } == 0
    {
        return Err(ManagedWriteTokenError::last_os_error(
            "CreateRestrictedToken",
        ));
    }
    // SAFETY: CreateRestrictedToken succeeded and transfers its returned handle.
    let token = unsafe { own_token(token)? };

    // A pre-restricted base can cause Windows to intersect the requested SIDs.
    // Accept only the exact resulting set; API success alone is not enough.
    let expected: HashSet<_> = capabilities
        .iter()
        .map(LocalSid::as_bytes)
        .chain([logon_groups.sid_bytes(logon)?, everyone.as_bytes()])
        .collect();
    let restricted = TokenGroupBuffer::query(&token, TokenRestrictedSids)?;
    let actual = restricted
        .entries()
        .iter()
        .map(|entry| restricted.sid_bytes(entry.Sid))
        .collect::<Result<HashSet<_>, _>>()?;
    if actual != expected {
        return Err(ManagedWriteTokenError::InvalidNative(
            "the restricted token did not retain exactly the requested restricting SIDs",
        ));
    }

    enable_traverse_privilege(&token)?;
    Ok(token)
}

/// # Safety
/// A nonsentinel handle must be a new, uniquely owned Windows token handle.
unsafe fn own_token(handle: HANDLE) -> Result<OwnedHandle, ManagedWriteTokenError> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(ManagedWriteTokenError::InvalidNative(
            "the token API returned an invalid handle",
        ));
    }
    // SAFETY: The caller transfers the new, nonsentinel handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct LocalSid(NonNull<std::ffi::c_void>);

impl LocalSid {
    fn parse(sid: &str) -> Result<Self, ManagedWriteTokenError> {
        let wide: Vec<u16> = sid.encode_utf16().chain([0]).collect();
        let mut sid = ptr::null_mut();
        // SAFETY: wide is terminated; sid is writable. Both outlive this synchronous call.
        if unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) } == 0 {
            return Err(ManagedWriteTokenError::last_os_error(
                "ConvertStringSidToSidW",
            ));
        }
        let sid = Self(
            NonNull::new(sid).ok_or(ManagedWriteTokenError::InvalidNative(
                "the SID converter returned a null SID",
            ))?,
        );
        // SAFETY: Successful conversion returns an owned, readable SID allocation.
        if unsafe { IsValidSid(sid.as_ptr()) } == 0 {
            return Err(ManagedWriteTokenError::InvalidNative(
                "the SID converter returned an invalid SID",
            ));
        }
        Ok(sid)
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: The converter returned a validated SID owned by self; GetLengthSid
        // returns its complete allocation length for reading the SID.
        unsafe { slice::from_raw_parts(self.as_ptr().cast(), GetLengthSid(self.as_ptr()) as usize) }
    }

    fn as_ptr(&self) -> PSID {
        self.0.as_ptr()
    }
}

impl Drop for LocalSid {
    fn drop(&mut self) {
        // SAFETY: This allocation came from ConvertStringSidToSidW and is uniquely owned.
        unsafe { LocalFree(self.as_ptr()) };
    }
}

struct TokenGroupBuffer {
    words: Vec<usize>,
    bytes_written: usize,
    group_count: usize,
}

impl TokenGroupBuffer {
    fn query(
        token: &OwnedHandle,
        class: TOKEN_INFORMATION_CLASS,
    ) -> Result<Self, ManagedWriteTokenError> {
        debug_assert!(class == TokenGroups || class == TokenRestrictedSids);
        let mut needed = 0;
        // SAFETY: A null/zero buffer requests the size; needed is a writable output slot.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                class,
                ptr::null_mut(),
                0,
                &mut needed,
            )
        } != 0
        {
            return Err(ManagedWriteTokenError::InvalidNative(
                "the token group size query unexpectedly succeeded",
            ));
        }
        let source = io::Error::last_os_error();
        if source.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(ManagedWriteTokenError::Native {
                operation: "GetTokenInformation(group size)",
                source,
            });
        }
        if (needed as usize) < size_of::<u32>() {
            return Err(ManagedWriteTokenError::InvalidNative(
                "the token group size cannot hold a group count",
            ));
        }

        // TOKEN_GROUPS contains pointers, so give Win32 pointer-aligned storage.
        let word_count = (needed as usize).div_ceil(size_of::<usize>());
        let mut words = Vec::<usize>::new();
        words.try_reserve_exact(word_count)?;
        words.resize(word_count, 0);
        let mut written = 0;
        // SAFETY: words has at least needed writable bytes; written is a writable output slot.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                class,
                words.as_mut_ptr().cast(),
                needed,
                &mut written,
            )
        } == 0
        {
            return Err(ManagedWriteTokenError::last_os_error(
                "GetTokenInformation(groups)",
            ));
        }
        if written > needed || (written as usize) < size_of::<u32>() {
            return Err(ManagedWriteTokenError::InvalidNative(
                "invalid returned token group byte count",
            ));
        }
        // SAFETY: words is aligned and the size check guarantees the first DWORD.
        let group_count = unsafe { words.as_ptr().cast::<u32>().read() } as usize;
        if group_count != 0
            && ((written as usize).saturating_sub(offset_of!(TOKEN_GROUPS, Groups))
                / size_of::<SID_AND_ATTRIBUTES>())
                < group_count
        {
            return Err(ManagedWriteTokenError::InvalidNative(
                "the token group list does not fit its returned buffer",
            ));
        }
        Ok(Self {
            words,
            bytes_written: written as usize,
            group_count,
        })
    }

    fn entries(&self) -> &[SID_AND_ATTRIBUTES] {
        if self.group_count == 0 {
            return &[];
        }
        // SAFETY: The pointer-aligned storage is alive, and query validated the full
        // range of entries at the native TOKEN_GROUPS array offset.
        unsafe {
            let start = self
                .words
                .as_ptr()
                .cast::<u8>()
                .add(offset_of!(TOKEN_GROUPS, Groups));
            slice::from_raw_parts(start.cast(), self.group_count)
        }
    }

    fn sid_bytes(&self, sid: PSID) -> Result<&[u8], ManagedWriteTokenError> {
        let invalid =
            || ManagedWriteTokenError::InvalidNative("a token group contains an invalid SID");
        let offset = (sid as usize)
            .checked_sub(self.words.as_ptr() as usize)
            .filter(|offset| offset.is_multiple_of(align_of::<SID>()))
            .ok_or_else(invalid)?;
        // SAFETY: query established that bytes_written fits the initialized storage.
        let bytes =
            unsafe { slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.bytes_written) };
        let tail = bytes.get(offset..).ok_or_else(invalid)?;
        if tail.len() < SID_HEADER_BYTES {
            return Err(invalid());
        }
        let sid_len = SID_HEADER_BYTES + usize::from(tail[1]) * size_of::<u32>();
        let bytes = tail.get(..sid_len).ok_or_else(invalid)?;
        // SAFETY: The checked SID address is aligned and the complete SID bytes fit
        // in the live storage, as measured by its SubAuthorityCount.
        if unsafe { IsValidSid(bytes.as_ptr().cast_mut().cast()) } == 0 {
            return Err(invalid());
        }
        Ok(bytes)
    }

    fn logon_sid_index(&self) -> Result<Option<usize>, ManagedWriteTokenError> {
        let index = self
            .entries()
            .iter()
            .position(|group| group.Attributes & SE_GROUP_LOGON_ID == SE_GROUP_LOGON_ID);
        if let Some(index) = index {
            self.sid_bytes(self.entries()[index].Sid)?;
        }
        Ok(index)
    }
}

fn find_logon_sid(
    token: &OwnedHandle,
) -> Result<(TokenGroupBuffer, usize), ManagedWriteTokenError> {
    let groups = TokenGroupBuffer::query(token, TokenGroups)?;
    if let Some(index) = groups.logon_sid_index()? {
        return Ok((groups, index));
    }

    // Match the historical linked-token lookup only on a known absence of a logon SID.
    let mut linked = TOKEN_LINKED_TOKEN::default();
    let mut written = 0;
    let capacity = size_of::<TOKEN_LINKED_TOKEN>() as u32;
    // SAFETY: linked has the native linked-token layout; both outputs are writable.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenLinkedToken,
            (&mut linked as *mut TOKEN_LINKED_TOKEN).cast(),
            capacity,
            &mut written,
        )
    } == 0
    {
        return Err(ManagedWriteTokenError::last_os_error(
            "GetTokenInformation(TokenLinkedToken)",
        ));
    }
    // SAFETY: A successful TokenLinkedToken query transfers the returned handle.
    let linked = unsafe { own_token(linked.LinkedToken)? };
    if written != capacity {
        return Err(ManagedWriteTokenError::InvalidNative(
            "invalid returned linked token byte count",
        ));
    }
    let groups = TokenGroupBuffer::query(&linked, TokenGroups)?;
    let index = groups
        .logon_sid_index()?
        .ok_or(ManagedWriteTokenError::InvalidNative(
            "no logon SID is present on the base or linked token",
        ))?;
    Ok((groups, index))
}

fn enable_traverse_privilege(token: &OwnedHandle) -> Result<(), ManagedWriteTokenError> {
    let mut luid = LUID::default();
    // SAFETY: Use the local system and a static NUL-terminated name; luid is writable.
    if unsafe { LookupPrivilegeValueW(ptr::null(), SE_CHANGE_NOTIFY_NAME, &mut luid) } == 0 {
        return Err(ManagedWriteTokenError::last_os_error(
            "LookupPrivilegeValueW",
        ));
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: The owned token is valid; privileges holds exactly the specified
    // single entry. No previous-state buffer is requested.
    let ok = unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    // SAFETY: Read this call's status immediately; even TRUE can mean not all were assigned.
    let status = unsafe { GetLastError() };
    if ok == 0 && status == ERROR_SUCCESS {
        return Err(ManagedWriteTokenError::InvalidNative(
            "AdjustTokenPrivileges failed without a Windows error",
        ));
    }
    if status != ERROR_SUCCESS {
        return Err(ManagedWriteTokenError::Native {
            operation: "AdjustTokenPrivileges(SeChangeNotifyPrivilege)",
            source: io::Error::from_raw_os_error(status as i32),
        });
    }
    Ok(())
}
