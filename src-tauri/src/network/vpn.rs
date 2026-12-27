//! Read-only Windows VPN, virtual route and proxy evidence.
//! Names and routes identify candidates. Only RAS confirms a connected VPN.

use super::{
    adapters, NetworkAdapter, ProxyInfo, ProxyProviderInfo, ProxySourceInfo, VpnAdapterInfo,
    VpnConnectionInfo, VpnReport,
};
use crate::ports;
use reqwest::Url;
use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FILETIME, STILL_ACTIVE,
};
use windows::Win32::NetworkManagement::{
    IpHelper::{
        FreeMibTable, GetIfTable2, GetIpForwardTable2, IF_TYPE_TUNNEL, MIB_IF_ROW2, MIB_IF_TABLE2,
        MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
    },
    Ndis::IfOperStatusUp,
    Rras::{
        RASCS_Connected, RASET_Vpn, RasEnumConnectionsW, RasGetConnectStatusW,
        RasGetEntryPropertiesW, ERROR_BUFFER_TOO_SMALL, RASCONNSTATUSW, RASCONNW, RASENTRYW,
    },
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::{
    Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    },
    SystemInformation::GetSystemTimeAsFileTime,
    Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    },
};

pub(super) fn local_addresses(adapters: &[NetworkAdapter]) -> HashSet<IpAddr> {
    adapters
        .iter()
        .filter(|a| a.oper_status == "up")
        .flat_map(|a| a.ipv4_addresses.iter().chain(&a.ipv6_addresses))
        .filter_map(|a| a.split('%').next()?.parse().ok())
        .collect()
}

pub(super) fn detect(local: Option<HashSet<IpAddr>>) -> (VpnReport, Option<String>) {
    let mut issues = Vec::new();
    let mut report = VpnReport::default();
    match ras_connections() {
        Ok(connections) => {
            for connection in connections {
                match connected_vpn(&connection) {
                    Ok(Some(vpn)) => report.connections.push(vpn),
                    Ok(None) => {}
                    Err(error) => issues.push(error),
                }
            }
        }
        Err(error) => issues.push(error),
    }
    let routes = default_routes().unwrap_or_else(|error| {
        issues.push(error);
        HashSet::new()
    });
    match active_tunnels(&routes) {
        Ok(list) => report.adapters = list,
        Err(error) => issues.push(error),
    }
    report.proxy = proxy_settings(local, &mut issues);
    report.tunnel_active = !report.connections.is_empty();
    report.active = report.tunnel_active || report.proxy.active;
    issues.sort_unstable();
    issues.dedup();
    (report, (!issues.is_empty()).then(|| issues.join(" | ")))
}

fn wide(value: &[u16]) -> String {
    let len = value
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..len])
}

fn ras_connections() -> Result<Vec<RASCONNW>, String> {
    let size = size_of::<RASCONNW>() as u32;
    let mut rows = vec![RASCONNW::default(); 4];
    for _ in 0..4 {
        rows[0].dwSize = size;
        let mut bytes = rows.len() as u32 * size;
        let mut count = 0;
        let result =
            unsafe { RasEnumConnectionsW(Some(rows.as_mut_ptr()), &mut bytes, &mut count) };
        match result {
            0 if count as usize <= rows.len() => {
                rows.truncate(count as usize);
                return Ok(rows);
            }
            ERROR_BUFFER_TOO_SMALL if bytes > 0 && bytes <= 16 * 1024 * 1024 => {
                rows.resize(bytes.div_ceil(size) as usize, RASCONNW::default());
            }
            code => return Err(format!("RasEnumConnectionsW: {code}")),
        }
    }
    Err("RAS connection list changed during enumeration".into())
}

fn is_connected_vpn(kind: &str, state: &RASCONNSTATUSW) -> bool {
    kind.eq_ignore_ascii_case("vpn") && state.rasconnstate == RASCS_Connected && state.dwError == 0
}

