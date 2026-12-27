//! Windows 设备与驱动诊断：聚合常用硬件类别，并把设备管理器错误转成稳定的语义标识。

use crate::utils::{
    command::{decode_os_text, run_command_with_timeout},
    device_name, elevated, wmi_runner,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Enable_DevNode, CM_Get_DevNode_Status, CM_Locate_DevNodeW, CM_Reenumerate_DevNode,
    CM_DEVNODE_STATUS_FLAGS, CM_LOCATE_DEVNODE_NORMAL, CM_PROB, CM_REENUMERATE_NORMAL, CONFIGRET,
    CR_ACCESS_DENIED, CR_NEED_RESTART, CR_SUCCESS,
};
use wmi::WMIConnection;

#[derive(Debug, Deserialize)]
struct PnpEntity {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "PNPClass")]
    class_name: Option<String>,
    #[serde(rename = "Service")]
    service: Option<String>,
    #[serde(rename = "DeviceID")]
    device_id: Option<String>,
    #[serde(rename = "ConfigManagerErrorCode")]
    error_code: Option<u32>,
    #[serde(rename = "Status")]
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PnpSignedDriver {
    #[serde(rename = "DeviceID")]
    device_id: Option<String>,
    #[serde(rename = "DriverProviderName")]
    provider: Option<String>,
    #[serde(rename = "DriverVersion")]
    version: Option<String>,
    #[serde(rename = "DriverDate")]
    date: Option<String>,
    #[serde(rename = "InfName")]
    inf_name: Option<String>,
    #[serde(rename = "IsSigned")]
    is_signed: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DriverEvidence {
    pub provider: Option<String>,
    pub version: Option<String>,
    pub date: Option<String>,
    pub inf_name: Option<String>,
    pub is_signed: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct DeviceClassSummary {
    pub id: String,
    pub count: usize,
}

#[derive(Debug, Serialize)]
pub struct DeviceProblem {
    pub name: String,
    pub class_id: String,
    pub device_id: String,
    pub error_code: u32,
    pub reason_id: String,
    pub status: Option<String>,
    pub driver: Option<DriverEvidence>,
    pub available_actions: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct DevicesDiagReport {
    pub classes: Vec<DeviceClassSummary>,
    pub problems: Vec<DeviceProblem>,
    pub unknown_status_count: usize,
    pub network_missing: bool,
    pub display_missing: bool,
}

#[derive(Debug, Serialize)]
pub struct DeviceRescanResult {
    pub success: bool,
    pub needs_admin: bool,
    pub details: String,
}

#[derive(Debug, Serialize)]
pub struct DeviceRepairResult {
    pub action_id: String,
    pub command_succeeded: bool,
    pub verified: bool,
    pub needs_admin: bool,
    pub reboot_required: bool,
    pub before_code: u32,
    pub after_code: Option<u32>,
    pub device_present: bool,
    pub details: String,
}

pub fn diagnose() -> Result<DevicesDiagReport, String> {
    wmi_runner::run(diagnose_inner)
}

fn diagnose_inner(wmi: &WMIConnection) -> Result<DevicesDiagReport, wmi::WMIError> {
    // 只枚举当前产品关心的常用硬件和当前异常项，避免扫描整个 PnP 树。
    let query = "SELECT Name, PNPClass, DeviceID, ConfigManagerErrorCode, Status, Service \
                 FROM Win32_PnPEntity \
                 WHERE Present=TRUE AND (ConfigManagerErrorCode <> 0 \
                    OR PNPClass='Net' OR PNPClass='Display' OR PNPClass='Camera' \
                    OR (PNPClass='Image' AND Service='usbvideo') \
                    OR PNPClass='Bluetooth' OR PNPClass='USB')";
    let entities: Vec<PnpEntity> = wmi.raw_query(query)?;
    let driver_by_device = load_problem_driver_evidence(wmi, &entities);

    let class_ids = ["network", "display", "camera", "bluetooth", "usb"];
    let mut counts = [0usize; 5];
    let mut problems = Vec::new();
    let mut unknown_status_count = 0;

    for entity in entities {
        let class_id = normalize_class(entity.class_name.as_deref(), entity.service.as_deref());
        if entity.error_code == Some(45) {
            // A disconnected historical record cannot prove current presence.
            continue;
        }
        if let Some(index) = class_ids.iter().position(|id| *id == class_id) {
            counts[index] += 1;
        }
        let Some(code) = entity.error_code else {
            unknown_status_count += 1;
            continue;
        };
        if code != 0 {
            let device_id = entity.device_id.unwrap_or_default();
            let raw_name = entity.name.unwrap_or_else(|| "Unknown device".into());
            let name = device_name::resolve_instance_id(&device_id)
                .unwrap_or_else(|| clarify_usb_device_name(&raw_name));
            let driver = driver_by_device
                .get(&device_id.to_ascii_uppercase())
                .cloned();
            let actions = if validate_device_id(&device_id).is_ok() {
                available_actions(code, driver.as_ref(), instance_actions_supported())
            } else {
                Vec::new()
            };
            problems.push(DeviceProblem {
                name,
                class_id: class_id.into(),
                device_id,
                error_code: code,
                reason_id: error_reason(code).into(),
                status: entity.status,
                available_actions: actions,
                driver,
            });
        }
    }

    let classes = class_ids
        .iter()
        .zip(counts)
        .map(|(id, count)| DeviceClassSummary {
            id: (*id).into(),
            count,
        })
        .collect::<Vec<_>>();

    Ok(DevicesDiagReport {
        network_missing: counts[0] == 0,
        display_missing: counts[1] == 0,
        classes,
        problems,
        unknown_status_count,
    })
}

// WQL escapes both the instance path separators and the quote delimiter with '\'.
fn device_filter(id: &str) -> String {
    let escaped = id.replace('\\', "\\\\").replace('\'', "\\'");
    format!("DeviceID='{escaped}'")
}

fn load_problem_driver_evidence(
    wmi: &WMIConnection,
    entities: &[PnpEntity],
) -> HashMap<String, DriverEvidence> {
    let mut device_ids = entities
        .iter()
        .filter(|entity| {
            let code = entity.error_code.unwrap_or(0);
            code != 0 && code != 45
        })
        .filter_map(|entity| entity.device_id.as_deref())
        .map(str::to_string)
        .collect::<Vec<_>>();
    device_ids.sort_unstable_by_key(|id| id.to_ascii_uppercase());
    device_ids.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    if device_ids.is_empty() {
        return HashMap::new();
    }

    let mut evidence = HashMap::new();
    for ids in device_ids.chunks(16) {
        let conditions = ids
            .iter()
            .map(|id| device_filter(id))
            .collect::<Vec<_>>()
            .join(" OR ");
        let query = format!(
            "SELECT DeviceID, DriverProviderName, DriverVersion, DriverDate, InfName, IsSigned \
             FROM Win32_PnPSignedDriver WHERE {conditions}"
        );
        let drivers: Vec<PnpSignedDriver> = match wmi.raw_query(&query) {
            Ok(drivers) => drivers,
            Err(error) => {
                crate::utils::logging::error(format!(
                    "targeted driver metadata query failed; keeping device error evidence: {error}"
                ));
                continue;
            }
        };
        evidence.extend(drivers.into_iter().filter_map(|driver| {
            let id = driver.device_id.as_ref()?.to_ascii_uppercase();
            Some((
                id,
                DriverEvidence {
                    provider: driver.provider,
                    version: driver.version,
                    date: driver.date,
                    inf_name: driver.inf_name,
                    is_signed: driver.is_signed,
                },
            ))
        }));
    }
    evidence
}

fn has_instance_commands(build: Option<u32>) -> bool {
    // PnPUtil added /restart-device and /remove-device in Windows 10 2004.
    build.is_some_and(|n| n >= 19041)
}

pub(crate) fn instance_actions_supported() -> bool {
    has_instance_commands(crate::utils::windows_host::version().map(|v| v.build))
}

fn install_args(path: &str, build: Option<u32>) -> Vec<&str> {
    if build.is_some_and(|n| n < 14393) {
        vec!["-i", "-a", path]
    } else {
        vec!["/add-driver", path, "/install"]
    }
}

fn available_actions(
    code: u32,
    driver: Option<&DriverEvidence>,
    instance_commands: bool,
) -> Vec<String> {
    let mut actions = Vec::new();
    if code == 22 {
        actions.push("enable".into());
    } else if code != 28 && instance_commands {
        actions.push("restart".into());
    }
    if code != 28
        && instance_commands
        && driver
            .and_then(|item| item.inf_name.as_deref())
            .is_some_and(|name| !name.trim().is_empty())
    {
        actions.push("reinstall_store".into());
    }
    actions.push("install_inf".into());
    actions
}

fn clarify_usb_device_name(name: &str) -> String {
    // Hardware ids and the raw Windows class name remain available in advanced
    // mode. Ordinary mode must not present a generic driver-node label as if it
    // were the product name.
    match name.trim().to_ascii_lowercase().as_str() {
        "usb composite device" | "usb device" | "unknown usb device" => "USB device".into(),
        _ => name.to_string(),
    }
}

fn normalize_class(class_name: Option<&str>, service: Option<&str>) -> &'static str {
    match class_name.unwrap_or_default().to_ascii_lowercase().as_str() {
        "net" => "network",
        "display" => "display",
        "camera" => "camera",
        // Older UVC cameras can be in Image, which also includes scanners.
        "image" if service.is_some_and(|s| s.eq_ignore_ascii_case("usbvideo")) => "camera",
        "bluetooth" => "bluetooth",
        "usb" => "usb",
        _ => "other",
    }
}

fn error_reason(code: u32) -> &'static str {
    match code {
        10 => "cannot_start",
        22 => "disabled",
        28 => "driver_missing",
        31 => "driver_load_failed",
        43 => "device_reported_problem",
        _ => "other",
    }
}

// Serialize device changes, including Bluetooth actions. A timed-out native
// request retains ownership until Configuration Manager actually returns.
static CHANGING: AtomicBool = AtomicBool::new(false);

pub(crate) struct DeviceChange(());

impl Drop for DeviceChange {
    fn drop(&mut self) {
        crate::bluetooth::invalidate_diagnostic_cache();
        crate::usb_storage::invalidate_diagnostic_cache();
        CHANGING.store(false, Ordering::Release);
    }
}

pub(crate) fn begin_device_change() -> Result<Arc<DeviceChange>, String> {
    CHANGING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map(|_| Arc::new(DeviceChange(())))
        .map_err(|_| "service_repair_busy".to_string())
}

// /scan-devices and /enable-device only arrived in Windows 10 2004.
// These Configuration Manager operations are supported on earlier builds.
fn cm_change(guard: Arc<DeviceChange>, enable_id: Option<&str>) -> Result<CONFIGRET, String> {
    let target = enable_id.map(|id| id.encode_utf16().chain([0]).collect::<Vec<_>>());
    let deadline = Instant::now() + Duration::from_secs(120);
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("device-change".into())
        .spawn(move || {
            let _guard = guard;
            let mut node = 0;
            let id = target
                .as_deref()
                .map_or(PCWSTR::null(), |wide| PCWSTR(wide.as_ptr()));
            let located = unsafe { CM_Locate_DevNodeW(&mut node, id, CM_LOCATE_DEVNODE_NORMAL) };
            let result = if located != CR_SUCCESS {
                Ok(located)
            } else if target.is_some() {
                let mut flags = CM_DEVNODE_STATUS_FLAGS(0);
                let mut code = CM_PROB(0);
                let status = unsafe { CM_Get_DevNode_Status(&mut flags, &mut code, node, 0) };
                enable_if_disabled(status, code.0, deadline, || unsafe {
                    CM_Enable_DevNode(node, 0)
                })
            } else if Instant::now() < deadline {
                Ok(unsafe { CM_Reenumerate_DevNode(node, CM_REENUMERATE_NORMAL) })
            } else {
                Err("Device rescan expired before dispatch".into())
            };
            let _ = send.send(result);
        })
        .map_err(|error| error.to_string())?;
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "Device operation timed out; result unconfirmed".to_string())?
}

