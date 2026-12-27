//! Task 3：BSOD 事后追溯 — 转储分析、根因推断与修复

use crate::events::{BsodAlertEvent, BsodFixAction};
use crate::notify;
use crate::settings;
use crate::tray::{self, TrayLevel};
use crate::utils::{command, logging, wmi_runner};
mod eventlog;
use chrono::{DateTime, Duration, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration as StdDuration;
use tauri::{AppHandle, Emitter};

const ALERT_WINDOW: Duration = Duration::hours(24);
const SYSTEM_REPAIR_TIMEOUT: StdDuration = StdDuration::from_secs(2 * 60 * 60);
static SEEN_STORE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct BsodReport {
    pub dump_path: PathBuf,
    pub modified_at: Option<DateTime<Local>>,
    pub is_recent: bool,
    pub bugcheck_code: Option<String>,
    pub faulting_driver: Option<String>,
    pub event_message: Option<String>,
    debugger_evidence: Option<DebuggerEvidence>,
}

#[derive(Debug, Clone)]
struct BsodAnalysis {
    code_name: Option<String>,
    analysis_id: String,
    analysis_kind: String,
    root_cause: String,
    fixes: Vec<BsodFixAction>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct DebuggerEvidence {
    debugger: String,
    bugcheck_code: Option<String>,
    module: Option<String>,
    image: Option<String>,
    failure_bucket: Option<String>,
    stack_summary: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SeenDump {
    path: String,
    modified_at: i64,
    debugger_attempted: bool,
    debugger_evidence: Option<DebuggerEvidence>,
}

#[derive(Debug, Deserialize)]
struct NtLogEvent {
    #[serde(rename = "RecordNumber")]
    record_number: Option<u32>,
    #[serde(rename = "InsertionStrings")]
    insertion_strings: Option<Vec<String>>,
    #[serde(rename = "EventCode")]
    event_code: Option<u32>,
    #[serde(rename = "Message")]
    message: Option<String>,
    #[serde(rename = "TimeGenerated")]
    time_generated: Option<String>,
    #[serde(rename = "SourceName")]
    source_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct BugcheckEvent {
    record_id: Option<u32>,
    code: Option<String>,
    driver: Option<String>,
    message: Option<String>,
    occurred_at: Option<DateTime<Utc>>,
}

pub fn init_seen_store(path: PathBuf) {
    let _ = SEEN_STORE.set(path);
}

/// 启动时扫描 Minidump 并通过 Tauri Event 推送
pub fn startup_scan_emit(app: &AppHandle) {
    match analyze_latest_dump() {
        Ok(Some(report)) => {
            if should_log_report(&report) {
                emit_report(&report);
            }
            emit_bsod_event(app, &report);
        }
        Ok(None) => logging::info("Minidump 目录无 .dmp 文件，跳过 BSOD 追溯"),
        Err(e) => logging::error(format!("BSOD 扫描失败: {e}")),
    }
}

pub fn report_to_event(report: &BsodReport) -> BsodAlertEvent {
    let module = report
        .debugger_evidence
        .as_ref()
        .and_then(|evidence| evidence.image.as_deref().or(evidence.module.as_deref()));
    let analysis = build_analysis(report.bugcheck_code.as_deref(), module);
    BsodAlertEvent {
        timestamp: Local::now().to_rfc3339(),
        is_recent: report.is_recent,
        dump_path: report.dump_path.display().to_string(),
        dump_time: report
            .modified_at
            .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string()),
        bugcheck_code: report.bugcheck_code.clone(),
        code_name: analysis.code_name,
        analysis_id: analysis.analysis_id,
        analysis_kind: analysis.analysis_kind,
        faulting_driver: report.faulting_driver.clone(),
        faulting_module: module.map(str::to_string),
        stack_summary: report
            .debugger_evidence
            .as_ref()
            .and_then(|evidence| evidence.stack_summary.clone()),
        debugger: report
            .debugger_evidence
            .as_ref()
            .map(|evidence| evidence.debugger.clone()),
        failure_bucket: report
            .debugger_evidence
            .as_ref()
            .and_then(|evidence| evidence.failure_bucket.clone()),
        root_cause: Some(analysis.root_cause),
        fixes: analysis.fixes,
        message: report.event_message.clone(),
    }
}

fn emit_bsod_event(app: &AppHandle, report: &BsodReport) {
    let event = report_to_event(report);
    if let Err(e) = app.emit("bsod-alert", &event) {
        logging::error(format!("emit bsod-alert 失败: {e}"));
    }
    if report.is_recent {
        let reason = report
            .bugcheck_code
            .clone()
            .unwrap_or_else(|| "BSOD".into());
        tray::set_level(app, TrayLevel::Critical, &reason);
        let body = event
            .root_cause
            .clone()
            .or_else(|| report.event_message.clone())
            .unwrap_or_else(|| format!("BugCheck {reason}"));
        notify::send_if_background(
            app,
            &crate::i18n::notify_bsod_title(&settings::get().locale),
            &body,
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
enum EventRelation {
    Related,
    Newer,
    Unrelated,
}

fn event_relation(event: &BugcheckEvent, path: &Path, modified: DateTime<Utc>) -> EventRelation {
    let Some(occurred) = event.occurred_at else {
        return EventRelation::Unrelated;
    };
    let delta = occurred.signed_duration_since(modified);
    // Event 1001 is normally written after reboot. Never join different named dumps.
    let message = event
        .message
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let different_dump = message.contains(".dmp")
        && !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let name = name.to_ascii_lowercase();
                // A short filename can be a suffix of another crash dump.
                message.match_indices(&name).any(|(index, _)| {
                    let prefix = message[..index].chars().next_back();
                    let suffix = message[index + name.len()..].chars().next();
                    let filename_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
                    !prefix.is_some_and(filename_char)
                        && !suffix.is_some_and(filename_char)
                        && !message[..index].ends_with('.')
                        && !message[index + name.len()..]
                            .strip_prefix('.')
                            .is_some_and(|s| s.starts_with(filename_char))
                })
            });
    if !different_dump && delta >= -Duration::minutes(1) && delta <= Duration::minutes(10) {
        EventRelation::Related
    } else if delta > Duration::zero() {
        EventRelation::Newer
    } else {
        EventRelation::Unrelated
    }
}

fn reject_conflicting_event(event: &mut BugcheckEvent, debugger_code: Option<&str>) {
    if debugger_code
        .zip(event.code.as_deref())
        .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
    {
        *event = BugcheckEvent::default();
    }
}

fn is_recent_crash(time: DateTime<Utc>) -> bool {
    (Duration::zero()..ALERT_WINDOW).contains(&Utc::now().signed_duration_since(time))
}

pub fn analyze_latest_dump() -> Result<Option<BsodReport>, String> {
    let latest = windows_dir().and_then(|dir| {
        let dump_dir = dir.join("Minidump");
        match dump_dir.try_exists() {
            Ok(true) => find_latest_dump(&dump_dir),
            Ok(false) => Ok(None),
            Err(error) => Err(format!("无法访问 Minidump 目录: {error}")),
        }
    });
    let event = query_bugcheck_event();
    let mut event_info = match event {
        Ok(info) => info,
        Err(error) if matches!(latest, Ok(Some(_))) => {
            logging::warn(format!("BugCheck 事件查询失败: {error}"));
            BugcheckEvent::default()
        }
        Err(error) => return Err(error),
    };
    let mut latest = match latest {
        Ok(value) => value,
        Err(error)
            if event_info.code.is_some()
                || event_info.occurred_at.is_some()
                || event_info.message.is_some() =>
        {
            logging::warn(error);
            None
        }
        Err(error) => return Err(error),
    };
    if let Some((path, modified)) = &latest {
        match event_relation(&event_info, path, *modified) {
            EventRelation::Newer => latest = None,
            EventRelation::Unrelated => event_info = BugcheckEvent::default(),
            EventRelation::Related => {}
        }
    }
    let Some((path, modified_utc)) = latest else {
        if event_info.code.is_none()
            && event_info.message.is_none()
            && event_info.occurred_at.is_none()
        {
            return Ok(None);
        }
        let is_recent = event_info.occurred_at.is_some_and(is_recent_crash);
        return Ok(Some(BsodReport {
            dump_path: PathBuf::new(),
            modified_at: event_info.occurred_at.map(DateTime::<Local>::from),
            is_recent,
            bugcheck_code: event_info.code,
            faulting_driver: event_info.driver,
            event_message: event_info.message,
            debugger_evidence: None,
        }));
    };
    let modified_at: DateTime<Local> = modified_utc.into();
    let is_recent = is_recent_crash(modified_utc);
    let cached = (!is_recent)
        .then(|| load_seen_dump(&path, modified_at.timestamp_millis()))
        .flatten();
    let debugger_evidence = match cached {
        Some(seen) if seen.debugger_evidence.is_some() => seen.debugger_evidence,
        _ => analyze_dump_with_debugger(&path),
    };
    reject_conflicting_event(
        &mut event_info,
        debugger_evidence
            .as_ref()
            .and_then(|e| e.bugcheck_code.as_deref()),
    );
    let bugcheck_code = debugger_evidence
        .as_ref()
        .and_then(|evidence| evidence.bugcheck_code.clone())
        .or(event_info.code);
    let faulting_driver = debugger_evidence
        .as_ref()
        .and_then(|evidence| {
            evidence
                .image
                .as_deref()
                .or(evidence.module.as_deref())
                .filter(|name| name.to_ascii_lowercase().ends_with(".sys"))
                .map(str::to_string)
        })
        .or(event_info.driver);
    Ok(Some(BsodReport {
        dump_path: path,
        modified_at: Some(modified_at),
        is_recent,
        bugcheck_code,
        faulting_driver,
        event_message: event_info.message,
        debugger_evidence,
    }))
}

pub fn apply_repairs(fix_ids: Vec<String>) -> Result<Vec<String>, String> {
    if !crate::utils::elevated::is_elevated() {
        return Err("bsod_repair:admin_required".into());
    }
    static REPAIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = REPAIR_LOCK
        .try_lock()
        .map_err(|_| "BSOD 系统检查正在运行")?;
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in fix_ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let result = match id.as_str() {
            "scan_devices" => rescan_hardware(),
            "check_image" => run_dism_check_health(),
            "chkdsk_scan" => run_chkdsk_scan(),
            "sfc_verify" => run_sfc_verify(),
            _ => continue,
        };
        match result {
            Ok(message) => results.push(format!("✓ {message}")),
            Err(error) => results.push(format!("✗ {id}: {error}")),
        }
    }
    if results.is_empty() {
        return Err("没有可执行的修复项".into());
    }
    Ok(results)
}

fn windows_dir() -> Result<PathBuf, String> {
    use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut path = [0u16; 261];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut path)) } as usize;
    if len == 0 || len >= path.len() {
        return Err("无法定位 Windows 系统目录".into());
    }
    use std::os::windows::ffi::OsStringExt;
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&path[..len])))
}