fn connected_vpn(row: &RASCONNW) -> Result<Option<VpnConnectionInfo>, String> {
    let mut state = RASCONNSTATUSW {
        dwSize: size_of::<RASCONNSTATUSW>() as u32,
        ..Default::default()
    };
    let result = unsafe { RasGetConnectStatusW(row.hrasconn, &mut state) };
    if result != 0 {
        return Err(format!("RasGetConnectStatusW: {result}"));
    }
    let kind = wide(&state.szDeviceType);
    let kind = if kind.is_empty() {
        wide(&row.szDeviceType)
    } else {
        kind
    };
    if !is_connected_vpn(&kind, &state) {
        return Ok(None);
    }
    let server = configured_server(row).unwrap_or_else(|| wide(&state.szPhoneNumber));
    Ok(Some(VpnConnectionInfo {
        name: wide(&row.szEntryName),
        server: (!server.is_empty()).then_some(server),
        status: "Connected".into(),
    }))
}

// Use this connection's own phone book (including all-user profiles). It can
// contain alternate targets after RASENTRYW, so size the output in bytes.
fn configured_server(row: &RASCONNW) -> Option<String> {
    let book = row.szPhonebook;
    let name = row.szEntryName;
    if !book.contains(&0) || !name.contains(&0) || name[0] == 0 {
        return None;
    }
    let path = if book[0] == 0 {
        PCWSTR::null()
    } else {
        PCWSTR(book.as_ptr())
    };
    let size = size_of::<RASENTRYW>() as u32;
    let mut data = vec![RASENTRYW::default()];
    for _ in 0..2 {
        data[0].dwSize = size;
        let mut bytes = data.len() as u32 * size;
        let result = unsafe {
            RasGetEntryPropertiesW(
                path,
                PCWSTR(name.as_ptr()),
                Some(data.as_mut_ptr()),
                &mut bytes,
                None,
                None,
            )
        };
        match result {
            0 if data[0].dwType == RASET_Vpn => {
                let target = wide(&data[0].szLocalPhoneNumber);
                return (!target.is_empty()).then_some(target);
            }
            ERROR_BUFFER_TOO_SMALL if bytes > 0 && bytes <= 1024 * 1024 => {
                data.resize(bytes.div_ceil(size) as usize, RASENTRYW::default());
            }
            _ => break,
        }
    }
    None
}

struct MibTable(*mut std::ffi::c_void);
impl Drop for MibTable {
    fn drop(&mut self) {
        unsafe { FreeMibTable(self.0) };
    }
}

// An interface index may be reused between the route and adapter reads.
// Retain the LUID as independent evidence of interface identity.
type DefaultRoutes = HashSet<(u32, u64)>;

fn has_default_route(routes: &DefaultRoutes, index: u32, luid: u64) -> bool {
    index != 0 && luid != 0 && routes.contains(&(index, luid))
}

fn default_routes() -> Result<DefaultRoutes, String> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let result = unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) };
    if result.0 != 0 || table.is_null() {
        return Err(format!("GetIpForwardTable2: {}", result.0));
    }
    let _allocated = MibTable(table.cast());
    // IP Helper allocates a flexible array of NumEntries rows. Address the
    // payload through the raw table pointer so the declared [T; 1] isn't sliced.
    let routes = unsafe {
        std::slice::from_raw_parts(
            (&raw const (*table).Table).cast::<MIB_IPFORWARD_ROW2>(),
            (*table).NumEntries as usize,
        )
    };
    Ok(routes
        .iter()
        .filter(|route| {
            route.DestinationPrefix.PrefixLength == 0 && route.ValidLifetime != 0 && !route.Loopback
        })
        .map(|route| (route.InterfaceIndex, unsafe { route.InterfaceLuid.Value }))
        .collect())
}