fn enable_if_disabled(
    status: CONFIGRET,
    problem: u32,
    deadline: Instant,
    enable: impl FnOnce() -> CONFIGRET,
) -> Result<CONFIGRET, String> {
    if status != CR_SUCCESS || problem != 22 || Instant::now() >= deadline {
        return Err("Unable to verify the disabled device before enabling it.".into());
    }
    Ok(enable())
}

fn rescan_result(status: CONFIGRET) -> DeviceRescanResult {
    DeviceRescanResult {
        success: status == CR_SUCCESS,
        needs_admin: status == CR_ACCESS_DENIED,
        details: format!("CM_Reenumerate_DevNode: {}", status.0),
    }
}

pub fn rescan() -> Result<DeviceRescanResult, String> {
    cm_change(begin_device_change()?, None).map(rescan_result)
}

pub fn repair_device(
    device_id: &str,
    action_id: &str,
    inf_path: Option<&str>,
) -> Result<DeviceRepairResult, String> {
    validate_device_id(device_id)?;
    let change = begin_device_change()?;
    let before_code = current_problem_code(device_id)?.ok_or_else(|| {
        "The selected device is no longer present. Scan again before repairing.".to_string()
    })?;
    if !elevated::is_elevated() {
        return Ok(DeviceRepairResult {
            action_id: action_id.into(),
            command_succeeded: false,
            verified: false,
            needs_admin: true,
            reboot_required: false,
            before_code,
            after_code: Some(before_code),
            device_present: true,
            details: "Administrator privileges are required for device driver changes.".into(),
        });
    }

    if matches!(before_code, 0 | 45) {
        return Err("The selected device no longer reports an error. No change was made.".into());
    }
    let args = match action_id {
        "enable" if before_code == 22 => None,
        "restart" if before_code != 22 && before_code != 28 => {
            Some(vec!["/restart-device", device_id])
        }
        "reinstall_store" if before_code != 28 && has_stored_driver(device_id)? => {
            Some(vec!["/remove-device", device_id])
        }
        "install_inf" => {
            let path = inf_path.ok_or_else(|| "No driver INF file was selected.".to_string())?;
            validate_inf_path(path)?;
            Some(install_args(
                path,
                crate::utils::windows_host::version().map(|v| v.build),
            ))
        }
        _ => return Err("This repair action does not apply to the device's current state.".into()),
    };

    let (mut command_succeeded, mut reboot_required, mut details) = if let Some(args) = args {
        // Metadata and INF validation can outlive a hot-plug. Recheck the
        // exact instance and original problem before issuing the command.
        if current_problem_code(device_id)? != Some(before_code) {
            return Err("Device changed before repair. Scan again.".into());
        }
        let output = run_pnputil(&args)?;
        (
            command_completed(&output),
            output.status.code() == Some(3010),
            command_details(&output),
        )
    } else {
        let status = cm_change(change.clone(), Some(device_id))?;
        (
            matches!(status, CR_SUCCESS | CR_NEED_RESTART),
            status == CR_NEED_RESTART,
            format!("CM_Enable_DevNode: {}", status.0),
        )
    };
    if command_succeeded && action_id == "reinstall_store" {
        let status = cm_change(change.clone(), None)?;
        command_succeeded = matches!(status, CR_SUCCESS | CR_NEED_RESTART);
        reboot_required |= status == CR_NEED_RESTART;
        if !command_succeeded {
            details.push_str(&format!("\nHardware rescan failed: CONFIGRET {}", status.0));
        }
    }

    let (after_code, verified) = verify_repair(
        command_succeeded && !reboot_required,
        || current_problem_code(device_id),
        || thread::sleep(Duration::from_millis(500)),
    )?;
    let device_present = after_code.is_some();
    Ok(DeviceRepairResult {
        action_id: action_id.into(),
        command_succeeded,
        verified,
        needs_admin: false,
        reboot_required,
        before_code,
        after_code,
        device_present,
        details,
    })
}

