//! 可移动存储（U 盘）— 列表、占用解除、安全弹出

use crate::services::{self, ServicesReport, USB};
use crate::utils::{logging, wmi_runner};
use serde::{Deserialize, Serialize};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Parent, CM_Locate_DevNodeW, CM_Request_Device_EjectW, CM_LOCATE_DEVNODE_NORMAL,
    CR_ACCESS_DENIED, CR_NO_SUCH_DEVNODE, CR_REMOVE_VETOED, CR_SUCCESS, PNP_VETO_TYPE,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, QueryDosDeviceW,
    FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::Debug::{
    GetThreadErrorMode, SetThreadErrorMode, SEM_FAILCRITICALERRORS, THREAD_ERROR_MODE,
};
use windows::Win32::System::Ioctl::{
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, VOLUME_DISK_EXTENTS,
};
use windows::Win32::System::IO::DeviceIoControl;
mod bitlocker;
mod dismount;
mod format;
mod processes;
pub use dismount::run_safe_dismount_helper_if_requested;
use dismount::safely_dismount_with_elevation;
mod pnp;
mod topology;

/// The mount GUID may survive an in-place format. Compare the file-system
/// serial and all available disk evidence as well, immediately before dispatch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatSnapshot {
    serial: u32,
    disk_number: Option<u32>,
    owner: Option<String>,
}