const TUNNELS: &[&str] = &[
    "vpn",
    "tap-windows",
    "wireguard",
    "wintun",
    "openvpn",
    "zerotier",
    "tailscale",
    "nordlynx",
    "cisco",
    "anyconnect",
    "pangp",
    "globalprotect",
    "juniper",
    "pulse secure",
    "fortinet",
    "cloudflare",
    "warp",
    "clash",
    "mihomo",
    "sing-box",
    "v2ray",
    "xray",
    "outline",
    "hiddify",
    "neko",
    "sstp",
    "ikev2",
    "l2tp",
    "pptp",
];
const PLATFORMS: &[&str] = &[
    "hyper-v",
    "vmware",
    "virtualbox",
    "wsl",
    "docker",
    "vethernet",
    "loopback",
    "npcap",
];
const KNOWN_PROXIES: &[&str] = &[
    "clash",
    "mihomo",
    "v2ray",
    "xray",
    "sing-box",
    "nekoray",
    "hiddify",
    "shadowsocks",
    "outline",
    "warp",
    "proxifier",
    "surge",
    "trojan",
    "naiveproxy",
];

fn tunnel_evidence(text: &str, hardware: bool, default_route: bool) -> Option<&'static str> {
    // A hardware NIC can have a vendor or user-chosen VPN name. A virtual
    // switch can similarly inherit the name of an attached VPN adapter.
    if hardware || PLATFORMS.iter().any(|&pattern| text.contains(pattern)) {
        return None;
    }
    let tun = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            word == "tunnel"
                || word
                    .strip_prefix("tun")
                    .is_some_and(|rest| rest.bytes().all(|c| c.is_ascii_digit()))
        });
    if tun || TUNNELS.iter().any(|&pattern| text.contains(pattern)) {
        Some("tunnel_name")
    } else if default_route {
        Some("default_virtual_route")
    } else {
        None
    }
}

fn active_tunnels(routes: &DefaultRoutes) -> Result<Vec<VpnAdapterInfo>, String> {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let result = unsafe { GetIfTable2(&mut table) };
    if result.0 != 0 || table.is_null() {
        return Err(format!("GetIfTable2: {}", result.0));
    }
    let _allocated = MibTable(table.cast());
    let rows = unsafe {
        std::slice::from_raw_parts(
            (&raw const (*table).Table).cast::<MIB_IF_ROW2>(),
            (*table).NumEntries as usize,
        )
    };
    Ok(rows
        .iter()
        .filter(|row| row.OperStatus == IfOperStatusUp)
        .filter_map(|row| {
            let name = wide(&row.Alias);
            let description = wide(&row.Description);
            let text = format!("{name} {description}").to_ascii_lowercase();
            // HardwareInterface is the first bit of MIB_IF_ROW2.InterfaceAndOperStatusFlags.
            let hardware =
                row.Type != IF_TYPE_TUNNEL && row.InterfaceAndOperStatusFlags._bitfield & 1 != 0;
            let routed = has_default_route(routes, row.InterfaceIndex, unsafe {
                row.InterfaceLuid.Value
            });
            let detection = tunnel_evidence(&text, hardware, routed)?;
            Some(VpnAdapterInfo {
                name,
                description,
                status: "Up".into(),
                detection: detection.into(),
            })
        })
        .collect())
}

const INTERNET_SETTINGS: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");

fn proxy_setting(name: PCWSTR, flag: bool) -> Result<Option<String>, String> {
    // Limit per-value allocation to 64 KiB. Oversize and access-denied values
    // are reported as unreadable, never interpreted as disabled.
    let mut buffer = vec![0u16; if flag { 2 } else { 32_768 }];
    let mut bytes = (buffer.len() * 2) as u32;
    let flags = if flag {
        RRF_RT_REG_DWORD
    } else {
        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ
    };
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            INTERNET_SETTINGS,
            name,
            flags,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if result == ERROR_FILE_NOT_FOUND || result == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    if result.0 != 0 || bytes % 2 != 0 || (flag && bytes != 4) {
        return Err(format!("RegGetValueW (proxy settings): {}", result.0));
    }
    if flag {
        return Ok(buffer
            .iter()
            .any(|&unit| unit != 0)
            .then(|| "enabled".into()));
    }
    Ok(Some(wide(&buffer[..bytes as usize / 2]).trim().to_string()).filter(|v| !v.is_empty()))
}