fn verify_repair(
    completed: bool,
    mut read: impl FnMut() -> Result<Option<u32>, String>,
    mut wait: impl FnMut(),
) -> Result<(Option<u32>, bool), String> {
    let mut current = read()?;
    if completed {
        for _ in 0..6 {
            wait();
            let previous = current;
            current = read()?;
            if current == Some(0) && previous == Some(0) {
                return Ok((current, true));
            }
        }
    }
    Ok((current, false))
}

fn validate_device_id(device_id: &str) -> Result<(), String> {
    if device_id.trim() != device_id
        || !device_id.contains('\\')
        || device_id.starts_with(['-', '/', '\\'])
        || device_id.len() > 512
        || device_id
            .chars()
            .any(|character| character.is_control() || matches!(character, '"' | '/' | '*' | '?'))
    {
        return Err("Invalid device instance identifier.".into());
    }
    Ok(())
}

fn validate_inf_path(path: &str) -> Result<(), String> {
    let path = Path::new(path);
    if !path.is_absolute()
        || !path.is_file()
        || !path
            .extension()
            .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("inf"))
    {
        return Err("Select an existing .inf driver package file.".into());
    }
    Ok(())
}

pub(crate) fn run_pnputil(args: &[&str]) -> Result<std::process::Output, String> {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    if matches!(args.first(), Some(&"/restart-device" | &"/remove-device"))
        && !instance_actions_supported()
    {
        return Err("device_action:unsupported_windows_build".into());
    }
    let mut directory = [0u16; 512];
    let len = unsafe { GetSystemDirectoryW(Some(&mut directory)) } as usize;
    if len == 0 || len >= directory.len() {
        return Err("Could not locate the Windows system directory.".into());
    }
    let directory = String::from_utf16(&directory[..len]).map_err(|e| e.to_string())?;
    let executable = Path::new(&directory).join("pnputil.exe");
    run_command_with_timeout(
        Command::new(executable).args(args),
        Duration::from_secs(120),
    )
    .map_err(|error| format!("Windows driver management failed: {error}"))
}

