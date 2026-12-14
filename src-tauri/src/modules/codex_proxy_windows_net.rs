//! Windows FlClash/TUN coexistence diagnostics, active physical NIC detection,
//! Fake-IP classification (`198.18.0.0/15`), and socket interface binding
//! (`IP_UNICAST_IF` / `IPV6_UNICAST_IF`), with clean cross-platform fallbacks.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(5);

const IF_TYPE_ETHERNET_CSMACD_VAL: u32 = 6;
const IF_TYPE_SOFTWARE_LOOPBACK_VAL: u32 = 24;
const IF_TYPE_PROP_VIRTUAL_VAL: u32 = 53;
const IF_TYPE_FASTETHER_VAL: u32 = 62;
const IF_TYPE_FASTETHER_FX_VAL: u32 = 69;
const IF_TYPE_IEEE80211_VAL: u32 = 71;
const IF_TYPE_GIGABITETHERNET_VAL: u32 = 117;
const IF_TYPE_TUNNEL_VAL: u32 = 131;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalNicInfo {
    pub name: String,
    pub description: String,
    pub if_index: u32,
    pub gateway: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunDiagnostics {
    pub tun_detected: bool,
    pub tun_adapters: Vec<String>,
    pub active_physical_nic: Option<PhysicalNicInfo>,
    pub system_proxy: Option<String>,
    pub configured_mode: String,
    pub effective_mode: String,
    pub flclash_bypass_rules: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct NetworkProbeSnapshot {
    tun_detected: bool,
    tun_adapters: Vec<String>,
    active_physical_nic: Option<PhysicalNicInfo>,
    system_proxy: Option<String>,
}

#[derive(Debug, Clone)]
struct AdapterRecord {
    friendly_name: String,
    description: String,
    if_index: u32,
    if_type: u32,
    oper_status_up: bool,
    ipv4_metric: u32,
    ipv4_gateways: Vec<Ipv4Addr>,
}

#[derive(Debug, Clone, Copy)]
struct Ipv4RouteRecord {
    if_index: u32,
    destination: Ipv4Addr,
    prefix_length: u8,
    next_hop: Ipv4Addr,
    metric: u32,
}

static PROBE_CACHE: LazyLock<Mutex<Option<(Instant, NetworkProbeSnapshot)>>> =
    LazyLock::new(|| Mutex::new(None));

/// Clear the 5-second in-memory Windows network probe cache.
pub fn invalidate_cache() {
    let mut cache = PROBE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = None;
}

/// Returns true when `ip` falls inside the RFC 2544 / Clash Fake-IP range `198.18.0.0/15`
/// (including IPv4-mapped IPv6 `::ffff:198.18.0.0/111`).
pub fn is_fake_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_fake_ipv4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(is_fake_ipv4),
    }
}

fn is_fake_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 198 && (b == 18 || b == 19)
}

/// Ready-to-copy Mihomo / FlClash process bypass rules.
pub fn default_flclash_bypass_rules() -> Vec<String> {
    vec![
        "PROCESS-NAME,cockpit-tools.exe,DIRECT".to_string(),
        "PROCESS-NAME,antigravity-cockpit-tools.exe,DIRECT".to_string(),
        "PROCESS-NAME,mihomo.exe,DIRECT".to_string(),
    ]
}

fn normalize_configured_mode(mode: &str) -> &'static str {
    match mode.trim() {
        "physical_nic" => "physical_nic",
        "follow_system" => "follow_system",
        _ => "auto",
    }
}

fn probe_snapshot(force_refresh: bool) -> NetworkProbeSnapshot {
    if !force_refresh {
        let cache = PROBE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((captured_at, snapshot)) = cache.as_ref() {
            if captured_at.elapsed() < CACHE_TTL {
                return snapshot.clone();
            }
        }
    }

    let snapshot = probe_platform_network_state();
    let mut cache = PROBE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = Some((Instant::now(), snapshot.clone()));
    snapshot
}