impl FormatSnapshot {
    fn matches(&self, serial: u32, disk_number: u32, owner: &str) -> bool {
        self.serial == serial
            && self.disk_number.is_none_or(|n| n == disk_number)
            && self
                .owner
                .as_ref()
                .is_none_or(|id| id.eq_ignore_ascii_case(owner))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UsbDrive {
    pub letter: String,
    /// Stable volume GUID path captured with the displayed metadata. Never fall back
    /// to a drive letter alone when the user confirms a destructive operation.
    pub volume_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_snapshot: Option<FormatSnapshot>,
    /// BitLocker may identify a locked volume before Mount Manager exposes
    /// its GUID. This binding only permits opening the Windows unlock UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unlock_volume_id: Option<String>,
    pub label: String,
    pub size_gb: f64,
    pub free_gb: f64,
    pub filesystem: String,
    /// ready | locked | unavailable
    pub access_state: String,
    /// IOCTL_STORAGE_GET_DEVICE_NUMBER with a current DOS mapping fallback.
    pub disk_number: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsbStorageSlot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_warning: Option<String>,
    pub name: String,
    pub instance_id: String,
    pub access_state: String,
    pub volume_letters: Vec<String>,
    pub disk_number: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsbStorageDevice {
    pub name: String,
    pub instance_id: String,
    pub bus_type: String,
    pub status: String,
    pub problem_code: Option<u32>,
    /// mounted | locked | offline | unpartitioned | no_drive_letter | no_media | unknown
    pub access_state: String,
    pub volume_letters: Vec<String>,
    /// Windows device container for one physical enclosure. Card readers remain per disk.
    pub physical_id: String,
    /// external_disk | card_reader | unknown
    pub device_kind: String,
    pub disk_numbers: Vec<u32>,
    /// Physical members exposed by the enclosure. Primarily used as card-reader slots.
    pub slots: Vec<UsbStorageSlot>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LockingProcess {
    pub drive_letter: String,
    pub volume_id: String,
    pub pid: u32,
    pub started_at: String,
    pub name: String,
    pub path: Option<String>,
    /// This list is a path/command-line correlation, not authoritative handle evidence.
    pub confidence: String,
    pub can_close: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsbDiagReport {
    pub services: ServicesReport,
    pub drives: Vec<UsbDrive>,
    pub devices: Vec<UsbStorageDevice>,
    pub topology_error: Option<String>,
    pub service_error: Option<String>,
    pub bitlocker_error: Option<String>,
    /// False only for the immediate Win32 volume snapshot while full topology
    /// and driver inspection continues in the background.
    pub complete: bool,
}

#[derive(Default)]
struct UsbDiagCache {
    running: bool,
    invalidated: bool,
    finished_at: Option<Instant>,
    report: Option<UsbDiagReport>,
}

static USB_DIAG_CACHE: OnceLock<(Mutex<UsbDiagCache>, Condvar)> = OnceLock::new();
static USB_OPERATION: Mutex<()> = Mutex::new(());
const DRIVE_TYPE_REMOVABLE: u32 = 2;
const DRIVE_TYPE_FIXED: u32 = 3;

#[derive(Debug, Deserialize)]
struct LogicalDisk {
    #[serde(rename = "DeviceID")]
    device_id: Option<String>,
    #[serde(rename = "VolumeName")]
    volume_name: Option<String>,
    #[serde(rename = "Size")]
    size: Option<u64>,
    #[serde(rename = "FreeSpace")]
    free_space: Option<u64>,
    #[serde(rename = "FileSystem")]
    file_system: Option<String>,
}

pub fn diagnose() -> Result<UsbDiagReport, String> {
    let requested_at = Instant::now();
    let (lock, ready) =
        USB_DIAG_CACHE.get_or_init(|| (Mutex::new(UsbDiagCache::default()), Condvar::new()));
    let mut cache = lock
        .lock()
        .map_err(|_| "USB diagnostic cache lock failed".to_string())?;
    loop {
        if let (Some(finished_at), Some(report)) = (cache.finished_at, cache.report.as_ref()) {
            // Only waiters that overlapped this query can reuse its evidence.
            if finished_at >= requested_at {
                return Ok(report.clone());
            }
        }
        if !cache.running {
            cache.running = true;
            cache.invalidated = false;
            break;
        }
        cache = ready
            .wait(cache)
            .map_err(|_| "USB diagnostic cache wait failed".to_string())?;
    }
    drop(cache);

    let result = std::panic::catch_unwind(diagnose_uncached)
        .unwrap_or_else(|_| Err("USB diagnostic terminated unexpectedly".into()));
    if let Ok(mut cache) = lock.lock() {
        cache.running = false;
        ready.notify_all();
        if cache.invalidated {
            return Err("usb:target_changed".into());
        }
        if let Ok(report) = &result {
            cache.finished_at = Some(Instant::now());
            cache.report = Some(report.clone());
        }
    }
    result
}

/// Fast first paint: Windows already exposes mounted volume metadata without
/// waiting for the slower Storage/PnP topology walk. The complete scan still
/// runs immediately afterward and replaces this report.
pub fn diagnose_quick() -> Result<UsbDiagReport, String> {
    let (services, drives) = std::thread::scope(|scope| {
        let services_task = scope.spawn(|| services::diagnose_group(USB));
        let drives_task = scope.spawn(list_removable_drives_native);
        (
            services_task
                .join()
                .unwrap_or_else(|_| Err("USB service quick scan stopped".into())),
            drives_task
                .join()
                .unwrap_or_else(|_| Err("USB volume quick scan stopped".into())),
        )
    });
    // An incomplete quick snapshot must not prevent the full query from running.
    let (services, service_error) = usb_services(services);
    let (drives, topology_error) = match drives {
        Ok(drives) => (drives, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    Ok(UsbDiagReport {
        services,
        service_error,
        drives,
        devices: Vec::new(),
        topology_error,
        bitlocker_error: None,
        complete: false,
    })
}

pub fn invalidate_diagnostic_cache() {
    if let Some((lock, _)) = USB_DIAG_CACHE.get() {
        if let Ok(mut cache) = lock.lock() {
            cache.invalidated = true;
            cache.finished_at = None;
            cache.report = None;
        }
    }
}

fn usb_services(result: Result<ServicesReport, String>) -> (ServicesReport, Option<String>) {
    match result {
        Ok(report) => (report, None),
        Err(error) => {
            crate::utils::logging::warn(format!("USB services: {error}"));
            (ServicesReport::default(), Some(error))
        }
    }
}

fn diagnose_uncached() -> Result<UsbDiagReport, String> {
    let (services, mut drives, mut devices, mut topology_error) = std::thread::scope(|scope| {
        let services_task = scope.spawn(|| {
            let started = std::time::Instant::now();
            let result = services::diagnose_group(USB);
            crate::utils::logging::info(format!(
                "performance usb_component=services run_ms={}",
                started.elapsed().as_millis()
            ));
            result
        });
        let drives_task = scope.spawn(|| {
            let started = std::time::Instant::now();
            let result = list_removable_drives_native();
            crate::utils::logging::info(format!(
                "performance usb_component=drives run_ms={}",
                started.elapsed().as_millis()
            ));
            result
        });
        let devices_task = scope.spawn(|| {
            let started = std::time::Instant::now();
            let result = topology::list();
            crate::utils::logging::info(format!(
                "performance usb_component=devices run_ms={}",
                started.elapsed().as_millis()
            ));
            result
        });
        let services = services_task
            .join()
            .unwrap_or_else(|_| Err("USB 服务扫描异常终止".to_string()));
        let drives = drives_task
            .join()
            .unwrap_or_else(|_| Err("USB 盘符扫描异常终止".to_string()));
        let (devices, mut topology_error) = devices_task
            .join()
            .unwrap_or_else(|_| (Vec::new(), Some("USB topology worker stopped".into())));
        let drives = read_drives(drives, &devices, &mut topology_error);
        Ok::<_, String>((services, drives, devices, topology_error))
    })?;
    let (services, service_error) = usb_services(services);
    let attach_started = std::time::Instant::now();
    attach_drive_letters_to_slots(&mut drives, &mut devices, &mut topology_error);
    crate::utils::logging::info(format!(
        "performance usb_component=slot_mapping run_ms={}",
        attach_started.elapsed().as_millis()
    ));
    let bitlocker_started = std::time::Instant::now();
    let candidates = bitlocker_candidate_letters(&drives, &devices);
    let bitlocker_error = bitlocker::refresh(&mut drives, &candidates);
    if let Some(error) = &bitlocker_error {
        crate::utils::logging::warn(format!("USB BitLocker: {error}"));
    }
    // A slow Storage or BitLocker provider may outlive the original mount.
    for drive in &mut drives {
        if drive.access_state == "ready" {
            let current = volume_identity(&drive.letter);
            if current.is_none() || !same_mount(drive.volume_id.as_deref(), current.as_deref()) {
                drive.invalidate_mount();
                note_topology_error(
                    &mut topology_error,
                    format!("USB {}: mount changed during scan", drive.letter),
                );
            }
        }
    }
    apply_volume_states(&drives, &mut devices);
    crate::utils::logging::info(format!(
        "performance usb_component=bitlocker run_ms={}",
        bitlocker_started.elapsed().as_millis()
    ));
    Ok(UsbDiagReport {
        services,
        drives,
        devices,
        topology_error,
        service_error,
        bitlocker_error,
        complete: true,
    })
}

fn list_removable_drives_native() -> Result<Vec<UsbDrive>, String> {
    list_drives_native(None)
}

// Empty removable drives can prompt for media in a background scan. Scope
// suppression to this synchronous worker, preserving the caller's other flags.
struct MediaProbe(THREAD_ERROR_MODE);

impl MediaProbe {
    fn start() -> Result<Self, String> {
        let previous = THREAD_ERROR_MODE(unsafe { GetThreadErrorMode() });
        unsafe { SetThreadErrorMode(previous | SEM_FAILCRITICALERRORS, None) }
            .map_err(|err| format!("USB media probe: {err}"))?;
        Ok(Self(previous))
    }
}

impl Drop for MediaProbe {
    fn drop(&mut self) {
        if let Err(err) = unsafe { SetThreadErrorMode(self.0, None) } {
            logging::warn(format!("USB media probe restore: {err}"));
        }
    }
}

fn list_drives_native(known_volumes: Option<&[String]>) -> Result<Vec<UsbDrive>, String> {
    let _probe = MediaProbe::start()?;
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err("GetLogicalDrives failed".into());
    }
    let mut drives = Vec::new();
    for index in 0..26_u32 {
        if mask & (1 << index) == 0 {
            continue;
        }
        let letter = (b'A' + index as u8) as char;
        let root = format!("{letter}:\\");
        let wide = root
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let drive_letter = format!("{letter}:");
        if known_volumes.is_some_and(|letters| !letters.contains(&drive_letter)) {
            continue;
        }
        let kind = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
        if kind != DRIVE_TYPE_REMOVABLE && !(known_volumes.is_some() && kind == DRIVE_TYPE_FIXED) {
            continue;
        }
        let volume_id = volume_identity(&drive_letter);
        let mut available = 0_u64;
        let mut total = 0_u64;
        let mut free = 0_u64;
        let space = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut available),
                Some(&mut total),
                Some(&mut free),
            )
        };
        let mut label_buffer = [0_u16; 261];
        let mut filesystem_buffer = [0_u16; 64];
        let mut serial = 0;
        let volume = unsafe {
            GetVolumeInformationW(
                PCWSTR(wide.as_ptr()),
                Some(&mut label_buffer),
                Some(&mut serial),
                None,
                None,
                Some(&mut filesystem_buffer),
            )
        };
        let label = wide_buffer_string(&label_buffer).filter(|value| !value.is_empty());
        let filesystem = wide_buffer_string(&filesystem_buffer)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "—".into());
        let disk_number = query_drive_disk_number(&drive_letter);
        let current = volume_identity(&drive_letter);
        if !same_mount(volume_id.as_deref(), current.as_deref()) {
            logging::warn(format!(
                "USB {drive_letter} changed during metadata collection"
            ));
            continue;
        }
        let ready = volume_id.is_some()
            && space.is_ok()
            && volume.is_ok()
            && total > 0
            && available <= total
            && filesystem_buffer[0] != 0;
        drives.push(UsbDrive {
            letter: drive_letter.clone(),
            volume_id,
            format_snapshot: ready.then_some(FormatSnapshot {
                serial,
                disk_number,
                owner: None,
            }),
            unlock_volume_id: None,
            label: label.unwrap_or_else(|| drive_letter.clone()),
            size_gb: total as f64 / 1_073_741_824.0,
            free_gb: available as f64 / 1_073_741_824.0,
            filesystem,
            access_state: if ready {
                "ready".into()
            } else {
                "unavailable".into()
            },
            disk_number,
        });
    }
    Ok(drives)
}

// A missing GUID at both ends can describe an empty slot or locked volume.
// Such rows are retained as unavailable, never as verified, mounted data.
fn same_mount(before: Option<&str>, after: Option<&str>) -> bool {
    match (before, after) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

impl UsbDrive {
    fn invalidate_mount(&mut self) {
        self.volume_id = None;
        self.unlock_volume_id = None;
        self.format_snapshot = None;
        self.access_state = "unavailable".into();
    }
}

fn volume_identity(letter: &str) -> Option<String> {
    let letter = normalize_drive_letter(letter).ok()?;
    let root: Vec<u16> = format!("{letter}:\\\0").encode_utf16().collect();
    let mut name = [0u16; 64];
    unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(root.as_ptr()), &mut name) }.ok()?;
    wide_buffer_string(&name).filter(|id| valid_volume_id(id))
}

fn valid_volume_id(id: &str) -> bool {
    let Some(guid) = id
        .strip_prefix(r"\\?\Volume{")
        .and_then(|value| value.strip_suffix("}\\"))
    else {
        return false;
    };
    guid.len() == 36
        && guid.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn volume_matches(letter: &str, expected: &str) -> bool {
    valid_volume_id(expected)
        && volume_identity(letter).is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
}

fn wide_buffer_string(buffer: &[u16]) -> Option<String> {
    let length = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    String::from_utf16(&buffer[..length]).ok()
}

#[derive(Debug, Serialize)]
pub struct UsbEjectResult {
    /// ejected | volume_ejected | busy | permission_required | vetoed | failed
    pub status: String,
    /// flush | lock | dismount | pnp
    pub stage: String,
    pub blockers: Vec<LockingProcess>,
    pub blocker_scan_failed: bool,
    pub data_removed: bool,
    /// Other partitions on the same confirmed removal target must not be
    /// ejected again by a multi-slot request.
    pub ejected_volume_ids: Vec<String>,
    pub veto_type: Option<String>,
    pub veto_name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UsbCloseProcessResult {
    /// requested | protected | no_window | not_found
    pub status: String,
}

#[derive(Debug)]
struct EjectTarget {
    scope: Option<pnp::RemovalScope>,
    pnp_device_id: String,
    storage_device_id: String,
    auxiliary_device_ids: Vec<String>,
    volume_letters: Vec<String>,
    volume_ids: Vec<String>,
    volume_device_ids: Vec<String>,
}

#[repr(C)]
struct RawDeviceInterfaceData {
    cb_size: u32,
    interface_class_guid: GUID,
    flags: u32,
    reserved: usize,
}

#[repr(C)]
struct RawDevInfoData {
    cb_size: u32,
    class_guid: GUID,
    dev_inst: u32,
    reserved: usize,
}

#[repr(C)]
#[derive(Default)]
struct StorageDeviceNumber {
    device_type: u32,
    device_number: u32,
    partition_number: u32,
}

struct VolumeHandle(HANDLE);

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[link(name = "setupapi")]
unsafe extern "system" {
    fn SetupDiGetClassDevsW(
        class_guid: *const GUID,
        enumerator: *const u16,
        hwnd_parent: *mut std::ffi::c_void,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn SetupDiEnumDeviceInterfaces(
        device_info_set: *mut std::ffi::c_void,
        device_info_data: *const RawDevInfoData,
        interface_class_guid: *const GUID,
        member_index: u32,
        device_interface_data: *mut RawDeviceInterfaceData,
    ) -> i32;
    fn SetupDiGetDeviceInterfaceDetailW(
        device_info_set: *mut std::ffi::c_void,
        device_interface_data: *const RawDeviceInterfaceData,
        device_interface_detail_data: *mut u8,
        device_interface_detail_data_size: u32,
        required_size: *mut u32,
        device_info_data: *mut RawDevInfoData,
    ) -> i32;
    fn SetupDiGetDeviceInstanceIdW(
        device_info_set: *mut std::ffi::c_void,
        device_info_data: *const RawDevInfoData,
        device_instance_id: *mut u16,
        device_instance_id_size: u32,
        required_size: *mut u32,
    ) -> i32;
    fn SetupDiDestroyDeviceInfoList(device_info_set: *mut std::ffi::c_void) -> i32;
}

fn is_detached_storage_node(device: &UsbStorageDevice) -> bool {
    // Windows keeps safely removed USBSTOR nodes in Win32_PnPEntity briefly (and
    // sometimes until the next enumeration). Codes 45 and 47 mean disconnected or
    // prepared for removal, not a driver fault that should be shown to the user.
    matches!(device.problem_code, Some(45 | 47))
        && device.volume_letters.is_empty()
        && matches!(device.access_state.as_str(), "unknown" | "no_media")
}

fn state_rank(state: &str) -> u8 {
    match state {
        "locked" => 6,
        "unavailable" => 5,
        // One enclosure can expose several LUNs (for example, a usable data disk
        // plus an offline virtual CD). A mounted member means the physical device
        // is usable and must not be hidden by an inactive companion LUN.
        "mounted" => 4,
        "offline" => 3,
        "no_drive_letter" | "unpartitioned" => 2,
        _ => 1,
    }
}

fn group_physical_devices(devices: Vec<UsbStorageDevice>) -> Vec<UsbStorageDevice> {
    use std::collections::HashMap;
    let mut groups: HashMap<String, UsbStorageDevice> = HashMap::new();
    for mut device in devices {
        let key = device.physical_id.clone();
        if let Some(existing) = groups.get_mut(&key) {
            if state_rank(&device.access_state) > state_rank(&existing.access_state) {
                existing.access_state = device.access_state;
            }
            existing.problem_code = match (existing.problem_code, device.problem_code) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(0), None) | (None, Some(0)) => None,
                (a, b) => a.or(b),
            };
            if device.device_kind == "card_reader" {
                existing.device_kind = device.device_kind;
            }
            existing.volume_letters.append(&mut device.volume_letters);
            existing.disk_numbers.append(&mut device.disk_numbers);
            existing.slots.append(&mut device.slots);
            existing.volume_letters.sort();
            existing.volume_letters.dedup();
            existing.disk_numbers.sort_unstable();
            existing.disk_numbers.dedup();
            existing.slots.sort_by_key(|slot| slot.disk_number);
        } else {
            groups.insert(key, device);
        }
    }
    let mut grouped: Vec<_> = groups.into_values().collect();
    for device in &mut grouped {
        let generic_multi_slot = device.slots.len() > 1
            && device.slots.iter().all(|slot| {
                let name = slot.name.to_ascii_lowercase();
                name.contains("massstorageclass") || name.contains("card reader")
            });
        if generic_multi_slot {
            device.device_kind = "card_reader".into();
        }
    }
    grouped.sort_by(|a, b| a.name.cmp(&b.name));
    grouped
}

fn read_drives(
    initial: Result<Vec<UsbDrive>, String>,
    devices: &[UsbStorageDevice],
    error: &mut Option<String>,
) -> Vec<UsbDrive> {
    let mut drives = match initial {
        Ok(drives) => drives,
        Err(cause) => {
            note_topology_error(error, cause);
            Vec::new()
        }
    };
    let mut wanted = devices
        .iter()
        .flat_map(|device| device.volume_letters.iter().cloned())
        .collect::<std::collections::BTreeSet<_>>();
    let numbers = devices
        .iter()
        .flat_map(|device| device.disk_numbers.iter().copied())
        .collect::<std::collections::BTreeSet<_>>();
    // Also cover fixed USB disks when the Storage partition provider is absent,
    // or a bridge does not expose a DriveLetter property.
    if !numbers.is_empty() {
        let mask = unsafe { GetLogicalDrives() };
        for i in 0u8..26 {
            if mask & (1u32 << i) == 0 {
                continue;
            }
            let letter = format!("{}:", (b'A' + i) as char);
            if wanted.contains(&letter) || drives.iter().any(|d| d.letter == letter) {
                continue;
            }
            let root: Vec<_> = format!("{letter}\\\0").encode_utf16().collect();
            if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_TYPE_FIXED
                && query_drive_disk_number(&letter).is_some_and(|n| numbers.contains(&n))
            {
                wanted.insert(letter);
            }
        }
    }
    let missing = wanted
        .iter()
        .filter(|l| !drives.iter().any(|d| &d.letter == *l))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        match list_drives_native(Some(&missing)) {
            Ok(extra) => drives.extend(extra),
            Err(cause) => note_topology_error(error, cause),
        }
    }
    if error.is_some()
        || wanted
            .iter()
            .any(|l| !drives.iter().any(|d| &d.letter == l))
    {
        match list_drives_fallback(numbers) {
            Ok(extra) => {
                for drive in extra {
                    if !drives.iter().any(|known| known.letter == drive.letter) {
                        drives.push(drive);
                    }
                }
            }
            Err(cause) => note_topology_error(error, cause),
        }
    }
    if wanted
        .iter()
        .any(|l| !drives.iter().any(|d| &d.letter == l))
    {
        note_topology_error(error, "USB volume mappings incomplete".into());
    }
    drives.sort_by(|a, b| a.letter.cmp(&b.letter));
    drives
}

fn note_topology_error(error: &mut Option<String>, cause: String) {
    crate::utils::logging::warn(format!("USB topology: {cause}"));
    if let Some(previous) = error {
        previous.push_str("; ");
        previous.push_str(&cause);
    } else {
        *error = Some(cause);
    }
}

fn attach_drive_letters_to_slots(
    drives: &mut [UsbDrive],
    devices: &mut [UsbStorageDevice],
    error: &mut Option<String>,
) {
    for drive in drives.iter_mut() {
        let mut matches = Vec::new();
        for (d, device) in devices.iter().enumerate() {
            for (s, slot) in device.slots.iter().enumerate() {
                if slot.volume_letters.contains(&drive.letter)
                    || (drive.disk_number.is_some() && slot.disk_number == drive.disk_number)
                {
                    matches.push((d, s));
                }
            }
        }
        if matches.is_empty() {
            continue;
        }
        let (d, s) = matches[0];
        let slot = &devices[d].slots[s];
        let mismatch = drive
            .disk_number
            .zip(slot.disk_number)
            .is_some_and(|(a, b)| a != b);
        if matches.len() > 1
            || mismatch
            || (slot.access_state == "no_media"
                && (drive.access_state == "ready" || drive.volume_id.is_some()))
            || (slot.access_state == "offline" && drive.access_state == "ready")
        {
            for (d, s) in matches {
                devices[d].slots[s]
                    .volume_letters
                    .retain(|l| l != &drive.letter);
                devices[d].volume_letters.retain(|l| l != &drive.letter);
            }
            drive.invalidate_mount();
            note_topology_error(error, "Conflicting USB disk and volume evidence".into());
            continue;
        }
        let device = &mut devices[d];
        let slot = &mut device.slots[s];
        if let Some(snapshot) = &mut drive.format_snapshot {
            snapshot.disk_number = snapshot.disk_number.or(slot.disk_number);
            // A fallback "disk:N" label is not a PnP instance identifier.
            if slot.instance_id.contains('\\') {
                snapshot.owner = Some(slot.instance_id.clone());
            }
        }
        if !slot.volume_letters.contains(&drive.letter) {
            slot.volume_letters.push(drive.letter.clone());
            slot.volume_letters.sort();
        }
        if !device.volume_letters.contains(&drive.letter) {
            device.volume_letters.push(drive.letter.clone());
            device.volume_letters.sort();
        }
    }
}

fn apply_volume_states(drives: &[UsbDrive], devices: &mut [UsbStorageDevice]) {
    for device in devices {
        for slot in &mut device.slots {
            if matches!(slot.access_state.as_str(), "no_media" | "offline")
                || slot.volume_letters.is_empty()
            {
                continue;
            }
            let volumes = drives
                .iter()
                .filter(|drive| slot.volume_letters.contains(&drive.letter));
            slot.access_state = if volumes.clone().any(|d| d.access_state == "locked") {
                "locked"
            } else if volumes.clone().any(|d| d.access_state != "ready")
                || volumes.count() != slot.volume_letters.len()
            {
                "unavailable"
            } else {
                "mounted"
            }
            .into();
        }
        if let Some(slot) = device
            .slots
            .iter()
            .max_by_key(|slot| state_rank(&slot.access_state))
        {
            device.access_state.clone_from(&slot.access_state);
        }
    }
}

fn query_drive_disk_number(letter: &str) -> Option<u32> {
    let letter = normalize_drive_letter(letter).ok()?;
    let dos_name = format!("{letter}:");
    if let Some(handle) = open_storage(&format!(r"\\.\{dos_name}")) {
        if let Some(number) = storage_number_from_handle(handle.0) {
            return Some(number.device_number);
        }
        // Extents are inventory evidence only. Operations still require
        // the direct disk IOCTL and independent ownership checks.
        if let Ok(number) = volume_disk_extent(handle.0) {
            return number;
        }
    }
    let wide = dos_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut target = [0u16; 1024];
    let length = unsafe { QueryDosDeviceW(PCWSTR(wide.as_ptr()), Some(&mut target)) };
    if length == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&target[..length as usize]);
    parse_disk_number_from_dos_target(&path)
}