fn rescan_hardware() -> Result<String, String> {
    let scan = crate::devices::rescan()?;
    if scan.success {
        Ok("Windows 已完成硬件重新扫描".into())
    } else {
        Err(format!("Windows 未能完成硬件重新扫描 ({})", scan.details))
    }
}

fn run_dism_check_health() -> Result<String, String> {
    run_maintenance(
        "DISM.exe",
        &["/Online", "/Cleanup-Image", "/RestoreHealth"],
        "DISM 组件存储修复",
        &[0],
    )
}

fn run_chkdsk_scan() -> Result<String, String> {
    let drive = system_drive(&windows_dir()?).ok_or("无法确认系统盘")?;
    run_maintenance(
        "chkdsk.exe",
        &[&drive, "/scan"],
        "CHKDSK 系统卷扫描",
        &[0, 1],
    )
}

fn system_drive(path: &Path) -> Option<String> {
    use std::path::{Component, Prefix};
    if !path.is_absolute() {
        return None;
    }
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) if letter.is_ascii_alphabetic() => {
            Some(format!("{}:", char::from(letter)))
        }
        _ => None,
    }
}

fn run_sfc_verify() -> Result<String, String> {
    run_maintenance("sfc.exe", &["/scannow"], "SFC 系统文件检查", &[0])
}

