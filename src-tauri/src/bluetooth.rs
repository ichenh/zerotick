//! Task 2：蓝牙驱动与状态异常诊断

use crate::events::BluetoothStatusEvent;
use crate::events::{BluetoothDeviceEntry, BluetoothIssue};
use crate::notify;
use crate::services::{self, BLUETOOTH};
use crate::settings;
use crate::tray::{self, TrayLevel};
use crate::utils::{device_name, logging, wmi_runner};
use chrono::Local;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::time;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicUuids, GattCommunicationStatus, GattServiceUuids,
};
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Locate_DevNodeW, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
    CM_DEVNODE_STATUS_FLAGS, CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT,
    CM_LOCATE_DEVNODE_NORMAL, CM_PROB, CR_BUFFER_SMALL, CR_NO_SUCH_DEVNODE, CR_SUCCESS,
    DIGCF_PRESENT, GUID_DEVCLASS_BLUETOOTH, HDEVINFO, SP_DEVINFO_DATA,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName,
    DEVPKEY_Device_ProblemCode, DEVPROPTYPE, DEVPROP_TYPE_STRING, DEVPROP_TYPE_UINT32,
};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use wmi::WMIConnection;

static LAST_HEALTHY: OnceLock<Mutex<Option<bool>>> = OnceLock::new();
static DIAGNOSE_CACHE: OnceLock<Mutex<BluetoothDiagnoseCache>> = OnceLock::new();
static DEVICE_GENERATION: AtomicU64 = AtomicU64::new(0);
const DIAGNOSE_CACHE_TTL: Duration = Duration::from_secs(2);

#[derive(Default)]
struct BluetoothDiagnoseCache {
    generation: u64,
    finished_at: Option<Instant>,
    report: Option<BluetoothReport>,
}

#[derive(Debug, Deserialize)]
struct PnPDevice {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "ConfigManagerErrorCode")]
    error_code: Option<u32>,
    #[serde(rename = "DeviceID")]
    device_id: String,
}

#[derive(Debug, Default, Clone)]
pub struct BluetoothReport {
    pub adapter_devices: Vec<String>,
    pub error_devices: Vec<String>,
    pub bthserv_state: Option<String>,
    pub bthserv_start_mode: Option<String>,
    pub issues: Vec<BluetoothIssue>,
    pub devices: Vec<BluetoothDeviceEntry>,
}

impl BluetoothReport {
    pub fn has_issues(&self) -> bool {
        !self.issues.is_empty()
    }
}

pub fn diagnose() -> Result<BluetoothReport, String> {
    let cache = DIAGNOSE_CACHE.get_or_init(|| Mutex::new(BluetoothDiagnoseCache::default()));
    let mut cache = cache
        .lock()
        .map_err(|_| "Bluetooth diagnostic cache lock failed".to_string())?;
    let generation = DEVICE_GENERATION.load(Ordering::Acquire);
    if let (Some(finished_at), Some(report)) = (cache.finished_at, cache.report.as_ref()) {
        if cache.generation == generation && finished_at.elapsed() <= DIAGNOSE_CACHE_TTL {
            return Ok(report.clone());
        }
    }

    let mut report = diagnose_health()?;
    ensure_generation(generation)?;
    mark_live_state_pending(&mut report);
    cache.generation = generation;
    cache.finished_at = Some(Instant::now());
    cache.report = Some(report.clone());
    Ok(report)
}

/// Adapter, driver and service evidence. Live transport and battery readings
/// are obtained separately so a slow peripheral cannot delay this stage.
pub fn diagnose_health() -> Result<BluetoothReport, String> {
    let started = Instant::now();
    let pnp_started = Instant::now();
    let pnp_report = diagnose_pnp();
    let pnp_ms = pnp_started.elapsed().as_millis();
    let service_started = Instant::now();
    let result = pnp_report.map(|mut report| {
        add_service_evidence(&mut report);
        report
    });
    let service_ms = service_started.elapsed().as_millis();
    let total_ms = started.elapsed().as_millis();
    if total_ms >= 500 {
        logging::info(format!(
            "performance bluetooth_health pnp_ms={pnp_ms} service_ms={service_ms} total_ms={total_ms}"
        ));
    }
    result
}

fn add_service_evidence(report: &mut BluetoothReport) {
    match services::diagnose_group(BLUETOOTH) {
        Ok(snapshot) => {
            if let Some(service) = snapshot.services.first() {
                report.bthserv_state = service.state.clone();
                report.bthserv_start_mode = service.start_mode.clone();
            }
        }
        Err(error) => logging::warn(format!("Bluetooth service query failed: {error}")),
    }
    let missing = if !known(&report.bthserv_state) || !known(&report.bthserv_start_mode) {
        match services::query_service_parts(BLUETOOTH[0].name) {
            Ok((state, mode)) => merge_service_evidence(report, state, mode),
            Err(error) => {
                logging::warn(format!("Bluetooth service fallback unavailable: {error}"));
                false
            }
        }
    } else {
        false
    };
    apply_bthserv_issues(report, missing);
}

fn known(value: &Option<String>) -> bool {
    value
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty() && s != "Unknown")
}

// The final SCM probe returns (None, None) only on confirmed absence.
// A missing field on an otherwise successful probe cannot erase evidence.
fn merge_service_evidence(
    report: &mut BluetoothReport,
    state: Option<String>,
    mode: Option<String>,
) -> bool {
    let missing = state.is_none() && mode.is_none();
    if missing || known(&state) {
        report.bthserv_state = state;
    }
    if missing || known(&mode) {
        report.bthserv_start_mode = mode;
    }
    missing
}

