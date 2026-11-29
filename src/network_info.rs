//! Local adapter information shown on the dashboard.

use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::align_of;
use std::net::Ipv4Addr;

use windows::ifdef::IfOperStatusUp;
use windows::iphlpapi::{GetAdaptersAddresses, GetAdaptersInfo};
use windows::iptypes::{
    GAA_FLAG_INCLUDE_GATEWAYS, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_GATEWAY_ADDRESS_LH,
    IP_ADAPTER_INFO, IP_ADAPTER_UNICAST_ADDRESS_LH, IP_ADDR_STRING,
};
use windows::minwinbase::SYSTEMTIME;
use windows::minwindef::FILETIME;
use windows::timezoneapi::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::winerror::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
use windows::ws2::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

#[derive(Clone, Default, PartialEq)]
pub enum DeviceNetworkInfo {
    #[default]
    Loading,
    Loaded(Vec<AdapterInfo>),
    Error(String),
}

impl DeviceNetworkInfo {
    pub fn primary_address(&self) -> String {
        match self {
            Self::Loading => "Loading...".to_string(),
            Self::Loaded(adapters) => adapters
                .first()
                .map(|adapter| format!("{}/{}", adapter.ip_address, adapter.subnet_prefix))
                .unwrap_or_else(|| "No IPv4 address".to_string()),
            Self::Error(_) => "Unavailable".to_string(),
        }
    }