fn run_maintenance(
    exe: &str,
    args: &[&str],
    label: &str,
    success_codes: &[i32],
) -> Result<String, String> {
    // Run the actual utility so the timeout governs it, not an intermediary shell.
    let result = command::run_command_with_timeout(
        Command::new(windows_dir()?.join("System32").join(exe)).args(args),
        SYSTEM_REPAIR_TIMEOUT,
    )?;
    let exit_code = result.status.code().unwrap_or(-1);
    let detail = summarize_command_output(&format!(
        "{}\n{}",
        command::decode_os_text(&result.stdout),
        command::decode_os_text(&result.stderr)
    ));
    if success_codes.contains(&exit_code) {
        if !detail.is_empty() {
            logging::info(format!("{label}输出: {detail}"));
        }
        Ok(format!("{label}已完成"))
    } else {
        if !detail.is_empty() {
            logging::warn(format!("{label}失败（退出码 {exit_code}）: {detail}"));
        }
        Err(format!(
            "{label}失败（退出码 {exit_code}），详细信息已写入诊断日志"
        ))
    }
}

fn summarize_command_output(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let start = lines.len().saturating_sub(4);
    let mut summary = lines[start..].join(" ");
    if summary.chars().count() > 600 {
        summary = summary.chars().take(597).collect::<String>() + "…";
    }
    summary
}

fn build_analysis(code: Option<&str>, driver: Option<&str>) -> BsodAnalysis {
    let normalized = code.map(normalize_bugcheck);
    let (code_name, root_cause, mut fixes) = match normalized.as_deref() {
        Some("0x0000000A") => (
            Some("IRQL_NOT_LESS_OR_EQUAL"),
            "内核或驱动在无效内存地址上执行操作，常见于驱动冲突、超频或内存故障。",
            base_fixes(true),
        ),
        Some("0x0000001E") => (
            Some("KMODE_EXCEPTION_NOT_HANDLED"),
            "内核模式代码抛出未处理异常，多为驱动或杀毒/虚拟化软件冲突。",
            base_fixes(true),
        ),
        Some("0x0000003B") => (
            Some("SYSTEM_SERVICE_EXCEPTION"),
            "系统服务执行时发生异常，常见于损坏的驱动或系统文件。",
            base_fixes(true),
        ),
        Some("0x00000050") => (
            Some("PAGE_FAULT_IN_NONPAGED_AREA"),
            "访问了无效的不可分页内存，可能由驱动、内存条或磁盘故障引起。",
            base_fixes(true),
        ),
        Some("0x0000007E") => (
            Some("SYSTEM_THREAD_EXCEPTION_NOT_HANDLED"),
            "系统线程未处理异常，多见于显卡/存储/网络驱动。",
            base_fixes(true),
        ),
        Some("0x0000007A") => (
            Some("KERNEL_DATA_INPAGE_ERROR"),
            "无法将所需数据读入内存，常见于硬盘/线缆/存储驱动问题。",
            vec![fix("chkdsk_scan", true), fix("check_image", true)],
        ),
        Some("0x000000D1") => (
            Some("DRIVER_IRQL_NOT_LESS_OR_EQUAL"),
            "驱动在过高的中断级别访问了无效内存，几乎总是驱动程序问题。",
            base_fixes(true),
        ),
        Some("0x000000EF") => (
            Some("CRITICAL_PROCESS_DIED"),
            "关键系统进程意外退出，可能由驱动、系统文件损坏或恶意软件导致。",
            base_fixes(true),
        ),
        Some("0x00000109") => (
            Some("CRITICAL_STRUCTURE_CORRUPTION"),
            "关键内核数据结构损坏，常见于驱动或硬盘/内存硬件故障。",
            base_fixes(true),
        ),
        Some("0x00000133") => (
            Some("DPC_WATCHDOG_VIOLATION"),
            "延迟过程调用超时，常见于驱动挂起、固件或存储/网卡驱动问题。",
            base_fixes(true),
        ),
        Some("0x00000139") => (
            Some("KERNEL_SECURITY_CHECK_FAILURE"),
            "内核安全检查失败，多见于驱动越界写或内存损坏。",
            base_fixes(true),
        ),
        Some("0x0000009F") => (
            Some("DRIVER_POWER_STATE_FAILURE"),
            "驱动电源状态切换失败，常见于笔记本睡眠/唤醒或 USB/显卡驱动。",
            base_fixes(true),
        ),
        _ => (
            None,
            "系统记录了蓝屏转储。请结合错误码、驱动与下方修复项进一步排查。",
            base_fixes(false),
        ),
    };

    let mut root_cause = root_cause.to_string();
    if let Some(name) = code_name {
        root_cause = format!("{root_cause}（{name}）");
    }
    let analysis_kind = if let Some(module) =
        driver.filter(|module| is_specific_fault_module(module))
    {
        root_cause = format!(
            "WinDbg/DbgEng 的 !analyze -v 与调用栈取得模块证据：{module}。错误类型背景：{root_cause}"
        );
        if is_driver_module(module) {
            fixes.push(fix("review_faulting_driver", false));
            fixes.push(fix("scan_devices", true));
        }
        "root_cause"
    } else {
        "error_type"
    };

    BsodAnalysis {
        code_name: code_name.map(str::to_string),
        analysis_id: code_name
            .map(|name| name.to_ascii_lowercase())
            .unwrap_or_else(|| "unknown".into()),
        analysis_kind: analysis_kind.into(),
        root_cause,
        fixes,
    }
}

