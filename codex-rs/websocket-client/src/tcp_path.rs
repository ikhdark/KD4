//! The local kernel's view of the TCP connection under a WebSocket.

use std::time::Duration;
use tokio::net::TcpStream;

/// Point-in-time TCP state, read without sending anything.
///
/// It describes the first TCP peer. That is the proxy, not the WebSocket server, when
/// `proxied` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpPathState {
    pub proxied: bool,
    /// The peer's TCP stack has not acknowledged everything that was sent.
    pub unacknowledged: bool,
    /// Bytes on Windows and segments on Linux. Only growth between two states of the same
    /// connection is meaningful.
    pub retransmitted: u64,
    pub received_bytes: u64,
    pub rtt_us: u64,
}

#[cfg(windows)]
pub(crate) fn read(stream: &TcpStream, proxied: bool) -> Option<TcpPathState> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::SIO_TCP_INFO;
    use windows_sys::Win32::Networking::WinSock::SOCKET;
    use windows_sys::Win32::Networking::WinSock::TCP_INFO_v0;
    use windows_sys::Win32::Networking::WinSock::WSAIoctl;

    let version = 0_u32;
    let mut info = TCP_INFO_v0::default();
    let mut returned = 0_u32;
    // SAFETY: `stream` keeps the socket open for the whole call. Both buffers are live and
    // passed with their exact sizes. Without an OVERLAPPED the call completes synchronously,
    // so the kernel keeps no pointer to them.
    let status = unsafe {
        WSAIoctl(
            stream.as_raw_socket() as SOCKET,
            SIO_TCP_INFO,
            (&raw const version).cast(),
            size_of::<u32>() as u32,
            (&raw mut info).cast(),
            size_of::<TCP_INFO_v0>() as u32,
            &raw mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    (status == 0 && returned as usize >= size_of::<TCP_INFO_v0>()).then(|| TcpPathState {
        proxied,
        unacknowledged: info.BytesInFlight > 0,
        retransmitted: u64::from(info.BytesRetrans),
        received_bytes: info.BytesIn,
        rtt_us: u64::from(info.RttUs),
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn read(stream: &TcpStream, proxied: bool) -> Option<TcpPathState> {
    use std::os::fd::AsRawFd;

    // SAFETY: `tcp_info` holds only integers, for which zero is a valid value.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut length = size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: `stream` keeps the descriptor open for the whole call, and the kernel writes at
    // most `length` bytes into `info`. Older kernels write fewer and leave the rest zero.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&raw mut info).cast(),
            &raw mut length,
        )
    };
    (status == 0).then(|| TcpPathState {
        proxied,
        unacknowledged: info.tcpi_unacked > 0,
        retransmitted: u64::from(info.tcpi_total_retrans),
        received_bytes: info.tcpi_bytes_received,
        rtt_us: u64::from(info.tcpi_rtt),
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn read(_stream: &TcpStream, _proxied: bool) -> Option<TcpPathState> {
    None
}

/// Windows fails a connection after about 20 seconds without an acknowledgement.
#[cfg(windows)]
pub(crate) fn set_resend_limit(stream: &TcpStream, limit: Option<Duration>) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::IPPROTO_TCP;
    use windows_sys::Win32::Networking::WinSock::SOCKET;
    use windows_sys::Win32::Networking::WinSock::TCP_MAXRT;
    use windows_sys::Win32::Networking::WinSock::setsockopt;

    const MAX_SECONDS: u64 = 24 * 60 * 60;
    // Zero is what a new socket has, and stands for the system default.
    let seconds = limit.map_or(0, |limit| limit.as_secs().clamp(1, MAX_SECONDS) as i32);
    // SAFETY: `stream` keeps the socket open for the whole call, and the option is a live
    // 32-bit value passed with its exact size. Failure leaves the previous limit in place.
    unsafe {
        setsockopt(
            stream.as_raw_socket() as SOCKET,
            IPPROTO_TCP,
            TCP_MAXRT,
            (&raw const seconds).cast(),
            size_of::<i32>() as i32,
        );
    }
}

/// Other systems resend for longer than a quiet response is allowed to last.
#[cfg(not(windows))]
pub(crate) fn set_resend_limit(_stream: &TcpStream, _limit: Option<Duration>) {}