/// Detect active TUN/VPN adapters, the active physical Ethernet/Wi-Fi NIC,
/// Windows WinINet system proxy, and effective TUN bypass mode (5s cache).
pub fn detect_tun_diagnostics(configured_mode: &str, force_refresh: bool) -> TunDiagnostics {
    let snapshot = probe_snapshot(force_refresh);
    build_tun_diagnostics(&snapshot, configured_mode)
}

fn build_tun_diagnostics(snapshot: &NetworkProbeSnapshot, configured_mode: &str) -> TunDiagnostics {
    let normalized = normalize_configured_mode(configured_mode);
    let effective_mode = match normalized {
        "follow_system" => "follow_system",
        "physical_nic" => {
            if snapshot.active_physical_nic.is_some() {
                "physical_nic"
            } else {
                "follow_system"
            }
        }
        _ => {
            if snapshot.tun_detected && snapshot.active_physical_nic.is_some() {
                "physical_nic"
            } else {
                "follow_system"
            }
        }
    };

    TunDiagnostics {
        tun_detected: snapshot.tun_detected,
        tun_adapters: snapshot.tun_adapters.clone(),
        active_physical_nic: snapshot.active_physical_nic.clone(),
        system_proxy: snapshot.system_proxy.clone(),
        configured_mode: normalized.to_string(),
        effective_mode: effective_mode.to_string(),
        flclash_bypass_rules: default_flclash_bypass_rules(),
    }
}

/// Return the best active physical Ethernet/Wi-Fi adapter holding a real non-TUN `0.0.0.0/0`
/// default route with the lowest combined metric.
pub fn active_physical_nic(force_refresh: bool) -> Option<PhysicalNicInfo> {
    probe_snapshot(force_refresh).active_physical_nic
}

/// Return true if any TUN/VPN adapter holds a default route or is UP with a known TUN descriptor.
pub fn is_tun_active(force_refresh: bool) -> bool {
    probe_snapshot(force_refresh).tun_detected
}

/// Bind an outbound socket directly to a specific interface index so traffic bypasses
/// Windows TUN default routes.
///
/// - Windows IPv4: `IP_UNICAST_IF` with `if_index` in network byte order (`htonl(if_index)`).
/// - Windows IPv6: `IPV6_UNICAST_IF` with `if_index` in host byte order (`if_index`).
/// - Non-Windows: clean no-op (`Ok(())`).
pub fn bind_socket_to_interface(
    socket: &socket2::Socket,
    if_index: u32,
    ipv6: bool,
) -> std::io::Result<()> {
    if if_index == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "interface index must be non-zero",
        ));
    }
    bind_socket_to_interface_platform(socket, if_index, ipv6)
}

#[cfg(target_os = "windows")]
fn bind_socket_to_interface_platform(
    socket: &socket2::Socket,
    if_index: u32,
    ipv6: bool,
) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        setsockopt, WSAGetLastError, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, IP_UNICAST_IF,
        SOCKET,
    };

    let raw = SOCKET(socket.as_raw_socket() as usize);
    let (level, optname, value_bytes) = if ipv6 {
        // MSDN: IPV6_UNICAST_IF expects the interface index in host byte order.
        (IPPROTO_IPV6.0, IPV6_UNICAST_IF, if_index.to_ne_bytes())
    } else {
        // MSDN: IP_UNICAST_IF expects the interface index in network byte order (htonl).
        (IPPROTO_IP.0, IP_UNICAST_IF, if_index.to_be_bytes())
    };
    let rc = unsafe { setsockopt(raw, level, optname, Some(value_bytes.as_slice())) };
    if rc != 0 {
        let code = unsafe { WSAGetLastError().0 };
        return Err(std::io::Error::from_raw_os_error(code));
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn bind_socket_to_interface_platform(
    _socket: &socket2::Socket,
    _if_index: u32,
    _ipv6: bool,
) -> std::io::Result<()> {
    Ok(())
}

fn contains_token(haystack_lower: &str, targets: &[&str]) -> bool {
    haystack_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            if token.is_empty() {
                return false;
            }
            if targets.contains(&token) {
                return true;
            }
            // Match tun0, tun1, etc.
            if let Some(rest) = token.strip_prefix("tun") {
                return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
            }
            false
        })
}