fn diagnose_pnp() -> Result<BluetoothReport, String> {
    diagnose_pnp_native().or_else(|setup| {
        logging::warn(format!("Bluetooth SetupAPI query failed: {setup}"));
        diagnose_pnp_cm().or_else(|cm| {
            logging::warn(format!(
                "Bluetooth Configuration Manager query failed: {cm}"
            ));
            wmi_runner::run(diagnose_pnp_inner).map_err(|wmi| {
                logging::warn(format!("Bluetooth WMI query failed: {wmi}"));
                format!("Bluetooth SetupAPI={setup}, CM={cm}, WMI={wmi}")
            })
        })
    })
}

struct DeviceInfoSet(HDEVINFO);

impl Drop for DeviceInfoSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn diagnose_pnp_native() -> Result<BluetoothReport, String> {
    let device_info = DeviceInfoSet(unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_BLUETOOTH),
            windows::core::PCWSTR::null(),
            None,
            DIGCF_PRESENT,
        )
        .map_err(|error| format!("open Bluetooth device set failed: {error}"))?
    });
    let mut report = BluetoothReport::default();
    let mut index = 0_u32;
    loop {
        let mut device = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if let Err(error) = unsafe { SetupDiEnumDeviceInfo(device_info.0, index, &mut device) } {
            if error.code()
                == windows::core::HRESULT::from_win32(
                    windows::Win32::Foundation::ERROR_NO_MORE_ITEMS.0,
                )
            {
                break;
            }
            return Err(format!("Bluetooth device enumeration failed: {error}"));
        }
        index += 1;
        let mut instance_buffer = [0_u16; 512];
        unsafe {
            SetupDiGetDeviceInstanceIdW(device_info.0, &device, Some(&mut instance_buffer), None)
        }
        .map_err(|error| format!("Bluetooth instance ID unavailable: {error}"))?;
        let instance_length = instance_buffer
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(instance_buffer.len());
        let instance_id = String::from_utf16_lossy(&instance_buffer[..instance_length]);
        add_pnp_device(&mut report, instance_id, None, problem_code(device.DevInst));
    }
    Ok(finish_pnp(report))
}

fn problem_code(node: u32) -> Option<u32> {
    let mut status = CM_DEVNODE_STATUS_FLAGS(0);
    let mut problem = CM_PROB(0);
    if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) } == CR_SUCCESS {
        return Some(problem.0);
    }
    let mut code = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let mut kind = DEVPROPTYPE::default();
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_ProblemCode,
            &mut kind,
            Some(std::ptr::from_mut(&mut code).cast()),
            &mut size,
            0,
        )
    };
    (result == CR_SUCCESS && kind == DEVPROP_TYPE_UINT32 && size == 4).then_some(code)
}

fn add_pnp_device(
    report: &mut BluetoothReport,
    instance_id: String,
    name: Option<String>,
    problem_code: Option<u32>,
) {
    let name = name
        .filter(|name| !name.trim().is_empty())
        .or_else(|| device_name::resolve_instance_id(&instance_id))
        .unwrap_or_else(|| "Bluetooth device".into());
    if is_bluetooth_adapter_id(&instance_id) {
        report.adapter_devices.push(name.clone());
    }
    match problem_code {
        Some(0) => {}
        code => {
            let id = if code.is_some() {
                report.error_devices.push(name.clone());
                "driver_error"
            } else {
                "driver_status_unknown"
            };
            report.issues.push(BluetoothIssue {
                id: id.into(),
                name: Some(name.clone()),
                state: None,
                code,
            });
        }
    }
    if is_bluetooth_peripheral_id(&instance_id) {
        report.devices.push(BluetoothDeviceEntry {
            name,
            instance_id,
            status: match problem_code {
                Some(0) => "OK".into(),
                Some(code) => format!("Error {code}"),
                None => "Unknown".into(),
            },
            connected: None,
            battery_percent: None,
            battery_state: None,
        });
    }
}

fn finish_pnp(mut report: BluetoothReport) -> BluetoothReport {
    if report.adapter_devices.is_empty() {
        report.issues.push(BluetoothIssue {
            id: "no_radio".into(),
            name: None,
            state: None,
            code: None,
        });
    }
    report
}

fn diagnose_pnp_inner(wmi: &WMIConnection) -> Result<BluetoothReport, wmi::WMIError> {
    let mut report = BluetoothReport::default();
    let devices:Vec<PnPDevice> = wmi.raw_query(
        "SELECT Name, ConfigManagerErrorCode, DeviceID FROM Win32_PnPEntity WHERE PNPClass='Bluetooth' AND Present=TRUE")?;
    for dev in devices {
        add_pnp_device(&mut report, dev.device_id, dev.name, dev.error_code);
    }
    Ok(finish_pnp(report))
}

fn cm_name(node: u32) -> Option<String> {
    [
        DEVPKEY_Device_FriendlyName,
        DEVPKEY_Device_BusReportedDeviceDesc,
        DEVPKEY_Device_DeviceDesc,
    ]
    .iter()
    .find_map(|key| {
        let mut kind = DEVPROPTYPE::default();
        let mut size = 0;
        if unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, None, &mut size, 0) }
            != CR_BUFFER_SMALL
            || !(2..=65536).contains(&size)
            || size % 2 != 0
        {
            return None;
        }
        let mut buffer = vec![0u16; size as usize / 2];
        let result = unsafe {
            CM_Get_DevNode_PropertyW(
                node,
                key,
                &mut kind,
                Some(buffer.as_mut_ptr().cast()),
                &mut size,
                0,
            )
        };
        if result != CR_SUCCESS || kind != DEVPROP_TYPE_STRING || size % 2 != 0 {
            return None;
        }
        let text = buffer.get(..size as usize / 2)?.strip_suffix(&[0])?;
        String::from_utf16(text)
            .ok()
            .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
    })
}