fn parse_disk_number_from_dos_target(path: &str) -> Option<u32> {
    let current = path.split('\0').next()?.to_ascii_lowercase();
    let tail = current.strip_prefix(r"\device\harddisk")?;
    let (number, _) = tail.split_once('\\')?;
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok().filter(|&n| n != u32::MAX)
}

fn list_drives_fallback(numbers: std::collections::BTreeSet<u32>) -> Result<Vec<UsbDrive>, String> {
    let _probe = MediaProbe::start()?;
    // The Storage provider can take several seconds. Bind a GUID to the result
    // only if the same local volume was present at both ends of enumeration.
    let mask = unsafe { GetLogicalDrives() };
    let identities: std::collections::HashMap<_, _> = (0u8..26)
        .filter(|index| mask & (1u32 << *index) != 0)
        .filter_map(|index| {
            let letter = format!("{}:", (b'A' + index) as char);
            let root: Vec<u16> = format!("{letter}\\\0").encode_utf16().collect();
            let drive_type = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
            if !matches!(drive_type, DRIVE_TYPE_REMOVABLE | DRIVE_TYPE_FIXED) {
                return None;
            }
            volume_identity(&letter).map(|id| (letter, id))
        })
        .collect();
    let mut drives = wmi_runner::run(move |wmi| {
        let mut disks: Vec<LogicalDisk> = wmi.raw_query(
            "SELECT DeviceID, VolumeName, Size, FreeSpace, FileSystem FROM Win32_LogicalDisk WHERE DriveType=2"
        )?;
        // Older bridges may be missing from MSFT_Partition. Query only proven USB
        // members and use the legacy associations to recover their fixed letters.
        for number in numbers {
            let query =
                format!("SELECT DeviceID FROM Win32_DiskPartition WHERE DiskIndex={number}");
            #[derive(Deserialize)]
            struct LegacyPartition {
                #[serde(rename = "DeviceID")]
                id: String,
            }
            let partitions: Vec<LegacyPartition> = match wmi.raw_query(query) {
                Ok(rows) => rows,
                Err(cause) => {
                    crate::utils::logging::warn(format!("Win32_DiskPartition: {cause}"));
                    continue;
                }
            };
            for partition in partitions {
                if !partition
                    .id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " #,".contains(c))
                {
                    continue;
                }
                let query = format!("ASSOCIATORS OF {{Win32_DiskPartition.DeviceID='{}'}} WHERE AssocClass=Win32_LogicalDiskToPartition ResultClass=Win32_LogicalDisk",partition.id);
                match wmi.raw_query::<LogicalDisk>(query) {
                    Ok(rows) => disks.extend(rows),
                    Err(cause) => crate::utils::logging::warn(format!(
                        "Win32_LogicalDiskToPartition: {cause}"
                    )),
                }
            }
        }
        Ok(disks
            .into_iter()
            .filter_map(map_logical_disk)
            .collect::<Vec<_>>())
    })?;
    drives.retain_mut(|drive| {
        drive.disk_number = query_drive_disk_number(&drive.letter);
        let saved = identities.get(&drive.letter);
        let current = volume_identity(&drive.letter);
        if !same_mount(saved.map(String::as_str), current.as_deref()) {
            logging::warn(format!("USB {} changed during WMI fallback", drive.letter));
            return false;
        }
        drive.volume_id = current;
        true
    });
    drives.sort_by(|a, b| a.letter.cmp(&b.letter));
    Ok(drives)
}

fn map_logical_disk(d: LogicalDisk) -> Option<UsbDrive> {
    let letter = format!("{}:", normalize_drive_letter(&d.device_id?).ok()?);
    Some(UsbDrive {
        letter: letter.clone(),
        volume_id: None,
        format_snapshot: None,
        unlock_volume_id: None,
        label: d
            .volume_name
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| letter.clone()),
        size_gb: d.size.unwrap_or(0) as f64 / 1_073_741_824.0,
        free_gb: d.free_space.unwrap_or(0) as f64 / 1_073_741_824.0,
        filesystem: d.file_system.unwrap_or_else(|| "—".into()),
        // Win32_LogicalDisk can retain the last file system and capacity.
        // Only a successful live scan can establish volume readiness.
        access_state: "unavailable".into(),
        disk_number: None,
    })
}

fn bitlocker_candidate_letters(drives: &[UsbDrive], devices: &[UsbStorageDevice]) -> Vec<String> {
    use std::collections::HashSet;

    let no_media_letters = devices
        .iter()
        .flat_map(|device| &device.slots)
        .filter(|slot| slot.access_state == "no_media")
        .flat_map(|slot| &slot.volume_letters)
        .map(|letter| letter.trim_end_matches(':').to_ascii_uppercase())
        .collect::<HashSet<_>>();
    drives
        .iter()
        .filter(|drive| drive.access_state == "unavailable")
        .map(|drive| drive.letter.trim_end_matches(':').to_ascii_uppercase())
        .filter(|letter| !no_media_letters.contains(letter))
        .collect()
}

pub fn find_locking_processes(
    drive_letter: &str,
    expected_volume_id: &str,
) -> Result<Vec<LockingProcess>, String> {
    let letter = normalize_drive_letter(drive_letter)?;
    if !volume_matches(&letter, expected_volume_id) {
        return Err("usb_processes:target_changed".into());
    }
    processes::find(&letter, expected_volume_id)
}

fn begin_operation() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    let guard = USB_OPERATION.try_lock().map_err(|_| "usb:busy")?;
    if format::in_progress() {
        return Err("usb:busy".into());
    }
    Ok(guard)
}

fn normalize_format_filesystem(value: &str) -> Result<&'static str, String> {
    match value.trim().to_ascii_uppercase().as_str() {
        "NTFS" => Ok("NTFS"),
        "EXFAT" => Ok("exFAT"),
        "FAT32" => Ok("FAT32"),
        _ => Err("unsupported_filesystem".into()),
    }
}

fn read_volume_format_state(letter: &str) -> Result<(String, String, u32), String> {
    let _probe = MediaProbe::start()?;
    let root = format!("{letter}:\\");
    let wide = root
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut label_buffer = [0_u16; 261];
    let mut filesystem_buffer = [0_u16; 64];
    let mut serial = 0;
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            Some(&mut label_buffer),
            Some(&mut serial),
            None,
            None,
            Some(&mut filesystem_buffer),
        )
        .map_err(|error| format!("usb_format:verification_read_failed:{error}"))?;
    }
    Ok((
        wide_buffer_string(&filesystem_buffer).unwrap_or_default(),
        wide_buffer_string(&label_buffer).unwrap_or_default(),
        serial,
    ))
}