#[derive(Default)]
struct ProxyEvidence {
    info: ProxyInfo,
    endpoints: BTreeSet<SocketAddr>,
    modes: BTreeSet<&'static str>,
}

fn endpoint(part: &str) -> Option<(String, String, u16)> {
    let value = match part.split_once('=') {
        Some((prefix, rest))
            if matches!(
                prefix.trim().to_ascii_lowercase().as_str(),
                "http" | "https" | "ftp" | "socks" | "socks4" | "socks5"
            ) =>
        {
            rest.trim()
        }
        _ => part,
    };
    let url = if value.contains("://") {
        Url::parse(value)
    } else {
        Url::parse(&format!("http://{value}"))
    }
    .ok()?;
    let host = url.host_str()?;
    let port = match url.scheme() {
        "http" | "https" | "ftp" => url.port_or_known_default()?,
        "socks" | "socks4" | "socks4a" | "socks5" | "socks5h" => url.port().unwrap_or(1080),
        _ => return None,
    };
    if port == 0 {
        return None;
    }
    Some((
        format!("{}://{host}:{port}", url.scheme()),
        host.trim_matches(['[', ']']).to_string(),
        port,
    ))
}

impl ProxyEvidence {
    fn add(&mut self, kind: &'static str, value: &str, issues: &mut Vec<String>) {
        if value.trim().is_empty() {
            return;
        }
        if kind == "pac" {
            // The PAC host serves configuration. It is not a proxy listener.
            let Some(address) = Url::parse(value)
                .ok()
                .filter(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.port() != Some(0)
                })
                .map(|url| url.origin().ascii_serialization())
            else {
                issues.push("Invalid or unsupported PAC address".into());
                return;
            };
            self.modes.insert(kind);
            self.info.sources.push(ProxySourceInfo {
                kind: kind.into(),
                address,
            });
            return;
        }
        let mut parts = value
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .peekable();
        if parts.peek().is_none() {
            issues.push(format!("Invalid {kind} proxy address"));
        }
        for part in parts {
            let Some((address, host, port)) = endpoint(part) else {
                issues.push(format!("Invalid {kind} proxy address"));
                continue;
            };
            self.modes.insert(kind);
            if host.eq_ignore_ascii_case("localhost") {
                self.endpoints
                    .insert(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port));
                self.endpoints
                    .insert(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port));
            } else if let Ok(ip) = host.parse::<IpAddr>() {
                self.endpoints.insert(SocketAddr::new(ip, port));
            }
            self.info.sources.push(ProxySourceInfo {
                kind: kind.into(),
                address,
            });
        }
    }

    fn finish(mut self, local: Option<HashSet<IpAddr>>, issues: &mut Vec<String>) -> ProxyInfo {
        self.info.active = !self.modes.is_empty();
        self.info.mode = match self.modes.len() {
            0 => "none",
            1 => self.modes.first().copied().unwrap_or("none"),
            _ => "combined",
        }
        .into();
        self.info
            .sources
            .sort_by(|a, b| a.kind.cmp(&b.kind).then(a.address.cmp(&b.address)));
        self.info
            .sources
            .dedup_by(|a, b| a.kind == b.kind && a.address == b.address);
        if self.info.active {
            let mut local = local;
            if local.is_none() && self.endpoints.iter().any(|ep| !ep.ip().is_loopback()) {
                match adapters::snapshot() {
                    Ok(adapters) => local = Some(local_addresses(&adapters)),
                    Err(error) => issues.push(error),
                }
            }
            self.endpoints.retain(|ep| {
                ep.ip().is_loopback() || local.as_ref().is_some_and(|ips| ips.contains(&ep.ip()))
            });
            self.info.providers = providers(&self.endpoints, issues);
        }
        self.info
    }
}

