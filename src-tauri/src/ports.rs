//! Windows 本地端口占用扫描与释放
use crate::utils::{command::run_command_with_timeout, logging};

use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
    MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    TCP_TABLE_OWNER_PID_LISTENER, UDP_TABLE_OWNER_PID,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    GetProcessTimes, IsProcessCritical, OpenProcess, TerminateProcess, WaitForSingleObject,
    PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

const EXCLUDED_RANGES_TTL: Duration = Duration::from_secs(30);
const PROCESS_SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
type ExcludedRangesCache = Option<(Instant, Vec<(u16, u16)>)>;
static EXCLUDED_RANGES_CACHE: OnceLock<Mutex<ExcludedRangesCache>> = OnceLock::new();
static PORT_SCANS: Mutex<VecDeque<PortScan>> = Mutex::new(VecDeque::new());
static NEXT_SCAN: AtomicU64 = AtomicU64::new(1);
const SCAN_TTL: Duration = Duration::from_secs(300);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

struct PortScan {
    id: String,
    finished: Instant,
    targets: Vec<ReleaseTarget>,
}

#[derive(Clone)]
struct ReleaseTarget {
    row: NetRow,
    name: String,
    created: u64,
    batch: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExcludedRange {
    pub start: u16,
    pub end: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortEntry {
    pub port: u16,
    pub local_address: String,
    pub remote_address: String,
    pub protocol: String,
    pub state: String,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    /// releasable | in_use | time_wait | system_reserved
    pub category: String,
    pub category_label: String,
    pub message_id: String,
    pub can_release: bool,
    /// The user may explicitly terminate this known, non-critical process.
    /// This is intentionally broader than `can_release`, which is reserved for
    /// the conservative batch cleanup allowlist.
    pub can_terminate: bool,
    pub message: String,
    /// 排序权重：可解除残留 < 可解除连接 < 普通占用 < 系统保留
    pub sort_priority: u8,
    /// Reserved for backward-compatible payloads. Windows does not expose a
    /// supported API for deleting an individual TCP TIME_WAIT entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortScanReport {
    pub scan_id: String,
    pub excluded_ranges: Vec<ExcludedRange>,
    pub excluded_error: Option<String>,
    pub entries: Vec<PortEntry>,
    pub releasable_count: usize,
    pub residual_releasable_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseReport {
    pub released_pids: Vec<u32>,
    pub errors: Vec<String>,
}

pub fn scan() -> Result<PortScanReport, String> {
    // A process born after collection started cannot safely be associated
    // with a row from that scan, even if Windows has already recycled its PID.
    let started = ticks(unsafe { GetSystemTimeAsFileTime() });
    let (process_cache, excluded, rows) = std::thread::scope(|scope| {
        let process_task = scope.spawn(build_process_cache);
        let excluded_task = scope.spawn(load_excluded_ranges);
        let rows_task = scope.spawn(socket_rows);
        let process_cache = process_task
            .join()
            .map_err(|_| "进程扫描异常终止".to_string())?;
        let excluded = excluded_task
            .join()
            .unwrap_or_else(|_| Err("Windows 保留端口扫描异常终止".to_string()));
        let rows = rows_task
            .join()
            .map_err(|_| "端口扫描异常终止".to_string())??;
        Ok::<_, String>((process_cache, excluded, rows))
    })?;
    let (excluded, excluded_error) = match excluded {
        Ok(ranges) => (ranges, None),
        Err(error) => {
            logging::warn(&error);
            (Vec::new(), Some(error))
        }
    };
    let self_pid = std::process::id();
    let mut targets = Vec::new();
    let mut identities = HashMap::new();
    let mut entries = Vec::with_capacity(rows.len());
    // Termination affects a process, not just the selected socket. A
    // second IPv6/UDP row cannot bypass a protected IPv4 TCP listener.
    let reserved_owners: HashSet<_> = rows
        .iter()
        .filter(|r| is_reserved(r, &excluded))
        .map(|r| r.pid)
        .collect();
    for row in rows {
        let mut entry = build_entry(&row, &excluded, self_pid, &process_cache);
        if entry.can_terminate {
            let created = identities.entry(row.pid).or_insert_with(|| {
                ProcessHandle::open(row.pid, PROCESS_QUERY_LIMITED_INFORMATION)
                    .and_then(|handle| handle.creation_time())
                    .ok()
                    .filter(|time| {
                        *time != 0 && *time < started && !reserved_owners.contains(&row.pid)
                    })
            });
            if let (Some(created), None, Some(name)) =
                (*created, &excluded_error, &entry.process_name)
            {
                targets.push(ReleaseTarget {
                    row,
                    name: name.clone(),
                    created,
                    batch: entry.can_release,
                });
            } else {
                entry.can_terminate = false;
                entry.can_release = false;
                entry.category = "in_use".into();
                entry.category_label = "in_use".into();
                entry.message_id = "unknown".into();
                entry.message = "unknown".into();
                entry.sort_priority = 2;
            }
        }
        entries.push(entry);
    }

    entries.sort_by(|a, b| {
        a.port
            .cmp(&b.port)
            .then(a.state.cmp(&b.state))
            .then(a.pid.unwrap_or(0).cmp(&b.pid.unwrap_or(0)))
    });

    let releasable_count = targets
        .iter()
        .filter(|target| target.batch)
        .map(|target| target.row.pid)
        .collect::<HashSet<_>>()
        .len();
    let residual_releasable_count = entries
        .iter()
        .filter(|e| e.can_release && e.connection_key.is_some())
        .count();

    let scan_id = NEXT_SCAN.fetch_add(1, Ordering::Relaxed).to_string();
    let mut scans = PORT_SCANS.lock().map_err(|_| "端口快照不可用")?;
    scans.retain(|scan| scan.finished.elapsed() <= SCAN_TTL);
    scans.truncate(3);
    scans.push_front(PortScan {
        id: scan_id.clone(),
        finished: Instant::now(),
        targets,
    });
    Ok(PortScanReport {
        scan_id,
        excluded_error,
        excluded_ranges: excluded
            .iter()
            .map(|(s, e)| ExcludedRange { start: *s, end: *e })
            .collect(),
        entries,
        releasable_count,
        residual_releasable_count,
    })
}

fn confirmed_targets(
    scan_id: &str,
    include: impl Fn(&ReleaseTarget) -> bool,
) -> Result<Vec<ReleaseTarget>, String> {
    let scans = PORT_SCANS.lock().map_err(|_| "端口快照不可用")?;
    let scan = scans
        .iter()
        .find(|scan| scan.id == scan_id && scan.finished.elapsed() <= SCAN_TTL)
        .ok_or("端口扫描已过期，请重新扫描")?;
    Ok(scan
        .targets
        .iter()
        .filter(|t| include(t))
        .cloned()
        .collect())
}

pub fn release_pid(
    pid: u32,
    expected_process_name: &str,
    port: u16,
    scan_id: &str,
) -> Result<(), String> {
    let targets = confirmed_targets(scan_id, |target| {
        target.row.pid == pid
            && target.name.eq_ignore_ascii_case(expected_process_name)
            && parse_port(&target.row.local) == Some(port)
    })?;
    if targets.is_empty() {
        return Err("目标与端口扫描结果不符，请重新扫描".into());
    }
    terminate_verified(&targets, &query_excluded_ranges()?)
}

pub fn release_all_releasable(scan_id: &str) -> Result<ReleaseReport, String> {
    let targets = confirmed_targets(scan_id, |target| target.batch)?;
    let excluded = query_excluded_ranges()?;
    let mut released = Vec::new();
    let mut errors = Vec::new();
    let mut by_pid = HashMap::<u32, Vec<ReleaseTarget>>::new();
    for target in targets {
        by_pid.entry(target.row.pid).or_default().push(target);
    }
    for (pid, targets) in by_pid {
        match terminate_verified(&targets, &excluded) {
            Ok(()) => released.push(pid),
            Err(e) => errors.push(e),
        }
    }

    Ok(ReleaseReport {
        released_pids: released,
        errors,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NetRow {
    protocol: String,
    local: String,
    remote: String,
    state: String,
    pid: u32,
}

fn build_entry(
    row: &NetRow,
    excluded: &[(u16, u16)],
    self_pid: u32,
    process_cache: &HashMap<u32, String>,
) -> PortEntry {
    let port = parse_port(&row.local).unwrap_or(0);
    let pid_opt = if row.pid == 0 { None } else { Some(row.pid) };
    let process_name = pid_opt.and_then(|p| process_name(p, process_cache));

    let (category, category_label, message_id, can_release, message, sort_priority, connection_key) =
        if row.state.eq_ignore_ascii_case("TIME_WAIT") {
            (
                "time_wait",
                "time_wait",
                "time_wait",
                false,
                row.state.as_str(),
                1,
                None,
            )
        } else if is_reserved(row, excluded) {
            (
                "system_reserved",
                "system_reserved",
                "system_reserved",
                false,
                "system_reserved",
                4,
                None,
            )
        } else if pid_opt == Some(self_pid) {
            ("in_use", "in_use", "self_app", false, "self_app", 3, None)
        } else if let Some(ref name) = process_name {
            if is_protected_process(name) {
                ("in_use", "in_use", "protected", false, "protected", 3, None)
            } else if row.protocol == "TCP"
                && row.state == "LISTENING"
                && port != 0
                && is_releasable_process(name, row.pid, self_pid)
            {
                (
                    "releasable",
                    "releasable",
                    "releasable",
                    true,
                    "releasable",
                    0,
                    None,
                )
            } else {
                ("in_use", "in_use", "in_use", false, "in_use", 2, None)
            }
        } else if row.state.eq_ignore_ascii_case("LISTENING") {
            ("in_use", "in_use", "unknown", false, "unknown", 2, None)
        } else {
            (
                "in_use",
                "in_use",
                "other",
                false,
                row.state.as_str(),
                2,
                None,
            )
        };

    let can_terminate = pid_opt.is_some_and(|pid| {
        pid > 4
            && port != 0
            && pid != self_pid
            && matches!(category, "releasable" | "in_use")
            && process_name
                .as_deref()
                .is_some_and(|name| !is_protected_process(name))
    });

    PortEntry {
        port,
        local_address: row.local.clone(),
        remote_address: row.remote.clone(),
        protocol: row.protocol.clone(),
        state: row.state.clone(),
        pid: pid_opt,
        process_name,
        category: category.into(),
        category_label: category_label.into(),
        message_id: message_id.into(),
        can_release,
        can_terminate,
        message: message.to_string(),
        sort_priority,
        connection_key,
    }
}

fn is_releasable_process(name: &str, pid: u32, self_pid: u32) -> bool {
    pid > 4
        && pid != self_pid
        && matches!(
            name.to_ascii_lowercase().as_str(),
            "node.exe" | "esbuild.exe" | "vite.exe"
        )
}

fn is_protected_process(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        lower.as_str(),
        "system"
            | "registry"
            | "smss.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "services.exe"
            | "lsass.exe"
            | "svchost.exe"
            | "fontdrvhost.exe"
            | "dwm.exe"
            | "winlogon.exe"
            | "msmpeng.exe"
            | "system idle process"
    )
}

fn is_reserved(row: &NetRow, ranges: &[(u16, u16)]) -> bool {
    // The netsh query below covers IPv4 TCP only.
    row.protocol == "TCP"
        && !row.local.starts_with('[')
        && row.state == "LISTENING"
        && parse_port(&row.local)
            .is_some_and(|port| ranges.iter().any(|(s, e)| port >= *s && port <= *e))
}

fn parse_port(addr: &str) -> Option<u16> {
    addr.trim()
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|a| a.port())
}

fn socket_rows() -> Result<Vec<NetRow>, String> {
    native_rows(false).or_else(|error| {
        logging::warn(format!("Windows IP Helper 端口扫描失败: {error}"));
        parse_netstat().map_err(|fallback| format!("{error}; {fallback}"))
    })
}

/// Passive listener evidence only. Do not request UDP, query excluded ranges,
/// start netstat, apply the port panel's loopback filter, or mint a release ID.
pub(crate) fn tcp_listeners() -> Result<Vec<(std::net::SocketAddr, u32)>, String> {
    native_rows(true)?
        .into_iter()
        .map(|row| {
            row.local
                .parse()
                .map(|addr| (addr, row.pid))
                .map_err(|_| "Invalid local TCP listener address".to_string())
        })
        .collect()
}

fn native_rows(listeners_only: bool) -> Result<Vec<NetRow>, String> {
    let mut rows = Vec::new();
    for (tcp, family) in [
        (true, AF_INET),
        (true, AF_INET6),
        (false, AF_INET),
        (false, AF_INET6),
    ] {
        if listeners_only && !tcp {
            continue;
        }
        let mut words = vec![0u32; 4096];
        let mut filled = false;
        for _ in 0..4 {
            let mut bytes = (words.len() * 4) as u32;
            let buf = Some(words.as_mut_ptr().cast());
            // Both OWNER_PID table layouts contain only DWORDs and byte arrays.
            // Windows fills an aligned buffer, starting with a DWORD row count.
            let code = unsafe {
                if tcp {
                    GetExtendedTcpTable(
                        buf,
                        &mut bytes,
                        false,
                        family.0.into(),
                        if listeners_only {
                            TCP_TABLE_OWNER_PID_LISTENER
                        } else {
                            TCP_TABLE_OWNER_PID_ALL
                        },
                        0,
                    )
                } else {
                    GetExtendedUdpTable(
                        buf,
                        &mut bytes,
                        false,
                        family.0.into(),
                        UDP_TABLE_OWNER_PID,
                        0,
                    )
                }
            };
            if code == ERROR_INSUFFICIENT_BUFFER.0 && bytes <= 32 * 1024 * 1024 {
                words.resize(bytes.div_ceil(4) as usize, 0);
            } else if code == 0 {
                filled = true;
                break;
            } else {
                return Err(format!("Windows 端口表读取失败: {code}"));
            }
        }
        if !filled {
            return Err("Windows 端口表持续变化，请重新扫描".into());
        }
        // Check each table's size before interpreting the rows. The types here
        // are the exact OWNER_PID layouts paired with the API calls above.
        macro_rules! table {
            ($ty:ty) => {{
                const _: () = assert!(std::mem::align_of::<$ty>() == 4);
                let count = words[0] as usize;
                if count > (words.len() - 1) / (size_of::<$ty>() / 4) {
                    return Err("Windows 端口表长度无效".into());
                }
                unsafe { std::slice::from_raw_parts(words[1..].as_ptr().cast::<$ty>(), count) }
            }};
        }
        let v4 = |ip: u32, port: u32| {
            format!(
                "{}:{}",
                Ipv4Addr::from(ip.to_ne_bytes()),
                u16::from_be(port as u16)
            )
        };
        let v6 = |ip: [u8; 16], scope: u32, port: u32| {
            std::net::SocketAddrV6::new(
                Ipv6Addr::from(ip),
                u16::from_be(port as u16),
                0,
                u32::from_be(scope),
            )
            .to_string()
        };
        let mut append = |pid, local: String, remote: String, state: &str| {
            if (listeners_only && state == "LISTENING")
                || (!listeners_only && is_local_binding(&local))
            {
                rows.push(NetRow {
                    protocol: if tcp { "TCP".into() } else { "UDP".into() },
                    local,
                    remote,
                    state: state.into(),
                    pid,
                });
            }
        };
        match (tcp, family) {
            (true, AF_INET) => {
                for r in table!(MIB_TCPROW_OWNER_PID) {
                    append(
                        r.dwOwningPid,
                        v4(r.dwLocalAddr, r.dwLocalPort),
                        if r.dwState == 2 {
                            "0.0.0.0:0".into()
                        } else {
                            v4(r.dwRemoteAddr, r.dwRemotePort)
                        },
                        tcp_state(r.dwState),
                    );
                }
            }
            (true, _) => {
                for r in table!(MIB_TCP6ROW_OWNER_PID) {
                    append(
                        r.dwOwningPid,
                        v6(r.ucLocalAddr, r.dwLocalScopeId, r.dwLocalPort),
                        if r.dwState == 2 {
                            "[::]:0".into()
                        } else {
                            v6(r.ucRemoteAddr, r.dwRemoteScopeId, r.dwRemotePort)
                        },
                        tcp_state(r.dwState),
                    );
                }
            }
            (false, AF_INET) => {
                for r in table!(MIB_UDPROW_OWNER_PID) {
                    append(
                        r.dwOwningPid,
                        v4(r.dwLocalAddr, r.dwLocalPort),
                        "*:*".into(),
                        "LISTENING",
                    );
                }
            }
            (false, _) => {
                for r in table!(MIB_UDP6ROW_OWNER_PID) {
                    append(
                        r.dwOwningPid,
                        v6(r.ucLocalAddr, r.dwLocalScopeId, r.dwLocalPort),
                        "*:*".into(),
                        "LISTENING",
                    );
                }
            }
        }
    }
    Ok(rows)
}

fn tcp_state(state: u32) -> &'static str {
    match state {
        1 => "CLOSED",
        2 => "LISTENING",
        3 => "SYN_SENT",
        4 => "SYN_RECEIVED",
        5 => "ESTABLISHED",
        6 => "FIN_WAIT_1",
        7 => "FIN_WAIT_2",
        8 => "CLOSE_WAIT",
        9 => "CLOSING",
        10 => "LAST_ACK",
        11 => "TIME_WAIT",
        12 => "DELETE_TCB",
        _ => "UNKNOWN",
    }
}

fn parse_netstat() -> Result<Vec<NetRow>, String> {
    let output = run_command_with_timeout(
        Command::new(crate::network::system_executable("netstat.exe")?).arg("-ano"),
        COMMAND_TIMEOUT,
    )
    .map_err(|e| format!("执行 netstat 失败: {e}"))?;
    if !output.status.success() {
        return Err("netstat 返回非零状态".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut rows = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("TCP") && !line.starts_with("UDP") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let protocol = parts[0].to_string();
        let local = parts[1].to_string();
        if !is_local_binding(&local) {
            continue;
        }
        if protocol == "TCP" && parts.len() >= 5 {
            rows.push(NetRow {
                protocol,
                local,
                remote: parts[2].to_string(),
                state: parts[3].to_string(),
                pid: parts[4].parse().unwrap_or(0),
            });
        } else if protocol == "UDP" && parts.len() >= 4 {
            rows.push(NetRow {
                protocol,
                local,
                remote: parts[2].to_string(),
                state: "LISTENING".into(),
                pid: parts[3].parse().unwrap_or(0),
            });
        }
    }
    Ok(rows)
}

fn is_local_binding(addr: &str) -> bool {
    addr.parse::<std::net::SocketAddr>().is_ok_and(|a| {
        let ip = a.ip().to_canonical();
        ip.is_loopback() || ip.is_unspecified()
    })
}

fn load_excluded_ranges() -> Result<Vec<(u16, u16)>, String> {
    let cache = EXCLUDED_RANGES_CACHE.get_or_init(|| Mutex::new(None));
    let mut cache = cache
        .lock()
        .map_err(|_| "Reserved port range cache lock failed".to_string())?;
    if let Some((finished_at, ranges)) = cache.as_ref() {
        if finished_at.elapsed() <= EXCLUDED_RANGES_TTL {
            return Ok(ranges.clone());
        }
    }

    let ranges = query_excluded_ranges()?;
    *cache = Some((Instant::now(), ranges.clone()));
    Ok(ranges)
}

fn query_excluded_ranges() -> Result<Vec<(u16, u16)>, String> {
    let output = run_command_with_timeout(
        Command::new(crate::network::system_executable("netsh.exe")?).args([
            "interface",
            "ipv4",
            "show",
            "excludedportrange",
            "protocol=tcp",
        ]),
        COMMAND_TIMEOUT,
    )
    .map_err(|e| format!("执行 netsh 失败: {e}"))?;
    if !output.status.success() {
        return Err(format!("Windows 保留端口读取失败: {}", output.status));
    }
    parse_excluded_ranges(&String::from_utf8_lossy(&output.stdout))
}

fn parse_excluded_ranges(text: &str) -> Result<Vec<(u16, u16)>, String> {
    // netsh may print localized help or an error even on successful exit.
    // Only a recognizable table may report an empty set of exclusions.
    const INVALID: &str = "Windows 保留端口表格式无法确认";
    let mut ranges = Vec::new();
    let mut header = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('*') {
            continue;
        }
        if !header {
            let mut columns = line.split_whitespace();
            let divider = |s: &str| s.len() >= 3 && s.bytes().all(|b| b == b'-');
            header = columns.next().is_some_and(divider) && columns.next().is_some_and(divider);
            continue;
        }
        let mut fields = line.trim_end_matches('*').split_whitespace();
        let start = fields
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or(INVALID)?;
        let end = fields
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or(INVALID)?;
        if start == 0 || start > end || fields.next().is_some() {
            return Err(INVALID.into());
        }
        ranges.push((start, end));
    }
    if !header {
        return Err(INVALID.into());
    }
    Ok(ranges)
}

fn build_process_cache() -> HashMap<u32, String> {
    process_names().unwrap_or_else(|error| {
        logging::warn(error);
        HashMap::new()
    })
}

pub(crate) fn process_names() -> Result<HashMap<u32, String>, String> {
    let mut map = HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|error| format!("Process snapshot: {error}"))?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let first = Process32FirstW(snapshot, &mut entry);
        if first.is_ok() {
            loop {
                let name = String::from_utf16_lossy(
                    &entry
                        .szExeFile
                        .iter()
                        .take_while(|&&c| c != 0)
                        .copied()
                        .collect::<Vec<_>>(),
                );
                map.insert(entry.th32ProcessID, name);
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        first.map_err(|error| format!("Read process snapshot: {error}"))?;
    }
    Ok(map)
}

fn process_name(pid: u32, cache: &HashMap<u32, String>) -> Option<String> {
    cache.get(&pid).cloned()
}

struct ProcessHandle(HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

impl ProcessHandle {
    fn open(pid: u32, rights: PROCESS_ACCESS_RIGHTS) -> Result<Self, String> {
        unsafe { OpenProcess(rights, false, pid) }
            .map(Self)
            .map_err(|error| format!("无法访问进程 (PID {pid}): {error}"))
    }

    fn creation_time(&self) -> Result<u64, String> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let mut critical = windows::core::BOOL::default();
        unsafe {
            IsProcessCritical(self.0, &mut critical)
                .map_err(|error| format!("无法确认系统关键进程状态: {error}"))?;
            if critical.as_bool() {
                return Err("不可结束系统关键进程".into());
            }
            GetProcessTimes(self.0, &mut created, &mut exited, &mut kernel, &mut user)
                .map_err(|error| format!("无法核实进程启动时间: {error}"))?;
        }
        Ok(ticks(created))
    }
}

fn still_owns_target(
    target: &ReleaseTarget,
    created: u64,
    current_rows: &[NetRow],
    excluded: &[(u16, u16)],
) -> bool {
    created != 0
        && created == target.created
        && !current_rows
            .iter()
            .any(|r| r.pid == target.row.pid && is_reserved(r, excluded))
        && current_rows.contains(&target.row)
}

fn terminate_verified(targets: &[ReleaseTarget], excluded: &[(u16, u16)]) -> Result<(), String> {
    let target = targets.first().ok_or("请重新扫描端口")?;
    let pid = target.row.pid;
    if pid <= 4 || pid == std::process::id() || is_protected_process(&target.name) {
        return Err(format!("不可结束受保护进程 (PID {pid})"));
    }
    // Keep the same handle from identity validation through termination.
    // A PID recycled after validation must never redirect the operation.
    let handle = ProcessHandle::open(
        pid,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
    )?;
    let rows = socket_rows()?;
    let created = handle.creation_time()?;
    if !targets
        .iter()
        .any(|t| still_owns_target(t, created, &rows, excluded))
    {
        return Err(format!(
            "{} (PID {pid}) 的进程或端口已变化，未结束进程，请重新扫描",
            target.name
        ));
    }
    unsafe {
        TerminateProcess(handle.0, 1)
            .map_err(|error| format!("结束进程失败 (PID {pid}): {error}"))?;
        if WaitForSingleObject(handle.0, 5_000) != WAIT_OBJECT_0 {
            return Err(format!("进程未在预期时间内退出 (PID {pid})"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ipv4_and_ipv6_ports() {
        assert_eq!(parse_port("127.0.0.1:55555"), Some(55555));
        assert_eq!(parse_port("[::1]:5173"), Some(5173));
        assert_eq!(parse_port("[::]:65535"), Some(65535));
        assert_eq!(parse_port("[::]:65536"), None);
    }

    #[test]
    fn loopback_aliases_and_native_mapped_addresses_are_local_only() {
        for local in [
            "127.0.0.2:3000",
            "[::ffff:127.0.0.4]:8080",
            "[::1]:80",
            "0.0.0.0:80",
        ] {
            assert!(is_local_binding(local));
        }
        for foreign in [
            "127.0.0.1:99999",
            "192.168.1.1:3000",
            "[::ffff:10.0.0.1]:8080",
        ] {
            assert!(!is_local_binding(foreign));
        }
    }

    #[test]
    fn localized_empty_tables_are_distinct_from_missing_or_corrupt_evidence() {
        let header = "开始端口    结束端口\r\n----------    --------\r\n";
        assert_eq!(parse_excluded_ranges(header).unwrap(), vec![]);
        assert_eq!(
            parse_excluded_ranges(&format!(
                "{header}  80   80 *\r\n  443 444*\r\n* - 管理员排除"
            ))
            .unwrap(),
            [(80, 80), (443, 444)]
        );
        for bad in ["", "Access denied", "Unrecognized option: 1 2", "1 2"] {
            assert!(parse_excluded_ranges(bad).is_err());
        }
        for bad in ["1", "0 10", "20 19", "1 65536", "100 200 300", "error"] {
            assert!(parse_excluded_ranges(&format!("{header}1 10\n{bad}")).is_err());
        }
    }

    #[test]
    fn only_known_development_tools_are_batch_candidates() {
        assert!(is_releasable_process("node.exe", 123, 1));
        assert!(!is_releasable_process("chrome.exe", 123, 1));
        assert!(!is_releasable_process("zerotick.exe", 123, 1));
        assert!(!is_releasable_process("vite.exe", 123, 123));
    }

    #[test]
    fn release_rejects_recycled_pid_rebound_address_and_new_reservation() {
        let mut row = NetRow {
            protocol: "TCP".into(),
            local: "127.0.0.1:5173".into(),
            remote: "0.0.0.0:0".into(),
            state: tcp_state(2).into(),
            pid: 123,
        };
        let target = ReleaseTarget {
            row: row.clone(),
            name: "node.exe".into(),
            created: 99,
            batch: true,
        };
        let current = std::slice::from_ref(&row);
        assert!(still_owns_target(&target, 99, current, &[]));
        assert!(!still_owns_target(&target, 100, current, &[]));
        assert!(!still_owns_target(&target, 99, current, &[(5100, 5200)]));
        let mut additional = row.clone();
        additional.local = "0.0.0.0:5500".into();
        let mut simultaneous = [row.clone(), additional];
        assert!(!still_owns_target(
            &target,
            99,
            &simultaneous,
            &[(5500, 5600)]
        ));
        simultaneous[1].pid += 1;
        assert!(still_owns_target(
            &target,
            99,
            &simultaneous,
            &[(5500, 5600)]
        ));
        row.local = "[::1]:5173".into();
        assert!(!still_owns_target(&target, 99, &[row], &[]));
    }

    #[test]
    fn batch_only_covers_listening_tcp_not_udp_or_established_connections() {
        let mut row = NetRow {
            protocol: "TCP".into(),
            local: "127.0.0.1:5173".into(),
            remote: "0.0.0.0:0".into(),
            state: tcp_state(2).into(),
            pid: 123,
        };
        let cache = HashMap::from([(123, "node.exe".to_string())]);
        let reserved = [(5100, 5200)];
        assert!(build_entry(&row, &[], 999, &cache).can_release);
        assert!(!build_entry(&row, &reserved, 999, &cache).can_terminate);
        row.state = tcp_state(5).into();
        assert!(!build_entry(&row, &[], 999, &cache).can_release);
        row.protocol = "UDP".into();
        row.state = "LISTENING".into();
        let datagram = build_entry(&row, &reserved, 999, &cache);
        assert!(!datagram.can_release);
        assert!(datagram.can_terminate);
    }

    #[test]
    fn ordinary_process_is_manual_only() {
        let row = NetRow {
            protocol: "TCP".into(),
            local: "127.0.0.1:8080".into(),
            remote: "0.0.0.0:0".into(),
            state: "LISTENING".into(),
            pid: 123,
        };
        let cache = HashMap::from([(123, "chrome.exe".to_string())]);
        let entry = build_entry(&row, &[], 999, &cache);
        assert_eq!(entry.category, "in_use");
        assert!(!entry.can_release);
        assert!(entry.can_terminate);
    }

    #[test]
    fn protected_process_has_no_termination_action() {
        let row = NetRow {
            protocol: "TCP".into(),
            local: "0.0.0.0:135".into(),
            remote: "0.0.0.0:0".into(),
            state: "LISTENING".into(),
            pid: 456,
        };
        let cache = HashMap::from([(456, "svchost.exe".to_string())]);
        let entry = build_entry(&row, &[], 999, &cache);
        assert!(!entry.can_release);
        assert!(!entry.can_terminate);
    }

    #[test]
    fn time_wait_is_informational_not_a_fake_release_action() {
        let row = NetRow {
            protocol: "TCP".into(),
            local: "127.0.0.1:55555".into(),
            remote: "127.0.0.1:60000".into(),
            state: "TIME_WAIT".into(),
            pid: 0,
        };
        let entry = build_entry(&row, &[], 999, &HashMap::new());
        assert_eq!(entry.category, "time_wait");
        assert!(!entry.can_release);
        assert!(!entry.can_terminate);
        assert!(entry.connection_key.is_none());
    }
}