fn command_completed(output: &std::process::Output) -> bool {
    output.status.success() || output.status.code() == Some(3010)
}

pub(crate) fn command_details(output: &std::process::Output) -> String {
    let stdout = decode_os_text(&output.stdout).trim().to_string();
    let stderr = decode_os_text(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        stdout
    } else if stdout.is_empty() {
        stderr
    } else {
        format!("{stdout}\n{stderr}")
    }
}

fn current_problem_code(device_id: &str) -> Result<Option<u32>, String> {
    let condition = device_filter(device_id);
    let entities: Vec<PnpEntity> = wmi_runner::run(move |wmi| {
        wmi.raw_query(format!(
            "SELECT DeviceID, ConfigManagerErrorCode FROM Win32_PnPEntity \
             WHERE Present=TRUE AND {condition}"
        ))
    })?;
    verified_problem_code(entities, device_id)
}

fn verified_problem_code(entities: Vec<PnpEntity>, device_id: &str) -> Result<Option<u32>, String> {
    match entities.as_slice() {
        [] => Ok(None),
        [entity]
            if entity
                .device_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(device_id)) =>
        {
            entity.error_code.map(Some).ok_or_else(|| {
                "Windows did not report a device status. Scan again to verify it.".to_string()
            })
        }
        _ => Err(
            "Windows returned ambiguous device identities. Scan again before changing the device."
                .into(),
        ),
    }
}