/// Format one mounted volume, never an entire physical disk. The USB and system-volume
/// checks are repeated immediately before the destructive operation so a stale scan or
/// reassigned drive letter cannot redirect the request to another disk.
pub fn format_volume(
    drive_letter: &str,
    filesystem: &str,
    label: &str,
    full: bool,
    expected_volume_id: &str,
    snapshot: FormatSnapshot,
) -> Result<(), String> {
    let letter = normalize_drive_letter(drive_letter)?;
    let filesystem = normalize_format_filesystem(filesystem)?;
    let label = label.trim();
    if label.encode_utf16().count() > 32 || label.contains(['\r', '\n', '\0']) {
        return Err("invalid_volume_label".into());
    }
    let _operation = begin_operation()?;
    if !volume_matches(&letter, expected_volume_id) {
        return Err("usb_format:volume_not_found:target_changed".into());
    }
    if !crate::utils::elevated::is_elevated() {
        return Err("usb_format:access_denied".into());
    }
    format::ensure_confirmed(&letter, expected_volume_id)?;
    let result = format::run(
        &letter,
        filesystem,
        label,
        full,
        expected_volume_id,
        snapshot,
    );
    invalidate_diagnostic_cache();
    result
}

/// Ask an interactive application to close normally. This never force-terminates a process,
/// so the application can still ask the user to save work or refuse to close.
pub fn request_close_process(
    pid: u32,
    drive_letter: &str,
    expected_process_name: &str,
    expected_started_at: &str,
    expected_volume_id: &str,
) -> Result<UsbCloseProcessResult, String> {
    if pid <= 4 || pid == std::process::id() {
        return Ok(UsbCloseProcessResult {
            status: "protected".into(),
        });
    }
    let letter = normalize_drive_letter(drive_letter)?;
    let expected_name = expected_process_name.trim();
    if expected_name.is_empty()
        || expected_name.len() > 260
        || expected_name
            .chars()
            .any(|character| matches!(character, '\r' | '\n' | '\0'))
    {
        return Err("usb_close:invalid_process_name".into());
    }
    let _operation = begin_operation()?;
    if !volume_matches(&letter, expected_volume_id) {
        return Err("usb_close:target_changed".into());
    }
    // A valid path on a system or unrelated disk must never authorize a
    // close request. Verify USB ownership independently of the UI.
    resolve_eject_target(&letter, expected_volume_id)?;
    processes::request_close(
        pid,
        &letter,
        expected_name,
        expected_started_at,
        expected_volume_id,
    )
}

pub fn open_volume(drive_letter: &str, expected_volume_id: &str) -> Result<(), String> {
    use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let letter = normalize_drive_letter(drive_letter)?;
    let mut windows = [0u16; 261];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut windows)) } as usize;
    if len == 0 || len >= windows.len() {
        return Err("usb_open:windows_directory".into());
    }
    let system = String::from_utf16(&windows[..len]).map_err(|_| "usb_open:windows_directory")?;
    if !bitlocker::unlock_target_matches(&letter, expected_volume_id) {
        return Err("usb_open:target_changed".into());
    }
    std::process::Command::new(std::path::Path::new(&system).join("explorer.exe"))
        .arg(format!(r"{letter}:\"))
        .spawn()
        .map_err(|error| format!("usb_open:failed:{error}"))?;
    Ok(())
}

pub fn eject_drive(drive_letter: &str, expected_volume_id: &str) -> Result<UsbEjectResult, String> {
    let letter = normalize_drive_letter(drive_letter)?;
    let expected_volume_id = expected_volume_id.to_owned();
    let deadline = Instant::now() + Duration::from_secs(90);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // Keep the mutation lock on the worker even if the caller stops waiting
    // for a Windows provider, shell extension or the UAC helper.
    std::thread::Builder::new()
        .name("usb-eject".into())
        .spawn(move || {
            let result = (|| {
                let _operation = begin_operation()?;
                if !volume_matches(&letter, &expected_volume_id) {
                    return Err("usb_eject:target_changed".into());
                }
                let target = resolve_eject_target(&letter, &expected_volume_id)?;
                let result = request_target_eject(&target, deadline).and_then(|mut report| {
                    if report.status == "ejected" {
                        confirm_ejected_volumes(
                            &target.volume_letters,
                            deadline,
                            || unsafe { GetLogicalDrives() },
                            std::thread::sleep,
                        )?;
                        report.ejected_volume_ids.clone_from(&target.volume_ids);
                    }
                    Ok(report)
                });
                invalidate_diagnostic_cache();
                result.map(|mut report| {
                    if report.status != "ejected" {
                        collect_blockers(&target, &mut report);
                    }
                    report
                })
            })();
            let _ = tx.send(result);
        })
        .map_err(|e| format!("usb_eject:worker:{e}"))?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "usb_eject:outcome_unknown".to_string())?
}

fn normalize_drive_letter(value: &str) -> Result<String, String> {
    let trimmed = value.trim().trim_end_matches([':', '\\', '/']);
    if trimmed.len() != 1 || !trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return Err("Invalid drive letter".into());
    }
    Ok(trimmed.to_ascii_uppercase())
}

fn resolve_eject_target(letter: &str, expected_volume_id: &str) -> Result<EjectTarget, String> {
    let (mut target, disk_ids) = topology::eject_target(letter)?;
    target.select_volume(letter, expected_volume_id)?;
    for (drive, id) in target.volume_letters.iter().zip(&target.volume_ids) {
        format::ensure_confirmed(drive.trim_end_matches(':'), id)?;
    }
    // Also protect disks whose volumes temporarily have no drive letters.
    for owner in disk_ids {
        format::ensure_disk_idle(&owner)?;
    }
    revalidate_target(&target)?;
    Ok(target)
}

impl EjectTarget {
    fn select_volume(&mut self, letter: &str, expected: &str) -> Result<(), String> {
        let selected = format!("{letter}:");
        if self.pnp_device_id.trim().is_empty()
            || self.storage_device_id.trim().is_empty()
            || self.volume_letters.len() != self.volume_ids.len()
            || self.volume_letters.len() != self.volume_device_ids.len()
        {
            return Err("usb_eject:target_changed".into());
        }
        let index = self
            .volume_letters
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&selected))
            .ok_or("usb_eject:target_changed")?;
        if !self.volume_ids[index].eq_ignore_ascii_case(expected)
            || !self.volume_device_ids[index].eq_ignore_ascii_case(&self.storage_device_id)
        {
            return Err("usb_eject:target_changed".into());
        }
        self.volume_letters.swap(0, index);
        self.volume_ids.swap(0, index);
        self.volume_device_ids.swap(0, index);
        Ok(())
    }
}

fn revalidate_target(target: &EjectTarget) -> Result<(), String> {
    check_attached_volumes(target, &std::collections::HashSet::new())
}

// A successful child removal can legitimately remove a drive letter. Never
// tolerate a reassignment, an unreadable mapping or an unverified owner.
fn check_attached_volumes(
    target: &EjectTarget,
    removed: &std::collections::HashSet<String>,
) -> Result<(), String> {
    if target
        .scope
        .as_ref()
        .is_some_and(|scope| !scope.revalidate(removed))
    {
        return Err("usb_eject:target_changed".into());
    }
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0
        || target.volume_letters.is_empty()
        || target.volume_letters.len() != target.volume_ids.len()
        || target.volume_letters.len() != target.volume_device_ids.len()
    {
        return Err("usb_eject:target_changed".into());
    }
    for ((drive, expected), owner) in target
        .volume_letters
        .iter()
        .zip(&target.volume_ids)
        .zip(&target.volume_device_ids)
    {
        let letter = normalize_drive_letter(drive)?;
        if removed.contains(drive) && mask & (1u32 << (letter.as_bytes()[0] - b'A')) == 0 {
            continue;
        }
        if !volume_matches(&letter, expected)
            || !storage_device_number(&format!(r"\\.\{letter}:"))
                .and_then(disk_instance_id)
                .is_some_and(|actual| actual.eq_ignore_ascii_case(owner))
        {
            return Err("usb_eject:target_changed".into());
        }
    }
    Ok(())
}

fn collect_blockers(target: &EjectTarget, result: &mut UsbEjectResult) {
    if result.status != "busy"
        && !matches!(
            result.veto_type.as_deref(),
            Some("pending_close" | "windows_app" | "windows_service" | "outstanding_open")
        )
    {
        return;
    }
    let volumes: Vec<_> = target
        .volume_letters
        .iter()
        .zip(&target.volume_ids)
        .filter(|(drive, id)| volume_matches(drive, id))
        .map(|(letter, id)| (letter.trim_end_matches(':'), id.as_str()))
        .collect();
    result.blocker_scan_failed = volumes.len() != target.volume_ids.len() && !result.data_removed;
    if volumes.is_empty() {
        result.blocker_scan_failed = true;
        return;
    }
    match processes::find_many(&volumes) {
        Ok(rows) => result.blockers = rows,
        Err(error) => {
            logging::warn(format!("USB process hints: {error}"));
            result.blocker_scan_failed = true;
        }
    }
}

fn storage_device_number(path: &str) -> Option<u32> {
    storage_number(path).map(|n| n.device_number)
}

fn storage_number(path: &str) -> Option<StorageDeviceNumber> {
    let handle = open_storage(path)?;
    storage_number_from_handle(handle.0)
}

fn open_storage(path: &str) -> Option<VolumeHandle> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .ok()?;
    Some(VolumeHandle(handle))
}

fn volume_disk_extent(handle: HANDLE) -> windows::core::Result<Option<u32>> {
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
    let mut extents = VOLUME_DISK_EXTENTS::default();
    let mut returned = 0;
    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            None,
            0,
            Some((&mut extents as *mut VOLUME_DISK_EXTENTS).cast()),
            std::mem::size_of_val(&extents) as u32,
            Some(&mut returned),
            None,
        )
    };
    // Never guess a unique owner from a DOS alias after a multi-extent reply.
    if let Err(error) = result {
        if error.code() == windows::Win32::Foundation::ERROR_MORE_DATA.to_hresult() {
            return Ok(None);
        }
        return Err(error);
    }
    Ok(single_disk_extent(&extents, returned))
}

fn single_disk_extent(extents: &VOLUME_DISK_EXTENTS, returned: u32) -> Option<u32> {
    let extent = &extents.Extents[0];
    (returned as usize == std::mem::size_of_val(extents)
        && extents.NumberOfDiskExtents == 1
        && extent.DiskNumber != u32::MAX
        && extent.StartingOffset >= 0
        && extent.ExtentLength > 0
        && extent
            .StartingOffset
            .checked_add(extent.ExtentLength)
            .is_some())
    .then_some(extent.DiskNumber)
}

fn storage_number_from_handle(handle: HANDLE) -> Option<StorageDeviceNumber> {
    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002d_1080;
    let mut number = StorageDeviceNumber::default();
    let mut returned = 0u32;
    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            None,
            0,
            Some((&mut number as *mut StorageDeviceNumber).cast()),
            std::mem::size_of::<StorageDeviceNumber>() as u32,
            Some(&mut returned),
            None,
        )
    };
    result.ok()?;
    checked_disk_number(number, returned)
}

fn checked_disk_number(number: StorageDeviceNumber, returned: u32) -> Option<StorageDeviceNumber> {
    const FILE_DEVICE_DISK: u32 = 7;
    (returned as usize == std::mem::size_of::<StorageDeviceNumber>()
        && number.device_type == FILE_DEVICE_DISK
        && number.device_number != u32::MAX)
        .then_some(number)
}