fn fix(id: &str, automatic: bool) -> BsodFixAction {
    BsodFixAction {
        id: id.into(),
        automatic,
    }
}

fn base_fixes(_driver_likely: bool) -> Vec<BsodFixAction> {
    vec![
        fix("check_image", true),
        fix("sfc_verify", true),
        fix("chkdsk_scan", true),
    ]
}

fn is_driver_module(module: &str) -> bool {
    let lower = module.to_ascii_lowercase();
    lower.ends_with(".sys") && !matches!(lower.as_str(), "ntoskrnl.exe" | "ntkrnlmp.exe")
}

fn is_specific_fault_module(module: &str) -> bool {
    !matches!(
        module.trim().to_ascii_lowercase().as_str(),
        "" | "nt"
            | "ntoskrnl"
            | "ntoskrnl.exe"
            | "ntkrnlmp"
            | "ntkrnlmp.exe"
            | "memory_corruption"
            | "unknown"
            | "unknown_image"
            | "unknown_module"
    )
}

fn normalize_bugcheck(code: &str) -> String {
    let c = code.trim().to_uppercase();
    let hex = c.strip_prefix("0X").unwrap_or(&c);
    if let Ok(n) = u32::from_str_radix(hex, 16) {
        return format!("0x{:08X}", n);
    }
    c
}

fn find_latest_dump(dir: &Path) -> Result<Option<(PathBuf, DateTime<Utc>)>, String> {
    let mut best: Option<(PathBuf, DateTime<Utc>)> = None;
    let entries = std::fs::read_dir(dir).map_err(|e| format!("无法读取 Minidump 目录: {e}"))?;
    let mut failure = None;
    for item in entries {
        let entry = match item {
            Ok(entry) => entry,
            Err(error) => {
                failure = Some(error.to_string());
                continue;
            }
        };
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dmp"))
        {
            continue;
        }
        let modified = match entry.metadata() {
            Ok(meta) if meta.is_file() && meta.len() > 0 => meta.modified(),
            Ok(meta) if !meta.is_file() => continue,
            Ok(_) => {
                failure = Some("转储文件为空".to_string());
                continue;
            }
            Err(error) => Err(error),
        };
        let modified = match modified {
            Ok(time) => time,
            Err(error) => {
                failure = Some(error.to_string());
                continue;
            }
        };
        let modified_utc: DateTime<Utc> = modified.into();
        if best.as_ref().is_none_or(|(_, t)| modified_utc > *t) {
            best = Some((path, modified_utc));
        }
    }
    if let Some(error) = failure {
        let reason = format!("Minidump 目录读取不完整: {error}");
        if best.is_none() {
            return Err(reason);
        }
        logging::warn(reason);
    }
    Ok(best)
}

fn query_bugcheck_event() -> Result<BugcheckEvent, String> {
    match eventlog::latest() {
        Ok(mut event) => {
            if let Some(id) = event.record_id.filter(|_| event.code.is_none()) {
                // A localized publisher may lack message resources. A previous
                // crash must never supply a code for this event.
                match query_wmi_event(Some(id)) {
                    Ok(other) if same_record(&event, &other) && other.code.is_some() => {
                        event.code = other.code;
                        event.driver = other.driver.or(event.driver);
                        event.message = other.message.or(event.message);
                    }
                    Err(error) => logging::warn(format!("BugCheck WMI supplement: {error}")),
                    _ => {}
                }
            }
            Ok(event)
        }
        Err(native) => {
            logging::warn(format!("Windows Event Log BugCheck query failed: {native}"));
            query_wmi_event(None)
                .map_err(|error| format!("BugCheck Event Log: {native}; WMI: {error}"))
        }
    }
}

fn same_record(a: &BugcheckEvent, b: &BugcheckEvent) -> bool {
    a.record_id.is_some()
        && a.record_id == b.record_id
        && matches!((a.occurred_at,b.occurred_at),(Some(left),Some(right)) if left.timestamp()==right.timestamp())
}

fn query_wmi_event(record: Option<u32>) -> Result<BugcheckEvent, String> {
    wmi_runner::run(move |wmi| {
        let mut query =
            "SELECT RecordNumber, EventCode, Message, TimeGenerated, SourceName, InsertionStrings \
         FROM Win32_NTLogEvent WHERE Logfile='System' AND EventCode=1001"
                .to_owned();
        if let Some(id) = record {
            query.push_str(&format!(" AND RecordNumber={id}"));
        }
        wmi.raw_query(query)
    })
    .and_then(select_wmi_event)
}