fn cm_ids(list: &[u16]) -> Result<Vec<String>, String> {
    let mut remaining = list;
    let mut ids = Vec::new();
    while remaining.first() != Some(&0) {
        let length = remaining
            .iter()
            .position(|&value| value == 0)
            .ok_or("Bluetooth CM list truncated")?;
        let id = String::from_utf16(&remaining[..length])
            .map_err(|_| "Bluetooth CM instance ID invalid")?;
        ids.push(id);
        remaining = &remaining[length + 1..];
    }
    Ok(ids)
}

// Independent of WMI and SetupAPI device sets. Both size and list queries use
// the Bluetooth class plus PRESENT. These are current device nodes, not
// evidence of a live Bluetooth connection.
fn diagnose_pnp_cm() -> Result<BluetoothReport, String> {
    const FLAGS: u32 = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let filter = windows::core::w!("{e0cbf06c-cd8b-4647-bb8a-263b43f0f974}");
    'snapshot: for _ in 0..3 {
        let mut length = 0;
        let size = unsafe { CM_Get_Device_ID_List_SizeW(&mut length, filter, FLAGS) };
        if size != CR_SUCCESS || length == 0 {
            return Err(format!("Bluetooth CM list size failed: {}", size.0));
        }
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(length as usize)
            .map_err(|_| "Bluetooth CM list too large")?;
        buffer.resize(length as usize, 0u16);
        let result = unsafe { CM_Get_Device_ID_ListW(filter, &mut buffer, FLAGS) };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            return Err(format!("Bluetooth CM list failed: {}", result.0));
        }
        let mut report = BluetoothReport::default();
        for id in cm_ids(&buffer)? {
            let mut node = 0;
            let wide: Vec<_> = id.encode_utf16().chain([0]).collect();
            let located = unsafe {
                CM_Locate_DevNodeW(
                    &mut node,
                    windows::core::PCWSTR(wide.as_ptr()),
                    CM_LOCATE_DEVNODE_NORMAL,
                )
            };
            if located == CR_NO_SUCH_DEVNODE {
                continue 'snapshot;
            }
            if located != CR_SUCCESS {
                return Err(format!("Bluetooth CM locate failed: {}", located.0));
            }
            add_pnp_device(&mut report, id, cm_name(node), problem_code(node));
        }
        return Ok(finish_pnp(report));
    }
    Err("Bluetooth CM device list changed repeatedly".into())
}

pub fn invalidate_diagnostic_cache() {
    // The notification thread must never wait for a slow PnP scan.
    DEVICE_GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn ensure_generation(generation: u64) -> Result<(), String> {
    if generation == DEVICE_GENERATION.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err("Bluetooth device list changed during the scan".into())
    }
}

fn mark_live_state_pending(report: &mut BluetoothReport) {
    for device in &mut report.devices {
        if bluetooth_address(&device.instance_id).is_some() {
            device.connected = None;
            device.battery_percent = None;
            device.battery_state = Some("refreshing".into());
        }
    }
}

pub fn diagnose_live() -> Result<BluetoothReport, String> {
    let generation = DEVICE_GENERATION.load(Ordering::Acquire);
    let limit = Duration::from_secs(settings::get().system_query_timeout_secs);
    let deadline = Instant::now() + limit.saturating_sub(Duration::from_millis(150));
    let mut report = diagnose()?;
    let targets = report
        .devices
        .iter()
        .filter_map(|device| {
            live_target(&device.instance_id).map(|target| (target, &device.instance_id))
        })
        .collect::<HashMap<_, _>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut live_results = HashMap::new();
    // Bound simultaneous WinRT/GATT requests even with many paired devices.
    let mut batches = targets.chunks(4);
    while let Some(batch) = batches.next() {
        ensure_generation(generation)?;
        let now = Instant::now();
        if now >= deadline {
            logging::warn("Bluetooth live scan reached its deadline");
            break;
        }
        let batch_deadline = now + (deadline - now) / (1 + batches.len() as u32);
        std::thread::scope(|scope| {
            let tasks = batch
                .iter()
                .map(|(key, instance_id)| {
                    let task = scope.spawn(move || {
                        read_live_bluetooth_state(instance_id, &key.1, batch_deadline)
                    });
                    (key, task)
                })
                .collect::<Vec<_>>();
            for (key, task) in tasks {
                let result = task
                    .join()
                    .unwrap_or_else(|_| Err("WinRT task terminated".into()));
                live_results.insert(key.clone(), result);
            }
        });
    }
    ensure_generation(generation)?;
    for device in &mut report.devices {
        let Some(target) = live_target(&device.instance_id) else {
            continue;
        };
        let name = &device.name;
        let Some(result) = live_results.get(&target) else {
            device.battery_state = Some("unavailable".into());
            continue;
        };
        match result {
            Ok(state) => {
                device.connected = Some(state.connected);
                match &state.battery {
                    Ok(Some(percent)) => {
                        device.battery_percent = Some(*percent);
                        device.battery_state = Some("live".into());
                    }
                    Ok(None) => device.battery_state = None,
                    Err(error) => {
                        device.battery_state = Some("unavailable".into());
                        logging::info(format!(
                            "Bluetooth live battery unavailable for {}: {error}",
                            name
                        ));
                    }
                }
            }
            Err(error) => {
                device.battery_state = Some("unavailable".into());
                logging::info(format!(
                    "Bluetooth live state unavailable for {}: {error}",
                    name
                ));
            }
        }
    }
    Ok(report)
}