fn is_windows_transition_tunnel(lower_name: &str, lower_desc: &str) -> bool {
    const BUILTIN_TRANSITION: &[&str] = &["teredo", "isatap", "6to4", "ip-https", "pseudo-interface"];
    BUILTIN_TRANSITION
        .iter()
        .any(|kw| lower_name.contains(kw) || lower_desc.contains(kw))
}

/// Strong TUN/VPN client signatures that indicate an active TUN interface whenever UP.
fn has_strong_tun_descriptor(name: &str, description: &str) -> bool {
    let lower_name = name.to_ascii_lowercase();
    let lower_desc = description.to_ascii_lowercase();
    if is_windows_transition_tunnel(&lower_name, &lower_desc) {
        return false;
    }

    const STRONG_SUBSTRINGS: &[&str] = &[
        "flclash",
        "mihomo",
        "clash",
        "wintun",
        "sing-box",
        "singbox",
        "wireguard",
        "nordlynx",
        "tailscale",
        "zerotier",
        "utun",
        "tun2socks",
        "hiddify",
    ];
    if STRONG_SUBSTRINGS
        .iter()
        .any(|kw| lower_name.contains(kw) || lower_desc.contains(kw))
    {
        return true;
    }

    contains_token(&lower_name, &["meta", "tun"]) || contains_token(&lower_desc, &["meta", "tun"])
}

/// Broader TUN/VPN adapter classifier (includes TAP / OpenVPN / generic Tunnel VPN adapters).
fn is_tun_vpn_adapter(name: &str, description: &str, if_type: u32) -> bool {
    let lower_name = name.to_ascii_lowercase();
    let lower_desc = description.to_ascii_lowercase();
    if is_windows_transition_tunnel(&lower_name, &lower_desc) {
        return false;
    }
    if has_strong_tun_descriptor(name, description) {
        return true;
    }
    const VPN_SUBSTRINGS: &[&str] = &["tunnel", "openvpn", "tap-windows", "tap-win"];
    if VPN_SUBSTRINGS
        .iter()
        .any(|kw| lower_name.contains(kw) || lower_desc.contains(kw))
    {
        return true;
    }
    if contains_token(&lower_name, &["tap"]) || contains_token(&lower_desc, &["tap"]) {
        return true;
    }
    if_type == IF_TYPE_TUNNEL_VAL
}

/// Adapters excluded from physical Ethernet/Wi-Fi NIC selection.
fn is_excluded_virtual_adapter(name: &str, description: &str, if_type: u32) -> bool {
    if is_tun_vpn_adapter(name, description, if_type) {
        return true;
    }
    if matches!(
        if_type,
        IF_TYPE_SOFTWARE_LOOPBACK_VAL | IF_TYPE_TUNNEL_VAL | IF_TYPE_PROP_VIRTUAL_VAL
    ) {
        return true;
    }
    let lower_name = name.to_ascii_lowercase();
    let lower_desc = description.to_ascii_lowercase();
    const VIRTUAL_SUBSTRINGS: &[&str] = &[
        "loopback",
        "vethernet",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vboxnet",
        "virtual",
        "wsl",
        "teredo",
        "isatap",
        "6to4",
        "ip-https",
        "bluetooth",
        "npcap",
        "km-test",
        "wan miniport",
        "wi-fi direct",
        "pseudo-interface",
    ];
    VIRTUAL_SUBSTRINGS
        .iter()
        .any(|kw| lower_name.contains(kw) || lower_desc.contains(kw))
}

fn is_physical_if_type(if_type: u32) -> bool {
    matches!(
        if_type,
        IF_TYPE_ETHERNET_CSMACD_VAL
            | IF_TYPE_IEEE80211_VAL
            | IF_TYPE_GIGABITETHERNET_VAL
            | IF_TYPE_FASTETHER_VAL
            | IF_TYPE_FASTETHER_FX_VAL
    )
}