fn select_wmi_event(events: Vec<NtLogEvent>) -> Result<BugcheckEvent, String> {
    let mut candidates: Vec<_> = events
        .into_iter()
        .filter(|event| {
            event.event_code == Some(1001) && is_bugcheck_event_source(event.source_name.as_deref())
        })
        .map(|event| {
            (
                event.time_generated.as_deref().and_then(parse_wmi_datetime),
                event,
            )
        })
        .collect();
    // Do not silently classify a missing/unreadable timestamp as older. First
    // remove only records known to be older by time, then use the System
    // log's wrapping record sequence for unknown times and timestamp ties.
    let newest_time = candidates.iter().filter_map(|(time, _)| *time).max();
    candidates.retain(|(time, _)| time.is_none() || *time == newest_time);
    if candidates.is_empty() {
        return Ok(BugcheckEvent::default());
    }
    let newer =
        |i: usize, j: usize| match (candidates[i].1.record_number, candidates[j].1.record_number) {
            (Some(a), Some(b)) => a != b && a.wrapping_sub(b) < (1u32 << 31),
            _ => false,
        };
    let winner = (1..candidates.len()).fold(0, |best, i| if newer(i, best) { i } else { best });
    // Reject missing identifiers, duplicate identifiers and ambiguous wraps.
    // A pairwise comparator alone would depend on the WMI row order.
    if (0..candidates.len()).any(|i| i != winner && !newer(winner, i)) {
        return Err(
            "BugCheck event order cannot be established from times and record numbers".into(),
        );
    }
    let (time, event) = candidates.swap_remove(winner);
    let result = event_evidence(
        event.record_number,
        time,
        event.message,
        event.insertion_strings.map(|fields| fields.join("\n")),
    );
    if result.occurred_at.is_none() && result.message.is_none() {
        return Err("BugCheck record has neither a readable timestamp nor event details".into());
    }
    Ok(result)
}

fn event_evidence(
    record_id: Option<u32>,
    occurred_at: Option<DateTime<Utc>>,
    message: Option<String>,
    raw: Option<String>,
) -> BugcheckEvent {
    let mut text = message.filter(|s| !s.trim().is_empty());
    let mut code = text.as_deref().and_then(parse_bugcheck_code);
    if code.is_none() {
        if let Some(raw) = raw.filter(|s| !s.trim().is_empty()) {
            code = parse_bugcheck_code(&raw);
            text = Some(match text {
                Some(original) if original != raw => format!("{original}\n{raw}"),
                _ => raw,
            });
        }
    }
    if code.is_none() {
        logging::warn("BugCheck event found without a readable stop code");
    }
    BugcheckEvent {
        record_id,
        occurred_at,
        code,
        driver: text.as_deref().and_then(parse_faulting_driver),
        message: text,
    }
}

fn is_bugcheck_event_source(source: Option<&str>) -> bool {
    source.is_some_and(|value| {
        let normalized = value.to_ascii_lowercase();
        normalized == "bugcheck" || normalized == "microsoft-windows-wer-systemerrorreporting"
    })
}

fn parse_wmi_datetime(value: &str) -> Option<DateTime<Utc>> {
    let local = if value.get(14..21)? == ".******" {
        NaiveDateTime::parse_from_str(value.get(..14)?, "%Y%m%d%H%M%S").ok()?
    } else {
        NaiveDateTime::parse_from_str(value.get(..21)?, "%Y%m%d%H%M%S%.6f").ok()?
    };
    let sign = value.as_bytes().get(21).copied();
    let offset_minutes = value.get(22..25)?.parse::<i32>().ok()?;
    let offset_seconds = offset_minutes.checked_mul(60)?;
    let offset = match sign {
        Some(b'+') => FixedOffset::east_opt(offset_seconds)?,
        Some(b'-') => FixedOffset::west_opt(offset_seconds)?,
        _ => return None,
    };
    offset
        .from_local_datetime(&local)
        .single()
        .map(|time| time.with_timezone(&Utc))
}

fn parse_bugcheck_code(message: &str) -> Option<String> {
    let bytes = message.as_bytes();
    for index in 0..bytes.len().saturating_sub(2) {
        if bytes[index] != b'0' || !matches!(bytes[index + 1], b'x' | b'X') {
            continue;
        }
        let start = index + 2;
        let mut end = start;
        while end < bytes.len() && end - start < 8 && bytes[end].is_ascii_hexdigit() {
            end += 1;
        }
        if bytes.get(end).is_some_and(u8::is_ascii_hexdigit) {
            // A 64-bit address is not a 32-bit stop code.
            return None;
        }
        if end > start {
            return Some(normalize_bugcheck(&message[index..end]));
        }
    }
    None
}

fn parse_faulting_driver(message: &str) -> Option<String> {
    // The markers are ASCII. Unicode case folding may change byte offsets
    // before the marker and invalidate a slice into the original text.
    let lower = message.to_ascii_lowercase();
    for marker in [
        "probably caused by",
        "faulting driver",
        "fault bucket",
        "image name",
        "image_name",
        "故障驱动程序",
        "故障驅動程式",
    ] {
        if let Some(pos) = lower.find(marker) {
            let rest = &message[pos + marker.len()..];
            if let Some(drv) = rest.lines().next().and_then(extract_sys_name) {
                return Some(drv);
            }
        }
    }
    // Keep standalone insertion data, but an arbitrary path or a driver
    // listed elsewhere in a message does not prove fault attribution.
    if message.split_whitespace().count() == 1 {
        extract_sys_name(message)
    } else {
        None
    }
}

fn extract_sys_name(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
        let file = cleaned.rsplit(['\\', '/']).next().unwrap_or_default();
        if file.len() > 4 && file.to_ascii_lowercase().ends_with(".sys") {
            return Some(file.to_ascii_lowercase());
        }
    }
    None
}

