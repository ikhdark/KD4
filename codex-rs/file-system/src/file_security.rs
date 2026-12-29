//! Windows security for staged replacements.

use std::io;
use std::path::Path;

pub(crate) fn writable_permissions(metadata: &std::fs::Metadata) -> io::Result<std::fs::Permissions> {
    let permissions = metadata.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "destination is read-only",
        ));
    }
    Ok(permissions)
}

// std::fs::Permissions carries only the read-only flag on Windows. Preserve
// ownership and the DACL too, before any replacement can make the new file live.
// Inability to read or install the descriptor is a failure, not permission to
// replace a protected file with a differently secured temporary file.
pub(crate) fn copy_file_security(source: &Path, destination: &Path) -> io::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    use windows_sys::Win32::Security::GROUP_SECURITY_INFORMATION;
    use windows_sys::Win32::Security::GetFileSecurityW;
    use windows_sys::Win32::Security::GetSecurityDescriptorControl;
    use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
    use windows_sys::Win32::Security::PROTECTED_DACL_SECURITY_INFORMATION;
    use windows_sys::Win32::Security::SE_DACL_PROTECTED;
    use windows_sys::Win32::Security::SetFileSecurityW;
    use windows_sys::Win32::Security::UNPROTECTED_DACL_SECURITY_INFORMATION;

    let source = crate::persist_synced::windows_path_z(source)?;
    let destination = crate::persist_synced::windows_path_z(destination)?;
    let information =
        OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut needed = 0;
    // SAFETY: both paths are NUL-terminated and the size output is writable.
    let result = unsafe {
        GetFileSecurityW(
            source.as_ptr(),
            information,
            std::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if result == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    if needed == 0 {
        return Err(io::Error::other("empty destination security descriptor"));
    }
    // A self-relative security descriptor requires DWORD alignment.
    let mut descriptor = vec![0_u32; (needed as usize).div_ceil(size_of::<u32>())];
    // SAFETY: the buffer is aligned, live, and at least `needed` bytes long.
    if unsafe {
        GetFileSecurityW(
            source.as_ptr(),
            information,
            descriptor.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: GetFileSecurityW initialized the descriptor and outputs are valid.
    if unsafe {
        GetSecurityDescriptorControl(descriptor.as_mut_ptr().cast(), &mut control, &mut revision)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let protection = if control & SE_DACL_PROTECTED != 0 {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    // SAFETY: the destination path and initialized descriptor remain live.
    if unsafe {
        SetFileSecurityW(
            destination.as_ptr(),
            information | protection,
            descriptor.as_mut_ptr().cast(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