fn is_default_ipv4_route(route: &Ipv4RouteRecord) -> bool {
    route.prefix_length == 0 && route.destination == Ipv4Addr::UNSPECIFIED
}

fn is_split_default_ipv4_route(route: &Ipv4RouteRecord) -> bool {
    route.prefix_length == 1
        && (route.destination == Ipv4Addr::new(0, 0, 0, 0)
            || route.destination == Ipv4Addr::new(128, 0, 0, 0))
}

fn select_network_state(
    adapters: &[AdapterRecord],
    routes: &[Ipv4RouteRecord],
    system_proxy: Option<String>,
) -> NetworkProbeSnapshot {
    let mut tun_route_ifs: HashSet<u32> = HashSet::new();
    let mut best_default_route_by_if: HashMap<u32, (u8, u32, Option<Ipv4Addr>)> = HashMap::new();

    for route in routes {
        if is_default_ipv4_route(route) {
            tun_route_ifs.insert(route.if_index);

            if is_fake_ipv4(route.next_hop) {
                continue;
            }
            let (tier, gateway) = if !route.next_hop.is_unspecified() {
                (0u8, Some(route.next_hop))
            } else {
                (1u8, None)
            };
            let entry = (tier, route.metric, gateway);
            best_default_route_by_if
                .entry(route.if_index)
                .and_modify(|current| {
                    if (entry.0, entry.1) < (current.0, current.1) {
                        *current = entry;
                    }
                })
                .or_insert(entry);
        } else if is_split_default_ipv4_route(route) {
            tun_route_ifs.insert(route.if_index);
        }
    }

    let mut tun_adapters = Vec::new();
    let mut seen_tun_names = HashSet::new();
    let mut best_physical: Option<((u8, u32, u32), PhysicalNicInfo)> = None;

    for adapter in adapters {
        if !adapter.oper_status_up || adapter.if_index == 0 {
            continue;
        }

        let display_name = if !adapter.friendly_name.trim().is_empty() {
            adapter.friendly_name.trim().to_string()
        } else {
            adapter.description.trim().to_string()
        };

        let strong_tun = has_strong_tun_descriptor(&adapter.friendly_name, &adapter.description);
        let vpn_with_default = is_tun_vpn_adapter(
            &adapter.friendly_name,
            &adapter.description,
            adapter.if_type,
        ) && tun_route_ifs.contains(&adapter.if_index);

        if strong_tun || vpn_with_default {
            if !display_name.is_empty() && seen_tun_names.insert(display_name.to_ascii_lowercase())
            {
                tun_adapters.push(display_name);
            }
            continue;
        }

        if is_excluded_virtual_adapter(
            &adapter.friendly_name,
            &adapter.description,
            adapter.if_type,
        ) {
            continue;
        }

        if !is_physical_if_type(adapter.if_type) {
            continue;
        }

        let Some(&(route_tier, route_metric, route_gateway)) =
            best_default_route_by_if.get(&adapter.if_index)
        else {
            continue;
        };

        let resolved_gateway = route_gateway.or_else(|| {
            adapter
                .ipv4_gateways
                .iter()
                .copied()
                .find(|gw| !gw.is_unspecified() && !is_fake_ipv4(*gw))
        });
        let effective_tier = if resolved_gateway.is_some() {
            0u8
        } else {
            route_tier.max(1)
        };
        let combined_metric = route_metric.saturating_add(adapter.ipv4_metric);
        let sort_key = (effective_tier, combined_metric, adapter.if_index);

        let info = PhysicalNicInfo {
            name: if !adapter.friendly_name.trim().is_empty() {
                adapter.friendly_name.trim().to_string()
            } else {
                adapter.description.trim().to_string()
            },
            description: adapter.description.trim().to_string(),
            if_index: adapter.if_index,
            gateway: resolved_gateway.map(|ip| ip.to_string()),
        };

        if best_physical
            .as_ref()
            .is_none_or(|(best_key, _)| sort_key < *best_key)
        {
            best_physical = Some((sort_key, info));
        }
    }

    NetworkProbeSnapshot {
        tun_detected: !tun_adapters.is_empty(),
        tun_adapters,
        active_physical_nic: best_physical.map(|(_, info)| info),
        system_proxy,
    }
}

