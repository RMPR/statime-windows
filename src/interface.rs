//! Lookup of network interfaces on windows.

use std::{fmt::Display, str::FromStr};

use serde::{Deserialize, Deserializer};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST, INTERFACE_TIMESTAMP_CAPABILITIES,
            IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::{IfOperStatusUp, NET_LUID_LH},
    },
    Networking::WinSock::AF_UNSPEC,
    System::LibraryLoader::{GetProcAddress, LoadLibraryA},
};

/// The name of a network interface, as given in the configuration.
///
/// On windows, this is the name of the network connection as shown by
/// `Get-NetAdapter` or `ipconfig` (for example `Ethernet` or `Ethernet 2`).
/// Matching is case insensitive. For convenience, the adapter description
/// (for example `Intel(R) Ethernet Controller I226-V`) is accepted as well.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InterfaceName(String);

impl InterfaceName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Find the network interface this name refers to.
    pub fn lookup(&self) -> std::io::Result<InterfaceInfo> {
        let interfaces = interfaces()?;

        let found = interfaces
            .iter()
            .find(|i| i.name.to_lowercase() == self.0.to_lowercase())
            .or_else(|| {
                interfaces
                    .iter()
                    .find(|i| i.description.to_lowercase() == self.0.to_lowercase())
            });

        match found {
            Some(info) => Ok(info.clone()),
            None => {
                let available = interfaces
                    .iter()
                    .map(|i| format!("{:?}", i.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "network interface {:?} not found, available interfaces: {}",
                        self.0, available
                    ),
                ))
            }
        }
    }
}

impl FromStr for InterfaceName {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_owned()))
    }
}

impl Display for InterfaceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<'de> Deserialize<'de> for InterfaceName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceInfo {
    /// Name of the connection (`Ethernet`, `Wi-Fi`, ...)
    pub name: String,
    /// Description of the adapter
    pub description: String,
    /// Interface index for IPv4, 0 if IPv4 is not enabled on the interface
    pub ipv4_index: u32,
    /// Interface index for IPv6, 0 if IPv6 is not enabled on the interface
    pub ipv6_index: u32,
    /// Hardware address of the interface, if it has a 6 byte one
    pub mac: Option<[u8; 6]>,
    /// Whether the interface is operational
    pub up: bool,
    /// Locally unique identifier of the interface
    pub luid: u64,
}

/// The timestamps a network adapter is currently configured to generate for
/// packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampCapability {
    /// The driver of the adapter does not timestamp packets
    None,
    /// The driver of the adapter timestamps packets in software, using the
    /// performance counter
    Software,
    /// The adapter timestamps packets using its own hardware clock
    Hardware,
}

type GetInterfaceActiveTimestampCapabilities =
    unsafe extern "system" fn(*const NET_LUID_LH, *mut INTERFACE_TIMESTAMP_CAPABILITIES) -> u32;

impl InterfaceInfo {
    /// Determine which timestamps the adapter currently generates for sent
    /// and received packets.
    pub fn timestamp_capability(&self) -> TimestampCapability {
        // This function is only available from Windows 11 and Windows Server 2022,
        // so we look it up at runtime to keep working on older versions.
        // Safety: both names are valid nul terminated strings
        let function = unsafe {
            let library = LoadLibraryA(b"iphlpapi.dll\0".as_ptr());
            if library.is_null() {
                return TimestampCapability::None;
            }
            GetProcAddress(
                library,
                b"GetInterfaceActiveTimestampCapabilities\0".as_ptr(),
            )
        };
        let Some(function) = function else {
            return TimestampCapability::None;
        };
        // Safety: this is the signature of the function as documented
        let function: GetInterfaceActiveTimestampCapabilities =
            unsafe { std::mem::transmute(function) };

        let luid = NET_LUID_LH { Value: self.luid };
        let mut capabilities = INTERFACE_TIMESTAMP_CAPABILITIES::default();
        // Safety: both pointers are valid
        if unsafe { function(&luid, &mut capabilities) } != ERROR_SUCCESS {
            // Most commonly this is because of ERROR_NOT_SUPPORTED
            return TimestampCapability::None;
        }

        let software = capabilities.SoftwareCapabilities;
        let hardware = capabilities.HardwareCapabilities;
        if software.AllReceive && (software.TaggedTransmit || software.AllTransmit) {
            TimestampCapability::Software
        } else if hardware.AllReceive
            || hardware.PtpV2OverUdpIPv4EventMessageReceive
            || hardware.PtpV2OverUdpIPv6EventMessageReceive
        {
            TimestampCapability::Hardware
        } else {
            TimestampCapability::None
        }
    }
}