struct WinRtApartment;

impl WinRtApartment {
    fn initialize() -> Result<Self, String> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .map_err(|e| format!("WinRT initialization failed: {e}"))?;
        Ok(Self)
    }
}

impl Drop for WinRtApartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

struct LiveBluetoothState {
    connected: bool,
    battery: Result<Option<u8>, String>,
}

// Keep the timeout inside the worker: timing out only the outer IPC call
// would leave all later scans waiting for the same stalled WinRT operation.
fn await_read<T>(
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut poll: impl FnMut() -> Result<Option<T>, String>,
    mut sleep: impl FnMut(Duration),
    cancel: impl FnOnce(),
) -> Result<T, String> {
    loop {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            cancel();
            return Err("Bluetooth request timed out".into());
        }
        match poll() {
            Ok(Some(result)) if now() < deadline => return Ok(result),
            Ok(Some(_)) => return Err("Bluetooth response arrived after deadline".into()),
            Ok(None) => sleep(remaining.min(Duration::from_millis(15))),
            Err(error) => {
                cancel();
                return Err(error);
            }
        }
    }
}

// The projected IAsyncOperation types vary per call. Infer each from its
// request. WinRT AsyncStatus: 0 started, 1 completed, 2 cancelled, 3 error.
macro_rules! live_read {
    ($deadline:expr, $request:expr, $stage:literal) => {{
        if Instant::now() >= $deadline {
            return Err(format!("{} deadline expired", $stage));
        }
        let op = $request.map_err(|e| format!("{} request failed: {e}", $stage))?;
        await_read(
            $deadline,
            Instant::now,
            || match op
                .Status()
                .map_err(|e| format!("{} status failed: {e}", $stage))?
                .0
            {
                0 => Ok(None),
                1 => op
                    .GetResults()
                    .map(Some)
                    .map_err(|e| format!("{} failed: {e}", $stage)),
                3 => Err(format!("{} error: {:?}", $stage, op.ErrorCode())),
                code => Err(format!("{} stopped: {code}", $stage)),
            },
            std::thread::sleep,
            || {
                let _ = op.Cancel();
            },
        )?
    }};
}

fn connected(status: BluetoothConnectionStatus) -> Result<bool, String> {
    match status {
        BluetoothConnectionStatus::Connected => Ok(true),
        BluetoothConnectionStatus::Disconnected => Ok(false),
        other => Err(format!("unknown Bluetooth connection state: {}", other.0)),
    }
}

fn read_live_bluetooth_state(
    instance_id: &str,
    address: &str,
    deadline: Instant,
) -> Result<LiveBluetoothState, String> {
    let address_value = u64::from_str_radix(address, 16)
        .map_err(|error| format!("invalid Bluetooth address: {error}"))?;
    let _apartment = WinRtApartment::initialize()?;
    if !instance_id.to_ascii_uppercase().starts_with("BTHLE\\") {
        let device = live_read!(
            deadline,
            BluetoothDevice::FromBluetoothAddressAsync(address_value),
            "open classic device"
        );
        let status = device
            .ConnectionStatus()
            .map_err(|e| format!("classic connection status failed: {e}"))?;
        return Ok(LiveBluetoothState {
            connected: connected(status)?,
            battery: Ok(None),
        });
    }
    let device = live_read!(
        deadline,
        BluetoothLEDevice::FromBluetoothAddressAsync(address_value),
        "open BLE device"
    );
    read_ble_state(
        || {
            device
                .ConnectionStatus()
                .map_err(|e| format!("BLE connection status failed: {e}"))
        },
        || read_gatt_battery_level(&device, deadline),
    )
}

fn read_ble_state(
    mut connection: impl FnMut() -> Result<BluetoothConnectionStatus, String>,
    battery: impl FnOnce() -> Result<Option<u8>, String>,
) -> Result<LiveBluetoothState, String> {
    if !connected(connection()?)? {
        return Ok(LiveBluetoothState {
            connected: false,
            battery: Ok(None),
        });
    }
    let reading = battery();
    // An earbud can leave range while service discovery is in progress.
    let connected = connected(connection()?)?;
    Ok(LiveBluetoothState {
        connected,
        battery: if connected { reading } else { Ok(None) },
    })
}

fn gatt_success(status: GattCommunicationStatus) -> Result<(), String> {
    if status != GattCommunicationStatus::Success {
        return Err(format!("GATT communication failed: {}", status.0));
    }
    Ok(())
}

fn first_battery(
    count: u32,
    mut read: impl FnMut(u32) -> Result<Option<u8>, String>,
) -> Result<Option<u8>, String> {
    let mut error = None;
    for index in 0..count {
        match read(index) {
            Ok(Some(value)) => return Ok(Some(value)),
            Ok(None) => {}
            Err(reason) => {
                error.get_or_insert(reason);
            }
        }
    }
    error.map_or(Ok(None), Err)
}

fn battery_value(
    length: u32,
    read: impl FnOnce() -> Result<u8, String>,
) -> Result<Option<u8>, String> {
    if length != 1 {
        return Err(format!("invalid battery level length: {length}"));
    }
    let value = read()?;
    if value > 100 {
        return Err(format!("invalid battery percentage: {value}"));
    }
    Ok(Some(value))
}