#[cfg(target_os = "windows")]
fn probe_platform_network_state() -> NetworkProbeSnapshot {
    let adapters = collect_windows_adapters();
    let routes = collect_windows_ipv4_routes();
    let system_proxy = read_windows_system_proxy();
    select_network_state(&adapters, &routes, system_proxy)
}

#[cfg(not(target_os = "windows"))]
fn probe_platform_network_state() -> NetworkProbeSnapshot {
    NetworkProbeSnapshot::default()
}

#[cfg(target_os = "windows")]
unsafe fn pwstr_to_string(ptr: windows::core::PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    ptr.to_string().unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn collect_windows_adapters() -> Vec<AdapterRecord> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
        IP_ADAPTER_GATEWAY_ADDRESS_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};

    const MAX_BUF_BYTES: u32 = 16 * 1024 * 1024;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;

    let mut buf_bytes: u32 = 32 * 1024;
    let mut storage: Vec<u64> = Vec::new();

    for _ in 0..4 {
        let words = (buf_bytes as usize).div_ceil(std::mem::size_of::<u64>());
        storage.resize(words, 0u64);
        let ptr = storage.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let rc = unsafe { GetAdaptersAddresses(u32::from(AF_UNSPEC.0), flags, None, Some(ptr), &mut buf_bytes) };
        if rc == NO_ERROR.0 {
            let mut results = Vec::new();
            let mut current = ptr as *const IP_ADAPTER_ADDRESSES_LH;
            while !current.is_null() {
                unsafe {
                    let adapter = &*current;
                    let if_index = adapter.Anonymous1.Anonymous.IfIndex;
                    let friendly_name = pwstr_to_string(adapter.FriendlyName);
                    let description = pwstr_to_string(adapter.Description);

                    let mut ipv4_gateways = Vec::new();
                    let mut gw = adapter.FirstGatewayAddress as *const IP_ADAPTER_GATEWAY_ADDRESS_LH;
                    while !gw.is_null() {
                        let gw_ref = &*gw;
                        let sa = gw_ref.Address.lpSockaddr;
                        if !sa.is_null() && (*sa).sa_family == AF_INET {
                            let sa_in = &*(sa as *const SOCKADDR_IN);
                            let ip = Ipv4Addr::from(sa_in.sin_addr.S_un.S_addr.to_ne_bytes());
                            if !ip.is_unspecified() {
                                ipv4_gateways.push(ip);
                            }
                        }
                        gw = gw_ref.Next as *const IP_ADAPTER_GATEWAY_ADDRESS_LH;
                    }

                    results.push(AdapterRecord {
                        friendly_name,
                        description,
                        if_index,
                        if_type: adapter.IfType,
                        oper_status_up: adapter.OperStatus == IfOperStatusUp,
                        ipv4_metric: adapter.Ipv4Metric,
                        ipv4_gateways,
                    });
                    current = adapter.Next as *const IP_ADAPTER_ADDRESSES_LH;
                }
            }
            return results;
        }
        if rc != ERROR_BUFFER_OVERFLOW.0 || buf_bytes == 0 || buf_bytes > MAX_BUF_BYTES {
            break;
        }
    }
    Vec::new()
}