    pub fn adapter_name(&self) -> String {
        match self {
            Self::Loaded(adapters) => adapters
                .first()
                .map(|adapter| adapter.name.clone())
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    pub fn connection_details(&self, now_ms: i64) -> String {
        match self {
            Self::Loading => "Loading network information...".to_string(),
            Self::Loaded(adapters) => adapters
                .first()
                .map(|adapter| adapter.connection_details(now_ms))
                .unwrap_or_else(|| "No active adapter detected".to_string()),
            Self::Error(message) => format!("Network information unavailable: {message}"),
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct AdapterInfo {
    pub name: String,
    pub ip_address: String,
    pub subnet_prefix: u32,
    pub gateway: Option<String>,
    pub dhcp_server: Option<String>,
    pub lease_obtained_ms: Option<i64>,
    pub lease_expires_ms: Option<i64>,
}

impl AdapterInfo {
    fn connection_details(&self, now_ms: i64) -> String {
        let gateway = self.gateway.as_deref().unwrap_or("not reported");
        match self.dhcp_server.as_deref() {
            Some(server) => {
                let obtained = self
                    .lease_obtained_ms
                    .map(format_timestamp)
                    .unwrap_or_else(|| "unknown".to_string());
                let expires = self
                    .lease_expires_ms
                    .map(format_timestamp)
                    .unwrap_or_else(|| "unknown".to_string());
                let remaining = self
                    .lease_expires_ms
                    .map(|expires_ms| format_remaining(expires_ms - now_ms))
                    .unwrap_or_else(|| "unknown".to_string());
                format!(
                    "Gateway: {gateway}\nDHCP: {server}\nLease: {obtained}\nto {expires}\nExpires in: {remaining}"
                )
            }
            None => format!("Gateway: {gateway}\nDHCP: not enabled"),
        }
    }
}

#[derive(Default)]
struct DhcpInfo {
    server: Option<String>,
    obtained_ms: Option<i64>,
    expires_ms: Option<i64>,
}

pub fn query() -> DeviceNetworkInfo {
    match query_native() {
        Ok(adapters) => DeviceNetworkInfo::Loaded(adapters),
        Err(error) => DeviceNetworkInfo::Error(error),
    }
}

/// First IPv4 gateway on an Up adapter with an IPv4 address, in native order.
/// This lookup deliberately does not depend on DHCP information.
pub fn query_gateway() -> Result<Option<Ipv4Addr>, String> {
    gateway_from_query(get_adapters_addresses())
}

fn gateway_from_query(
    result: Result<Vec<u64>, AdapterQueryError>,
) -> Result<Option<Ipv4Addr>, String> {
    match result {
        // All linked nodes belong to this allocation, which stays alive for the walk.
        Ok(buffer) => Ok(unsafe { first_ipv4_gateway(buffer.as_ptr().cast()) }),
        Err(AdapterQueryError::Native(ERROR_NO_DATA)) => Ok(None),
        Err(error) => Err(error.message()),
    }
}

/// The caller must keep the native adapter list and every nested pointer alive.
unsafe fn first_ipv4_gateway(mut adapter: *const IP_ADAPTER_ADDRESSES_LH) -> Option<Ipv4Addr> {
    unsafe {
        while let Some(current) = adapter.as_ref() {
            if current.OperStatus == IfOperStatusUp {
                let mut unicast = current.FirstUnicastAddress;
                let mut has_ipv4 = false;
                while let Some(address) = unicast.as_ref() {
                    if socket_ipv4(&address.Address).is_some() {
                        has_ipv4 = true;
                        break;
                    }
                    unicast = address.Next;
                }
                if has_ipv4 {
                    let mut gateway = current.FirstGatewayAddress;
                    while let Some(address) = gateway.as_ref() {
                        if let Some(ip) = socket_ipv4(&address.Address) {
                            return Some(ip);
                        }
                        gateway = address.Next;
                    }
                }
            }
            adapter = current.Next;
        }
    }
    None
}

fn query_native() -> Result<Vec<AdapterInfo>, String> {
    let dhcp = query_dhcp_info()?;
    let buffer = get_adapters_addresses().map_err(AdapterQueryError::message)?;
    let mut adapters = Vec::new();

    // The buffer owns every node and nested pointer for the duration of this walk.
    unsafe {
        let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while let Some(current) = adapter.as_ref() {
            if current.OperStatus != IfOperStatusUp || current.FirstGatewayAddress.is_null() {
                adapter = current.Next;
                continue;
            }
            let mut unicast = current.FirstUnicastAddress;
            while let Some(address) = unicast.as_ref() {
                if let Some(ip_address) = socket_ipv4(&address.Address) {
                    let ip_address = ip_address.to_string();
                    let details = dhcp.get(&ip_address);
                    adapters.push(AdapterInfo {
                        name: wide_string(current.FriendlyName),
                        ip_address,
                        subnet_prefix: address.OnLinkPrefixLength as u32,
                        gateway: current
                            .FirstGatewayAddress
                            .as_ref()
                            .and_then(|gateway| socket_ipv4(&gateway.Address))
                            .map(|ip| ip.to_string()),
                        dhcp_server: details.and_then(|info| info.server.clone()),
                        lease_obtained_ms: details.and_then(|info| info.obtained_ms),
                        lease_expires_ms: details.and_then(|info| info.expires_ms),
                    });
                    break;
                }
                unicast = address.Next;
            }
            adapter = current.Next;
        }
    }

    Ok(adapters)
}

const _: () = {
    assert!(align_of::<u64>() >= align_of::<IP_ADAPTER_ADDRESSES_LH>());
    assert!(align_of::<u64>() >= align_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>());
    assert!(align_of::<u64>() >= align_of::<IP_ADAPTER_GATEWAY_ADDRESS_LH>());
    assert!(align_of::<u64>() >= align_of::<SOCKADDR_IN>());
};

#[derive(Debug)]
enum AdapterQueryError {
    Native(u32),
    Buffer(String),
}

impl AdapterQueryError {
    fn message(self) -> String {
        match self {
            Self::Native(code) => format!("GetAdaptersAddresses failed with error {code}"),
            Self::Buffer(message) => format!("GetAdaptersAddresses {message}"),
        }
    }
}

fn get_adapters_addresses() -> Result<Vec<u64>, AdapterQueryError> {
    get_adapters_addresses_with(|buffer, size| unsafe {
        GetAdaptersAddresses(AF_INET, GAA_FLAG_INCLUDE_GATEWAYS, None, Some(buffer), size)
    })
}

fn get_adapters_addresses_with(
    mut query: impl FnMut(*mut IP_ADAPTER_ADDRESSES_LH, &mut u32) -> u32,
) -> Result<Vec<u64>, AdapterQueryError> {
    let mut size = 15_000u32;
    for _ in 0..3 {
        if (size as usize) < size_of::<IP_ADAPTER_ADDRESSES_LH>() {
            return Err(AdapterQueryError::Buffer(format!(
                "returned an invalid buffer size {size}"
            )));
        }
        let words = (size as usize).div_ceil(size_of::<u64>());
        let mut buffer = Vec::<u64>::new();
        buffer.try_reserve_exact(words).map_err(|error| {
            AdapterQueryError::Buffer(format!("buffer allocation failed: {error}"))
        })?;
        buffer.resize(words, 0);
        let supplied_size = size;
        let result = query(buffer.as_mut_ptr().cast(), &mut size);
        if result == NO_ERROR {
            if size > supplied_size || (size as usize) < size_of::<IP_ADAPTER_ADDRESSES_LH>() {
                return Err(AdapterQueryError::Buffer(format!(
                    "returned an invalid result size {size} for buffer size {supplied_size}"
                )));
            }
            return Ok(buffer);
        }
        if result != ERROR_BUFFER_OVERFLOW {
            return Err(AdapterQueryError::Native(result));
        }
        if size <= supplied_size {
            return Err(AdapterQueryError::Buffer(format!(
                "returned error {ERROR_BUFFER_OVERFLOW} without increasing buffer size {supplied_size}"
            )));
        }
    }
    Err(AdapterQueryError::Buffer(format!(
        "failed with error {ERROR_BUFFER_OVERFLOW} after 3 attempts"
    )))
}

fn query_dhcp_info() -> Result<HashMap<String, DhcpInfo>, String> {
    let mut size = 0u32;
    let first = unsafe { GetAdaptersInfo(None, &mut size) };
    if first != ERROR_BUFFER_OVERFLOW {
        return Err(format!("GetAdaptersInfo sizing failed with error {first}"));
    }

    let mut buffer = vec![0u8; size as usize];
    let result = unsafe {
        GetAdaptersInfo(
            Some(buffer.as_mut_ptr().cast::<IP_ADAPTER_INFO>()),
            &mut size,
        )
    };
    if result != NO_ERROR {
        return Err(format!("GetAdaptersInfo failed with error {result}"));
    }

    let mut result = HashMap::new();
    unsafe {
        let mut adapter = buffer.as_ptr() as *const IP_ADAPTER_INFO;
        while let Some(current) = adapter.as_ref() {
            let details = if current.DhcpEnabled != 0 {
                DhcpInfo {
                    server: ip_addr_string(&current.DhcpServer),
                    obtained_ms: unix_seconds_to_ms(current.LeaseObtained.0),
                    expires_ms: unix_seconds_to_ms(current.LeaseExpires.0),
                }
            } else {
                DhcpInfo::default()
            };
            if let Some(ip_address) = ip_addr_string(&current.IpAddressList) {
                result.insert(ip_address, details);
            }
            adapter = current.Next;
        }
    }
    Ok(result)
}

unsafe fn socket_ipv4(address: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
    if address.lpSockaddr.is_null() || address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32 {
        return None;
    }
    let socket = unsafe { &*address.lpSockaddr.cast::<SOCKADDR_IN>() };
    if socket.sin_family.0 as u32 != AF_INET {
        return None;
    }
    let bytes = unsafe { socket.sin_addr.S_un.S_un_b };
    Some(Ipv4Addr::new(
        bytes.s_b1, bytes.s_b2, bytes.s_b3, bytes.s_b4,
    ))
}

unsafe fn wide_string(value: windows::winnt::PWCHAR) -> String {
    if value.is_null() {
        return String::new();
    }
    let mut len = 0;
    while unsafe { *value.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value, len) })
}

fn ip_addr_string(value: &IP_ADDR_STRING) -> Option<String> {
    let ptr = value.IpAddress.String.as_ptr().cast();
    let value = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    (!value.is_empty() && value != "0.0.0.0").then(|| value.into_owned())
}

fn unix_seconds_to_ms(value: i64) -> Option<i64> {
    (value > 0).then(|| value.saturating_mul(1000))
}

fn format_remaining(remaining_ms: i64) -> String {
    if remaining_ms <= 0 {
        return "expired".to_string();
    }

    let total_seconds = (remaining_ms + 999) / 1000;
    let days = total_seconds / (24 * 60 * 60);
    let hours = total_seconds % (24 * 60 * 60) / (60 * 60);
    let minutes = total_seconds % (60 * 60) / 60;
    let seconds = total_seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m {seconds}s")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn format_timestamp(timestamp_ms: i64) -> String {
    const WINDOWS_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;
    let ticks = (timestamp_ms / 1000 + WINDOWS_EPOCH_OFFSET_SECS) as u64 * 10_000_000;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    if unsafe { FileTimeToSystemTime(&file_time, &mut utc) }.as_bool()
        && unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.as_bool()
    {
        let (hour, suffix) = match local.wHour {
            0 => (12, "AM"),
            1..=11 => (local.wHour, "AM"),
            12 => (12, "PM"),
            hour => (hour - 12, "PM"),
        };
        format!(
            "{}/{}/{} {}:{:02} {}",
            local.wMonth, local.wDay, local.wYear, hour, local.wMinute, suffix
        )
    } else {
        "unknown".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::ifdef::IfOperStatusDown;
    use windows::inaddr::{IN_ADDR, IN_ADDR_0};
    use windows::ws2::{ADDRESS_FAMILY, AF_INET6};

    struct AdapterFixture {
        adapter: Box<IP_ADAPTER_ADDRESSES_LH>,
        _unicast: Box<IP_ADAPTER_UNICAST_ADDRESS_LH>,
        ip: Box<SOCKADDR_IN>,
        gateways: Vec<IP_ADAPTER_GATEWAY_ADDRESS_LH>,
        gateway_ips: Vec<SOCKADDR_IN>,
    }

    fn ipv4_socket(ip: Ipv4Addr) -> SOCKADDR_IN {
        SOCKADDR_IN {
            sin_family: ADDRESS_FAMILY(AF_INET as u16),
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(ip.octets()),
                },
            },
            ..Default::default()
        }
    }

    fn socket_address(socket: &mut SOCKADDR_IN) -> SOCKET_ADDRESS {
        SOCKET_ADDRESS {
            lpSockaddr: std::ptr::from_mut(socket).cast(),
            iSockaddrLength: size_of::<SOCKADDR_IN>() as i32,
        }
    }

    fn adapter_fixture(up: bool, gateway_ips: &[Ipv4Addr]) -> AdapterFixture {
        let mut ip = Box::new(ipv4_socket(Ipv4Addr::new(192, 0, 2, 10)));
        let mut unicast = Box::new(IP_ADAPTER_UNICAST_ADDRESS_LH {
            Address: socket_address(&mut ip),
            ..Default::default()
        });
        let mut gateway_ips: Vec<_> = gateway_ips.iter().copied().map(ipv4_socket).collect();
        let mut gateways: Vec<_> = gateway_ips
            .iter_mut()
            .map(|ip| IP_ADAPTER_GATEWAY_ADDRESS_LH {
                Address: socket_address(ip),
                ..Default::default()
            })
            .collect();
        for index in 1..gateways.len() {
            gateways[index - 1].Next = std::ptr::from_mut(&mut gateways[index]);
        }
        let adapter = Box::new(IP_ADAPTER_ADDRESSES_LH {
            OperStatus: if up { IfOperStatusUp } else { IfOperStatusDown },
            FirstUnicastAddress: std::ptr::from_mut(&mut *unicast),
            FirstGatewayAddress: if gateways.is_empty() {
                std::ptr::null_mut()
            } else {
                gateways.as_mut_ptr()
            },
            ..Default::default()
        });
        AdapterFixture {
            adapter,
            _unicast: unicast,
            ip,
            gateways,
            gateway_ips,
        }
    }

    #[test]
    fn gateway_selection_preserves_adapter_and_gateway_order() {
        let first_ip = Ipv4Addr::new(192, 0, 2, 1);
        let mut first = adapter_fixture(true, &[first_ip, Ipv4Addr::new(192, 0, 2, 2)]);
        let mut second = adapter_fixture(true, &[Ipv4Addr::new(198, 51, 100, 1)]);
        first.adapter.Next = std::ptr::from_mut(&mut *second.adapter);
        assert_eq!(
            unsafe { first_ipv4_gateway(&*first.adapter) },
            Some(first_ip)
        );
    }

    #[test]
    fn gateway_selection_skips_down_ipv6_and_gatewayless_adapters() {
        let skipped_ip = Ipv4Addr::new(192, 0, 2, 1);
        let expected = Ipv4Addr::new(198, 51, 100, 1);
        let mut down = adapter_fixture(false, &[skipped_ip]);
        let mut ipv6 = adapter_fixture(true, &[skipped_ip]);
        ipv6.ip.sin_family = ADDRESS_FAMILY(AF_INET6 as u16);
        let mut gatewayless = adapter_fixture(true, &[]);
        let mut active = adapter_fixture(true, &[expected]);
        down.adapter.Next = std::ptr::from_mut(&mut *ipv6.adapter);
        ipv6.adapter.Next = std::ptr::from_mut(&mut *gatewayless.adapter);
        gatewayless.adapter.Next = std::ptr::from_mut(&mut *active.adapter);
        assert_eq!(
            unsafe { first_ipv4_gateway(&*down.adapter) },
            Some(expected)
        );
        active.adapter.FirstUnicastAddress = std::ptr::null_mut();
        assert_eq!(unsafe { first_ipv4_gateway(&*down.adapter) }, None);
    }

    #[test]
    fn gateway_selection_walks_past_unusable_gateway_entries() {
        let expected = Ipv4Addr::new(192, 0, 2, 1);
        let mut fixture = adapter_fixture(true, &[expected; 4]);
        fixture.gateways[0].Address.lpSockaddr = std::ptr::null_mut();
        fixture.gateways[1].Address.iSockaddrLength = 1;
        fixture.gateway_ips[2].sin_family = ADDRESS_FAMILY(AF_INET6 as u16);
        assert_eq!(
            unsafe { first_ipv4_gateway(&*fixture.adapter) },
            Some(expected)
        );

        let mut next = adapter_fixture(true, &[Ipv4Addr::new(198, 51, 100, 1)]);
        fixture.gateways[3].Address.lpSockaddr = std::ptr::null_mut();
        fixture.adapter.Next = std::ptr::from_mut(&mut *next.adapter);
        assert_eq!(
            unsafe { first_ipv4_gateway(&*fixture.adapter) },
            Some(Ipv4Addr::new(198, 51, 100, 1))
        );
    }

    #[test]
    fn gateway_query_distinguishes_absence_from_failure() {
        assert_eq!(unsafe { first_ipv4_gateway(std::ptr::null()) }, None);
        assert_eq!(
            gateway_from_query(get_adapters_addresses_with(|_, _| ERROR_NO_DATA)).unwrap(),
            None
        );
        assert_eq!(
            gateway_from_query(get_adapters_addresses_with(|_, _| NO_ERROR)).unwrap(),
            None
        );
        assert!(
            gateway_from_query(get_adapters_addresses_with(|_, _| 5))
                .unwrap_err()
                .contains("GetAdaptersAddresses failed with error 5")
        );
    }

    #[test]
    fn adapter_query_retries_with_an_aligned_owned_buffer() {
        let mut calls = 0;
        let buffer = get_adapters_addresses_with(|buffer, size| {
            assert_eq!((buffer as usize) % align_of::<IP_ADAPTER_ADDRESSES_LH>(), 0);
            calls += 1;
            if calls == 1 {
                assert_eq!(*size, 15_000);
                *size = 30_001;
                ERROR_BUFFER_OVERFLOW
            } else {
                assert_eq!(*size, 30_001);
                // The native API writes into the allocation supplied for this call.
                unsafe { (*buffer).OperStatus = IfOperStatusUp };
                NO_ERROR
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert!(buffer.len() * size_of::<u64>() >= 30_001);
        assert_eq!(
            unsafe { (*buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()).OperStatus },
            IfOperStatusUp
        );
    }

    #[test]
    fn adapter_query_rejects_invalid_sizes_and_bounds_retries() {
        let mut calls = 0;
        let error = get_adapters_addresses_with(|_, size| {
            calls += 1;
            *size += 15_000;
            ERROR_BUFFER_OVERFLOW
        })
        .unwrap_err();
        assert_eq!(calls, 3);
        assert!(error.message().contains("error 111 after 3 attempts"));

        for size in [0, 1, 15_001] {
            let error = get_adapters_addresses_with(|_, reported_size| {
                *reported_size = size;
                NO_ERROR
            })
            .unwrap_err();
            assert!(error.message().contains("invalid result size"));
        }
        let error = get_adapters_addresses_with(|_, _| ERROR_BUFFER_OVERFLOW).unwrap_err();
        assert!(error.message().contains("without increasing buffer size"));
    }

    #[test]
    fn formats_lease_countdown() {
        assert_eq!(format_remaining(0), "expired");
        assert_eq!(format_remaining(1_000), "1s");
        assert_eq!(format_remaining(61_000), "1m 1s");
        assert_eq!(format_remaining(3_661_000), "1h 1m 1s");
        assert_eq!(format_remaining(90_061_000), "1d 1h 1m 1s");
    }
}
