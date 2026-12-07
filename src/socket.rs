//! Event and General sockets for windows systems

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    os::windows::io::AsRawSocket,
};

use socket2::{Domain, Protocol, SockAddr, Type};
use tokio::{io::Interest, net::UdpSocket};
use windows_sys::Win32::Networking::WinSock::{
    setsockopt, WSAGetLastError, WSAIoctl, WSASendMsg, CMSGHDR, IN6_PKTINFO, IN_PKTINFO,
    IPPROTO_IP, IPPROTO_IPV6, IPV6_PKTINFO, IP_PKTINFO, LPFN_WSARECVMSG, MSG_CTRUNC, MSG_TRUNC,
    SIO_GET_EXTENSION_FUNCTION_POINTER, SIO_GET_TX_TIMESTAMP, SIO_TIMESTAMPING, SOCKET,
    SOCKET_ERROR, SOL_SOCKET, SO_TIMESTAMP, SO_TIMESTAMP_ID, TIMESTAMPING_CONFIG,
    TIMESTAMPING_FLAG_RX, TIMESTAMPING_FLAG_TX, WSABUF, WSAECONNRESET, WSAEMSGSIZE, WSAENETRESET,
    WSAEWOULDBLOCK, WSAID_WSARECVMSG, WSAMSG,
};

use crate::{
    clock::counter_now,
    interface::{InterfaceInfo, TimestampCapability},
};

const IPV6_PRIMARY_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff0e, 0, 0, 0, 0, 0, 0, 0x181);
const IPV6_PDELAY_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x6b);

const IPV4_PRIMARY_MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);
const IPV4_PDELAY_MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 107);

const EVENT_PORT: u16 = 319;
const GENERAL_PORT: u16 = 320;

/// How long we wait for the network stack to produce a transmit timestamp
const TX_TIMESTAMP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

/// Number of transmit timestamps windows keeps around for us. We always
/// retrieve the timestamp before sending the next packet, so this is ample.
const TX_TIMESTAMPS_BUFFERED: u16 = 16;

pub trait PtpTargetAddress: Into<SocketAddr> {
    const PRIMARY_EVENT: Self;
    const PRIMARY_GENERAL: Self;
    const PDELAY_EVENT: Self;
    const PDELAY_GENERAL: Self;
}

impl PtpTargetAddress for SocketAddrV4 {
    const PRIMARY_EVENT: Self = SocketAddrV4::new(IPV4_PRIMARY_MULTICAST, EVENT_PORT);
    const PRIMARY_GENERAL: Self = SocketAddrV4::new(IPV4_PRIMARY_MULTICAST, GENERAL_PORT);
    const PDELAY_EVENT: Self = SocketAddrV4::new(IPV4_PDELAY_MULTICAST, EVENT_PORT);
    const PDELAY_GENERAL: Self = SocketAddrV4::new(IPV4_PDELAY_MULTICAST, GENERAL_PORT);
}

impl PtpTargetAddress for SocketAddrV6 {
    const PRIMARY_EVENT: Self = SocketAddrV6::new(IPV6_PRIMARY_MULTICAST, EVENT_PORT, 0, 0);
    const PRIMARY_GENERAL: Self = SocketAddrV6::new(IPV6_PRIMARY_MULTICAST, GENERAL_PORT, 0, 0);
    const PDELAY_EVENT: Self = SocketAddrV6::new(IPV6_PDELAY_MULTICAST, EVENT_PORT, 0, 0);
    const PDELAY_GENERAL: Self = SocketAddrV6::new(IPV6_PDELAY_MULTICAST, GENERAL_PORT, 0, 0);
}

/// A timestamp for a sent or received packet, as a value of the windows
/// performance counter (see `QueryPerformanceCounter`).
///
/// Use [`WindowsClock::timestamp_to_time`](crate::clock::WindowsClock::timestamp_to_time)
/// to convert it to a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    pub counter: u64,
}