#[cfg(target_os = "windows")]
fn collect_windows_ipv4_routes() -> Vec<Ipv4RouteRecord> {
    use core::ffi::c_void;
    use windows::Win32::Foundation::NO_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpForwardTable2, MIB_IPFORWARD_TABLE2,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    struct MibTableGuard(*mut MIB_IPFORWARD_TABLE2);
    impl Drop for MibTableGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    FreeMibTable(self.0 as *const c_void);
                }
            }
        }
    }

    let mut table_ptr: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let status = unsafe { GetIpForwardTable2(AF_INET, &mut table_ptr) };
    if status != NO_ERROR || table_ptr.is_null() {
        return Vec::new();
    }
    let _guard = MibTableGuard(table_ptr);

    let rows = unsafe {
        let count = (*table_ptr).NumEntries as usize;
        std::slice::from_raw_parts((*table_ptr).Table.as_ptr(), count)
    };

    let mut routes = Vec::with_capacity(rows.len());
    for row in rows {
        unsafe {
            if row.DestinationPrefix.Prefix.si_family != AF_INET {
                continue;
            }
            let dest_addr =
                Ipv4Addr::from(row.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes());
            let next_hop = if row.NextHop.si_family == AF_INET {
                Ipv4Addr::from(row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes())
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            routes.push(Ipv4RouteRecord {
                if_index: row.InterfaceIndex,
                destination: dest_addr,
                prefix_length: row.DestinationPrefix.PrefixLength,
                next_hop,
                metric: row.Metric,
            });
        }
    }
    routes
}

#[cfg(target_os = "windows")]
fn read_windows_system_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let settings = hkcu
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
        .ok()?;
    let enabled: u32 = settings.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let raw: String = settings.get_value("ProxyServer").ok()?;
    sanitize_system_proxy_display(&raw)
}