fn analyze_dump_with_debugger(dump_path: &Path) -> Option<DebuggerEvidence> {
    let debugger = match find_cdb() {
        Some(path) => path,
        None => {
            logging::info("WinDbg/DbgEng 未安装，保留错误类型分析");
            return None;
        }
    };
    let symbol_cache = std::env::temp_dir().join("ZeroTickSymbols");
    let _ = std::fs::create_dir_all(&symbol_cache);
    let symbol_path = format!(
        "srv*{}*https://msdl.microsoft.com/download/symbols",
        symbol_cache.display()
    );
    let mut command = Command::new(&debugger);
    command
        .args(["-y", &symbol_path, "-z"])
        .arg(dump_path)
        .args([
            "-c",
            "!analyze -v; .echo ZEROTICK_STACK_BEGIN; kv 20; .echo ZEROTICK_STACK_END; q",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let debugger_timeout = StdDuration::from_secs(settings::get().bsod_debugger_timeout_secs);
    let output = match run_with_timeout(command, debugger_timeout) {
        Ok(output) => output,
        Err(error) => {
            logging::info(format!(
                "WinDbg/DbgEng 分析未完成，保留错误类型分析: {error}"
            ));
            return None;
        }
    };
    let text = String::from_utf8_lossy(&output).to_string();
    let evidence = parse_debugger_output(
        debugger
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cdb.exe"),
        &text,
    );
    if evidence.module.is_some() || evidence.image.is_some() {
        logging::info(format!(
            "WinDbg/DbgEng 分析完成，模块证据={}",
            evidence
                .image
                .as_deref()
                .or(evidence.module.as_deref())
                .unwrap_or("—")
        ));
    } else {
        logging::info("WinDbg/DbgEng 已运行，但未取得可验证的故障模块");
    }
    Some(evidence)
}

fn find_cdb() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for root in [
        std::env::var_os("ProgramFiles(x86)"),
        std::env::var_os("ProgramFiles"),
    ]
    .into_iter()
    .flatten()
    .filter(|root| Path::new(root).is_absolute())
    {
        for arch in ["x64", "x86", "arm64"] {
            candidates.push(
                PathBuf::from(&root)
                    .join("Windows Kits")
                    .join("10")
                    .join("Debuggers")
                    .join(arch)
                    .join("cdb.exe"),
            );
        }
    }
    if let Some(path) = candidates.into_iter().find(|path| path.is_file()) {
        return Some(path);
    }
    // Preserve non-ASCII installation paths. Do not implicitly search the
    // process working directory as where.exe does.
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("cdb.exe"))
        .find(|path| path.is_file())
}

fn run_with_timeout(mut command: Command, timeout: StdDuration) -> Result<Vec<u8>, String> {
    let result = command::run_command_with_timeout(&mut command, timeout)?;
    let mut output = result.stdout;
    output.extend_from_slice(&result.stderr);
    if !result.status.success() {
        return Err(format!(
            "调试器退出码 {}: {}",
            result.status.code().unwrap_or(-1),
            summarize_command_output(&String::from_utf8_lossy(&output))
        ));
    }
    Ok(output)
}

fn parse_debugger_output(debugger: &str, output: &str) -> DebuggerEvidence {
    DebuggerEvidence {
        debugger: debugger.to_string(),
        bugcheck_code: debugger_field(output, "BUGCHECK_CODE").and_then(|code| {
            let digits = code
                .strip_prefix("0x")
                .or_else(|| code.strip_prefix("0X"))
                .unwrap_or(&code);
            (matches!(digits.len(), 1..=8) && digits.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| normalize_bugcheck(digits))
        }),
        module: debugger_field(output, "MODULE_NAME"),
        image: debugger_field(output, "IMAGE_NAME"),
        failure_bucket: debugger_field(output, "FAILURE_BUCKET_ID"),
        stack_summary: summarize_stack(output),
    }
}

fn debugger_field(output: &str, field: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(field) {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        } else {
            None
        }
    })
}

fn summarize_stack(output: &str) -> Option<String> {
    let stack = output
        .split_once("ZEROTICK_STACK_BEGIN")?
        .1
        .split_once("ZEROTICK_STACK_END")?
        .0;
    let mut frames = Vec::new();
    for token in stack.split_whitespace().filter(|token| token.contains('!')) {
        let frame = token
            .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '!' | '_' | '.'))
            .split('+')
            .next()
            .unwrap_or("");
        if !frame.is_empty() && !frames.iter().any(|existing| existing == frame) {
            frames.push(frame.to_string());
        }
        if frames.len() == 8 {
            break;
        }
    }
    (!frames.is_empty()).then(|| frames.join(" → "))
}

fn should_log_report(report: &BsodReport) -> bool {
    if report.is_recent {
        return true;
    }
    let Some(store) = SEEN_STORE.get() else {
        return true;
    };
    let current = SeenDump {
        path: report.dump_path.display().to_string(),
        modified_at: report
            .modified_at
            .map(|time| time.timestamp_millis())
            .unwrap_or_default(),
        debugger_attempted: report.debugger_evidence.is_some(),
        debugger_evidence: report.debugger_evidence.clone(),
    };
    let previous = std::fs::read_to_string(store)
        .ok()
        .and_then(|text| serde_json::from_str::<SeenDump>(&text).ok());
    if previous.as_ref() == Some(&current) {
        logging::info(format!(
            "旧转储已记录，跳过重复诊断日志: {}",
            report.dump_path.display()
        ));
        return false;
    }
    if let Ok(text) = serde_json::to_string(&current) {
        let _ = std::fs::write(store, text);
    }
    true
}

fn load_seen_dump(path: &Path, modified_at: i64) -> Option<SeenDump> {
    let store = SEEN_STORE.get()?;
    let seen = std::fs::read_to_string(store)
        .ok()
        .and_then(|text| serde_json::from_str::<SeenDump>(&text).ok())?;
    (seen.path == path.display().to_string() && seen.modified_at == modified_at).then_some(seen)
}

