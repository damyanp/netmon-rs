//! Synchronous IPv4 echo requests with thread-owned, reusable native resources.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};

use windows::errhandlingapi::GetLastError;
use windows::handleapi::INVALID_HANDLE_VALUE;
use windows::icmpapi::{IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho};
use windows::ipexport::{
    ICMP_ECHO_REPLY, IP_DEST_HOST_UNREACHABLE, IP_DEST_NET_UNREACHABLE, IP_DEST_PORT_UNREACHABLE,
    IP_DEST_PROT_UNREACHABLE, IP_REQ_TIMED_OUT, IP_SUCCESS, IP_TTL_EXPIRED_REASSEM,
    IP_TTL_EXPIRED_TRANSIT,
};
use windows::ntddndis::IPAddr;
use windows::winnt::HANDLE;

const PAYLOAD: [u8; 32] = *b"abcdefghijklmnopqrstuvwxyzabcdef";

#[derive(Debug)]
pub(crate) enum Error {
    Resolve(std::io::Error),
    NoIpv4Address,
    Native { operation: &'static str, code: u32 },
    InvalidReplyCount(u32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolve(error) => write!(f, "IPv4 name resolution failed: {error}"),
            Self::NoIpv4Address => write!(f, "host has no IPv4 address"),
            Self::Native { operation, code } => {
                write!(f, "{operation} failed (native code {code})")
            }
            Self::InvalidReplyCount(count) => write!(f, "unexpected ICMP reply count: {count}"),
        }
    }
}

// The native API writes a reply header, payload, and up to 8 ICMP-error bytes.
// A byte Vec alone would not guarantee alignment for ICMP_ECHO_REPLY.
#[repr(C)]
struct ReplyBuffer {
    reply: ICMP_ECHO_REPLY,
    data: [u8; PAYLOAD.len() + 8],
}

pub(crate) struct EchoClient {
    handle: HANDLE,
    buffer: ReplyBuffer,
}

impl EchoClient {
    pub(crate) fn new() -> Result<Self, Error> {
        let handle = unsafe { IcmpCreateFile() };
        if handle == INVALID_HANDLE_VALUE {
            return Err(native_error("IcmpCreateFile", unsafe { GetLastError() }));
        }
        Ok(Self {
            handle,
            buffer: ReplyBuffer {
                reply: ICMP_ECHO_REPLY::default(),
                data: [0; PAYLOAD.len() + 8],
            },
        })
    }

    pub(crate) fn ping_host(&mut self, host: &str, timeout_ms: u32) -> Result<Option<u32>, Error> {
        let ip = match host.parse::<Ipv4Addr>() {
            Ok(ip) => ip,
            Err(_) => first_ipv4((host, 0).to_socket_addrs().map_err(Error::Resolve)?)?,
        };
        self.ping_ipv4(ip, timeout_ms)
    }

    pub(crate) fn ping_ipv4(
        &mut self,
        ip: Ipv4Addr,
        timeout_ms: u32,
    ) -> Result<Option<u32>, Error> {
        // All buffers and the handle stay owned here until the synchronous call
        // returns. Only the header is read; returned data pointers are never used.
        let replies = unsafe {
            IcmpSendEcho(
                self.handle,
                native_address(ip),
                PAYLOAD.as_ptr().cast(),
                PAYLOAD.len() as u16,
                None,
                (&mut self.buffer as *mut ReplyBuffer).cast(),
                size_of::<ReplyBuffer>() as u32,
                timeout_ms,
            )
        };
        if replies == 0 {
            let code = unsafe { GetLastError() };
            return missing_reply(code);
        }
        if replies != 1 {
            return Err(Error::InvalidReplyCount(replies));
        }
        reply_latency(self.buffer.reply.Status, self.buffer.reply.RoundTripTime)
    }
}

impl Drop for EchoClient {
    fn drop(&mut self) {
        if !unsafe { IcmpCloseHandle(self.handle) }.as_bool() {
            let code = unsafe { GetLastError() };
            eprintln!("{}", native_error("IcmpCloseHandle", code));
        }
    }
}

fn native_address(ip: Ipv4Addr) -> IPAddr {
    IPAddr(u32::from_ne_bytes(ip.octets()))
}

fn first_ipv4(addresses: impl IntoIterator<Item = SocketAddr>) -> Result<Ipv4Addr, Error> {
    addresses
        .into_iter()
        .find_map(|address| match address {
            SocketAddr::V4(address) => Some(*address.ip()),
            SocketAddr::V6(_) => None,
        })
        .ok_or(Error::NoIpv4Address)
}

fn native_error(operation: &'static str, code: u32) -> Error {
    Error::Native { operation, code }
}

