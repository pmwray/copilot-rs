//! Which local program sent a request.
//!
//! The API only listens on loopback, so every caller is a process on this
//! machine. Windows records the owning process of each TCP connection, which
//! lets the app give each program (and each VS Code window, whose extensions run
//! in their own process) a tab of its own without the client sending anything.

use std::net::SocketAddr;

/// A program connected to the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub pid: u32,
    /// The executable's name without extension, e.g. `Code`.
    pub name: String,
}

impl Client {
    /// The key requests from this program share a tab under.
    pub fn key(&self) -> String {
        format!("{} (pid {})", self.name, self.pid)
    }
}

/// Find the process on the other end of a connection to our `server_port`.
pub fn identify(peer: SocketAddr, server_port: u16) -> Option<Client> {
    let pid = sys::owning_pid(peer, server_port)?;
    if pid == std::process::id() {
        return None;
    }
    let name = sys::process_name(pid).unwrap_or_else(|| "app".into());
    Some(Client { pid, name })
}

/// Whether a process is still running.
pub fn is_running(pid: u32) -> bool {
    sys::is_running(pid)
}

#[cfg(windows)]
mod sys {
    use std::net::{IpAddr, SocketAddr};

    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };

    /// The TCP table for one address family, as raw bytes.
    fn table(family: u16) -> Option<Vec<u8>> {
        let mut size = 0u32;
        // SAFETY: a null buffer with size 0 asks for the size needed.
        unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                family as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        for _ in 0..3 {
            // u32 storage keeps the rows aligned.
            let mut buffer = vec![0u32; (size as usize).div_ceil(4) + 64];
            let mut len = (buffer.len() * 4) as u32;
            // SAFETY: the buffer holds `len` bytes.
            let status = unsafe {
                GetExtendedTcpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut len,
                    0,
                    family as u32,
                    TCP_TABLE_OWNER_PID_ALL,
                    0,
                )
            };
            if status == 0 {
                let bytes = buffer.iter().flat_map(|w| w.to_ne_bytes()).collect();
                return Some(bytes);
            }
            size = len;
        }
        None
    }

    /// Rows of a table: the entry count is followed by the rows (after padding
    /// to the row's alignment, which is 4 for both row types).
    fn rows<T: Copy>(bytes: &[u8]) -> Vec<T> {
        if bytes.len() < 4 {
            return Vec::new();
        }
        let count = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize;
        let size = std::mem::size_of::<T>();
        (0..count)
            .map_while(|i| {
                let start = 4 + i * size;
                let row = bytes.get(start..start + size)?;
                // SAFETY: T is a plain C struct of integers and byte arrays.
                Some(unsafe { std::ptr::read_unaligned(row.as_ptr().cast::<T>()) })
            })
            .collect()
    }

    fn port(raw: u32) -> u16 {
        u16::from_be(raw as u16)
    }

    pub fn owning_pid(peer: SocketAddr, server_port: u16) -> Option<u32> {
        match peer.ip() {
            IpAddr::V4(ip) => rows::<MIB_TCPROW_OWNER_PID>(&table(AF_INET)?)
                .into_iter()
                .find(|r| {
                    port(r.dwLocalPort) == peer.port()
                        && port(r.dwRemotePort) == server_port
                        && r.dwLocalAddr.to_ne_bytes() == ip.octets()
                })
                .map(|r| r.dwOwningPid),
            IpAddr::V6(ip) => rows::<MIB_TCP6ROW_OWNER_PID>(&table(AF_INET6)?)
                .into_iter()
                .find(|r| {
                    port(r.dwLocalPort) == peer.port()
                        && port(r.dwRemotePort) == server_port
                        && r.ucLocalAddr == ip.octets()
                })
                .map(|r| r.dwOwningPid),
        }
    }

    pub fn process_name(pid: u32) -> Option<String> {
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut buffer = [0u16; 1024];
            let mut len = buffer.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len);
            CloseHandle(handle);
            if ok == 0 {
                return None;
            }
            let path = String::from_utf16_lossy(&buffer[..len as usize]);
            std::path::Path::new(&path)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
        }
    }

    pub fn is_running(pid: u32) -> bool {
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use std::net::SocketAddr;

    pub fn owning_pid(_peer: SocketAddr, _server_port: u16) -> Option<u32> {
        None
    }
    pub fn process_name(_pid: u32) -> Option<String> {
        None
    }
    pub fn is_running(_pid: u32) -> bool {
        true
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn finds_the_process_on_the_other_end() {
        // Connect to ourselves: the connecting socket is owned by this process.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let stream = std::net::TcpStream::connect(("127.0.0.1", server_port)).unwrap();
        let (_accepted, peer) = listener.accept().unwrap();
        assert_eq!(peer, stream.local_addr().unwrap());
        assert_eq!(sys::owning_pid(peer, server_port), Some(std::process::id()));
        // Our own process is not a client.
        assert_eq!(identify(peer, server_port), None);
        assert!(is_running(std::process::id()));
        assert!(sys::process_name(std::process::id()).is_some());
    }
}