fn sanitize_system_proxy_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip any embedded user:pass@ credentials before exposing diagnostics.
    let parts: Vec<String> = trimmed
        .split(';')
        .filter_map(|segment| {
            let segment = segment.trim();
            if segment.is_empty() {
                return None;
            }
            if let Some((scheme, rest)) = segment.split_once('=') {
                Some(format!("{scheme}={}", strip_credentials(rest)))
            } else {
                Some(strip_credentials(segment))
            }
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

fn strip_credentials(value: &str) -> String {
    let trimmed = value.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        if let Some((_, host_part)) = rest.rsplit_once('@') {
            return format!("{scheme}://{host_part}");
        }
        return trimmed.to_string();
    }
    if let Some((_, host_part)) = trimmed.rsplit_once('@') {
        return host_part.to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(
        name: &str,
        desc: &str,
        if_index: u32,
        if_type: u32,
        up: bool,
        metric: u32,
        gateways: &[Ipv4Addr],
    ) -> AdapterRecord {
        AdapterRecord {
            friendly_name: name.to_string(),
            description: desc.to_string(),
            if_index,
            if_type,
            oper_status_up: up,
            ipv4_metric: metric,
            ipv4_gateways: gateways.to_vec(),
        }
    }

    fn default_route(if_index: u32, next_hop: Ipv4Addr, metric: u32) -> Ipv4RouteRecord {
        Ipv4RouteRecord {
            if_index,
            destination: Ipv4Addr::UNSPECIFIED,
            prefix_length: 0,
            next_hop,
            metric,
        }
    }

    #[test]
    fn fake_ip_detection_matches_rfc2544_clash_range() {
        assert!(is_fake_ip(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));
        assert!(is_fake_ip(IpAddr::V4(Ipv4Addr::new(198, 18, 42, 7))));
        assert!(is_fake_ip(IpAddr::V4(Ipv4Addr::new(198, 19, 255, 254))));
        assert!(!is_fake_ip(IpAddr::V4(Ipv4Addr::new(198, 17, 255, 255))));
        assert!(!is_fake_ip(IpAddr::V4(Ipv4Addr::new(198, 20, 0, 1))));
        assert!(!is_fake_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_fake_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));

        // IPv4-mapped IPv6 address inside 198.18.0.0/15
        let mapped: IpAddr = "::ffff:198.18.0.10".parse().unwrap();
        assert!(is_fake_ip(mapped));
        let public_v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert!(!is_fake_ip(public_v6));
    }

    #[test]
    fn selects_lowest_metric_physical_nic_and_detects_flclash_tun() {
        let adapters = vec![
            adapter(
                "FlClash",
                "Wintun Userspace Tunnel",
                21,
                IF_TYPE_PROP_VIRTUAL_VAL,
                true,
                0,
                &[],
            ),
            adapter(
                "vEthernet (WSL)",
                "Hyper-V Virtual Ethernet Adapter",
                14,
                IF_TYPE_ETHERNET_CSMACD_VAL,
                true,
                5,
                &[Ipv4Addr::new(172, 24, 0, 1)],
            ),
            adapter(
                "WLAN",
                "Intel(R) Wi-Fi 6E AX211",
                12,
                IF_TYPE_IEEE80211_VAL,
                true,
                35,
                &[Ipv4Addr::new(192, 168, 1, 1)],
            ),
            adapter(
                "Ethernet",
                "Realtek PCIe GbE Family Controller",
                8,
                IF_TYPE_ETHERNET_CSMACD_VAL,
                true,
                15,
                &[Ipv4Addr::new(10, 0, 0, 1)],
            ),
            adapter(
                "Loopback Pseudo-Interface 1",
                "Software Loopback Interface 1",
                1,
                IF_TYPE_SOFTWARE_LOOPBACK_VAL,
                true,
                0,
                &[],
            ),
        ];
        let routes = vec![
            default_route(21, Ipv4Addr::UNSPECIFIED, 0),
            default_route(14, Ipv4Addr::new(172, 24, 0, 1), 0),
            default_route(12, Ipv4Addr::new(192, 168, 1, 1), 10),
            default_route(8, Ipv4Addr::new(10, 0, 0, 1), 5),
        ];

        let state = select_network_state(&adapters, &routes, Some("127.0.0.1:7890".into()));
        assert!(state.tun_detected);
        assert_eq!(state.tun_adapters, vec!["FlClash".to_string()]);
        assert_eq!(
            state.active_physical_nic,
            Some(PhysicalNicInfo {
                name: "Ethernet".to_string(),
                description: "Realtek PCIe GbE Family Controller".to_string(),
                if_index: 8,
                gateway: Some("10.0.0.1".to_string()),
            })
        );
        assert_eq!(state.system_proxy.as_deref(), Some("127.0.0.1:7890"));

        let auto_diag = build_tun_diagnostics(&state, "auto");
        assert_eq!(auto_diag.configured_mode, "auto");
        assert_eq!(auto_diag.effective_mode, "physical_nic");
        assert!(auto_diag
            .flclash_bypass_rules
            .iter()
            .any(|rule| rule == "PROCESS-NAME,mihomo.exe,DIRECT"));

        let follow_diag = build_tun_diagnostics(&state, "follow_system");
        assert_eq!(follow_diag.configured_mode, "follow_system");
        assert_eq!(follow_diag.effective_mode, "follow_system");
    }

    #[test]
    fn down_tun_and_virtual_adapters_do_not_trigger_tun_detected() {
        let adapters = vec![
            adapter(
                "FlClash",
                "Wintun Userspace Tunnel",
                21,
                IF_TYPE_PROP_VIRTUAL_VAL,
                false,
                0,
                &[],
            ),
            adapter(
                "VMware Network Adapter VMnet8",
                "VMware Virtual Ethernet Adapter for VMnet8",
                16,
                IF_TYPE_ETHERNET_CSMACD_VAL,
                true,
                10,
                &[Ipv4Addr::new(192, 168, 137, 1)],
            ),
            adapter(
                "Teredo Tunneling Pseudo-Interface",
                "Microsoft Teredo Tunneling Adapter",
                19,
                IF_TYPE_TUNNEL_VAL,
                true,
                0,
                &[],
            ),
            adapter(
                "WLAN",
                "Intel(R) Wi-Fi 6E AX211",
                12,
                IF_TYPE_IEEE80211_VAL,
                true,
                25,
                &[Ipv4Addr::new(192, 168, 50, 1)],
            ),
        ];
        let routes = vec![
            default_route(16, Ipv4Addr::new(192, 168, 137, 1), 0),
            default_route(12, Ipv4Addr::new(192, 168, 50, 1), 0),
        ];

        let state = select_network_state(&adapters, &routes, None);
        assert!(!state.tun_detected);
        assert!(state.tun_adapters.is_empty());
        assert_eq!(
            state.active_physical_nic.as_ref().map(|nic| nic.name.as_str()),
            Some("WLAN")
        );

        // In "auto" mode without TUN, effective mode stays "follow_system".
        assert_eq!(
            build_tun_diagnostics(&state, "auto").effective_mode,
            "follow_system"
        );
        // In explicit "physical_nic" mode, effective mode is "physical_nic".
        assert_eq!(
            build_tun_diagnostics(&state, "physical_nic").effective_mode,
            "physical_nic"
        );
    }

    #[test]
    fn split_default_route_vpn_and_fake_ip_gateway_filtering() {
        let adapters = vec![
            adapter(
                "Corporate VPN",
                "TAP-Windows Adapter V9",
                30,
                IF_TYPE_ETHERNET_CSMACD_VAL,
                true,
                5,
                &[],
            ),
            adapter(
                "Ethernet",
                "Intel Ethernet Connection",
                5,
                IF_TYPE_ETHERNET_CSMACD_VAL,
                true,
                20,
                &[Ipv4Addr::new(192, 168, 0, 1)],
            ),
        ];
        let routes = vec![
            Ipv4RouteRecord {
                if_index: 30,
                destination: Ipv4Addr::new(0, 0, 0, 0),
                prefix_length: 1,
                next_hop: Ipv4Addr::new(10, 8, 0, 1),
                metric: 0,
            },
            Ipv4RouteRecord {
                if_index: 30,
                destination: Ipv4Addr::new(128, 0, 0, 0),
                prefix_length: 1,
                next_hop: Ipv4Addr::new(10, 8, 0, 1),
                metric: 0,
            },
            // Fake-IP route must be ignored for physical NIC selection.
            default_route(5, Ipv4Addr::new(198, 18, 0, 1), 0),
            default_route(5, Ipv4Addr::new(192, 168, 0, 1), 10),
        ];

        let state = select_network_state(&adapters, &routes, None);
        assert!(state.tun_detected);
        assert_eq!(state.tun_adapters, vec!["Corporate VPN".to_string()]);
        assert_eq!(
            state.active_physical_nic.as_ref().and_then(|nic| nic.gateway.as_deref()),
            Some("192.168.0.1")
        );
    }

    #[test]
    fn sanitize_system_proxy_strips_credentials() {
        assert_eq!(
            sanitize_system_proxy_display("127.0.0.1:7890"),
            Some("127.0.0.1:7890".to_string())
        );
        assert_eq!(
            sanitize_system_proxy_display("http=user:secret@127.0.0.1:7890;https=http://u:p@127.0.0.1:7891"),
            Some("http=127.0.0.1:7890;https=http://127.0.0.1:7891".to_string())
        );
        assert_eq!(sanitize_system_proxy_display("   "), None);
    }

    #[test]
    fn bind_socket_rejects_zero_if_index() {
        let sock = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();
        let err = bind_socket_to_interface(&sock, 0, false).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn live_windows_probe_and_socket_bind_smoke() {
        invalidate_cache();
        let diag = detect_tun_diagnostics("auto", true);
        assert_eq!(diag.configured_mode, "auto");
        assert!(!diag.flclash_bypass_rules.is_empty());
        if let Some(nic) = diag.active_physical_nic {
            assert!(nic.if_index > 0);
            assert!(!nic.name.is_empty());
            let sock = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::STREAM,
                Some(socket2::Protocol::TCP),
            )
            .unwrap();
            bind_socket_to_interface(&sock, nic.if_index, false)
                .expect("IP_UNICAST_IF bind on detected physical NIC should succeed");
        }
    }
}