fn disk_instance_id(target_disk_number: u32) -> Option<String> {
    const DIGCF_PRESENT: u32 = 0x2;
    const DIGCF_DEVICEINTERFACE: u32 = 0x10;
    const GUID_DEVINTERFACE_DISK: GUID = GUID::from_u128(0x53f56307_b6bf_11d0_94f2_00a0c91efb8b);
    let info_set = unsafe {
        SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_DISK,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if info_set as isize == -1 {
        return None;
    }

    let mut found = None;
    for index in 0..256 {
        let mut interface_data = RawDeviceInterfaceData {
            cb_size: std::mem::size_of::<RawDeviceInterfaceData>() as u32,
            interface_class_guid: GUID::zeroed(),
            flags: 0,
            reserved: 0,
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(
                info_set,
                std::ptr::null(),
                &GUID_DEVINTERFACE_DISK,
                index,
                &mut interface_data,
            )
        } == 0
        {
            break;
        }

        let mut required = 0u32;
        let mut dev_info = RawDevInfoData {
            cb_size: std::mem::size_of::<RawDevInfoData>() as u32,
            class_guid: GUID::zeroed(),
            dev_inst: 0,
            reserved: 0,
        };
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &interface_data,
                std::ptr::null_mut(),
                0,
                &mut required,
                &mut dev_info,
            );
        }
        if required < 8 {
            continue;
        }
        let mut detail = vec![0u8; required as usize];
        unsafe {
            *(detail.as_mut_ptr() as *mut u32) = if cfg!(target_pointer_width = "64") {
                8
            } else {
                6
            };
        }
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &interface_data,
                detail.as_mut_ptr(),
                required,
                &mut required,
                &mut dev_info,
            )
        } == 0
        {
            continue;
        }
        let path_ptr = unsafe { detail.as_ptr().add(4) as *const u16 };
        let mut path_length = 0usize;
        while unsafe { *path_ptr.add(path_length) } != 0 {
            path_length += 1;
        }
        let path =
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(path_ptr, path_length) });
        if storage_device_number(&path) != Some(target_disk_number) {
            continue;
        }

        let mut instance_id = vec![0u16; 512];
        let mut instance_length = 0u32;
        if unsafe {
            SetupDiGetDeviceInstanceIdW(
                info_set,
                &dev_info,
                instance_id.as_mut_ptr(),
                instance_id.len() as u32,
                &mut instance_length,
            )
        } != 0
        {
            let length = instance_id
                .iter()
                .position(|value| *value == 0)
                .unwrap_or(instance_id.len());
            found = Some(String::from_utf16_lossy(&instance_id[..length]));
        }
        break;
    }
    unsafe {
        SetupDiDestroyDeviceInfoList(info_set);
    }
    found
}

fn eject_optical_media(device_id: &str) -> bool {
    const GUID_DEVINTERFACE_CDROM: GUID = GUID::from_u128(0x53f56308_b6bf_11d0_94f2_00a0c91efb8b);
    const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002d_4808;
    let Some(path) = device_interface_path(&GUID_DEVINTERFACE_CDROM, device_id) else {
        return false;
    };
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }) else {
        return false;
    };
    let mut returned = 0u32;
    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_EJECT_MEDIA,
            None,
            0,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .is_ok();
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

fn device_interface_path(class_guid: &GUID, target_device_id: &str) -> Option<String> {
    const DIGCF_PRESENT: u32 = 0x2;
    const DIGCF_DEVICEINTERFACE: u32 = 0x10;
    let info_set = unsafe {
        SetupDiGetClassDevsW(
            class_guid,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if info_set as isize == -1 {
        return None;
    }

    let mut found = None;
    for index in 0..256 {
        let mut interface_data = RawDeviceInterfaceData {
            cb_size: std::mem::size_of::<RawDeviceInterfaceData>() as u32,
            interface_class_guid: GUID::zeroed(),
            flags: 0,
            reserved: 0,
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(
                info_set,
                std::ptr::null(),
                class_guid,
                index,
                &mut interface_data,
            )
        } == 0
        {
            break;
        }
        let mut required = 0u32;
        let mut dev_info = RawDevInfoData {
            cb_size: std::mem::size_of::<RawDevInfoData>() as u32,
            class_guid: GUID::zeroed(),
            dev_inst: 0,
            reserved: 0,
        };
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &interface_data,
                std::ptr::null_mut(),
                0,
                &mut required,
                &mut dev_info,
            );
        }
        if required < 8 {
            continue;
        }
        let mut detail = vec![0u8; required as usize];
        unsafe {
            *(detail.as_mut_ptr() as *mut u32) = if cfg!(target_pointer_width = "64") {
                8
            } else {
                6
            };
        }
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &interface_data,
                detail.as_mut_ptr(),
                required,
                &mut required,
                &mut dev_info,
            )
        } == 0
        {
            continue;
        }
        let mut instance_id = vec![0u16; 512];
        let mut instance_length = 0u32;
        if unsafe {
            SetupDiGetDeviceInstanceIdW(
                info_set,
                &dev_info,
                instance_id.as_mut_ptr(),
                instance_id.len() as u32,
                &mut instance_length,
            )
        } == 0
        {
            continue;
        }
        let instance_length = instance_id
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(instance_id.len());
        let instance_id = String::from_utf16_lossy(&instance_id[..instance_length]);
        if !instance_id.eq_ignore_ascii_case(target_device_id) {
            continue;
        }
        let path_ptr = unsafe { detail.as_ptr().add(4) as *const u16 };
        let mut path_length = 0usize;
        while unsafe { *path_ptr.add(path_length) } != 0 {
            path_length += 1;
        }
        found = Some(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(path_ptr, path_length)
        }));
        break;
    }
    unsafe {
        SetupDiDestroyDeviceInfoList(info_set);
    }
    found
}

fn is_target_volume_node(device_id: &str, target: &EjectTarget) -> bool {
    if !is_storage_volume_device_id(device_id) {
        return false;
    }
    let locate = |name: &str| {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut node = 0u32;
        let status = unsafe {
            CM_Locate_DevNodeW(&mut node, PCWSTR(wide.as_ptr()), CM_LOCATE_DEVNODE_NORMAL)
        };
        (status == CR_SUCCESS).then_some(node)
    };
    let (Some(mut node), Some(storage)) = (locate(device_id), locate(&target.storage_device_id))
    else {
        return false;
    };
    for _ in 0..8 {
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            break;
        }
        if parent == storage {
            return true;
        }
        node = parent;
    }
    false
}

fn is_target_veto(result: &UsbEjectResult, target: &EjectTarget) -> bool {
    result.status == "vetoed"
        && result.veto_type.as_deref() == Some("device")
        && result.veto_name.as_deref().is_some_and(|id| {
            is_target_volume_node(id, target)
                || (is_auxiliary_optical_veto(result)
                    && target
                        .auxiliary_device_ids
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(id)))
        })
}

// A successful request for a volume child permits exactly that partition's
// letter to disappear on subsequent PnP retries. Never infer the child from
// the drive order or exempt every volume on the same disk.
fn volume_child_letter(target: &EjectTarget, child: &str) -> Option<String> {
    const VOLUME: GUID = GUID::from_u128(0x53f5630d_b6bf_11d0_94f2_00a0c91efb8b);
    let path = device_interface_path(&VOLUME, child)?;
    let number = storage_number(&path)?;
    if number.partition_number == u32::MAX {
        return None;
    }
    let mut matches = target
        .volume_letters
        .iter()
        .zip(&target.volume_device_ids)
        .filter(|(letter, owner)| {
            owner.eq_ignore_ascii_case(&target.storage_device_id)
                && storage_number(&format!(r"\\.\{letter}")).is_some_and(|other| {
                    other.device_number == number.device_number
                        && other.partition_number == number.partition_number
                })
        });
    let (letter, _) = matches.next()?;
    matches.next().is_none().then(|| letter.clone())
}

fn record_child_removal(
    target: &EjectTarget,
    removed: &mut std::collections::HashSet<String>,
    id: &str,
    child: Option<String>,
) {
    if let Some(letter) = child {
        removed.insert(letter);
    }
    if id.eq_ignore_ascii_case(&target.storage_device_id) {
        removed.insert(id.to_ascii_uppercase());
        for (letter, owner) in target.volume_letters.iter().zip(&target.volume_device_ids) {
            if owner.eq_ignore_ascii_case(id) {
                removed.insert(letter.clone());
            }
        }
    } else if target
        .auxiliary_device_ids
        .iter()
        .any(|cd| cd.eq_ignore_ascii_case(id))
    {
        removed.insert(id.to_ascii_uppercase());
    }
}

fn request_target_eject(target: &EjectTarget, deadline: Instant) -> Result<UsbEjectResult, String> {
    let removed = std::cell::RefCell::new(std::collections::HashSet::new());
    let mut requested = false;
    let mut eject = |id: &str| {
        check_deadline(deadline)?;
        let child = if is_storage_volume_device_id(id) {
            volume_child_letter(target, id)
        } else {
            None
        };
        let result = request_pnp_eject(id, target, deadline, &removed.borrow(), requested)?;
        requested = true;
        if result.status == "ejected" {
            record_child_removal(target, &mut removed.borrow_mut(), id, child);
        }
        Ok::<_, String>(result)
    };
    // Query-remove before touching any child node.
    revalidate_target(target)?;
    let enclosure = eject(&target.pnp_device_id)?;
    if target
        .pnp_device_id
        .eq_ignore_ascii_case(&target.storage_device_id)
        || !is_target_veto(&enclosure, target)
    {
        return Ok(enclosure);
    }

    // Explorer can release references held by the shell itself. Don't start
    // another removal while InvokeVerb or a shell extension is running.
    match invoke_shell_eject(target, deadline) {
        Ok(()) => {
            for _ in 0..10 {
                if logical_volumes_are_gone(&target.volume_letters) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Err(error) if error.starts_with("shell:") => logging::warn(format!("USB {error}")),
        Err(error) => return Err(error),
    }
    let mut blocked = eject(&target.pnp_device_id)?;
    if !is_target_veto(&blocked, target) {
        return Ok(blocked);
    }
    if let Some(node) = blocked
        .veto_name
        .as_deref()
        .filter(|id| is_target_volume_node(id, target))
    {
        let volume = eject(node)?;
        if volume.status == "ejected" {
            blocked = eject(&target.pnp_device_id)?;
            if !is_target_veto(&blocked, target) {
                return Ok(blocked);
            }
        } else if !is_target_veto(&volume, target) {
            return Ok(volume);
        }
    }
    // Only touch the specific companion currently vetoing removal.
    let mut handled = Vec::new();
    while let Some(cd) = blocking_optical_id(&blocked, target) {
        if handled.contains(&cd) {
            break;
        }
        handled.push(cd);
        let mut child = eject(cd)?;
        if child.status != "ejected" {
            if blocking_optical_id(&child, target) != Some(cd) {
                if !is_target_veto(&child, target) {
                    return Ok(child);
                }
                break;
            }
            check_attached_volumes(target, &removed.borrow())?;
            check_deadline(deadline)?;
            if !eject_optical_media(cd) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
            child = eject(cd)?;
            if child.status != "ejected" && !is_target_veto(&child, target) {
                return Ok(child);
            }
        }
        blocked = eject(&target.pnp_device_id)?;
        if !is_target_veto(&blocked, target) {
            return Ok(blocked);
        }
    }

    let mut data = eject(&target.storage_device_id)?;
    if is_target_veto(&data, target) {
        if let Some(id) = data
            .veto_name
            .as_deref()
            .filter(|id| is_target_volume_node(id, target))
        {
            let volume = eject(id)?;
            if volume.status == "ejected" {
                data = eject(&target.storage_device_id)?;
            } else if !is_target_veto(&volume, target) {
                return Ok(volume);
            }
        }
    }
    finish_data_eject(target, &blocked, data, eject, || {
        check_attached_volumes(target, &removed.borrow())?;
        check_deadline(deadline)?;
        Ok(safely_dismount_with_elevation(target, deadline))
    })
}

fn finish_data_eject(
    target: &EjectTarget,
    blocked: &UsbEjectResult,
    mut data: UsbEjectResult,
    mut eject: impl FnMut(&str) -> Result<UsbEjectResult, String>,
    dismount: impl FnOnce() -> Result<Result<(), &'static str>, String>,
) -> Result<UsbEjectResult, String> {
    if blocking_optical_id(blocked, target).is_some() && is_target_veto(&data, target) {
        if let Err(stage) = dismount()? {
            let status = match stage {
                "permission_required" => "permission_required",
                "lock" => "busy",
                "target_changed" => return Err("usb_eject:target_changed".into()),
                "helper_failed" => return Err("usb_eject:outcome_unknown".into()),
                _ => "failed",
            };
            return Ok(eject_result(status, stage, None, None));
        }
        // A dismounted volume can be mounted again. Ask PnP to actually
        // remove the data branch before reporting even partial success.
        data = eject(&target.storage_device_id)?;
    }
    if data.status == "ejected" {
        let mut final_result = eject(&target.pnp_device_id)?;
        if final_result.status != "ejected" {
            final_result.data_removed = true;
            if blocking_optical_id(&final_result, target).is_some()
                && target
                    .volume_device_ids
                    .iter()
                    .all(|owner| owner.eq_ignore_ascii_case(&target.storage_device_id))
            {
                final_result.status = "volume_ejected".into();
            }
        }
        return Ok(final_result);
    }
    Ok(data)
}

fn blocking_optical_id<'a>(result: &UsbEjectResult, target: &'a EjectTarget) -> Option<&'a str> {
    if result.veto_type.as_deref() != Some("device") || !is_auxiliary_optical_veto(result) {
        return None;
    }
    let veto = result.veto_name.as_ref()?;
    target
        .auxiliary_device_ids
        .iter()
        .find(|id| id.eq_ignore_ascii_case(veto))
        .map(String::as_str)
}