fn emit_report(report: &BsodReport) {
    let source = if report.dump_path.as_os_str().is_empty() {
        "Windows BugCheck event".to_string()
    } else {
        format!("Dump: {}", report.dump_path.display())
    };
    let timestamp = report
        .modified_at
        .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "时间未知".into());
    if report.is_recent {
        logging::critical("⚠ BSOD 高能预警 — 过去 24 小时内发生蓝屏！");
        logging::warn(format!("{source} ({})", timestamp));
    } else {
        logging::info(format!("历史 {source} ({})", timestamp));
    }
    if let Some(code) = &report.bugcheck_code {
        if report.is_recent {
            logging::critical(format!("BugCheck: {code}"));
        } else {
            logging::info(format!("历史 BugCheck: {code}"));
        }
    }
    if let Some(driver) = &report.faulting_driver {
        if report.is_recent {
            logging::critical(format!("WinDbg 驱动证据: {driver}"));
        } else {
            logging::info(format!("历史 WinDbg 驱动证据: {driver}"));
        }
    }
    let module = report
        .debugger_evidence
        .as_ref()
        .and_then(|evidence| evidence.image.as_deref().or(evidence.module.as_deref()));
    let analysis = build_analysis(report.bugcheck_code.as_deref(), module);
    let label = if analysis.analysis_kind == "root_cause" {
        "具体根因"
    } else {
        "错误类型分析"
    };
    if report.is_recent {
        logging::warn(format!("{label}: {}", analysis.root_cause));
    } else {
        logging::info(format!("历史{label}: {}", analysis.root_cause));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suffix_or_backup_is_not_the_selected_dump() {
        let time = Utc::now();
        let path = Path::new("sample.dmp");
        for (message, expected) in [
            (r"C:\Windows\Minidump\SAMPLE.DMP.", EventRelation::Related),
            ("「sample.dmp」", EventRelation::Related),
            ("other-sample.dmp", EventRelation::Newer),
            ("old.sample.dmp", EventRelation::Newer),
            ("sample.dmp.bak", EventRelation::Newer),
        ] {
            let event = BugcheckEvent {
                message: Some(message.to_owned()),
                occurred_at: Some(time + Duration::seconds(10)),
                ..Default::default()
            };
            assert_eq!(event_relation(&event, path, time), expected);
        }
    }

    #[test]
    fn system_scan_uses_only_an_absolute_local_windows_volume() {
        assert_eq!(
            system_drive(Path::new(r"D:\Windows")).as_deref(),
            Some("D:")
        );
        for path in [r"C:Windows", r"\Windows", r"\\server\share\Windows", ""] {
            assert_eq!(system_drive(Path::new(path)), None);
        }
    }

    #[test]
    fn incomplete_debugger_or_unattributed_driver_never_overrides_the_event() {
        for code in ["?", "0x", "0xFFFF800012345678", "unavailable"] {
            let debug = parse_debugger_output("cdb", &format!("BUGCHECK_CODE: {code}"));
            assert!(debug.bugcheck_code.is_none());
        }
        assert!(!is_specific_fault_module("UNKNOWN_IMAGE"));
        assert_eq!(parse_faulting_driver("Also loaded: unrelated.sys"), None);
        assert_eq!(
            parse_faulting_driver("Faulting driver: unknown\nLoaded: other.sys"),
            None
        );
        assert_eq!(
            parse_faulting_driver("故障驱动程序： Example.SYS").as_deref(),
            Some("example.sys")
        );
        assert_eq!(
            parse_faulting_driver("vendor.sys").as_deref(),
            Some("vendor.sys")
        );
    }

    #[test]
    fn separates_unrelated_events_from_dump_evidence() {
        let now = Utc::now();
        let path = Path::new("sample.dmp");
        let mut event = BugcheckEvent::default();
        assert_eq!(event_relation(&event, path, now), EventRelation::Unrelated);
        event.occurred_at = Some(now - Duration::hours(1));
        assert_eq!(event_relation(&event, path, now), EventRelation::Unrelated);
        event.occurred_at = Some(now + Duration::hours(1));
        assert_eq!(event_relation(&event, path, now), EventRelation::Newer);
        event.occurred_at = Some(now + Duration::minutes(1));
        event.message = Some("other.dmp".into());
        assert_eq!(event_relation(&event, path, now), EventRelation::Newer);
        event.message = Some("SAMPLE.DMP".into());
        assert_eq!(event_relation(&event, path, now), EventRelation::Related);
        assert!(!is_recent_crash(now + Duration::hours(1)));
    }

    #[test]
    fn conflicting_debugger_code_drops_event_driver() {
        let mut event = BugcheckEvent {
            code: Some("0x000000D1".into()),
            driver: Some("other.sys".into()),
            ..Default::default()
        };
        reject_conflicting_event(&mut event, Some("0x000000EF"));
        assert!(event.driver.is_none());
        assert!(event.code.is_none());
    }

    #[test]
    fn parses_bugcheck_code() {
        let msg = "The bugcheck was: 0x000000d1 (0x1, 0x2, 0x0, 0x4).";
        assert_eq!(parse_bugcheck_code(msg).as_deref(), Some("0x000000D1"));
    }

    #[test]
    fn parses_localized_bugcheck_code() {
        let msg = "计算机已经从检测错误后重新启动。检测错误: 0x00000133 (0x0, 0x1)。";
        assert_eq!(parse_bugcheck_code(msg).as_deref(), Some("0x00000133"));
    }

    #[test]
    fn wmi_fallback_uses_actual_time_and_unlocalized_parameters() {
        let event = |time: &str, code: &str| NtLogEvent {
            record_number: Some(1),
            event_code: Some(1001),
            source_name: Some("BugCheck".into()),
            message: None,
            insertion_strings: Some(vec![code.into(), r"C:\Windows\Minidump\saved.dmp".into()]),
            time_generated: Some(time.into()),
        };
        let result = select_wmi_event(vec![
            event("20261101013000.000000-240", "0x1"),
            event("20261101011500.000000-300", "0x2"),
        ])
        .unwrap();
        assert_eq!(result.code.as_deref(), Some("0x00000002"));
        assert!(result.message.unwrap().contains("saved.dmp"));
        let newest = select_wmi_event(vec![
            event("20261101011500.000000-300", "missing"),
            event("20261101013000.000000-240", "0x1"),
        ])
        .unwrap();
        assert!(newest.code.is_none());
        assert_eq!(newest.occurred_at, result.occurred_at);
        assert!(select_wmi_event(Vec::new()).unwrap().code.is_none());
        assert_eq!(parse_bugcheck_code("0xFFFF800012345678"), None);
        assert_eq!(
            parse_faulting_driver("İ faulting driver： example.sys").as_deref(),
            Some("example.sys")
        );
        assert_eq!(
            parse_wmi_datetime("20261101011500.345678-300")
                .unwrap()
                .timestamp_subsec_micros(),
            345_678
        );
    }

    #[test]
    fn incomplete_bugcheck_times_use_wrapping_system_record_numbers() {
        let known = Some("20261101011500.000000-300");
        let entry = |id, time: Option<&str>, code: &str| NtLogEvent {
            record_number: id,
            time_generated: time.map(str::to_owned),
            event_code: Some(1001),
            source_name: Some("BugCheck".into()),
            message: Some(code.into()),
            insertion_strings: None,
        };
        for (rows, expected_missing) in [
            (
                vec![entry(Some(4), known, "0x1"), entry(Some(5), None, "0x2")],
                true,
            ),
            (
                vec![
                    entry(Some(1), Some("invalid"), "0x2"),
                    entry(Some(u32::MAX), known, "0x1"),
                ],
                true,
            ),
            (
                vec![
                    entry(Some(1), known, "0x2"),
                    entry(Some(u32::MAX), known, "0x1"),
                ],
                false,
            ),
            (
                vec![entry(Some(5), known, "0x2"), entry(Some(4), None, "0x1")],
                false,
            ),
        ] {
            let result = select_wmi_event(rows).unwrap();
            assert_eq!(result.code.as_deref(), Some("0x00000002"));
            assert_eq!(result.occurred_at.is_none(), expected_missing);
        }
        for id in [None, Some(5), Some(5 + (1u32 << 31))] {
            assert!(
                select_wmi_event(vec![entry(Some(5), known, "0x1"), entry(id, None, "0x2")])
                    .is_err()
            );
        }
    }

    #[test]
    fn parses_wmi_event_time_with_utc_offset() {
        let parsed = parse_wmi_datetime("20260729143015.000000+480").expect("valid WMI timestamp");
        assert_eq!(
            parsed,
            Utc.with_ymd_and_hms(2026, 7, 29, 6, 30, 15)
                .single()
                .unwrap()
        );
    }

    #[test]
    fn incomplete_messages_use_their_own_insertion_data() {
        let time = Some(Utc::now());
        let partial = event_evidence(Some(3), time, Some("Message unavailable".into()), None);
        let full = event_evidence(
            Some(3),
            time,
            partial.message.clone(),
            Some("0xD1 (0x0,0x0)".into()),
        );
        assert!(same_record(&partial, &full));
        assert_eq!(full.code.as_deref(), Some("0x000000D1"));
        assert!(!same_record(
            &partial,
            &BugcheckEvent {
                record_id: Some(4),
                ..full.clone()
            }
        ));
        assert!(!same_record(
            &partial,
            &BugcheckEvent {
                occurred_at: None,
                ..full
            }
        ));
    }

    #[test]
    fn accepts_only_windows_bugcheck_event_sources() {
        assert!(is_bugcheck_event_source(Some(
            "Microsoft-Windows-WER-SystemErrorReporting"
        )));
        assert!(is_bugcheck_event_source(Some("BugCheck")));
        assert!(!is_bugcheck_event_source(Some("Application Error")));
        assert!(!is_bugcheck_event_source(None));
    }

    #[test]
    fn command_output_summary_keeps_the_actionable_tail() {
        let output = "line 1\n\nline 2\nline 3\nline 4\nfinal result";
        assert_eq!(
            summarize_command_output(output),
            "line 2 line 3 line 4 final result"
        );
    }

    #[test]
    fn parses_debugger_module_bucket_and_stack() {
        let output = r#"
BUGCHECK_CODE:  a
MODULE_NAME: vendor_driver
IMAGE_NAME: vendor_driver.sys
FAILURE_BUCKET_ID: AV_vendor_driver!HandleRequest
ZEROTICK_STACK_BEGIN
fffff800`00000000 fffff800`00000001 nt!KeBugCheckEx
fffff800`00000010 fffff800`00000011 vendor_driver!HandleRequest+0x42
ZEROTICK_STACK_END
"#;
        let evidence = parse_debugger_output("cdb.exe", output);
        assert_eq!(evidence.bugcheck_code.as_deref(), Some("0x0000000A"));
        assert_eq!(evidence.image.as_deref(), Some("vendor_driver.sys"));
        assert_eq!(
            evidence.stack_summary.as_deref(),
            Some("nt!KeBugCheckEx → vendor_driver!HandleRequest")
        );
    }

    #[test]
    fn stop_code_alone_is_not_reported_as_a_specific_root_cause() {
        let analysis = build_analysis(Some("0xA"), None);
        assert_eq!(analysis.analysis_kind, "error_type");
        assert!(!analysis.fixes.iter().any(|fix| fix.id == "scan_devices"));
    }

    #[test]
    fn debugger_driver_evidence_enables_targeted_driver_actions() {
        let analysis = build_analysis(Some("0xA"), Some("vendor_driver.sys"));
        assert_eq!(analysis.analysis_kind, "root_cause");
        assert!(analysis
            .fixes
            .iter()
            .any(|fix| fix.id == "review_faulting_driver"));
        assert!(analysis.fixes.iter().any(|fix| fix.id == "scan_devices"));
    }

    #[test]
    fn kernel_image_alone_is_not_a_specific_root_cause() {
        let analysis = build_analysis(Some("0xA"), Some("ntkrnlmp.exe"));
        assert_eq!(analysis.analysis_kind, "error_type");
    }
}
