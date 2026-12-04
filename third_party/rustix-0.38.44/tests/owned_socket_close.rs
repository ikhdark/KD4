#![cfg(all(windows, not(feature = "std")))]

use std::io::{ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::{AsRawSocket, IntoRawSocket};
use windows_sys::Win32::Networking::WinSock::*;

fn set_int(s: SOCKET, opt: i32, value: i32) {
    assert_eq!(
        unsafe { setsockopt(s, SOL_SOCKET, opt, (&value as *const i32).cast(), 4) },
        0
    );
}

fn pending_data() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (rx, _) = listener.accept().unwrap();
    set_int(tx.as_raw_socket() as _, SO_SNDBUF, 4_096);
    set_int(rx.as_raw_socket() as _, SO_RCVBUF, 4_096);
    tx.set_nonblocking(true).unwrap();
    let data = [0xab; 16_384];
    let mut blocked = false;
    for _ in 0..256 {
        match tx.write(&data) {
            Ok(n) => assert!(n > 0),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                blocked = true;
                break;
            }
            Err(err) => panic!("loopback send: {err}"),
        }
    }
    assert!(blocked, "test did not fill loopback send queue");
    (tx, rx)
}

fn linger(s: SOCKET, enabled: bool) {
    let setting = LINGER {
        l_onoff: enabled.into(),
        l_linger: if enabled { 2 } else { 0 },
    };
    assert_eq!(
        unsafe {
            setsockopt(
                s,
                SOL_SOCKET,
                SO_LINGER,
                (&setting as *const LINGER).cast(),
                std::mem::size_of::<LINGER>() as i32,
            )
        },
        0
    );
}

fn get_socket_type(s: SOCKET) -> Result<i32, i32> {
    let mut result: i32 = 0;
    let mut len = 4;
    if unsafe {
        getsockopt(
            s,
            SOL_SOCKET,
            SO_TYPE,
            (&mut result as *mut i32).cast(),
            &mut len,
        )
    } == 0
    {
        Ok(result)
    } else {
        Err(unsafe { WSAGetLastError() })
    }
}

#[test]
fn native_winsock_reports_unclosed_on_positive_nonblocking_linger() {
    let (tx, _rx) = pending_data();
    linger(tx.as_raw_socket() as _, true);
    let s = tx.into_raw_socket() as SOCKET;
    let status = unsafe { closesocket(s) };
    let error = if status == SOCKET_ERROR {
        unsafe { WSAGetLastError() }
    } else {
        0
    };
    if error == WSAEWOULDBLOCK {
        assert_eq!(get_socket_type(s), Ok(SOCK_STREAM));
        linger(s, false);
        assert_eq!(unsafe { closesocket(s) }, 0);
    }
    assert_eq!(
        error, WSAEWOULDBLOCK,
        "could not reach documented Winsock branch"
    );
    assert_eq!(get_socket_type(s), Err(WSAENOTSOCK));
}

#[test]
fn owned_socket_falls_back_to_background_close() {
    use rustix::fd::{FromRawSocket, OwnedFd};

    for positive_linger in [true, false] {
        let (tx, _rx) = pending_data();
        linger(tx.as_raw_socket() as _, positive_linger);
        let socket = tx.into_raw_socket() as SOCKET;
        // Only OwnedFd owns this handle; there are no concurrent users.
        drop(unsafe { OwnedFd::from_raw_socket(socket as _) });
        let observed = get_socket_type(socket);
        if observed == Ok(SOCK_STREAM) {
            // Clean up the test handle even on failure.
            linger(socket, false);
            assert_eq!(unsafe { closesocket(socket) }, 0);
        }
        assert_eq!(observed, Err(WSAENOTSOCK));
    }
}