fn missing_reply(code: u32) -> Result<Option<u32>, Error> {
    if expected_network_failure(code) {
        Ok(None)
    } else {
        Err(native_error("IcmpSendEcho", code))
    }
}

fn expected_network_failure(status: u32) -> bool {
    matches!(
        status,
        IP_REQ_TIMED_OUT
            | IP_DEST_NET_UNREACHABLE
            | IP_DEST_HOST_UNREACHABLE
            | IP_DEST_PROT_UNREACHABLE
            | IP_DEST_PORT_UNREACHABLE
            | IP_TTL_EXPIRED_TRANSIT
            | IP_TTL_EXPIRED_REASSEM
    )
}

fn reply_latency(status: u32, rtt: u32) -> Result<Option<u32>, Error> {
    if status == IP_SUCCESS {
        Ok(Some(rtt.max(1)))
    } else if expected_network_failure(status) {
        Ok(None)
    } else {
        Err(native_error("ICMP reply", status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::ipexport::{IP_BUF_TOO_SMALL, IP_GENERAL_FAILURE, IP_NO_RESOURCES};
    use windows::winerror::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER};

    #[test]
    fn preserves_millisecond_rtt_and_submillisecond_convention() {
        assert_eq!(reply_latency(IP_SUCCESS, 0).unwrap(), Some(1));
        assert_eq!(reply_latency(IP_SUCCESS, 12).unwrap(), Some(12));
    }

    #[test]
    fn distinguishes_network_failures_from_api_and_unknown_failures() {
        for status in [
            IP_REQ_TIMED_OUT,
            IP_DEST_NET_UNREACHABLE,
            IP_DEST_HOST_UNREACHABLE,
            IP_DEST_PROT_UNREACHABLE,
            IP_DEST_PORT_UNREACHABLE,
            IP_TTL_EXPIRED_TRANSIT,
            IP_TTL_EXPIRED_REASSEM,
        ] {
            assert!(expected_network_failure(status));
            assert_eq!(missing_reply(status).unwrap(), None);
            assert_eq!(reply_latency(status, 12).unwrap(), None);
        }
        for status in [
            ERROR_INVALID_HANDLE,
            ERROR_INVALID_PARAMETER,
            IP_BUF_TOO_SMALL,
            IP_NO_RESOURCES,
            IP_GENERAL_FAILURE,
            123456,
        ] {
            assert!(!expected_network_failure(status));
            assert!(matches!(
                missing_reply(status),
                Err(Error::Native { operation: "IcmpSendEcho", code }) if code == status
            ));
            assert!(matches!(
                reply_latency(status, 12),
                Err(Error::Native { code, .. }) if code == status
            ));
        }
    }

    #[test]
    fn preserves_network_bytes_in_native_ipv4_address() {
        let ip = Ipv4Addr::new(192, 168, 1, 42);
        assert_eq!(native_address(ip).0.to_ne_bytes(), [192, 168, 1, 42]);
    }

    #[test]
    fn selects_first_ipv4_answer_and_rejects_ipv6_only_answers() {
        let v6 = "[::1]:0".parse::<SocketAddr>().unwrap();
        let first = "192.0.2.1:0".parse::<SocketAddr>().unwrap();
        let second = "192.0.2.2:0".parse::<SocketAddr>().unwrap();
        assert_eq!(
            first_ipv4([v6, first, second]).unwrap(),
            Ipv4Addr::new(192, 0, 2, 1)
        );
        assert!(matches!(first_ipv4([v6]), Err(Error::NoIpv4Address)));
        assert!(matches!(first_ipv4([]), Err(Error::NoIpv4Address)));
    }

    #[test]
    fn native_client_owns_aligned_reusable_reply_storage_without_probing() {
        let client = EchoClient::new().unwrap();
        assert_eq!(
            (&client.buffer as *const ReplyBuffer as usize) % align_of::<ICMP_ECHO_REPLY>(),
            0
        );
        assert!(size_of::<ReplyBuffer>() >= size_of::<ICMP_ECHO_REPLY>() + PAYLOAD.len() + 8);
        // Drop closes the real native handle, without sending network traffic.
        drop(client);
    }

    #[test]
    #[ignore = "sends three loopback-only ICMP requests; run with explicit authorization"]
    fn native_echo_loopback() {
        let mut client = EchoClient::new().unwrap();
        for _ in 0..2 {
            assert!(
                client
                    .ping_ipv4(Ipv4Addr::LOCALHOST, 500)
                    .unwrap()
                    .is_some_and(|rtt| rtt >= 1)
            );
        }
        assert!(
            client
                .ping_host("localhost", 500)
                .unwrap()
                .is_some_and(|rtt| rtt >= 1)
        );
    }
}