fn has_stored_driver(device_id: &str) -> Result<bool, String> {
    let condition = device_filter(device_id);
    let device_id = device_id.to_owned();
    wmi_runner::run(move |wmi| {
        let query = format!(
            "SELECT DeviceID, DriverProviderName, DriverVersion, DriverDate, InfName, IsSigned \
             FROM Win32_PnPSignedDriver WHERE {condition}"
        );
        let drivers: Vec<PnpSignedDriver> = wmi.raw_query(&query)?;
        Ok(drivers.into_iter().any(|driver| {
            driver
                .device_id
                .is_some_and(|id| id.eq_ignore_ascii_case(&device_id))
                && driver.inf_name.is_some_and(|name| !name.trim().is_empty())
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_conditions_escape_wql_paths_and_quotes() {
        assert_eq!(device_filter(r"USB\A'B\2"), r"DeviceID='USB\\A\'B\\2'");
    }

    #[test]
    fn verification_distinguishes_missing_unknown_and_healthy() {
        let device = |error_code| PnpEntity {
            device_id: Some("USB\\A".into()),
            error_code,
            name: None,
            class_name: None,
            service: None,
            status: None,
        };
        let verify = |entity| verified_problem_code(vec![entity], "usb\\a");
        assert_eq!(verified_problem_code(vec![], "USB\\A"), Ok(None));
        assert!(verify(device(None)).is_err());
        assert_eq!(verify(device(Some(0))), Ok(Some(0)));
        assert!(verified_problem_code(vec![device(Some(0)), device(Some(22))], "usb\\a").is_err());
        assert!(verified_problem_code(vec![device(Some(0))], "usb\\b").is_err());
    }

    #[test]
    fn older_usb_video_class_does_not_turn_scanners_into_cameras() {
        assert_eq!(normalize_class(Some("Camera"), None), "camera");
        assert_eq!(normalize_class(Some("IMAGE"), Some("USBVIDEO")), "camera");
        assert_eq!(normalize_class(Some("Image"), Some("usbscan")), "other");
        assert_eq!(normalize_class(Some("Image"), None), "other");
    }

    #[test]
    fn native_enable_rejects_changed_ambiguous_or_timed_out_nodes() {
        let now = Instant::now();
        let future = now + Duration::from_secs(3);
        for (status, problem, deadline) in [
            (CR_ACCESS_DENIED, 22, future),
            (CR_SUCCESS, 0, future),
            (CR_SUCCESS, 43, future),
            (CR_SUCCESS, 22, now),
        ] {
            assert!(enable_if_disabled(status, problem, deadline, || panic!()).is_err());
        }
        assert_eq!(
            enable_if_disabled(CR_SUCCESS, 22, future, || CR_NEED_RESTART),
            Ok(CR_NEED_RESTART)
        );
    }

    #[test]
    fn rescan_denial_is_not_a_missing_interface_or_success() {
        let denied = rescan_result(CR_ACCESS_DENIED);
        assert!(denied.needs_admin && !denied.success);
        let failed = rescan_result(CR_NEED_RESTART);
        assert!(!failed.needs_admin && !failed.success);
        assert!(rescan_result(CR_SUCCESS).success);
    }

    #[test]
    fn driver_recovery_needs_consecutive_clean_readings_after_a_completed_change() {
        let mut delayed = [None, Some(0), Some(43), Some(0), Some(0)].into_iter();
        assert_eq!(
            verify_repair(true, || Ok(delayed.next().unwrap()), || {}).unwrap(),
            (Some(0), true)
        );
        let mut unstable = [Some(0), None].into_iter().cycle();
        assert_eq!(
            verify_repair(true, || Ok(unstable.next().unwrap()), || {}).unwrap(),
            (Some(0), false)
        );
        assert_eq!(
            verify_repair(false, || Ok(Some(0)), || panic!()).unwrap(),
            (Some(0), false)
        );
        assert!(verify_repair(true, || Err("lost query".into()), || panic!()).is_err());
    }

    #[test]
    fn maps_common_device_manager_codes() {
        assert_eq!(error_reason(10), "cannot_start");
        assert_eq!(error_reason(28), "driver_missing");
        assert_eq!(error_reason(43), "device_reported_problem");
        assert_eq!(error_reason(999), "other");
    }

    #[test]
    fn does_not_expose_hardware_ids_in_the_display_name() {
        assert_eq!(
            clarify_usb_device_name("USB Composite Device"),
            "USB device"
        );
    }

    #[test]
    fn offers_only_actions_that_apply_to_the_current_error() {
        assert_eq!(
            available_actions(22, None, true),
            vec!["enable", "install_inf"]
        );
        assert_eq!(available_actions(28, None, true), vec!["install_inf"]);
        let stored = DriverEvidence {
            provider: None,
            version: None,
            date: None,
            inf_name: Some("oem42.inf".into()),
            is_signed: Some(true),
        };
        assert_eq!(
            available_actions(10, Some(&stored), true),
            vec!["restart", "reinstall_store", "install_inf"]
        );
    }

    #[test]
    fn commands_follow_the_documented_windows_build_boundaries() {
        let path = r"C:\Official Drivers\sample.inf";
        for build in [
            10240, 10586, 14393, 16299, 17763, 18363, 19041, 19045, 22000, 22631, 26100, 26200,
        ] {
            let supported = has_instance_commands(Some(build));
            assert_eq!(supported, build >= 19041);
            let expected = if build < 14393 {
                vec!["-i", "-a", path]
            } else {
                vec!["/add-driver", path, "/install"]
            };
            assert_eq!(install_args(path, Some(build)), expected);
            assert_eq!(
                available_actions(22, None, supported),
                ["enable", "install_inf"]
            );
            assert_eq!(
                available_actions(10, None, supported)
                    .iter()
                    .any(|id| id == "restart"),
                supported
            );
        }
        assert!(!has_instance_commands(None));
        assert_eq!(available_actions(10, None, false), ["install_inf"]);
    }

    #[test]
    fn rejects_device_ids_that_could_change_command_boundaries() {
        assert!(validate_device_id("").is_err());
        assert!(validate_device_id("PCI\\VALID_DEVICE\\1").is_ok());
        assert!(validate_device_id("PCI\\DEVICE\n/scan-devices").is_err());
    }
}