/// # Safety
///
/// `ptr` must be null or point to a nul terminated utf-16 string.
unsafe fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }

    let mut len = 0;
    // Safety: the string is nul terminated, so we never read past its end.
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }

    // Safety: we just determined that there are len valid characters
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// List all the network interfaces of the system
pub fn interfaces() -> std::io::Result<Vec<InterfaceInfo>> {
    const FLAGS: u32 = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_SKIP_UNICAST;

    // Use u64 storage to guarantee sufficient alignment for the returned
    // structures.
    let mut size: u32 = 16 * 1024;
    let mut buffer: Vec<u64>;

    let mut attempts = 0;
    loop {
        buffer = vec![0u64; (size as usize + 7) / 8];

        // Safety: the buffer is valid for size bytes, and size is a valid pointer.
        let result = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                FLAGS,
                std::ptr::null(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };

        match result {
            ERROR_SUCCESS => break,
            // size has been updated to the required size, try again
            ERROR_BUFFER_OVERFLOW if attempts < 4 => attempts += 1,
            error => return Err(std::io::Error::from_raw_os_error(error as i32)),
        }
    }

    let mut result = vec![];
    let mut current = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();

    while !current.is_null() {
        // Safety: GetAdaptersAddresses succeeded, so the buffer contains a properly
        // linked list of adapters, which stays valid as long as buffer is alive.
        let adapter = unsafe { &*current };

        let mac = if adapter.PhysicalAddressLength == 6 {
            let mut mac = [0; 6];
            mac.copy_from_slice(&adapter.PhysicalAddress[..6]);
            Some(mac)
        } else {
            None
        };

        result.push(InterfaceInfo {
            // Safety: these are nul terminated strings according to the documentation
            name: unsafe { wide_to_string(adapter.FriendlyName) },
            description: unsafe { wide_to_string(adapter.Description) },
            // Safety: we used the LH version of the struct, for which this union is always
            // the length/index pair
            ipv4_index: unsafe { adapter.Anonymous1.Anonymous.IfIndex },
            ipv6_index: adapter.Ipv6IfIndex,
            mac,
            up: adapter.OperStatus == IfOperStatusUp,
            // Safety: both variants of the union are plain integers of the same size
            luid: unsafe { adapter.Luid.Value },
        });

        current = adapter.Next;
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_list_interfaces() {
        let interfaces = interfaces().unwrap();
        // every windows system has at least a loopback interface
        assert!(!interfaces.is_empty());
        assert!(interfaces.iter().all(|i| !i.name.is_empty()));
    }

    #[test]
    fn lookup_is_case_insensitive() {
        let first = interfaces().unwrap().remove(0);
        let name = InterfaceName(first.name.to_uppercase());
        assert_eq!(name.lookup().unwrap().name, first.name);
    }

    #[test]
    fn can_query_timestamp_capabilities() {
        // No particular outcome can be expected, but it should work without crashing
        for interface in interfaces().unwrap() {
            println!("{}: {:?}", interface.name, interface.timestamp_capability());
        }
    }

    #[test]
    fn lookup_unknown_interface() {
        let name = InterfaceName("this interface does not exist".into());
        let error = name.lookup().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