fn read_gatt_battery_level(
    device: &BluetoothLEDevice,
    deadline: Instant,
) -> Result<Option<u8>, String> {
    let service_uuid = GattServiceUuids::Battery()
        .map_err(|e| format!("battery service UUID unavailable: {e}"))?;
    let services_result = live_read!(
        deadline,
        device.GetGattServicesForUuidWithCacheModeAsync(service_uuid, BluetoothCacheMode::Uncached),
        "battery service"
    );
    gatt_success(services_result.Status().map_err(|e| e.to_string())?)?;
    let services = services_result.Services().map_err(|e| e.to_string())?;
    let characteristic_uuid = GattCharacteristicUuids::BatteryLevel()
        .map_err(|e| format!("battery characteristic UUID unavailable: {e}"))?;
    first_battery(services.Size().map_err(|e| e.to_string())?, |index| {
        let service = services.GetAt(index).map_err(|e| e.to_string())?;
        let characteristics_result = live_read!(
            deadline,
            service.GetCharacteristicsForUuidWithCacheModeAsync(
                characteristic_uuid,
                BluetoothCacheMode::Uncached
            ),
            "battery characteristic"
        );
        gatt_success(characteristics_result.Status().map_err(|e| e.to_string())?)?;
        let characteristics = characteristics_result
            .Characteristics()
            .map_err(|e| e.to_string())?;
        first_battery(
            characteristics.Size().map_err(|e| e.to_string())?,
            |index| {
                let characteristic = characteristics.GetAt(index).map_err(|e| e.to_string())?;
                let result = live_read!(
                    deadline,
                    characteristic.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached),
                    "battery read"
                );
                gatt_success(result.Status().map_err(|e| e.to_string())?)?;
                let buffer = result.Value().map_err(|e| e.to_string())?;
                battery_value(buffer.Length().map_err(|e| e.to_string())?, || {
                    DataReader::FromBuffer(&buffer)
                        .and_then(|r| r.ReadByte())
                        .map_err(|e| e.to_string())
                })
            },
        )
    })
}

// Dual-mode devices can use one address for two independent connections.
fn live_target(instance_id: &str) -> Option<(bool, String)> {
    let address = bluetooth_address(instance_id)?;
    let low_energy = instance_id.to_ascii_uppercase().starts_with("BTHLE\\");
    Some((low_energy, address))
}

fn bluetooth_address(instance_id: &str) -> Option<String> {
    let upper = instance_id.to_ascii_uppercase();
    let mut parts = upper.split('\\');
    if !matches!(parts.next(), Some("BTHLE" | "BTHENUM")) {
        return None;
    }
    let address = parts.next()?.strip_prefix("DEV_")?;
    (address.len() == 12
        && address.bytes().all(|byte| byte.is_ascii_hexdigit())
        && address != "000000000000"
        && address != "FFFFFFFFFFFF")
        .then(|| address.to_string())
}

fn apply_bthserv_issues(report: &mut BluetoothReport, missing: bool) {
    if missing {
        report.issues.push(BluetoothIssue {
            id: "bthserv_missing".into(),
            name: None,
            state: None,
            code: None,
        });
        return;
    }
    match report.bthserv_state.as_deref() {
        Some("Running") if known(&report.bthserv_start_mode) => {}
        Some(state) if known(&report.bthserv_state) && state != "Running" => {
            report.issues.push(BluetoothIssue {
                id: "bthserv_not_running".into(),
                name: None,
                state: Some(state.to_string()),
                code: None,
            })
        }
        _ => report.issues.push(BluetoothIssue {
            id: "bthserv_status_unknown".into(),
            name: None,
            state: None,
            code: None,
        }),
    }
    if report.bthserv_start_mode.as_deref() == Some("Disabled") {
        report.issues.push(BluetoothIssue {
            id: "bthserv_disabled".into(),
            name: None,
            state: None,
            code: None,
        });
    }
}

