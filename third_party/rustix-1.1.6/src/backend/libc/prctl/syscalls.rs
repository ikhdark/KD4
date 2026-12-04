use crate::backend::c;
use crate::backend::conv::ret_c_int;
use crate::io;

#[inline]
pub(crate) unsafe fn prctl(
    option: c::c_int,
    arg2: *mut c::c_void,
    arg3: *mut c::c_void,
    arg4: *mut c::c_void,
    arg5: *mut c::c_void,
) -> io::Result<c::c_int> {
    ret_c_int(c::prctl(option, arg2, arg3, arg4, arg5))
}

#[inline]
pub(crate) fn prctl_get_timerslack() -> io::Result<u64> {
    const PR_GET_TIMERSLACK: c::c_ulong = 30;
    // libc's prctl wrapper returns int; this operation returns a syscall word.
    let zero: c::c_ulong = 0;
    let raw = unsafe { c::syscall(c::SYS_prctl, PR_GET_TIMERSLACK, zero, zero, zero, zero) };
    if raw == -1 {
        Err(io::Errno::last_os_error())
    } else {
        Ok(raw as c::c_ulong as u64)
    }
}