fn proxy_settings(local: Option<HashSet<IpAddr>>, issues: &mut Vec<String>) -> ProxyInfo {
    let mut proxy = ProxyEvidence::default();
    match proxy_setting(w!("ProxyEnable"), true) {
        Ok(Some(_)) => match proxy_setting(w!("ProxyServer"), false) {
            Ok(Some(value)) => proxy.add("manual", &value, issues),
            Ok(None) => issues.push("Proxy enabled without a server".into()),
            Err(error) => issues.push(error),
        },
        Ok(None) => {}
        Err(error) => issues.push(error),
    }
    match proxy_setting(w!("AutoConfigURL"), false) {
        Ok(Some(value)) => proxy.add("pac", &value, issues),
        Ok(None) => {}
        Err(error) => issues.push(error),
    }
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
        match std::env::var(key) {
            Ok(value) => proxy.add("environment", &value, issues),
            Err(std::env::VarError::NotUnicode(_)) => {
                issues.push(format!("Invalid {key} encoding"))
            }
            Err(std::env::VarError::NotPresent) => {}
        }
    }
    proxy.finish(local, issues)
}

fn matches_endpoint(binding: SocketAddr, endpoint: SocketAddr) -> bool {
    // A bare link-local address is ambiguous on a multi-homed machine.
    if let SocketAddr::V6(peer) = endpoint {
        if peer.ip().is_unicast_link_local()
            && (peer.scope_id() == 0
                || !matches!(binding, SocketAddr::V6(local) if local.scope_id() == peer.scope_id()))
        {
            return false;
        }
    }
    binding.port() == endpoint.port()
        && binding.is_ipv4() == endpoint.is_ipv4()
        && (binding.ip().is_unspecified() || binding.ip() == endpoint.ip())
}