fn safely_dismount_data_volumes(target: &EjectTarget, until: u64) -> Result<(), &'static str> {
    let open = |volume: &str| {
        let path = volume.trim_end_matches('\\');
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|error| dismount::open_failure(error.code()))?;
        let handle = VolumeHandle(handle);
        let owner = storage_number_from_handle(handle.0)
            .and_then(|number| disk_instance_id(number.device_number))
            .ok_or("target_changed")?;
        Ok((handle, owner))
    };
    let control = |handle: &VolumeHandle, code| {
        let mut returned = 0;
        unsafe { DeviceIoControl(handle.0, code, None, 0, None, 0, Some(&mut returned), None) }
    };
    dismount::lock_and_dismount(
        target,
        || dismount::before_deadline(until),
        open,
        || revalidate_target(target).map_err(|_| "target_changed"),
        |handle| unsafe { FlushFileBuffers(handle.0) }.map_err(|_| "flush"),
        |handle| control(handle, FSCTL_LOCK_VOLUME).map_err(|_| "lock"),
        |handle| control(handle, FSCTL_DISMOUNT_VOLUME).map_err(|_| "dismount"),
    )
}

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("usb_eject:outcome_unknown".into())
    } else {
        Ok(())
    }
}

fn invoke_shell_eject(target: &EjectTarget, deadline: Instant) -> Result<(), String> {
    use windows::core::BSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Shell::{IShellDispatch, Shell};
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    // Only reached on the dedicated eject thread. Release the shell objects
    // before leaving the apartment. InvokeVerb alone never proves removal.
    check_deadline(deadline)?;
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .map_err(|e| format!("shell:init:{e}"))?;
    let _apartment = Apartment;
    let shell: IShellDispatch =
        unsafe { CoCreateInstance(&Shell, None, CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER) }
            .map_err(|e| format!("shell:create:{e}"))?;
    let drives = unsafe { shell.NameSpace(&VARIANT::from(17_i32)) }
        .map_err(|e| format!("shell:drives:{e}"))?;
    let item = unsafe { drives.ParseName(&BSTR::from(target.volume_letters[0].as_str())) }
        .map_err(|e| format!("shell:parse:{e}"))?;
    revalidate_target(target)?;
    check_deadline(deadline)?;
    unsafe { item.InvokeVerb(&VARIANT::from("Eject")) }.map_err(|e| format!("shell:invoke:{e}"))
}

fn is_auxiliary_optical_veto(result: &UsbEjectResult) -> bool {
    if result.status != "vetoed" {
        return false;
    }
    is_virtual_optical_device_id(result.veto_name.as_deref().unwrap_or_default())
}

fn is_virtual_optical_device_id(value: &str) -> bool {
    // USBSTOR\CdRom alone also describes real optical drives. Do not
    // operate a physical tray, or accept a marker in the serial number.
    let value = value.to_ascii_lowercase();
    let mut parts = value.split('\\');
    matches!(parts.next(), Some("usbstor" | "scsi"))
        && parts.next().is_some_and(|model| {
            model.starts_with("cdrom&")
                && (model.contains("virtual_cd") || model.contains("virtual cd"))
        })
}

fn is_storage_volume_device_id(value: &str) -> bool {
    value
        .trim()
        .to_ascii_lowercase()
        .starts_with("storage\\volume\\")
}

