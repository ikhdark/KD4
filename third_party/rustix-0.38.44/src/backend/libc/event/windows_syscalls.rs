//! Windows system calls in the `event` module.

use crate::backend::c;
use crate::backend::conv::ret_c_int;
use crate::event::{FdSetElement, PollFd};
use crate::io;

pub(crate) fn poll(fds: &mut [PollFd<'_>], timeout: c::c_int) -> io::Result<usize> {
    let nfds = fds
        .len()
        .try_into()
        .map_err(|_convert_err| io::Errno::INVAL)?;

    ret_c_int(unsafe { c::poll(fds.as_mut_ptr().cast(), nfds, timeout) })
        .map(|nready| nready as usize)
}

pub(crate) fn select(
    nfds: i32,
    readfds: Option<&mut [FdSetElement]>,
    writefds: Option<&mut [FdSetElement]>,
    exceptfds: Option<&mut [FdSetElement]>,
    timeout: Option<&crate::timespec::Timespec>,
) -> io::Result<i32> {
    use core::ptr::{null, null_mut};

    fn checked_set(fds: Option<&mut [FdSetElement]>) -> io::Result<*mut FdSetElement> {
        match fds {
            Some(fds) if !fds.is_empty() => {
                crate::event::fd_array_count(fds).ok_or(io::Errno::INVAL)?;
                Ok(fds.as_mut_ptr())
            }
            _ => Ok(null_mut()),
        }
    }

    let readfds = checked_set(readfds)?;
    let writefds = checked_set(writefds)?;
    let exceptfds = checked_set(exceptfds)?;

    let timeout_data;
    let timeout_ptr = match timeout {
        Some(timeout) => {
            let (seconds, micros) = crate::timespec::select_timeout_parts(timeout)?;
            timeout_data = c::TIMEVAL {
                tv_sec: seconds.try_into().map_err(|_| io::Errno::OPNOTSUPP)?,
                tv_usec: micros as _,
            };
            &timeout_data
        }
        None => null(),
    };

    unsafe {
        ret_c_int(c::select(
            nfds,
            readfds.cast(),
            writefds.cast(),
            exceptfds.cast(),
            timeout_ptr,
        ))
    }
}