/// How packets get their timestamps
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampMode {
    /// No timestamps are generated
    None,
    /// Timestamps are taken in software by the driver of the network adapter.
    /// Available from Windows 11 and Windows Server 2022, for network adapters
    /// with a driver supporting this.
    Kernel,
    /// Timestamps are taken in the daemon around the send and receive calls.
    /// Fallback for when kernel timestamps are not available.
    Userspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecvResult {
    pub bytes_read: usize,
    pub timestamp: Option<Timestamp>,
}

/// A UDP socket for PTP traffic over a specific network interface
pub struct PtpSocket {
    socket: UdpSocket,
    recv_msg: WsaRecvMsg,
    interface_index: u32,
    timestamping: TimestampMode,
    next_timestamp_id: u32,
}

fn last_wsa_error() -> std::io::Error {
    // Safety: always safe to call
    std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

/// Size of the header of a control message, including padding
const CMSG_HEADER_SIZE: usize = cmsg_align(std::mem::size_of::<CMSGHDR>());

/// Round a length up to the alignment used for control messages
const fn cmsg_align(len: usize) -> usize {
    let align = std::mem::align_of::<CMSGHDR>();
    (len + align - 1) & !(align - 1)
}

/// The space a control message with the given payload size takes in a control
/// buffer.
const fn cmsg_space(payload: usize) -> usize {
    CMSG_HEADER_SIZE + cmsg_align(payload)
}

/// Storage for control messages with proper alignment
#[repr(C, align(8))]
struct ControlBuffer<const N: usize>([u8; N]);

// Control messages we can receive: a timestamp and packet info
const RECV_CONTROL_SIZE: usize = cmsg_space(std::mem::size_of::<u64>())
    + cmsg_space(std::mem::size_of::<IN6_PKTINFO>())
    + cmsg_space(std::mem::size_of::<IN_PKTINFO>());
// Control messages we send: just the timestamp id
const SEND_CONTROL_SIZE: usize = cmsg_space(std::mem::size_of::<u32>());

/// Information from the control messages of a received packet
#[derive(Debug, Default, PartialEq, Eq)]
struct ControlInfo {
    timestamp: Option<u64>,
    interface_index: Option<u32>,
}

/// Parse the control messages as produced by WSARecvMsg
fn parse_control(control: &[u8]) -> ControlInfo {
    let mut info = ControlInfo::default();
    let mut offset = 0;

    while offset + std::mem::size_of::<CMSGHDR>() <= control.len() {
        // Safety: the bounds were just checked, and read_unaligned has no alignment
        // requirements. CMSGHDR is plain old data.
        let header: CMSGHDR =
            unsafe { std::ptr::read_unaligned(control.as_ptr().add(offset).cast()) };

        if header.cmsg_len < CMSG_HEADER_SIZE || offset + header.cmsg_len > control.len() {
            break;
        }

        let data = &control[offset + CMSG_HEADER_SIZE..offset + header.cmsg_len];

        match (header.cmsg_level, header.cmsg_type) {
            (SOL_SOCKET, t) if t == SO_TIMESTAMP as i32 && data.len() >= 8 => {
                info.timestamp = Some(u64::from_ne_bytes(data[..8].try_into().unwrap()));
            }
            (IPPROTO_IP, IP_PKTINFO) if data.len() >= std::mem::size_of::<IN_PKTINFO>() => {
                // Safety: length was just checked, and IN_PKTINFO is plain old data
                let pktinfo: IN_PKTINFO = unsafe { std::ptr::read_unaligned(data.as_ptr().cast()) };
                info.interface_index = Some(pktinfo.ipi_ifindex);
            }
            (IPPROTO_IPV6, IPV6_PKTINFO) if data.len() >= std::mem::size_of::<IN6_PKTINFO>() => {
                // Safety: length was just checked, and IN6_PKTINFO is plain old data
                let pktinfo: IN6_PKTINFO =
                    unsafe { std::ptr::read_unaligned(data.as_ptr().cast()) };
                info.interface_index = Some(pktinfo.ipi6_ifindex);
            }
            _ => {}
        }

        offset += cmsg_align(header.cmsg_len);
    }

    info
}

/// Write a single control message into the buffer, returning its length
fn write_control(buffer: &mut [u8], level: i32, ty: i32, payload: &[u8]) -> usize {
    let header = CMSGHDR {
        cmsg_len: CMSG_HEADER_SIZE + payload.len(),
        cmsg_level: level,
        cmsg_type: ty,
    };

    assert!(buffer.len() >= cmsg_space(payload.len()));
    // Safety: the buffer is large enough as per the assert above, and
    // write_unaligned has no alignment requirements.
    unsafe { std::ptr::write_unaligned(buffer.as_mut_ptr().cast(), header) };
    buffer[CMSG_HEADER_SIZE..CMSG_HEADER_SIZE + payload.len()].copy_from_slice(payload);

    cmsg_space(payload.len())
}

type WsaRecvMsg = unsafe extern "system" fn(
    SOCKET,
    *mut WSAMSG,
    *mut u32,
    *mut windows_sys::Win32::System::IO::OVERLAPPED,
    windows_sys::Win32::Networking::WinSock::LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> i32;

/// WSARecvMsg is not exported by the winsock library, but needs to be
/// requested at runtime.
fn wsa_recv_msg(socket: SOCKET) -> std::io::Result<WsaRecvMsg> {
    let mut function: LPFN_WSARECVMSG = None;
    let mut bytes_returned = 0u32;
    // Safety: all the buffers are valid for the sizes given
    let result = unsafe {
        WSAIoctl(
            socket,
            SIO_GET_EXTENSION_FUNCTION_POINTER,
            (&WSAID_WSARECVMSG as *const windows_sys::core::GUID).cast(),
            std::mem::size_of_val(&WSAID_WSARECVMSG) as u32,
            (&mut function as *mut LPFN_WSARECVMSG).cast(),
            std::mem::size_of::<LPFN_WSARECVMSG>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
            None,
        )
    };

    if result == SOCKET_ERROR {
        return Err(last_wsa_error());
    }

    function.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Unsupported, "no WSARecvMsg"))
}

fn set_bool_option(socket: SOCKET, level: i32, option: i32) -> std::io::Result<()> {
    let value: u32 = 1;
    // Safety: value is valid for the size given
    let result = unsafe {
        setsockopt(
            socket,
            level,
            option,
            (&value as *const u32).cast(),
            std::mem::size_of::<u32>() as i32,
        )
    };
    if result == SOCKET_ERROR {
        return Err(last_wsa_error());
    }
    Ok(())
}

fn enable_kernel_timestamping(socket: SOCKET) -> std::io::Result<()> {
    let config = TIMESTAMPING_CONFIG {
        Flags: TIMESTAMPING_FLAG_RX | TIMESTAMPING_FLAG_TX,
        TxTimestampsBuffered: TX_TIMESTAMPS_BUFFERED,
    };
    let mut bytes_returned = 0u32;

    // Safety: all the buffers are valid for the sizes given
    let result = unsafe {
        WSAIoctl(
            socket,
            SIO_TIMESTAMPING,
            (&config as *const TIMESTAMPING_CONFIG).cast(),
            std::mem::size_of::<TIMESTAMPING_CONFIG>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR {
        return Err(last_wsa_error());
    }
    Ok(())
}

/// Try to get the transmit timestamp for the packet sent with the given id.
/// Returns WouldBlock when the timestamp is not available yet.
fn get_tx_timestamp(socket: SOCKET, id: u32) -> std::io::Result<u64> {
    let mut timestamp = 0u64;
    let mut bytes_returned = 0u32;

    // Safety: all the buffers are valid for the sizes given
    let result = unsafe {
        WSAIoctl(
            socket,
            SIO_GET_TX_TIMESTAMP,
            (&id as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
            (&mut timestamp as *mut u64).cast(),
            std::mem::size_of::<u64>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR {
        return Err(last_wsa_error());
    }
    Ok(timestamp)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}

impl PtpSocket {
    fn open(
        interface: &InterfaceInfo,
        family: Family,
        port: u16,
        timestamping: bool,
    ) -> std::io::Result<Self> {
        let interface_index = match family {
            Family::V4 => interface.ipv4_index,
            Family::V6 => interface.ipv6_index,
        };
        if interface_index == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                format!(
                    "{:?} is not enabled on interface {:?}",
                    family, interface.name
                ),
            ));
        }

        let socket = match family {
            Family::V4 => socket2::Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?,
            Family::V6 => socket2::Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?,
        };
        let raw = socket.as_raw_socket() as SOCKET;

        // There is no way to bind a socket to just an interface on windows. Therefore,
        // we bind to all interfaces (allowing multiple sockets to do so for the
        // case of multiple ports) and filter received packets on the interface
        // they came in on. Outgoing multicast is directed to the proper interface.
        socket.set_reuse_address(true)?;
        match family {
            Family::V4 => {
                // An address in 0.0.0.0/8 is interpreted by windows as an interface index
                let interface_address = Ipv4Addr::from(interface_index);

                socket.bind(&SockAddr::from(SocketAddrV4::new(
                    Ipv4Addr::UNSPECIFIED,
                    port,
                )))?;
                socket.set_multicast_if_v4(&interface_address)?;
                // We are not interested in our own messages
                socket.set_multicast_loop_v4(false)?;
                socket.join_multicast_v4(&IPV4_PRIMARY_MULTICAST, &interface_address)?;
                socket.join_multicast_v4(&IPV4_PDELAY_MULTICAST, &interface_address)?;
                set_bool_option(raw, IPPROTO_IP, IP_PKTINFO)?;
            }
            Family::V6 => {
                socket.set_only_v6(true)?;
                socket.bind(&SockAddr::from(SocketAddrV6::new(
                    Ipv6Addr::UNSPECIFIED,
                    port,
                    0,
                    0,
                )))?;
                socket.set_multicast_if_v6(interface_index)?;
                // We are not interested in our own messages
                socket.set_multicast_loop_v6(false)?;
                socket.join_multicast_v6(&IPV6_PRIMARY_MULTICAST, interface_index)?;
                socket.join_multicast_v6(&IPV6_PDELAY_MULTICAST, interface_index)?;
                set_bool_option(raw, IPPROTO_IPV6, IPV6_PKTINFO)?;
            }
        }

        let recv_msg = wsa_recv_msg(raw)?;

        let timestamping = if !timestamping {
            TimestampMode::None
        } else {
            match interface.timestamp_capability() {
                TimestampCapability::Software => match enable_kernel_timestamping(raw) {
                    Ok(()) => TimestampMode::Kernel,
                    Err(e) => {
                        log::warn!(
                            "Interface {:?}: could not enable timestamping by the network \
                             adapter driver: {e}",
                            interface.name
                        );
                        TimestampMode::Userspace
                    }
                },
                TimestampCapability::Hardware => {
                    log::warn!(
                        "Interface {:?}: the network adapter is configured for hardware \
                         timestamping, which is not supported by statime. Enable software \
                         timestamping in the advanced properties of the adapter for better \
                         precision.",
                        interface.name
                    );
                    TimestampMode::Userspace
                }
                TimestampCapability::None => TimestampMode::Userspace,
            }
        };

        socket.set_nonblocking(true)?;
        let socket = UdpSocket::from_std(socket.into())?;

        Ok(Self {
            socket,
            recv_msg,
            interface_index,
            timestamping,
            next_timestamp_id: 0,
        })
    }

    /// The way packets on this socket are timestamped
    pub fn timestamp_mode(&self) -> TimestampMode {
        self.timestamping
    }

    /// Receive a single packet that arrived on the interface of this socket.
    ///
    /// This function is cancel safe: when dropped before completion no packet
    /// is lost.
    pub async fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<RecvResult> {
        let raw = self.socket.as_raw_socket() as SOCKET;
        let recv_msg = self.recv_msg;

        loop {
            let mut control = ControlBuffer([0u8; RECV_CONTROL_SIZE]);

            let result = self
                .socket
                .async_io(Interest::READABLE, || {
                    let mut data = WSABUF {
                        len: buf.len().try_into().unwrap_or(u32::MAX),
                        buf: buf.as_mut_ptr(),
                    };
                    let mut msg = WSAMSG {
                        name: std::ptr::null_mut(),
                        namelen: 0,
                        lpBuffers: &mut data,
                        dwBufferCount: 1,
                        Control: WSABUF {
                            len: control.0.len() as u32,
                            buf: control.0.as_mut_ptr(),
                        },
                        dwFlags: 0,
                    };
                    let mut bytes_read = 0u32;

                    // Safety: all the pointers in msg are valid for the given lengths, and
                    // the socket is nonblocking so no overlapped structure is needed.
                    let result = unsafe {
                        recv_msg(raw, &mut msg, &mut bytes_read, std::ptr::null_mut(), None)
                    };
                    if result == SOCKET_ERROR {
                        return Err(last_wsa_error());
                    }

                    let userspace_timestamp = counter_now();
                    let truncated = msg.dwFlags & (MSG_TRUNC | MSG_CTRUNC) != 0;
                    Ok((
                        bytes_read as usize,
                        msg.Control.len as usize,
                        truncated,
                        userspace_timestamp,
                    ))
                })
                .await;

            let (bytes_read, control_len, truncated, userspace_timestamp) = match result {
                Ok(v) => v,
                Err(e) => match e.raw_os_error() {
                    // Packet larger than our buffer, which means it can't be anything
                    // useful. The packet has been dropped by the network stack.
                    Some(WSAEMSGSIZE) => continue,
                    // An earlier packet we sent triggered an ICMP error. This is
                    // reported on receive for UDP sockets, but is not of interest.
                    Some(WSAECONNRESET) | Some(WSAENETRESET) => continue,
                    _ => return Err(e),
                },
            };

            if truncated {
                continue;
            }

            let info = parse_control(&control.0[..control_len.min(RECV_CONTROL_SIZE)]);

            // We receive the packets coming in on all interfaces, only pass on those of
            // the interface we are interested in.
            if info.interface_index != Some(self.interface_index) {
                log::trace!(
                    "Ignoring packet from interface {:?}, expected interface {}",
                    info.interface_index,
                    self.interface_index
                );
                continue;
            }

            let timestamp = match self.timestamping {
                TimestampMode::None => None,
                // A driver that did not actually timestamp the packet results in a zero
                TimestampMode::Kernel => match info.timestamp {
                    None | Some(0) => Some(userspace_timestamp),
                    timestamp => timestamp,
                },
                TimestampMode::Userspace => Some(userspace_timestamp),
            }
            .map(|counter| Timestamp { counter });

            return Ok(RecvResult {
                bytes_read,
                timestamp,
            });
        }
    }

    /// Send a packet over the interface of this socket. Returns the timestamp
    /// of the transmission when timestamping is enabled for this socket.
    pub async fn send_to(
        &mut self,
        data: &[u8],
        address: impl Into<SocketAddr>,
    ) -> std::io::Result<Option<Timestamp>> {
        let raw = self.socket.as_raw_socket() as SOCKET;

        // The interface used for outgoing multicast packets was configured when
        // opening the socket.
        let address = SockAddr::from(address.into());

        let timestamp_id = self.next_timestamp_id;
        self.next_timestamp_id = self.next_timestamp_id.wrapping_add(1);

        let mut control = ControlBuffer([0u8; SEND_CONTROL_SIZE]);
        let control_len = if self.timestamping == TimestampMode::Kernel {
            write_control(
                &mut control.0,
                SOL_SOCKET,
                SO_TIMESTAMP_ID as i32,
                &timestamp_id.to_ne_bytes(),
            )
        } else {
            0
        };

        let userspace_timestamp = self
            .socket
            .async_io(Interest::WRITABLE, || {
                let mut buffer = WSABUF {
                    len: data.len().try_into().unwrap_or(u32::MAX),
                    buf: data.as_ptr().cast_mut(),
                };
                let msg = WSAMSG {
                    name: address.as_ptr().cast_mut().cast(),
                    namelen: address.len(),
                    lpBuffers: &mut buffer,
                    dwBufferCount: 1,
                    Control: WSABUF {
                        len: control_len as u32,
                        buf: if control_len == 0 {
                            std::ptr::null_mut()
                        } else {
                            control.0.as_mut_ptr()
                        },
                    },
                    dwFlags: 0,
                };
                let mut bytes_sent = 0u32;

                let before = counter_now();
                // Safety: all the pointers in msg are valid for the given lengths, and
                // are only read from. The socket is nonblocking so no overlapped
                // structure is needed.
                let result = unsafe {
                    WSASendMsg(raw, &msg, 0, &mut bytes_sent, std::ptr::null_mut(), None)
                };
                if result == SOCKET_ERROR {
                    return Err(last_wsa_error());
                }

                Ok(before)
            })
            .await?;

        match self.timestamping {
            TimestampMode::None => Ok(None),
            TimestampMode::Userspace => Ok(Some(Timestamp {
                counter: userspace_timestamp,
            })),
            TimestampMode::Kernel => {
                // A driver that did not actually timestamp the packet results in a zero
                let counter = match self.fetch_tx_timestamp(raw, timestamp_id).await {
                    None | Some(0) => userspace_timestamp,
                    Some(timestamp) => timestamp,
                };
                Ok(Some(Timestamp { counter }))
            }
        }
    }

    async fn fetch_tx_timestamp(&self, raw: SOCKET, id: u32) -> Option<u64> {
        let start = std::time::Instant::now();
        let mut attempt = 0u32;

        loop {
            match get_tx_timestamp(raw, id) {
                Ok(timestamp) => return Some(timestamp),
                Err(e) if e.raw_os_error() == Some(WSAEWOULDBLOCK) => {
                    if start.elapsed() > TX_TIMESTAMP_TIMEOUT {
                        log::warn!("Timeout waiting for transmit timestamp");
                        return None;
                    }
                }
                Err(e) => {
                    log::warn!("Could not get transmit timestamp: {e}");
                    return None;
                }
            }

            // The timestamp is usually available (almost) immediately, so first try
            // again quickly a few times before backing off to proper sleeps.
            attempt += 1;
            if attempt < 16 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
    }
}

pub fn open_ipv4_event_socket(interface: &InterfaceInfo) -> std::io::Result<PtpSocket> {
    PtpSocket::open(interface, Family::V4, EVENT_PORT, true)
}

pub fn open_ipv4_general_socket(interface: &InterfaceInfo) -> std::io::Result<PtpSocket> {
    PtpSocket::open(interface, Family::V4, GENERAL_PORT, false)
}

pub fn open_ipv6_event_socket(interface: &InterfaceInfo) -> std::io::Result<PtpSocket> {
    PtpSocket::open(interface, Family::V6, EVENT_PORT, true)
}

pub fn open_ipv6_general_socket(interface: &InterfaceInfo) -> std::io::Result<PtpSocket> {
    PtpSocket::open(interface, Family::V6, GENERAL_PORT, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_message_roundtrip() {
        let mut buffer = ControlBuffer([0u8; 128]);
        let mut len = write_control(
            &mut buffer.0,
            SOL_SOCKET,
            SO_TIMESTAMP as i32,
            &0x0123_4567_89ab_cdefu64.to_ne_bytes(),
        );

        let pktinfo = IN_PKTINFO {
            ipi_addr: unsafe { std::mem::zeroed() },
            ipi_ifindex: 42,
        };
        // Safety: IN_PKTINFO is plain old data without padding
        let pktinfo_bytes: [u8; std::mem::size_of::<IN_PKTINFO>()] =
            unsafe { std::mem::transmute(pktinfo) };
        len += write_control(&mut buffer.0[len..], IPPROTO_IP, IP_PKTINFO, &pktinfo_bytes);

        assert_eq!(
            parse_control(&buffer.0[..len]),
            ControlInfo {
                timestamp: Some(0x0123_4567_89ab_cdef),
                interface_index: Some(42),
            }
        );
    }

    #[test]
    fn control_message_garbage() {
        assert_eq!(parse_control(&[]), ControlInfo::default());
        assert_eq!(parse_control(&[0xff; 7]), ControlInfo::default());
        assert_eq!(parse_control(&[0xff; 64]), ControlInfo::default());
        assert_eq!(parse_control(&[0; 64]), ControlInfo::default());
    }
}