// The Storage query has already selected the enclosure inside its container.
// Never climb further to a removable ancestor (which could be a shared hub).
fn request_pnp_eject(
    device_id: &str,
    target: &EjectTarget,
    deadline: Instant,
    removed: &std::collections::HashSet<String>,
    requested: bool,
) -> Result<UsbEjectResult, String> {
    let drive_letters = &target.volume_letters;
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    let mut eject_node = 0u32;
    let located = unsafe {
        CM_Locate_DevNodeW(
            &mut eject_node,
            PCWSTR(wide.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    };
    if located != CR_SUCCESS {
        if located == CR_NO_SUCH_DEVNODE {
            if requested && logical_volumes_are_gone(drive_letters) {
                return Ok(eject_result("ejected", "pnp", None, None));
            }
            return Err("usb_eject:target_changed".into());
        }
        return Ok(eject_result("failed", "pnp", None, None));
    }
    check_attached_volumes(target, removed)?;
    check_deadline(deadline)?;
    let mut veto = PNP_VETO_TYPE(0);
    let mut veto_name = [0u16; 260];
    let result =
        unsafe { CM_Request_Device_EjectW(eject_node, Some(&mut veto), Some(&mut veto_name), 0) };
    if result == CR_SUCCESS {
        return Ok(eject_result("ejected", "pnp", None, None));
    }

    // Veto outputs are only meaningful on CR_REMOVE_VETOED. Unspecified
    // output must never authorize a second request against a child device.
    if result != CR_REMOVE_VETOED {
        logging::warn(format!("USB PnP removal failed (CONFIGRET {})", result.0));
        let status = if result == CR_ACCESS_DENIED {
            "permission_required"
        } else {
            "failed"
        };
        return Ok(eject_result(status, "pnp", None, None));
    }

    // Some multi-LUN devices report the last child veto even though Windows has already
    // removed the physical enclosure. Recheck the observable volume state before showing
    // a failure; this prevents a stale WD virtual-CD veto from becoming a false error.
    for _ in 0..5 {
        if veto_type_name(veto) != "device" {
            break;
        }
        check_deadline(deadline)?;
        if logical_volumes_are_gone(drive_letters)
            && unsafe {
                CM_Locate_DevNodeW(
                    &mut eject_node,
                    PCWSTR(wide.as_ptr()),
                    CM_LOCATE_DEVNODE_NORMAL,
                )
            } == CR_NO_SUCH_DEVNODE
        {
            return Ok(eject_result("ejected", "pnp", None, None));
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }

    let name_len = veto_name
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(veto_name.len());
    let name = String::from_utf16_lossy(&veto_name[..name_len]);
    let veto_type = veto_type_name(veto).to_string();
    let status = if veto.0 == 12 {
        "permission_required"
    } else {
        "vetoed"
    };
    Ok(eject_result(
        status,
        "pnp",
        Some(veto_type),
        (!name.is_empty()).then_some(name),
    ))
}

// PnP can finish before Mount Manager. Only check the final enclosure
// result here, never require the other LUNs to disappear after a child step.
fn confirm_ejected_volumes(
    letters: &[String],
    deadline: Instant,
    mut read_mask: impl FnMut() -> u32,
    mut wait: impl FnMut(Duration),
) -> Result<(), String> {
    let mut absent = false;
    for delay in [0, 50, 100, 150, 250, 350, 500, 500] {
        check_deadline(deadline)?;
        if delay != 0 {
            wait(
                Duration::from_millis(delay)
                    .min(deadline.saturating_duration_since(Instant::now())),
            );
        }
        check_deadline(deadline)?;
        let now_absent = logical_volumes_are_gone_in_mask(read_mask(), letters);
        if absent && now_absent {
            return check_deadline(deadline);
        }
        absent = now_absent;
    }
    Err("usb_eject:outcome_unknown".into())
}

fn logical_volumes_are_gone(drive_letters: &[String]) -> bool {
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return false;
    }
    logical_volumes_are_gone_in_mask(mask, drive_letters)
}

fn logical_volumes_are_gone_in_mask(mask: u32, drive_letters: &[String]) -> bool {
    mask != 0
        && !drive_letters.is_empty()
        && drive_letters.iter().all(|letter| {
            normalize_drive_letter(letter)
                .is_ok_and(|name| mask & (1u32 << (name.as_bytes()[0] - b'A')) == 0)
        })
}

fn eject_result(
    status: &str,
    stage: &str,
    veto_type: Option<String>,
    veto_name: Option<String>,
) -> UsbEjectResult {
    UsbEjectResult {
        status: status.into(),
        stage: stage.into(),
        blockers: Vec::new(),
        blocker_scan_failed: false,
        data_removed: false,
        ejected_volume_ids: Vec::new(),
        veto_type,
        veto_name,
    }
}

fn veto_type_name(veto: PNP_VETO_TYPE) -> &'static str {
    match veto.0 {
        1 => "legacy_device",
        2 => "pending_close",
        3 => "windows_app",
        4 => "windows_service",
        5 => "outstanding_open",
        6 => "device",
        7 => "driver",
        8 => "illegal_request",
        9 => "insufficient_power",
        10 => "non_disableable",
        11 => "legacy_driver",
        12 => "insufficient_rights",
        13 => "already_removed",
        _ => "unknown",
    }
}

pub fn repair() -> (Vec<String>, Vec<String>) {
    services::repair_group(USB)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage_device(id: &str, physical_id: &str, kind: &str, letter: &str) -> UsbStorageDevice {
        let disk_number = letter.as_bytes()[0] as u32;
        let slot = UsbStorageSlot {
            storage_warning: None,
            name: "Test slot".into(),
            instance_id: id.into(),
            access_state: "mounted".into(),
            volume_letters: vec![letter.into()],
            disk_number: Some(disk_number),
        };
        UsbStorageDevice {
            name: "Test storage".into(),
            instance_id: id.into(),
            bus_type: "USB".into(),
            status: "Online".into(),
            problem_code: Some(0),
            access_state: "mounted".into(),
            volume_letters: vec![letter.into()],
            physical_id: physical_id.into(),
            device_kind: kind.into(),
            disk_numbers: vec![disk_number],
            slots: vec![slot],
        }
    }

    #[test]
    fn drive_letter_is_normalized_and_restricted() {
        assert_eq!(normalize_drive_letter(" e: ").unwrap(), "E");
        assert!(normalize_drive_letter("C:\\Windows").is_err());
        assert!(normalize_drive_letter("1:").is_err());
    }

    #[test]
    fn dos_device_target_maps_card_reader_letter_to_disk_number() {
        assert_eq!(
            parse_disk_number_from_dos_target(r"\Device\Harddisk2\DP(1)0-0+11"),
            Some(2)
        );
        assert_eq!(
            parse_disk_number_from_dos_target(r"\Device\HarddiskVolume12"),
            None
        );
        assert_eq!(
            parse_disk_number_from_dos_target(
                "\\Device\\HarddiskVolume3\0\\Device\\Harddisk9\\Partition1\0"
            ),
            None
        );
        assert_eq!(
            parse_disk_number_from_dos_target(r"\Device\Harddisk7x\Partition2"),
            None
        );
    }

    #[test]
    fn format_parameters_are_restricted_before_provider_access() {
        assert_eq!(normalize_format_filesystem("ntfs").unwrap(), "NTFS");
        assert_eq!(normalize_format_filesystem("exFAT").unwrap(), "exFAT");
        assert!(normalize_format_filesystem("ReFS").is_err());
        for label in ["a\0b", &"💾".repeat(17)] {
            assert_eq!(
                format_volume("E", "NTFS", label, false, "", snapshot()).unwrap_err(),
                "invalid_volume_label"
            );
        }
    }

    fn snapshot() -> FormatSnapshot {
        FormatSnapshot {
            serial: 0,
            disk_number: Some(5),
            owner: Some(r"SCSI\Disk\USB-A".into()),
        }
    }

    #[test]
    fn confirmation_expires_after_reformat_or_disk_replacement() {
        let echoed: FormatSnapshot =
            serde_json::from_value(serde_json::to_value(snapshot()).unwrap()).unwrap();
        let owner = r"scsi\disk\usb-a";
        assert!(echoed.matches(0, 5, owner));
        assert!(!echoed.matches(1, 5, owner));
        assert!(!echoed.matches(0, 6, owner));
        assert!(!echoed.matches(0, 5, r"SCSI\Disk\USB-B"));
        let legacy = FormatSnapshot {
            serial: u32::MAX,
            disk_number: None,
            owner: None,
        };
        assert!(legacy.matches(u32::MAX, 5, owner));
        assert!(!legacy.matches(0, 5, owner));
        assert!(serde_json::from_str::<FormatSnapshot>(r#"{"disk_number":5}"#).is_err());
    }

    #[test]
    fn empty_media_probe_restores_the_calling_threads_error_mode() {
        let initial = unsafe { GetThreadErrorMode() };
        {
            let _outer = MediaProbe::start().unwrap();
            drop(MediaProbe::start().unwrap());
            assert_eq!(
                unsafe { GetThreadErrorMode() },
                initial | SEM_FAILCRITICALERRORS.0
            );
        }
        assert_eq!(unsafe { GetThreadErrorMode() }, initial);
    }

    #[test]
    fn storage_ioctl_rejects_cdrom_numbers_and_truncated_or_unassigned_disks() {
        let bytes = std::mem::size_of::<StorageDeviceNumber>() as u32;
        for (device_type, device_number, returned, expected) in [
            (7, 0, bytes, Some(0)),
            (7, 256, bytes, Some(256)),
            (2, 0, bytes, None),
            (0, 0, bytes, None),
            (7, u32::MAX, bytes, None),
            (7, 0, bytes - 1, None),
        ] {
            let number = StorageDeviceNumber {
                device_type,
                device_number,
                partition_number: u32::MAX,
            };
            assert_eq!(
                checked_disk_number(number, returned).map(|n| n.device_number),
                expected
            );
        }
        assert_eq!(
            parse_disk_number_from_dos_target(r"\Device\Harddisk4294967295\Partition0"),
            None
        );
    }

    #[test]
    fn extent_only_bridges_need_a_single_complete_positive_extent() {
        let bytes = std::mem::size_of::<VOLUME_DISK_EXTENTS>() as u32;
        for (count, disk, start, length, returned, expected) in [
            (1, 7, 0, 4096, bytes, Some(7)),
            (1, 0, 4096, 1_i64 << 43, bytes, Some(0)),
            (0, 7, 0, 4096, bytes, None),
            (2, 7, 0, 4096, bytes, None),
            (1, 7, 0, 4096, bytes - 1, None),
            (1, u32::MAX, 0, 4096, bytes, None),
            (1, 7, -1, 4096, bytes, None),
            (1, 7, 0, 0, bytes, None),
            (1, 7, i64::MAX, 1, bytes, None),
        ] {
            let extents = VOLUME_DISK_EXTENTS {
                NumberOfDiskExtents: count,
                Extents: [windows::Win32::System::Ioctl::DISK_EXTENT {
                    DiskNumber: disk,
                    StartingOffset: start,
                    ExtentLength: length,
                }],
            };
            assert_eq!(single_disk_extent(&extents, returned), expected);
        }
    }

    #[test]
    fn unknown_slot_status_survives_grouping_in_any_order_without_masking_a_fault() {
        for (a, b, expected) in [
            (Some(0), None, None),
            (None, Some(0), None),
            (Some(10), None, Some(10)),
            (None, Some(28), Some(28)),
        ] {
            let mut first = storage_device("a", "dock", "card_reader", "E:");
            let mut second = storage_device("b", "dock", "card_reader", "F:");
            first.problem_code = a;
            second.problem_code = b;
            let grouped = group_physical_devices(vec![first, second]);
            assert_eq!(grouped[0].problem_code, expected);
        }
    }

    #[test]
    fn actions_require_a_well_formed_volume_guid_path() {
        let id = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\";
        assert!(valid_volume_id(id));
        assert!(!valid_volume_id("E:"));
        assert!(!valid_volume_id(""));
        assert!(!valid_volume_id(&id.replace('-', "_")));
        assert!(!valid_volume_id(&format!("{id}'")));
        assert!(!valid_volume_id(id.trim_end_matches('\\')));
        let mut malformed = composite();
        malformed.volume_ids.clear();
        assert!(safely_dismount_data_volumes(&malformed, 0).is_err());
        assert!(safely_dismount_data_volumes(&composite(), 0).is_err());
    }

    #[test]
    fn missing_volume_evidence_is_not_ready() {
        assert!(same_mount(Some("id"), Some("ID")));
        assert!(!same_mount(Some("first"), Some("replacement")));
        assert!(!same_mount(Some("id"), None));
        assert!(!same_mount(None, Some("id")));
        let cached: LogicalDisk = serde_json::from_value(serde_json::json!({
            "DeviceID": "F:", "FileSystem": "NTFS", "Size": 8192, "FreeSpace": 4096
        }))
        .unwrap();
        assert_eq!(
            map_logical_disk(cached).unwrap().access_state,
            "unavailable"
        );
        let disk = |name: &str| {
            serde_json::from_value::<LogicalDisk>(serde_json::json!({"DeviceID":name})).unwrap()
        };
        assert!(map_logical_disk(disk("F:\\invalid")).is_none());
        assert_eq!(
            map_logical_disk(disk("E:")).unwrap().access_state,
            "unavailable"
        );
    }

    #[test]
    fn pnp_veto_values_have_stable_ui_ids() {
        assert_eq!(veto_type_name(PNP_VETO_TYPE(5)), "outstanding_open");
        assert_eq!(veto_type_name(PNP_VETO_TYPE(12)), "insufficient_rights");
        assert_eq!(veto_type_name(PNP_VETO_TYPE(999)), "unknown");
    }

    #[test]
    fn only_virtual_optical_companions_enable_partial_eject_fallback() {
        let mut result = eject_result(
            "vetoed",
            "pnp",
            Some("outstanding_open".into()),
            Some(r"USBSTOR\CdRom&Ven_WD&Prod_Virtual_CD\123".into()),
        );
        assert!(is_auxiliary_optical_veto(&result));

        result.veto_name = Some(r"USBSTOR\Disk&Ven_WD&Prod_My_Passport\123".into());
        assert!(!is_auxiliary_optical_veto(&result));
        result.status = "ejected".into();
        result.veto_name = Some(r"USBSTOR\CdRom&Ven_WD&Prod_Virtual_CD\123".into());
        assert!(!is_auxiliary_optical_veto(&result));
    }

    fn composite() -> EjectTarget {
        EjectTarget {
            scope: None,
            pnp_device_id: "enclosure".into(),
            storage_device_id: "disk".into(),
            auxiliary_device_ids: vec![r"USBSTOR\CDROM&Prod_Virtual_CD\known".into()],
            volume_letters: vec!["E:".into(), "F:".into()],
            volume_ids: vec!["first".into(), "second".into()],
            volume_device_ids: vec!["other".into(), "disk".into()],
        }
    }

    #[test]
    fn removed_members_do_not_exempt_sibling_disks_or_unknown_nodes() {
        let target = composite();
        let mut removed = std::collections::HashSet::new();
        record_child_removal(&target, &mut removed, "other", None);
        assert!(removed.is_empty());
        let cd = &target.auxiliary_device_ids[0];
        record_child_removal(&target, &mut removed, cd, None);
        assert_eq!(
            removed,
            std::collections::HashSet::from([cd.to_ascii_uppercase()])
        );
        record_child_removal(&target, &mut removed, "DiSk", None);
        assert!(removed.contains("DISK") && removed.contains("F:"));
        assert!(!removed.contains("E:") && !removed.contains("OTHER"));
    }

    fn optical_veto() -> UsbEjectResult {
        eject_result(
            "vetoed",
            "pnp",
            Some("device".into()),
            Some(r"USBSTOR\CDROM&Prod_Virtual_CD\known".into()),
        )
    }

    #[test]
    fn selection_keeps_the_user_volume_and_owner_together() {
        let mut target = composite();
        assert!(target.select_volume("E", "first").is_err());
        assert!(target.select_volume("F", "first").is_err());
        target.select_volume("F", "second").unwrap();
        assert_eq!(target.volume_letters, ["F:", "E:"]);
        assert_eq!(target.volume_ids, ["second", "first"]);
        assert_eq!(target.volume_device_ids, ["disk", "other"]);
        target.volume_device_ids.pop();
        assert!(target.select_volume("F", "second").is_err());
    }
    #[test]
    fn dismount_does_not_prove_safe_removal() {
        let mut target = composite();
        target.volume_device_ids[0] = "disk".into();
        for (data_removed, enclosure_removed, expected) in [
            (false, false, "vetoed"),
            (true, false, "volume_ejected"),
            (true, true, "ejected"),
        ] {
            let mut calls = vec![];
            let result = finish_data_eject(
                &target,
                &optical_veto(),
                optical_veto(),
                |node| {
                    calls.push(node.to_owned());
                    if (node == "disk" && data_removed)
                        || (node == "enclosure" && enclosure_removed)
                    {
                        Ok(eject_result("ejected", "pnp", None, None))
                    } else {
                        Ok(optical_veto())
                    }
                },
                || Ok(Ok(())),
            )
            .unwrap();
            assert_eq!(result.status, expected);
            assert_eq!(
                calls,
                if data_removed {
                    vec!["disk", "enclosure"]
                } else {
                    vec!["disk"]
                }
            );
        }
    }

    #[test]
    fn a_second_disk_or_an_app_veto_cannot_be_hidden_by_partial_removal() {
        let target = composite();
        for veto in [
            optical_veto(),
            eject_result(
                "vetoed",
                "pnp",
                Some("windows_app".into()),
                Some("app".into()),
            ),
        ] {
            let reason = veto.veto_type.clone();
            let mut reply = Some(veto);
            let result = finish_data_eject(
                &target,
                &optical_veto(),
                eject_result("ejected", "pnp", None, None),
                |_| Ok(reply.take().unwrap()),
                || panic!(),
            )
            .unwrap();
            assert!(result.data_removed);
            assert_eq!(result.status, "vetoed");
            assert_eq!(result.veto_type, reason);
        }
    }

    #[test]
    fn open_files_or_missing_permission_stop_removal() {
        let target = composite();
        let busy = eject_result("vetoed", "pnp", Some("outstanding_open".into()), None);
        let stopped =
            finish_data_eject(&target, &optical_veto(), busy, |_| panic!(), || panic!()).unwrap();
        assert_eq!(stopped.veto_type.as_deref(), Some("outstanding_open"));
        let denied = finish_data_eject(
            &target,
            &optical_veto(),
            optical_veto(),
            |_| panic!(),
            || Ok(Err("permission_required")),
        )
        .unwrap();
        assert_eq!(denied.status, "permission_required");
        assert!(check_deadline(Instant::now()).is_err());
    }

    #[test]
    fn optical_veto_requires_membership_in_the_selected_enclosure() {
        let target = composite();
        let mut result = eject_result(
            "vetoed",
            "pnp",
            Some("device".into()),
            Some(r"USBSTOR\CDROM&Prod_Virtual_CD\unrelated".into()),
        );
        assert!(!is_target_veto(&result, &target));
        result.veto_name = Some(r"usbstor\cdrom&prod_virtual_cd\known".into());
        assert!(is_target_veto(&result, &target));
    }

    #[test]
    fn real_trays_and_failed_ejects_never_trigger_media_or_dismount_fallback() {
        for id in [
            r"USBSTOR\CDROM\known",
            r"USBSTOR\CdRom&Prod_DVD\Virtual_CD",
            r"SCSI\Disk&Prod_Virtual_CD\123",
            r"USBSTOR\CdRom&Prod_BD\123",
        ] {
            let mut target = composite();
            target.auxiliary_device_ids = vec![id.into()];
            let mut veto = optical_veto();
            veto.veto_name = Some(id.into());
            assert!(!is_target_veto(&veto, &target));
            assert_eq!(blocking_optical_id(&veto, &target), None);
        }
        for status in ["permission_required", "failed", "busy"] {
            let mut denied = optical_veto();
            denied.status = status.into();
            let report = finish_data_eject(
                &composite(),
                &optical_veto(),
                denied,
                |_| panic!(),
                || panic!(),
            )
            .unwrap();
            assert_eq!(report.status, status);
        }
    }

    #[test]
    fn external_disk_luns_and_card_reader_slots_group_by_container() {
        let grouped = group_physical_devices(vec![
            storage_device("wd-lun-0", "wd-container", "external_disk", "E:"),
            storage_device("wd-lun-1", "wd-container", "external_disk", "F:"),
        ]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].volume_letters, vec!["E:", "F:"]);

        let readers = group_physical_devices(vec![
            storage_device("reader-slot-0", "reader-container", "card_reader", "G:"),
            storage_device("reader-slot-1", "reader-container", "card_reader", "H:"),
        ]);
        assert_eq!(readers.len(), 1);
        assert_eq!(readers[0].slots.len(), 2);
        assert_eq!(readers[0].volume_letters, vec!["G:", "H:"]);
    }

    #[test]
    fn empty_card_slot_needs_proven_disk_mapping_before_excluding_bitlocker() {
        let mut reader = storage_device("reader-slot-0", "reader-container", "card_reader", "E:");
        reader.access_state = "no_media".into();
        reader.volume_letters.clear();
        reader.slots[0].access_state = "no_media".into();
        reader.slots[0].volume_letters.clear();
        let mut devices = group_physical_devices(vec![reader]);
        let mut drives = vec![UsbDrive {
            format_snapshot: None,
            unlock_volume_id: None,
            letter: "E:".into(),
            volume_id: None,
            label: "E:".into(),
            size_gb: 0.0,
            free_gb: 0.0,
            filesystem: "".into(),
            access_state: "unavailable".into(),
            disk_number: None,
        }];

        let mut issue = None;
        attach_drive_letters_to_slots(&mut drives, &mut devices, &mut issue);
        assert!(devices[0].volume_letters.is_empty());
        assert_eq!(bitlocker_candidate_letters(&drives, &devices), vec!["E"]);
        drives[0].disk_number = devices[0].slots[0].disk_number;
        attach_drive_letters_to_slots(&mut drives, &mut devices, &mut issue);
        assert!(issue.is_none());
        assert_eq!(devices[0].volume_letters, vec!["E:"]);
        assert_eq!(devices[0].slots[0].volume_letters, vec!["E:"]);
        assert_eq!(devices[0].slots[0].access_state, "no_media");
        assert!(bitlocker_candidate_letters(&drives, &devices).is_empty());
    }

    #[test]
    fn contradictory_disk_numbers_clear_binding_and_do_not_hide_lock_candidates() {
        let mut devices = vec![
            storage_device("disk1", "c1", "external_disk", "E:"),
            storage_device("disk2", "c2", "external_disk", "F:"),
        ];
        let mut drives = vec![UsbDrive {
            format_snapshot: Some(snapshot()),
            unlock_volume_id: None,
            letter: "E:".into(),
            volume_id: Some("old".into()),
            label: String::new(),
            size_gb: 0.0,
            free_gb: 0.0,
            filesystem: String::new(),
            access_state: "unavailable".into(),
            disk_number: devices[1].slots[0].disk_number,
        }];
        let mut error = None;
        attach_drive_letters_to_slots(&mut drives, &mut devices, &mut error);
        assert!(error.is_some());
        assert!(drives[0].volume_id.is_none());
        assert!(drives[0].format_snapshot.is_none());
        assert_eq!(drives[0].access_state, "unavailable");
        assert!(!devices
            .iter()
            .any(|d| d.volume_letters.iter().any(|l| l == "E:")));
        assert_eq!(bitlocker_candidate_letters(&drives, &devices), vec!["E"]);
    }

    #[test]
    fn only_verified_volumes_promote_a_slot_to_mounted() {
        let mut devices = vec![storage_device("disk", "enclosure", "external_disk", "E:")];
        let mut drives = vec![UsbDrive {
            format_snapshot: None,
            unlock_volume_id: None,
            letter: "E:".into(),
            volume_id: None,
            label: String::new(),
            size_gb: 0.0,
            free_gb: 0.0,
            filesystem: String::new(),
            access_state: "unavailable".into(),
            disk_number: None,
        }];
        for (evidence, expected) in [
            ("unavailable", "unavailable"),
            ("locked", "locked"),
            ("ready", "mounted"),
        ] {
            drives[0].access_state = evidence.into();
            apply_volume_states(&drives, &mut devices);
            assert_eq!(devices[0].access_state, expected);
            assert_eq!(devices[0].slots[0].access_state, expected);
        }
    }

    #[test]
    fn generic_mass_storage_luns_with_empty_slot_are_recognized_as_card_reader() {
        let mut empty = storage_device("generic-0", "generic-container", "external_disk", "E:");
        empty.name = "Generic MassStorageClass".into();
        empty.slots[0].name = empty.name.clone();
        empty.access_state = "no_media".into();
        empty.slots[0].access_state = "no_media".into();
        let mut inserted = storage_device("generic-1", "generic-container", "external_disk", "F:");
        inserted.name = "Generic MassStorageClass".into();
        inserted.slots[0].name = inserted.name.clone();

        let devices = group_physical_devices(vec![empty, inserted]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_kind, "card_reader");
        assert_eq!(devices[0].slots.len(), 2);
    }

    #[test]
    fn mounted_lun_is_not_overridden_by_offline_companion_lun() {
        let mounted = storage_device("wd-data", "wd-container", "external_disk", "E:");
        let mut offline = storage_device("wd-virtual-cd", "wd-container", "external_disk", "F:");
        offline.access_state = "offline".into();
        offline.volume_letters.clear();

        let grouped = group_physical_devices(vec![mounted, offline]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].access_state, "mounted");
        assert_eq!(grouped[0].volume_letters, vec!["E:"]);
    }

    #[test]
    fn safely_removed_storage_nodes_are_not_driver_errors() {
        for problem_code in [45, 47] {
            let mut removed = storage_device("removed", "reader", "unknown", "E:");
            removed.problem_code = Some(problem_code);
            removed.access_state = "unknown".into();
            removed.volume_letters.clear();
            assert!(is_detached_storage_node(&removed));

            removed.volume_letters.push("E:".into());
            assert!(!is_detached_storage_node(&removed));
        }

        let mut broken = storage_device("broken", "reader", "unknown", "E:");
        broken.problem_code = Some(10);
        broken.access_state = "unknown".into();
        broken.volume_letters.clear();
        assert!(!is_detached_storage_node(&broken));
    }

    #[test]
    fn eject_waits_for_all_partitions_and_rejects_a_transient_disappearance() {
        let letters = ["E:".into(), "F:".into()];
        let until = Instant::now() + Duration::from_secs(10);
        for (trace, ok) in [
            (vec![52, 20, 0, 4, 4], true),
            (vec![4, 20, 4, 36], false),
            (vec![4, 0, 4, 0], false),
            (vec![0], false),
            (vec![20], false),
        ] {
            let mut masks = trace.into_iter();
            let mut delay = Duration::ZERO;
            let result = confirm_ejected_volumes(
                &letters,
                until,
                || masks.next().unwrap_or(0),
                |d| delay += d,
            );
            assert_eq!(result.is_ok(), ok);
            assert!(delay <= Duration::from_millis(1900));
        }
        assert!(
            confirm_ejected_volumes(&letters, Instant::now(), || panic!(), |_| panic!()).is_err()
        );
    }

    #[test]
    fn stale_veto_is_ignored_only_after_all_target_volumes_disappear() {
        let targets = vec!["E:".to_string(), "F:".to_string()];
        let e_present = 1u32 << (b'E' - b'A');
        let f_present = 1u32 << (b'F' - b'A');
        assert!(!logical_volumes_are_gone_in_mask(
            e_present | f_present,
            &targets
        ));
        assert!(!logical_volumes_are_gone_in_mask(f_present, &targets));
        assert!(logical_volumes_are_gone_in_mask(1, &targets));
        assert!(!logical_volumes_are_gone_in_mask(0, &targets));
        assert!(!logical_volumes_are_gone_in_mask(1, &[]));
        assert!(!logical_volumes_are_gone_in_mask(1, &["bad".into()]));
    }
}