fn providers(endpoints: &BTreeSet<SocketAddr>, issues: &mut Vec<String>) -> Vec<ProxyProviderInfo> {
    let started = ticks(unsafe { GetSystemTimeAsFileTime() });
    let mut owners = BTreeSet::new();
    if !endpoints.is_empty() {
        match ports::tcp_listeners() {
            Ok(listeners) => {
                for (socket, pid) in listeners {
                    if pid != 0
                        && endpoints
                            .iter()
                            .any(|&endpoint| matches_endpoint(socket, endpoint))
                    {
                        owners.insert(pid);
                    }
                }
            }
            Err(error) => issues.push(error),
        }
    }
    let mut result = Vec::new();
    for pid in owners {
        if let Some(path) = process_image(pid, started) {
            let name = file_description(&path).unwrap_or_else(|| {
                std::path::Path::new(&path)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
            result.push(ProxyProviderInfo {
                name,
                pid: Some(pid),
                path: Some(path),
                evidence: "listener".into(),
            });
        } else {
            issues.push("Cannot verify proxy listener process".into());
        }
    }
    if result.is_empty() {
        // Weak evidence only. A running client does not prove it owns a proxy port.
        let names = match ports::process_names() {
            Ok(names) => names,
            Err(error) => {
                issues.push(error);
                return result;
            }
        };
        for (pid, name) in names {
            let lower = name.to_ascii_lowercase();
            if KNOWN_PROXIES.iter().any(|&pattern| lower.contains(pattern)) {
                result.push(ProxyProviderInfo {
                    name,
                    pid: Some(pid),
                    path: process_image(pid, started),
                    evidence: "related_process".into(),
                });
            }
        }
        result.sort_by_key(|p| p.pid);
    }
    result
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn process_image(pid: u32, started: u64) -> Option<String> {
    // A reused PID must never inherit a listener attribution from an older process.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut path = vec![0u16; 32_768];
    let mut length = path.len() as u32;
    let mut exit_code = 0u32;
    let valid = unsafe {
        let ok = GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user).is_ok()
            && ticks(created) < started
            && QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut length,
            )
            .is_ok()
            && GetExitCodeProcess(handle, &mut exit_code).is_ok()
            && exit_code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(handle);
        ok
    };
    valid.then(|| wide(&path[..length as usize]))
}

// Preserve the human-readable file description/product name when available.
fn file_description(path: &str) -> Option<String> {
    if path.starts_with(r"\\") {
        return None;
    }
    let path = windows::core::HSTRING::from(path);
    let bytes = unsafe { GetFileVersionInfoSizeW(&path, None) };
    if bytes == 0 || bytes > 4 * 1024 * 1024 {
        return None;
    }
    let mut data = vec![0u32; bytes.div_ceil(4) as usize];
    unsafe { GetFileVersionInfoW(&path, None, bytes, data.as_mut_ptr().cast()) }.ok()?;
    let query = |key: &str, translation: bool| {
        let key = windows::core::HSTRING::from(key);
        let mut value = std::ptr::null_mut();
        let mut length = 0u32;
        if !unsafe { VerQueryValueW(data.as_ptr().cast(), &key, &mut value, &mut length) }.as_bool()
        {
            return None;
        }
        let count = if translation { length / 2 } else { length } as usize;
        let offset = (value as usize).checked_sub(data.as_ptr() as usize)?;
        if offset % 2 != 0 || offset.checked_add(count.checked_mul(2)?)? > bytes as usize {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(value.cast::<u16>(), count) })
    };
    let translations = query(r"\VarFileInfo\Translation", true)?;
    for pair in translations.chunks_exact(2) {
        for key in ["FileDescription", "ProductName"] {
            let field = format!(r"\StringFileInfo\{:04x}{:04x}\{key}", pair[0], pair[1]);
            if let Some(value) = query(&field, false)
                .map(wide)
                .filter(|v| !v.trim().is_empty())
            {
                return Some(value);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ras_requires_live_vpn_type_and_success() {
        let mut state = RASCONNSTATUSW {
            rasconnstate: RASCS_Connected,
            ..Default::default()
        };
        assert!(is_connected_vpn("VPN", &state));
        assert!(!is_connected_vpn("modem", &state));
        state.dwError = 1;
        assert!(!is_connected_vpn("vpn", &state));
        state.dwError = 0;
        state.rasconnstate = windows::Win32::NetworkManagement::Rras::RASCS_Disconnected;
        assert!(!is_connected_vpn("vpn", &state));
    }

    #[test]
    fn only_virtual_default_routes_or_tunnel_names_are_candidates() {
        assert_eq!(
            tunnel_evidence("wireguard", false, false),
            Some("tunnel_name")
        );
        assert_eq!(
            tunnel_evidence("adapter", false, true),
            Some("default_virtual_route")
        );
        assert_eq!(tunnel_evidence("adapter", true, true), None);
        assert_eq!(tunnel_evidence("vethernet hyper-v", false, true), None);
        assert_eq!(tunnel_evidence("adapter", false, false), None);
        assert_eq!(
            tunnel_evidence("cisco usb network adapter", true, true),
            None
        );
        assert_eq!(tunnel_evidence("ethernet vpn", true, false), None);
        assert_eq!(tunnel_evidence("vethernet (wireguard)", false, true), None);
        assert_eq!(tunnel_evidence("fortune bridge", false, false), None);
        assert_eq!(tunnel_evidence("tun0", false, false), Some("tunnel_name"));
    }

    #[test]
    fn redacts_credentials_and_pac_path_without_attributing_the_pac_host() {
        let mut evidence = ProxyEvidence::default();
        let mut issues = Vec::new();
        evidence.add(
            "manual",
            "http=127.0.0.1:8123;https=https://user:pw@[::1]:443/private?token=test",
            &mut issues,
        );
        evidence.add(
            "pac",
            "https://user:pw@127.0.0.1:1234/pac?key=test",
            &mut issues,
        );
        evidence.add(
            "environment",
            "socks5://alice:pw@localhost:7890",
            &mut issues,
        );
        assert!(issues.is_empty());
        assert_eq!(evidence.info.sources[0].address, "http://127.0.0.1:8123");
        assert_eq!(evidence.info.sources[1].address, "https://[::1]:443");
        assert_eq!(evidence.info.sources[2].address, "https://127.0.0.1:1234");
        assert_eq!(evidence.info.sources[3].address, "socks5://localhost:7890");
        assert!(!evidence.endpoints.iter().any(|ep| ep.port() == 1234));
        assert_eq!(evidence.endpoints.len(), 4);
    }

    #[test]
    fn malformed_proxy_never_exposes_raw_input_or_silently_disappears() {
        let mut evidence = ProxyEvidence::default();
        let mut issues = Vec::new();
        evidence.add(
            "environment",
            "http://alice:pw@localhost:65536",
            &mut issues,
        );
        assert_eq!(issues, ["Invalid environment proxy address"]);
        assert!(evidence.modes.is_empty());
        assert!(evidence.info.sources.is_empty());
        evidence.add("pac", "not a URL?password=test", &mut issues);
        evidence.add("manual", "; ;", &mut issues);
        let info = evidence.finish(None, &mut issues);
        assert_eq!(issues.len(), 3);
        assert!(!issues.join(" ").contains("password"));
        assert!(!info.active);
        assert_eq!(info.mode, "none");
    }

    #[test]
    fn invalid_entries_do_not_discard_valid_sources_or_add_a_mode() {
        let mut evidence = ProxyEvidence::default();
        let mut issues = Vec::new();
        evidence.add("pac", "https://server:0/script", &mut issues);
        evidence.add(
            "manual",
            "invalid address;https=proxy.example:443",
            &mut issues,
        );
        assert_eq!(issues.len(), 2);
        assert_eq!(evidence.modes, BTreeSet::from(["manual"]));
        assert_eq!(evidence.info.sources.len(), 1);
        assert_eq!(evidence.info.sources[0].address, "http://proxy.example:443");
    }

    #[test]
    fn virtual_route_cannot_move_to_a_recycled_adapter_index() {
        let routes = DefaultRoutes::from([(7, 1234), (8, 0)]);
        assert!(has_default_route(&routes, 7, 1234));
        assert!(!has_default_route(&routes, 7, 4321));
        assert!(!has_default_route(&routes, 8, 1234));
        assert!(!has_default_route(&routes, 8, 0));
    }

    #[test]
    fn link_local_proxy_attribution_requires_the_same_interface_zone() {
        let listener = "[fe80::1%12]:7890".parse().unwrap();
        assert!(matches_endpoint(listener, listener));
        assert!(!matches_endpoint(
            listener,
            "[fe80::1%13]:7890".parse().unwrap()
        ));
        assert!(!matches_endpoint(
            listener,
            "[fe80::1]:7890".parse().unwrap()
        ));
        assert!(!matches_endpoint("[::]:7890".parse().unwrap(), listener));
    }

    #[test]
    fn listener_must_match_host_port_and_address_family() {
        let target = "127.0.0.1:8080".parse().unwrap();
        for (addr, matches) in [
            ("127.0.0.1:8080", true),
            ("0.0.0.0:8080", true),
            ("127.0.0.2:8080", false),
            ("127.0.0.1:8081", false),
            ("[::]:8080", false),
        ] {
            assert_eq!(matches_endpoint(addr.parse().unwrap(), target), matches);
        }
    }

    #[test]
    #[ignore = "read-only native VPN and proxy diagnostics on this Windows host"]
    fn native_read_only_smoke() {
        let (report, issue) = detect(None);
        eprintln!("native VPN: RAS={}, candidate interfaces={}, proxy sources={}, process evidence={}, incomplete={}",
            report.connections.len(), report.adapters.len(), report.proxy.sources.len(), report.proxy.providers.len(), issue.is_some());
        assert!(issue.is_none(), "native VPN evidence incomplete: {issue:?}");
        assert_eq!(report.active, report.tunnel_active || report.proxy.active);
        assert!(report
            .connections
            .iter()
            .all(|entry| entry.status == "Connected"));
        assert!(report
            .proxy
            .sources
            .iter()
            .all(|source| !source.address.contains(['@', '?', '#'])));
        assert!(ports::tcp_listeners().is_ok());
    }
}
