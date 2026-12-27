//! 网络诊断 — 服务、网速测试、连通性、VPN

mod adapters;
mod icmp;
pub mod probe;
pub mod reset;
mod vpn;
pub use adapters::NetworkAdapter;

use crate::services::{self, ServicesReport, NETWORK};
use crate::utils::logging;
use crate::utils::process::CommandExt;
use serde::Serialize;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NetworkListManager, NLM_CONNECTIVITY, NLM_CONNECTIVITY_IPV4_INTERNET,
    NLM_CONNECTIVITY_IPV4_LOCALNETWORK, NLM_CONNECTIVITY_IPV4_NOTRAFFIC,
    NLM_CONNECTIVITY_IPV4_SUBNET, NLM_CONNECTIVITY_IPV6_INTERNET,
    NLM_CONNECTIVITY_IPV6_LOCALNETWORK, NLM_CONNECTIVITY_IPV6_NOTRAFFIC,
    NLM_CONNECTIVITY_IPV6_SUBNET,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

#[derive(Debug, Clone, Serialize)]
pub struct VpnAdapterInfo {
    pub name: String,
    pub description: String,
    pub status: String,
    pub detection: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VpnConnectionInfo {
    pub name: String,
    pub server: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VpnReport {
    /// A connected system VPN or at least one valid proxy configuration.
    pub active: bool,
    /// Only RAS confirms a live tunnel. Adapter evidence stays separate.
    pub tunnel_active: bool,
    pub connections: Vec<VpnConnectionInfo>,
    pub adapters: Vec<VpnAdapterInfo>,
    pub proxy: ProxyInfo,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProxyInfo {
    pub active: bool,
    /// manual | pac | environment | combined | none
    pub mode: String,
    pub sources: Vec<ProxySourceInfo>,
    pub providers: Vec<ProxyProviderInfo>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProxySourceInfo {
    /// manual | pac | environment
    pub kind: String,
    /// Redacted proxy endpoint or PAC location. Never includes credentials.
    pub address: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProxyProviderInfo {
    pub name: String,
    pub pid: Option<u32>,
    pub path: Option<String>,
    /// listener | related_process
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetworkDiagReport {
    pub services: ServicesReport,
    pub service_error: Option<String>,
    pub adapters: Vec<NetworkAdapter>,
    pub adapter_error: Option<String>,
    /// Windows Network List Manager currently sees a network connection.
    pub network_connected: Option<bool>,
    /// Windows NCSI currently reports IPv4 or IPv6 Internet access.
    pub internet_reachable: Option<bool>,
    pub gateway: Option<String>,
    pub gateway_reachable: Option<bool>,
    pub gateway_checks: Vec<GatewayCheck>,
    /// Adapters currently present in Windows, including disconnected or disabled adapters.
    pub adapter_present_count: usize,
    /// Adapters whose current operational status is Up.
    pub adapter_count: usize,
    pub vpn: Option<VpnReport>,
    pub vpn_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GatewayCheck {
    pub adapter_id: String,
    pub gateway: String,
    /// ICMP response evidence only. No reply does not establish a broken router.
    pub reachable: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct SpeedTestResult {
    pub bytes: u64,
    pub duration_ms: u64,
    pub speed_mbps: f64,
    pub url: String,
    pub vpn_active: Option<bool>,
}

#[derive(Default)]
struct DiagnosticFlight {
    result: Mutex<Option<Result<NetworkDiagReport, String>>>,
    completed: Condvar,
}

static ACTIVE_DIAGNOSIS: Mutex<Option<Arc<DiagnosticFlight>>> = Mutex::new(None);

pub fn diagnose() -> Result<NetworkDiagReport, String> {
    diagnose_with_freshness(false)
}

fn diagnose_with_freshness(require_fresh: bool) -> Result<NetworkDiagReport, String> {
    loop {
        let (flight, leader) = {
            let mut active = ACTIVE_DIAGNOSIS
                .lock()
                .map_err(|_| "network_scan:lock_failed")?;
            match active.as_ref() {
                Some(flight) => (flight.clone(), false),
                None => {
                    if require_fresh {
                        // Reserve this new flight and invalidate under the same lock:
                        // another caller cannot publish an older snapshot between them.
                        services::invalidate_diagnostic_cache();
                    }
                    let flight = Arc::new(DiagnosticFlight::default());
                    *active = Some(flight.clone());
                    (flight, true)
                }
            }
        };
        if leader {
            let result = std::panic::catch_unwind(diagnose_uncached)
                .unwrap_or_else(|_| Err("network_scan:worker_failed".into()));
            *flight
                .result
                .lock()
                .map_err(|_| "network_scan:lock_failed")? = Some(result);
            // Only overlapping scans share this result. A later scan starts fresh.
            *ACTIVE_DIAGNOSIS
                .lock()
                .map_err(|_| "network_scan:lock_failed")? = None;
            flight.completed.notify_all();
        }
        let mut result = flight
            .result
            .lock()
            .map_err(|_| "network_scan:lock_failed")?;
        while result.is_none() {
            result = flight
                .completed
                .wait(result)
                .map_err(|_| "network_scan:lock_failed")?;
        }
        if require_fresh && !leader {
            // An overlapping scan may have started before the repair. Wait for it,
            // then reserve a new generation rather than returning its evidence.
            drop(result);
            continue;
        }
        return result
            .as_ref()
            .expect("completed network scan has a result")
            .clone();
    }
}

/// A repair must observe a new snapshot, never join a scan started before it.
pub fn diagnose_after_repair() -> Result<NetworkDiagReport, String> {
    diagnose_with_freshness(true)
}

fn diagnose_uncached() -> Result<NetworkDiagReport, String> {
    let (services, connectivity, adapters, gateway_checks, vpn) = std::thread::scope(|scope| {
        let services_task = scope.spawn(|| services::diagnose_group(NETWORK));
        let connectivity_task = scope.spawn(detect_windows_connectivity);
        let adapters = adapters::snapshot();
        // Share this scan's interface addresses with proxy attribution. Gateway probes
        // and the independent native VPN queries can then proceed concurrently.
        let local = adapters.as_deref().ok().map(vpn::local_addresses);
        let vpn_task = scope.spawn(move || vpn::detect(local));
        let gateway_task = scope.spawn(move || {
            let checks = adapters.as_deref().map(check_gateways).unwrap_or_default();
            (adapters, checks)
        });
        let services = services_task
            .join()
            .unwrap_or_else(|_| Err("网络服务扫描异常终止".into()));
        let connectivity = connectivity_task
            .join()
            .unwrap_or_else(|_| Err("网络连通性扫描异常终止".into()));
        let (adapters, gateway_checks) = gateway_task
            .join()
            .unwrap_or_else(|_| (Err("网关扫描异常终止".to_string()), Vec::new()));
        let vpn = vpn_task.join().map_err(|_| "VPN 扫描异常终止".to_string());
        (services, connectivity, adapters, gateway_checks, vpn)
    });
    let (services, service_error) = match services {
        Ok(report) => (report, None),
        Err(error) => (ServicesReport::default(), Some(error)),
    };
    let (adapters, adapter_error) = match adapters {
        Ok(adapters) => (adapters, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let (vpn, vpn_error) = match vpn {
        Ok((report, issue)) => (Some(report), issue),
        Err(error) => (None, Some(error)),
    };
    let (network_connected, internet_reachable) = match connectivity {
        Ok(status) => (status.connected, status.internet),
        Err(error) => {
            logging::warn(format!("Windows 网络连通性读取失败: {error}"));
            (None, None)
        }
    };
    for error in [&service_error, &adapter_error, &vpn_error]
        .into_iter()
        .flatten()
    {
        logging::warn(error);
    }
    // Multiple interfaces/VPNs can have different valid gateways. Do not pick
    // an arbitrary first route and present its failure as the whole network.
    let gateway = (gateway_checks.len() == 1).then(|| gateway_checks[0].gateway.clone());
    let gateway_reachable = if gateway_checks.len() == 1 {
        gateway_checks[0].reachable
    } else {
        None
    };
    Ok(NetworkDiagReport {
        services,
        service_error,
        network_connected,
        internet_reachable,
        gateway,
        gateway_reachable,
        gateway_checks,
        adapter_present_count: adapters
            .iter()
            .filter(|adapter| adapter.oper_status != "not_present")
            .count(),
        adapter_count: adapters
            .iter()
            .filter(|adapter| adapter.oper_status == "up")
            .count(),
        adapters,
        adapter_error,
        vpn,
        vpn_error,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct WindowsConnectivity {
    connected: Option<bool>,
    internet: Option<bool>,
}

impl WindowsConnectivity {
    // A single NLM observation avoids combining pre- and post-roaming
    // answers. Both NOTRAFFIC flags still indicate a local connection.
    fn snapshot(mask: NLM_CONNECTIVITY) -> Option<Self> {
        let internet = NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0;
        let known = internet
            | NLM_CONNECTIVITY_IPV4_NOTRAFFIC.0
            | NLM_CONNECTIVITY_IPV6_NOTRAFFIC.0
            | NLM_CONNECTIVITY_IPV4_LOCALNETWORK.0
            | NLM_CONNECTIVITY_IPV6_LOCALNETWORK.0
            | NLM_CONNECTIVITY_IPV4_SUBNET.0
            | NLM_CONNECTIVITY_IPV6_SUBNET.0;
        (mask.0 & !known == 0).then_some(Self {
            connected: Some(mask.0 != 0),
            internet: Some(mask.0 & internet != 0),
        })
    }

    fn fallback(connected: Option<bool>, internet: Option<bool>) -> Result<Self, String> {
        match (connected, internet) {
            (Some(false), Some(true)) => Err("network_connectivity:changing".into()),
            (None, None) => Err("network_connectivity:unavailable".into()),
            _ => Ok(Self {
                connected,
                internet,
            }),
        }
    }
}

fn detect_windows_connectivity() -> Result<WindowsConnectivity, String> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uninitialize_com = if init.is_ok() {
            true
        } else if init == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(format!("network_connectivity:com_init_failed:{init:?}"));
        };

        let result = (|| {
            let manager: INetworkListManager =
                CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)
                    .map_err(|error| format!("network_connectivity:create_failed:{error}"))?;
            match manager.GetConnectivity() {
                Ok(mask) => {
                    if let Some(snapshot) = WindowsConnectivity::snapshot(mask) {
                        return Ok(snapshot);
                    }
                    logging::warn(format!("network_connectivity:unknown_mask:{}", mask.0));
                }
                Err(error) => logging::warn(format!("network_connectivity:snapshot:{error}")),
            }
            let property = |name: &str,
                            result: windows::core::Result<
                windows::Win32::Foundation::VARIANT_BOOL,
            >| {
                result
                    .map(|v| v.as_bool())
                    .map_err(|e| logging::warn(format!("network_connectivity:{name}:{e}")))
                    .ok()
            };
            WindowsConnectivity::fallback(
                property("connected", manager.IsConnected()),
                property("internet", manager.IsConnectedToInternet()),
            )
        })();

        if uninitialize_com {
            CoUninitialize();
        }
        result
    }
}

pub fn flush_dns() -> Result<(), String> {
    // ipconfig /flushdns is the documented Windows cache-management operation;
    // use it only for explicit repairs, with no shell and a bounded lifetime.
    let status = run_system_command("ipconfig.exe", &["/flushdns"], Duration::from_secs(10))
        .map_err(|error| format!("network_dns_flush:{error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("network_dns_flush:exit_code:{:?}", status.code()))
    }
}

pub(crate) fn system_executable(name: &str) -> Result<std::path::PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    if !matches!(name, "netsh.exe" | "netstat.exe" | "ipconfig.exe") {
        return Err("unknown_system_command".into());
    }
    let mut system_directory = [0u16; 32768];
    let length = unsafe {
        windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut system_directory))
    } as usize;
    if length == 0 || length >= system_directory.len() {
        return Err("system_directory_unavailable".into());
    }
    Ok(
        std::path::PathBuf::from(std::ffi::OsString::from_wide(&system_directory[..length]))
            .join(name),
    )
}

fn run_system_command(name: &str, args: &[&str], timeout: Duration) -> Result<ExitStatus, String> {
    let executable = system_executable(name)?;
    let mut child = Command::new(executable)
        .hide_window()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("start_failed:{error}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(50))
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match result {
                    Err(error) => format!("wait_failed:{error}"),
                    _ => "timeout".into(),
                });
            }
        }
    }
}

const SAMPLE_BYTES: u64 = 1_048_576;

pub fn speed_test() -> Result<SpeedTestResult, String> {
    const URL: &str = "https://speed.cloudflare.com/__down?bytes=1048576";
    let (vpn, issue) = vpn::detect(None);
    if let Some(message) = &issue {
        logging::warn(format!("测速前 VPN 证据不完整: {message}"));
    }
    let vpn_active =
        (vpn.active || (issue.is_none() && vpn.adapters.is_empty())).then_some(vpn.active);
    let (bytes, duration_ms) = download_speed_sample_rustls(URL)
        .inspect_err(|error| logging::warn(format!("Rustls 测速失败: {error}")))
        .or_else(|_| download_speed_sample_curl(URL, false))
        .inspect_err(|error| logging::warn(format!("curl 测速失败: {error}")))
        .or_else(|_| download_speed_sample_curl(URL, true))?;
    let speed_mbps = if duration_ms > 0 {
        (bytes as f64 * 8.0) / (duration_ms as f64 * 1000.0)
    } else {
        0.0
    };
    Ok(SpeedTestResult {
        bytes,
        duration_ms,
        speed_mbps,
        url: URL.into(),
        vpn_active,
    })
}

fn verify_sample(status: u16, bytes: u64) -> Result<(), String> {
    // Redirects, login pages, and truncated downloads are not speed samples.
    match (status, bytes) {
        (200, SAMPLE_BYTES) => Ok(()),
        (300..=399, _) => Err("speed_test:redirect".into()),
        (200, 0) => Err("speed_test:empty".into()),
        (200, _) => Err("speed_test:transfer".into()),
        _ => Err("speed_test:server".into()),
    }
}

fn download_speed_sample_rustls(url: &str) -> Result<(u64, u64), String> {
    let timeout_secs = crate::settings::get().network_test_timeout_secs;
    let connect_timeout_secs = (timeout_secs / 3).clamp(2, 10);
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(connect_timeout_secs))
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .user_agent("ZeroTick speed test")
        .build()
        .map_err(|_| "speed_test:tls".to_string())?;
    let started = Instant::now();
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("speed_test:{}", reqwest_error_id(&error)))?
        .error_for_status()
        .map_err(|_| "speed_test:server".to_string())?;
    let status = response.status().as_u16();
    let bytes = std::io::copy(&mut response.take(SAMPLE_BYTES + 1), &mut std::io::sink()).map_err(
        |error| match error.kind() {
            std::io::ErrorKind::TimedOut => "speed_test:timeout",
            _ => "speed_test:transfer",
        },
    )?;
    verify_sample(status, bytes)?;
    Ok((bytes, started.elapsed().as_millis().max(1) as u64))
}

fn reqwest_error_id(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        return "timeout";
    }
    let detail = error.to_string().to_ascii_lowercase();
    if detail.contains("dns") || detail.contains("resolve") {
        "dns"
    } else if detail.contains("certificate") || detail.contains("tls") || detail.contains("peer") {
        "tls"
    } else if error.is_connect() {
        "connect"
    } else {
        "transfer"
    }
}

fn download_speed_sample_curl(url: &str, ipv4_only: bool) -> Result<(u64, u64), String> {
    let started = Instant::now();
    let timeout_secs = crate::settings::get().network_test_timeout_secs;
    let connect_timeout_secs = (timeout_secs / 3).clamp(2, 10);
    let connect_timeout_arg = connect_timeout_secs.to_string();
    let timeout_arg = timeout_secs.to_string();
    let mut command = Command::new("curl.exe");
    command.hide_window().args([
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--connect-timeout",
        &connect_timeout_arg,
        "--max-time",
        &timeout_arg,
        "--output",
        "NUL",
        "--write-out",
        "%{http_code} %{size_download}",
        "--max-filesize",
        &SAMPLE_BYTES.to_string(),
    ]);
    if ipv4_only {
        command.arg("--ipv4");
    }
    let output = command.arg(url).output().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "speed_test:curl_missing".to_string()
        } else {
            "speed_test:launch_failed".to_string()
        }
    })?;
    if !output.status.success() {
        return Err(format!(
            "speed_test:{}",
            curl_error_id(output.status.code())
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split_whitespace();
    let status = fields
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("speed_test:server")?;
    let bytes = fields
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("speed_test:transfer")?;
    verify_sample(status, bytes)?;
    Ok((bytes, started.elapsed().as_millis().max(1) as u64))
}

fn curl_error_id(code: Option<i32>) -> &'static str {
    match code {
        Some(5) => "proxy_dns",
        Some(6) => "dns",
        Some(7) => "connect",
        Some(28) => "timeout",
        Some(35 | 51 | 58 | 59 | 60 | 77 | 80 | 82 | 83 | 90 | 91) => "tls",
        Some(47) => "redirect",
        Some(18 | 52 | 55 | 56 | 63 | 92) => "transfer",
        _ => "unknown",
    }
}

pub fn repair() -> (Vec<String>, Vec<String>) {
    services::repair_group(NETWORK)
}

impl Default for VpnReport {
    fn default() -> Self {
        Self {
            active: false,
            tunnel_active: false,
            connections: Vec::new(),
            adapters: Vec::new(),
            proxy: ProxyInfo {
                active: false,
                mode: "none".into(),
                sources: Vec::new(),
                providers: Vec::new(),
            },
        }
    }
}

fn check_gateways(adapters: &[NetworkAdapter]) -> Vec<GatewayCheck> {
    check_gateways_with(adapters, icmp::ping)
}

fn check_gateways_with(
    adapters: &[NetworkAdapter],
    ping: impl Fn(&str, Option<&str>) -> Option<bool> + Sync,
) -> Vec<GatewayCheck> {
    // Identical private gateways are common on simultaneous Wi-Fi and
    // Ethernet. Do not apply a single default-route reply to both cards.
    let mut gateways = Vec::new();
    let mut routes = std::collections::HashMap::new();
    let mut owners = std::collections::HashMap::new();
    for adapter in adapters.iter().filter(|a| a.oper_status == "up") {
        for gateway in &adapter.gateways {
            *routes.entry(gateway).or_insert(0usize) += 1;
            gateways.push((adapter, gateway));
        }
        for ip in adapter.ipv4_addresses.iter().chain(&adapter.ipv6_addresses) {
            *owners.entry(ip).or_insert(0usize) += 1;
        }
    }
    let probe = |adapter: &NetworkAdapter, gateway: &str, shared: bool| {
        if !shared {
            return ping(gateway, None);
        }
        let addresses = if gateway.contains(':') {
            &adapter.ipv6_addresses
        } else {
            &adapter.ipv4_addresses
        };
        // No unique source means no safe attribution, even if a generic
        // probe to that address could succeed through another interface.
        let source = addresses.iter().find(|ip| owners.get(*ip) == Some(&1))?;
        ping(gateway, Some(source))
    };
    let mut results = Vec::new();
    // Preserve gateway tests for all candidate routes, with at most two probes
    // active at once. Each child has its own timeout and no unbounded output pipe.
    for batch in gateways.chunks(2) {
        std::thread::scope(|scope| {
            let tasks = batch
                .iter()
                .map(|&(adapter, gateway)| {
                    let probe = &probe;
                    let shared = routes[gateway] > 1;
                    (
                        adapter,
                        gateway,
                        scope.spawn(move || probe(adapter, gateway, shared)),
                    )
                })
                .collect::<Vec<_>>();
            for (adapter, gateway, task) in tasks {
                results.push(GatewayCheck {
                    adapter_id: adapter.id.clone(),
                    gateway: gateway.clone(),
                    reachable: task.join().unwrap_or(None),
                });
            }
        });
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_gateways_are_probed_per_live_interface_and_failures_are_local() {
        let adapter = |id: &str, status: &str, source: &str| NetworkAdapter {
            id: id.into(),
            oper_status: status.into(),
            name: "same display name".into(),
            description: String::new(),
            kind: "other".into(),
            if_index: 0,
            ipv6_if_index: 0,
            dhcp_enabled: false,
            has_apipa: false,
            ipv4_metric: 0,
            ipv6_metric: 0,
            ipv4_addresses: vec![source.into()],
            ipv6_addresses: vec![],
            gateways: vec!["192.168.1.1".into()],
            dns_servers: vec![],
        };
        let mut adapters = [
            adapter("wired", "up", "192.168.1.3"),
            adapter("wifi", "up", "192.168.1.4"),
            adapter("offline", "down", "192.168.1.3"),
        ];
        let checks = check_gateways_with(&adapters, |host, source| {
            if host == "192.168.1.1" {
                source.map(|ip| ip == "192.168.1.4")
            } else {
                None
            }
        });
        let live = vpn::local_addresses(&adapters[1..]);
        assert!(live.contains(&"192.168.1.4".parse().unwrap()));
        assert!(!live.contains(&"192.168.1.3".parse().unwrap()));
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].adapter_id, "wired");
        assert_eq!(checks[0].reachable, Some(false));
        assert_eq!(checks[1].adapter_id, "wifi");
        assert_eq!(checks[1].reachable, Some(true));
        adapters[1].ipv4_addresses = adapters[0].ipv4_addresses.clone();
        let checks = check_gateways_with(&adapters, |_, _| Some(true));
        assert!(checks.iter().all(|check| check.reachable.is_none()));
        adapters[1].oper_status = "down".into();
        let checks = check_gateways_with(&adapters, |_, src| Some(src.is_none()));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].reachable, Some(true));
    }

    #[test]
    fn speed_requires_a_complete_fixed_size_sample() {
        assert!(verify_sample(200, SAMPLE_BYTES).is_ok());
        for (status, bytes) in [
            (302, SAMPLE_BYTES),
            (206, 4096),
            (200, 0),
            (200, SAMPLE_BYTES - 1),
            (200, SAMPLE_BYTES + 1),
        ] {
            assert!(verify_sample(status, bytes).is_err());
        }
        assert_eq!(curl_error_id(Some(63)), "transfer");
    }

    #[test]
    fn windows_connectivity_evidence_is_consistent() {
        let status =
            detect_windows_connectivity().expect("Network List Manager should be available");
        assert_ne!(
            (status.connected, status.internet),
            (Some(false), Some(true))
        );
    }

    #[test]
    fn roaming_and_partial_nlm_reads_do_not_create_false_outages() {
        let samples = [
            (0, false, false),
            (1, true, false),
            (2, true, false),
            (0x10, true, false),
            (0x200, true, false),
            (0x42, true, true),
            (0x401, true, true),
            (0x440, true, true),
        ];
        for (mask, link, internet) in samples {
            let s = WindowsConnectivity::snapshot(NLM_CONNECTIVITY(mask)).unwrap();
            assert_eq!((s.connected, s.internet), (Some(link), Some(internet)));
        }
        assert!(WindowsConnectivity::snapshot(NLM_CONNECTIVITY(0x8000)).is_none());
        assert!(WindowsConnectivity::fallback(Some(false), Some(true)).is_err());
        assert!(WindowsConnectivity::fallback(None, None).is_err());
        let partial = WindowsConnectivity::fallback(Some(true), None).unwrap();
        assert_eq!(partial.connected, Some(true));
        assert_eq!(partial.internet, None);
    }

    #[test]
    fn curl_failures_map_to_actionable_error_ids() {
        assert_eq!(curl_error_id(Some(5)), "proxy_dns");
        assert_eq!(curl_error_id(Some(28)), "timeout");
        assert_eq!(curl_error_id(Some(60)), "tls");
        assert_eq!(curl_error_id(Some(56)), "transfer");
    }

    #[test]
    fn proxy_provider_details_survive_ipc_serialization() {
        let report = super::VpnReport {
            active: true,
            proxy: super::ProxyInfo {
                active: true,
                mode: "manual".into(),
                sources: vec![super::ProxySourceInfo {
                    kind: "manual".into(),
                    address: "http://127.0.0.1:7890".into(),
                }],
                providers: vec![super::ProxyProviderInfo {
                    name: "Example Proxy".into(),
                    pid: Some(42),
                    path: Some(r"C:\Example\proxy.exe".into()),
                    evidence: "listener".into(),
                }],
            },
            ..Default::default()
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["proxy"]["providers"][0]["evidence"], "listener");
        assert_eq!(value["proxy"]["providers"][0]["pid"], 42);
        assert_eq!(report.proxy.sources.len(), 1);
        assert_eq!(report.proxy.providers.len(), 1);
        assert_eq!(report.proxy.providers[0].pid, Some(42));
        assert_eq!(report.proxy.providers[0].evidence, "listener");
    }
}