fn is_bluetooth_adapter_id(device_id: &str) -> bool {
    let upper = device_id.to_ascii_uppercase();
    ["USB\\", "PCI\\", "ACPI\\", "ROOT\\"]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

fn is_bluetooth_peripheral_id(device_id: &str) -> bool {
    let upper = device_id.to_ascii_uppercase();
    upper.starts_with("BTHLE\\DEV_") || upper.starts_with("BTHENUM\\DEV_")
}

fn validate_bluetooth_peripheral_id(instance_id: &str) -> Result<(), String> {
    if instance_id.trim() != instance_id
        || instance_id.is_empty()
        || instance_id.len() > 512
        || instance_id
            .chars()
            .any(|character| matches!(character, '\r' | '\n' | '\0'))
        || !is_bluetooth_peripheral_id(instance_id)
    {
        return Err("Invalid Bluetooth peripheral instance identifier.".into());
    }
    Ok(())
}

/// Destructive device operations must not trust an instance id supplied by the
/// WebView. Re-read the present Bluetooth class immediately before acting and
/// refuse the operation if the target disappeared or belongs to another class.
fn validate_present_bluetooth_peripheral(instance_id: &str) -> Result<(), String> {
    validate_bluetooth_peripheral_id(instance_id)?;
    let report = diagnose_pnp()?;
    if report
        .devices
        .iter()
        .any(|device| device.instance_id.eq_ignore_ascii_case(instance_id))
    {
        Ok(())
    } else {
        Err(
            "The selected Bluetooth device is no longer present. Scan again before changing it."
                .into(),
        )
    }
}

fn read_present_bluetooth_peripheral(
    instance_id: &str,
) -> Result<Option<BluetoothDeviceEntry>, String> {
    let report = diagnose_pnp()?;
    Ok(report
        .devices
        .into_iter()
        .find(|device| device.instance_id.eq_ignore_ascii_case(instance_id)))
}

fn wait_for_bluetooth_peripheral_state(
    instance_id: &str,
    should_be_present: bool,
) -> Result<Option<BluetoothDeviceEntry>, String> {
    verify_peripheral_state(
        should_be_present,
        || read_present_bluetooth_peripheral(instance_id),
        || std::thread::sleep(Duration::from_millis(150)),
    )
}

fn verify_peripheral_state(
    should_be_present: bool,
    mut read: impl FnMut() -> Result<Option<BluetoothDeviceEntry>, String>,
    mut wait: impl FnMut(),
) -> Result<Option<BluetoothDeviceEntry>, String> {
    let mut previous_match = false;
    for attempt in 0..12 {
        let current = read()?;
        let matches = if should_be_present {
            current.as_ref().is_some_and(|item| item.status == "OK")
        } else {
            current.is_none()
        };
        if matches && previous_match {
            return Ok(current);
        }
        previous_match = matches;
        if attempt < 11 {
            wait();
        } else if !matches {
            return Ok(current);
        }
    }
    Err("Bluetooth device state did not stabilize. Scan again.".into())
}

pub fn remove_device(instance_id: &str) -> Result<(), String> {
    let _guard = crate::devices::begin_device_change()?;
    validate_present_bluetooth_peripheral(instance_id)?;
    let output = crate::devices::run_pnputil(&["/remove-device", instance_id]);
    invalidate_diagnostic_cache();
    let output = output?;
    if output.status.success() {
        if wait_for_bluetooth_peripheral_state(instance_id, false)?.is_none() {
            Ok(())
        } else {
            Err("bluetooth_remove:verification_failed: Windows reported success, but the device is still present.".into())
        }
    } else {
        Err(format!(
            "Bluetooth removal failed ({}): {}",
            output.status,
            crate::devices::command_details(&output)
        ))
    }
}

pub fn reconnect_device(instance_id: &str) -> Result<(), String> {
    let _guard = crate::devices::begin_device_change()?;
    validate_present_bluetooth_peripheral(instance_id)?;
    // A single restart avoids leaving the peripheral disabled if the second
    // half of a disable/enable script fails or times out.
    let output = crate::devices::run_pnputil(&["/restart-device", instance_id]);
    invalidate_diagnostic_cache();
    let output = output?;
    if !output.status.success() {
        return Err(format!(
            "Bluetooth restart failed ({}): {}",
            output.status,
            crate::devices::command_details(&output)
        ));
    }
    match wait_for_bluetooth_peripheral_state(instance_id, true)? {
        Some(device) if device.status == "OK" => Ok(()),
        Some(device) => Err(format!(
            "bluetooth_reconnect:verification_failed: device status is {}.",
            device.status
        )),
        None => Err(
            "bluetooth_reconnect:verification_failed: the device did not return after restart."
                .into(),
        ),
    }
}

pub fn repair_service() -> (Vec<String>, Vec<String>) {
    let result = services::repair_group(BLUETOOTH);
    invalidate_diagnostic_cache();
    result
}

/// WMI 轮询监控，状态变更时才 emit `bluetooth-status`
pub async fn run_monitor(app: AppHandle) {
    loop {
        run_cycle(&app).await;
        let secs = settings::get().bluetooth_poll_secs;
        time::sleep(Duration::from_secs(secs)).await;
    }
}

async fn run_cycle(app: &AppHandle) {
    match tokio::task::spawn_blocking(diagnose).await {
        Ok(Ok(report)) => {
            emit_report(&report);
            emit_status_event(app, &report);
        }
        Ok(Err(e)) => logging::error(format!("Bluetooth diagnose failed: {e}")),
        Err(e) => logging::error(format!("Bluetooth diagnose task failed: {e}")),
    }
}

fn health_changed(healthy: bool) -> bool {
    let cell = LAST_HEALTHY.get_or_init(|| Mutex::new(None));
    let Ok(mut last) = cell.lock() else {
        return true;
    };
    let changed = *last != Some(healthy);
    if changed {
        *last = Some(healthy);
    }
    changed
}

fn emit_status_event(app: &AppHandle, report: &BluetoothReport) {
    let healthy = !report.has_issues();
    if !health_changed(healthy) {
        return;
    }

    let event = BluetoothStatusEvent {
        instance_actions: crate::devices::instance_actions_supported(),
        timestamp: Local::now().to_rfc3339(),
        healthy,
        bthserv_state: report.bthserv_state.clone(),
        issues: report.issues.clone(),
        adapter_count: report.adapter_devices.len(),
        adapters: report.adapter_devices.clone(),
        devices: report.devices.clone(),
    };
    if let Err(e) = app.emit("bluetooth-status", &event) {
        logging::error(format!("emit bluetooth-status failed: {e}"));
    }
    if !event.healthy {
        tray::set_level(app, TrayLevel::Critical, "bluetooth_issue");
        let locale = settings::get().locale;
        let detail = event
            .issues
            .first()
            .map(|i| crate::i18n::format_bluetooth_issue(&locale, i))
            .unwrap_or_else(|| crate::i18n::tray_reason(&locale, "bluetooth_issue"));
        notify::send_if_background(app, &crate::i18n::notify_bluetooth_title(&locale), &detail);
    }
}

fn emit_report(report: &BluetoothReport) {
    if report.has_issues() {
        logging::warn("Bluetooth diagnose: issues found");
        for issue in &report.issues {
            logging::warn(format!("  • {} {:?}", issue.id, issue.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winrt_pending_error_and_late_results_stop_at_the_shared_deadline() {
        use std::cell::Cell;
        let now = Cell::new(Instant::now());
        let deadline = now.get() + Duration::from_millis(31);
        let mut polls = 0;
        let mut cancelled = false;
        let timeout = await_read(
            deadline,
            || now.get(),
            || {
                polls += 1;
                Ok(None::<u8>)
            },
            |delay| now.set(now.get() + delay),
            || cancelled = true,
        );
        assert_eq!(polls, 3);
        assert!(timeout.is_err() && cancelled);
        assert_eq!(now.get(), deadline);
        let later = deadline + Duration::from_secs(1);
        let mut result = [None, Some(87)].into_iter();
        assert_eq!(
            await_read(
                later,
                || now.get(),
                || Ok(result.next().unwrap()),
                |d| now.set(now.get() + d),
                || panic!()
            ),
            Ok(87)
        );
        assert!(await_read(
            later,
            || now.get(),
            || {
                now.set(later);
                Ok(Some(50))
            },
            |_| panic!(),
            || panic!()
        )
        .is_err());
        let mut cancelled = false;
        let denied = await_read::<u8>(
            later,
            || deadline,
            || Err("access denied".into()),
            |_| panic!(),
            || cancelled = true,
        );
        assert!(denied.is_err() && cancelled);
    }

    #[test]
    fn disconnect_or_unknown_state_during_gatt_cannot_publish_a_live_battery() {
        let yes = BluetoothConnectionStatus::Connected;
        let no = BluetoothConnectionStatus::Disconnected;
        let mut replies = [yes, no].into_iter();
        let disconnected = read_ble_state(|| Ok(replies.next().unwrap()), || Ok(Some(81))).unwrap();
        assert!(!disconnected.connected && disconnected.battery == Ok(None));
        assert!(!read_ble_state(|| Ok(no), || panic!()).unwrap().connected);
        assert!(read_ble_state(|| Ok(BluetoothConnectionStatus(9)), || panic!()).is_err());
        let denied = read_ble_state(|| Ok(yes), || Err("denied".into())).unwrap();
        assert!(denied.connected && denied.battery.is_err());
    }

    #[test]
    fn gatt_absence_protocol_error_invalid_value_and_secondary_service_are_distinct() {
        assert_eq!(first_battery(0, |_| panic!()), Ok(None));
        for code in [1, 2, 3, 4] {
            assert!(gatt_success(GattCommunicationStatus(code)).is_err());
        }
        for length in [0, 2, 512] {
            assert!(battery_value(length, || panic!()).is_err());
        }
        assert!(first_battery(1, |_| battery_value(1, || Ok(255))).is_err());
        for level in [0, 50, 100] {
            assert_eq!(
                first_battery(2, |index| match index {
                    0 => Err("denied".into()),
                    _ => battery_value(1, || Ok(level)),
                }),
                Ok(Some(level))
            );
        }
    }

    #[test]
    fn transient_pnp_absence_or_zero_code_is_not_proof_of_a_bluetooth_change() {
        let entry = || BluetoothDeviceEntry {
            instance_id: "id".into(),
            name: "headphones".into(),
            status: "OK".into(),
            connected: None,
            battery_percent: None,
            battery_state: None,
        };
        let mut samples = [None, Some(entry()), None, None].into_iter();
        assert!(
            verify_peripheral_state(false, || Ok(samples.next().unwrap()), || {})
                .unwrap()
                .is_none()
        );
        assert!(samples.next().is_none());
        let mut replies = [None, Some(entry())].into_iter().cycle();
        assert!(verify_peripheral_state(true, || Ok(replies.next().unwrap()), || {}).is_err());
        assert!(
            verify_peripheral_state(false, || Err("permission denied".into()), || panic!())
                .is_err()
        );
    }

    #[test]
    fn cm_list_distinguishes_empty_present_and_truncated_snapshots() {
        let ids: Vec<_> = "USB\\A\0BTHENUM\\DEV_123\0\0".encode_utf16().collect();
        assert_eq!(cm_ids(&ids).unwrap(), [r"USB\A", r"BTHENUM\DEV_123"]);
        assert!(cm_ids(&[0]).unwrap().is_empty());
        assert!(cm_ids(&ids[..ids.len() - 1]).is_err());
        assert!(cm_ids(&[0xd800, 0, 0]).is_err());
        assert!(cm_ids(&[]).is_err());
    }

    #[test]
    fn device_evidence_never_implies_a_live_connection() {
        let mut report = BluetoothReport::default();
        for (id, code) in [
            (r"USB\A", Some(0)),
            (r"BTHENUM\DEV_1", None),
            (r"BTHLE\DEV_2", Some(0)),
            (r"BTH\CHILD", Some(43)),
        ] {
            add_pnp_device(&mut report, id.into(), Some("Test".into()), code);
        }
        let report = finish_pnp(report);
        assert_eq!(report.adapter_devices, ["Test"]);
        assert_eq!(report.error_devices, ["Test"]);
        assert_eq!(report.issues.len(), 2);
        assert_eq!(report.issues[0].id, "driver_status_unknown");
        assert_eq!(report.issues[1].code, Some(43));
        assert_eq!(report.devices.len(), 2);
        assert_eq!(report.devices[0].status, "Unknown");
        assert_eq!(report.devices[1].status, "OK");
        assert!(report
            .devices
            .iter()
            .all(|d| d.connected.is_none() && d.battery_percent.is_none()));
    }

    #[test]
    fn service_absence_and_partial_status_are_distinct() {
        let mut report = BluetoothReport::default();
        apply_bthserv_issues(&mut report, false);
        assert_eq!(report.issues[0].id, "bthserv_status_unknown");
        report.issues.clear();
        assert!(!merge_service_evidence(
            &mut report,
            Some("Running".into()),
            None
        ));
        apply_bthserv_issues(&mut report, false);
        assert_eq!(report.issues[0].id, "bthserv_status_unknown");
        report.issues.clear();
        assert!(!merge_service_evidence(
            &mut report,
            None,
            Some("Disabled".into())
        ));
        assert_eq!(report.bthserv_state.as_deref(), Some("Running"));
        apply_bthserv_issues(&mut report, false);
        assert_eq!(report.issues[0].id, "bthserv_disabled");
        report.issues.clear();
        let missing = merge_service_evidence(&mut report, None, None);
        assert!(missing);
        apply_bthserv_issues(&mut report, missing);
        assert_eq!(report.issues[0].id, "bthserv_missing");
    }

    #[test]
    #[ignore = "read-only Bluetooth class and service queries on Windows"]
    fn remaining_native_read_only_smoke() {
        let setup = diagnose_pnp_native().unwrap();
        let cm = diagnose_pnp_cm().unwrap();
        let ids = |report: &BluetoothReport| {
            let mut values: Vec<_> = report
                .devices
                .iter()
                .map(|d| d.instance_id.to_ascii_uppercase())
                .collect();
            values.sort();
            values
        };
        assert!(ids(&setup) == ids(&cm));
        assert_eq!(setup.adapter_devices.len(), cm.adapter_devices.len());
        let (state, mode) = services::query_service_parts(BLUETOOTH[0].name).unwrap();
        eprintln!("smoke: Bluetooth SetupAPI/CM agree, adapters={}, peripherals={}, SCM status={}, config={}",
            cm.adapter_devices.len(),cm.devices.len(),state.is_some(),mode.is_some());
    }

    #[test]
    fn distinguishes_adapter_from_bluetooth_children() {
        assert!(is_bluetooth_adapter_id(
            r"USB\VID_0489&PID_E13A&MI_00\B&26E6BFF2&0&0000"
        ));
        assert!(!is_bluetooth_adapter_id(
            r"BTHLE\DEV_D92825265D4F\D&B66BFB4&0&D92825265D4F"
        ));
    }

    #[test]
    fn keeps_only_real_peripherals() {
        assert!(is_bluetooth_peripheral_id(
            r"BTHLE\DEV_D92825265D4F\D&B66BFB4&0&D92825265D4F"
        ));
        assert!(is_bluetooth_peripheral_id(
            r"BTHENUM\DEV_605556B971C0\D&304C4053&0&BLUETOOTHDEVICE_605556B971C0"
        ));
        assert!(!is_bluetooth_peripheral_id(
            r"BTHLEDEVICE\{0000180F-0000-1000-8000-00805F9B34FB}_DEV_X"
        ));
        assert!(!is_bluetooth_peripheral_id(r"BTH\MS_BTHLE\C&1BA46DC9&2&3"));
    }

    #[test]
    fn extracts_bluetooth_address_for_battery_matching() {
        assert_ne!(
            live_target(r"BTHLE\DEV_D92825265D4F\1"),
            live_target(r"BTHENUM\DEV_D92825265D4F\2")
        );
        assert_eq!(
            bluetooth_address(r"BTHLE\DEV_D92825265D4F\D&B66BFB4&0&D92825265D4F"),
            Some("D92825265D4F".into())
        );
        assert_eq!(bluetooth_address(r"USB\VID_0489&PID_E13A"), None);
        for id in [
            r"BTHLE\DEV_000000000000\1",
            r"BTHENUM\DEV_FFFFFFFFFFFF\2",
            r"BTHLE\DEV_0123456789ABC\3",
            r"USB\DEV_0123456789AB\4",
        ] {
            assert!(live_target(id).is_none());
        }
    }

    #[test]
    fn destructive_actions_accept_only_bluetooth_peripheral_ids() {
        assert!(validate_bluetooth_peripheral_id(
            r"BTHLE\DEV_D92825265D4F\D&B66BFB4&0&D92825265D4F"
        )
        .is_ok());
        assert!(validate_bluetooth_peripheral_id(r"USB\VID_0489&PID_E13A\1").is_err());
        assert!(validate_bluetooth_peripheral_id("BTHLE\\DEV_1234\nUSB\\OTHER").is_err());
        assert!(validate_bluetooth_peripheral_id(" BTHENUM\\DEV_1234").is_err());
    }

    #[test]
    fn pending_live_check_never_reuses_a_previous_connection_or_battery_value() {
        let mut report = BluetoothReport {
            devices: vec![BluetoothDeviceEntry {
                name: "Test device".into(),
                instance_id: r"BTHLE\DEV_D92825265D4F\D&B66BFB4&0&D92825265D4F".into(),
                status: "OK".into(),
                connected: Some(true),
                battery_percent: Some(80),
                battery_state: Some("live".into()),
            }],
            ..Default::default()
        };
        mark_live_state_pending(&mut report);
        let device = &report.devices[0];
        assert_eq!(device.connected, None);
        assert_eq!(device.battery_percent, None);
        assert_eq!(device.battery_state.as_deref(), Some("refreshing"));
    }
}
