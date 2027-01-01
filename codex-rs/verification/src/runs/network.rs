//! Owns which ports of this machine are open, for which process, and who has connected to them. Asking
//! Windows opens no connection, so a server that takes only one client is not disturbed.

use std::collections::BTreeMap;
use std::mem::offset_of;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::Foundation::NO_ERROR;
use windows_sys::Win32::NetworkManagement::IpHelper::GetExtendedTcpTable;
use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_ESTAB;
use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_LISTEN;
use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP6ROW_OWNER_PID;
use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCPROW_OWNER_PID;
use windows_sys::Win32::NetworkManagement::IpHelper::TCP_TABLE_OWNER_PID_ALL;
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::Networking::WinSock::AF_INET6;

/// Room for connections that appear between two calls.
const SPARE_WORDS: usize = 1_024;
const MAX_CALLS: usize = 4;
const WORD: usize = size_of::<u32>();

/// The outgoing process and the two ports of a connection inside this machine.
type Connection = (u32, u16, u16);

#[derive(Default)]
pub(super) struct Network {
    /// The process behind each open port.
    pub(super) listeners: BTreeMap<u16, u32>,
    /// Windows still names a connection for a while after it was closed. The value tells whether it
    /// is open.
    connections: BTreeMap<Connection, bool>,
}

impl Network {
    /// Empty where Windows does not say it.
    pub(super) fn now() -> Self {
        let mut network = Self::default();
        network.read(AF_INET, Row {
            words: size_of::<MIB_TCPROW_OWNER_PID>() / WORD,
            state: offset_of!(MIB_TCPROW_OWNER_PID, dwState) / WORD,
            local: offset_of!(MIB_TCPROW_OWNER_PID, dwLocalAddr) / WORD,
            local_port: offset_of!(MIB_TCPROW_OWNER_PID, dwLocalPort) / WORD,
            remote: offset_of!(MIB_TCPROW_OWNER_PID, dwRemoteAddr) / WORD,
            remote_port: offset_of!(MIB_TCPROW_OWNER_PID, dwRemotePort) / WORD,
            address_words: 1,
            process: offset_of!(MIB_TCPROW_OWNER_PID, dwOwningPid) / WORD,
        });
        network.read(AF_INET6, Row {
            words: size_of::<MIB_TCP6ROW_OWNER_PID>() / WORD,
            state: offset_of!(MIB_TCP6ROW_OWNER_PID, dwState) / WORD,
            local: offset_of!(MIB_TCP6ROW_OWNER_PID, ucLocalAddr) / WORD,
            local_port: offset_of!(MIB_TCP6ROW_OWNER_PID, dwLocalPort) / WORD,
            remote: offset_of!(MIB_TCP6ROW_OWNER_PID, ucRemoteAddr) / WORD,
            remote_port: offset_of!(MIB_TCP6ROW_OWNER_PID, dwRemotePort) / WORD,
            address_words: 4,
            process: offset_of!(MIB_TCP6ROW_OWNER_PID, dwOwningPid) / WORD,
        });
        network
    }

    fn read(&mut self, family: u16, row: Row) {
        let table = table(family).unwrap_or_default();
        let Some((count, rows)) = table.split_first() else { return };
        // Only the lower half is set, and it has the byte order of the network.
        let port = |word: u32| u16::from_be(word as u16);
        for words in rows.chunks_exact(row.words).take(*count as usize) {
            let state = words[row.state].cast_signed();
            let address = |at: usize| &words[at..at + row.address_words];
            if state == MIB_TCP_STATE_LISTEN {
                // Distinct IPv4/IPv6 or interface owners make a port alone ambiguous.
                let owner = self.listeners.entry(port(words[row.local_port])).or_insert(words[row.process]);
                if *owner != words[row.process] {
                    *owner = 0;
                }
            } else if address(row.local) == address(row.remote) {
                let ports = (words[row.process], port(words[row.local_port]), port(words[row.remote_port]));
                *self.connections.entry(ports).or_default() |= state == MIB_TCP_STATE_ESTAB;
            }
        }
    }

    /// Only an observed connection from this client to this listener can identify a
    /// dynamically chosen endpoint. Traffic from another process does not count.
    pub(super) fn connected(&self, client: u32, port: u16, before: &Self) -> bool {
        self.connections.iter().any(|(key, open)| {
            key.0 == client && key.2 == port && (!before.connections.contains_key(key)
                || *open && before.connections.get(key) == Some(&false))
        })
    }
}

/// Where the parts of a row stand, counted in 32-bit words.
struct Row {
    words: usize,
    state: usize,
    local: usize,
    local_port: usize,
    remote: usize,
    remote_port: usize,
    address_words: usize,
    process: usize,
}

/// The number of rows and then the rows, all of them made of 32-bit words.
fn table(family: u16) -> Option<Vec<u32>> {
    let mut table: Vec<u32> = Vec::new();
    for _ in 0..MAX_CALLS {
        let mut bytes = u32::try_from(table.len() * WORD).ok()?;
        let buffer = if table.is_empty() { null_mut() } else { table.as_mut_ptr().cast() };
        // SAFETY: Windows writes at most `bytes` bytes, which is the size of the buffer.
        let status = unsafe { GetExtendedTcpTable(buffer, &mut bytes, 0, family.into(), TCP_TABLE_OWNER_PID_ALL, 0) };
        match status {
            NO_ERROR => return Some(table),
            ERROR_INSUFFICIENT_BUFFER => table = vec![0; bytes as usize / WORD + SPARE_WORDS],
            _ => return None,
        }
    }
    None
}
