//! 音频诊断 — 服务、输入/输出设备、默认设备、独占模式

use crate::services::{self, ServicesReport, AUDIO};
use crate::utils::logging;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{
    E_ACCESSDENIED, PROPERTYKEY, RPC_E_CHANGED_MODE, STG_E_ACCESSDENIED,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eMultimedia, eRender, EDataFlow, IMMDevice, IMMDeviceEnumerator,
    IMMEndpoint, MMDeviceEnumerator, PKEY_AudioEndpoint_FormFactor, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ, STGM_READWRITE,
};
use windows::Win32::System::Variant::{
    VT_BOOL, VT_I1, VT_I2, VT_I4, VT_I8, VT_INT, VT_UI1, VT_UI2, VT_UI4, VT_UI8, VT_UINT,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

#[cfg(feature = "audio-switch-compat")]
mod compat;
#[cfg(feature = "audio-switch-compat")]
pub(crate) use compat::run_if_requested as run_switch_worker;
mod defaults;
mod registry;
pub use defaults::set_default_device;

const DEVICE_PROPERTY_SET: GUID = GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0);
const PKEY_DEVICE_DESCRIPTION: PROPERTYKEY = PROPERTYKEY {
    fmtid: DEVICE_PROPERTY_SET,
    pid: 2,
};
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: DEVICE_PROPERTY_SET,
    pid: 14,
};

const AUDIO_ENDPOINT_PROPERTY_SET: GUID = GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc);
const PKEY_AUDIO_ENDPOINT_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: AUDIO_ENDPOINT_PROPERTY_SET,
    pid: 6,
};
const PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE: PROPERTYKEY = PROPERTYKEY {
    fmtid: AUDIO_ENDPOINT_PROPERTY_SET,
    pid: 3,
};
const PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY: PROPERTYKEY = PROPERTYKEY {
    fmtid: AUDIO_ENDPOINT_PROPERTY_SET,
    pid: 4,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    /// playback | capture
    pub kind: String,
    /// speakers | headphones | digital | microphone | headset | other
    pub category: String,
    /// Confirmed by Core Audio for the console role only.
    pub is_default: bool,
    #[serde(default)]
    pub multimedia_default: bool,
    #[serde(default)]
    pub registry_only: bool,
    #[serde(default)]
    pub mapper_hint: bool,
    /// shared | exclusive | exclusive_priority | unknown（仅输出）
    pub mode: String,
    /// 端点主音量（0-100）；驱动不支持时为 None。
    #[serde(default)]
    pub volume_percent: Option<u8>,
    /// Driver-reported index and count. Neither implies a percentage.
    #[serde(default)]
    pub volume_step: Option<VolumeStep>,
    /// 端点静音状态；驱动不支持时为 None。
    #[serde(default)]
    pub is_muted: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct AudioDiagReport {
    pub one_click_available: bool,
    pub services: ServicesReport,
    pub service_error: Option<String>,
    pub role_errors: Vec<String>,
    pub registry_fallback: bool,
    pub playback: Vec<AudioDevice>,
    pub capture: Vec<AudioDevice>,
}

pub fn diagnose() -> Result<AudioDiagReport, String> {
    diagnose_with(|| services::diagnose_group(AUDIO), || scan_endpoints(true))
}

/// Repair verification must use current SCM and Core Audio evidence. Registry
/// endpoint records cannot confirm that the audio engine recovered.
pub fn diagnose_live() -> Result<AudioDiagReport, String> {
    diagnose_with(
        || services::diagnose_group_native(AUDIO),
        || scan_endpoints(false),
    )
}

#[derive(Default)]
struct EndpointInventory {
    devices: Vec<AudioDevice>,
    registry_fallback: bool,
    role_errors: Vec<String>,
}

fn diagnose_with(
    service_query: fn() -> Result<ServicesReport, String>,
    device_query: fn() -> Result<EndpointInventory, String>,
) -> Result<AudioDiagReport, String> {
    let (services, inventory) = std::thread::scope(|scope| {
        let services_task = scope.spawn(service_query);
        let devices_task = scope.spawn(device_query);
        let services = services_task
            .join()
            .unwrap_or_else(|_| Err("音频服务扫描异常终止".to_string()));
        let devices = devices_task
            .join()
            .map_err(|_| "音频设备扫描异常终止".to_string())??;
        Ok::<_, String>((services, devices))
    })?;
    let (services, service_error) = match services {
        Ok(report) => (report, None),
        Err(error) => {
            logging::warn(format!("Audio services: {error}"));
            (ServicesReport::default(), Some(error))
        }
    };
    let mut playback = Vec::new();
    let mut capture = Vec::new();
    for dev in inventory.devices {
        if dev.kind == "capture" {
            capture.push(dev);
        } else {
            playback.push(dev);
        }
    }
    Ok(AudioDiagReport {
        one_click_available: defaults::one_click_available(),
        services,
        service_error,
        registry_fallback: inventory.registry_fallback,
        role_errors: inventory.role_errors,
        playback,
        capture,
    })
}

fn scan_endpoints(allow_registry: bool) -> Result<EndpointInventory, String> {
    let mut role_errors = Vec::new();
    let access = AudioEndpointAccess::inventory(&mut role_errors);
    let mut devices = Vec::new();
    let mut registry_fallback = false;
    let mut errors = Vec::new();
    for (flow, kind) in [(eRender, "playback"), (eCapture, "capture")] {
        let result = match &access {
            Ok(access) => access.enumerate(flow, kind, &mut devices),
            Err(error) => Err(error.clone()),
        };
        if let Err(error) = result {
            if !allow_registry {
                return Err(error);
            }
            registry_fallback = true;
            logging::warn(format!("Core Audio {kind}: {error}. Checking registry."));
            if let Err(fallback) = registry::supplement(&mut devices, kind, access.as_ref().ok()) {
                let reason = format!("audio_enumeration:native={error};fallback={fallback}");
                logging::warn(&reason);
                errors.push(reason);
            }
        }
    }
    if devices.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    // Bluetooth profile changes and USB unplug can move one role while other
    // endpoints are still being inspected. Do not certify a stale default.
    if let Ok(access) = &access {
        if let Some(enumerator) = &access.enumerator {
            for (flow, kind) in [(eRender, "playback"), (eCapture, "capture")] {
                for role in [eConsole, eMultimedia] {
                    let live = defaults::read_default(enumerator, flow, role);
                    if !confirm_role(&mut devices, kind, role == eMultimedia, &live) {
                        let reason = live
                            .err()
                            .unwrap_or_else(|| "default changed or absent from inventory".into());
                        let error = format!("Core Audio flow {} role {}: {reason}", flow.0, role.0);
                        logging::warn(&error);
                        role_errors.push(error);
                    }
                }
            }
        }
    }
    Ok(EndpointInventory {
        devices: sort_devices(devices),
        registry_fallback,
        role_errors,
    })
}

fn confirm_role(
    devices: &mut [AudioDevice],
    kind: &str,
    media: bool,
    live: &Result<Option<String>, String>,
) -> bool {
    let mut confirmed = 0;
    let mut changed = false;
    for device in devices.iter_mut().filter(|d| d.kind == kind) {
        let flag = if media {
            &mut device.multimedia_default
        } else {
            &mut device.is_default
        };
        if *flag {
            *flag = !device.registry_only
                && matches!(live, Ok(Some(id)) if device.id.eq_ignore_ascii_case(id));
            changed |= !*flag;
            confirmed += usize::from(*flag);
        }
    }
    !changed && matches!((live, confirmed), (Ok(None), 0) | (Ok(Some(_)), 1))
}

fn endpoint_name(description: Option<String>, container: Option<String>) -> Option<String> {
    match (description, container) {
        (Some(description), Some(endpoint)) if !description.eq_ignore_ascii_case(&endpoint) => {
            Some(format!("{description} ({endpoint})"))
        }
        (Some(description), _) => Some(description),
        (_, endpoint) => endpoint,
    }
}

struct AudioEndpointAccess {
    enumerator: Option<IMMDeviceEnumerator>,
    playback_default: Option<String>,
    capture_default: Option<String>,
    playback_media: Option<String>,
    capture_media: Option<String>,
    uninitialize_com: bool,
}

impl AudioEndpointAccess {
    fn new() -> Result<Self, String> {
        unsafe {
            let init = CoInitializeEx(None, COINIT_MULTITHREADED);
            let uninitialize_com = if init.is_ok() {
                true
            } else if init == RPC_E_CHANGED_MODE {
                false
            } else {
                return Err(format!("初始化 Windows 音频接口失败: {init:?}"));
            };
            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(value) => value,
                    Err(error) => {
                        if uninitialize_com {
                            CoUninitialize();
                        }
                        return Err(format!("创建 Windows 音频设备枚举器失败: {error}"));
                    }
                };
            Ok(Self {
                enumerator: Some(enumerator),
                playback_default: None,
                capture_default: None,
                playback_media: None,
                capture_media: None,
                uninitialize_com,
            })
        }
    }

    // Only an inventory needs all four roles. A control request rechecks
    // the selected endpoint directly, independent of unrelated devices.
    fn inventory(errors: &mut Vec<String>) -> Result<Self, String> {
        let mut access = Self::new()?;
        let enumerator = access
            .enumerator
            .as_ref()
            .ok_or("audio_enumeration:interface_released")?;
        let mut current = |flow, role| {
            defaults::read_default(enumerator, flow, role).unwrap_or_else(|error| {
                let reason = format!("Core Audio flow {}: {error}", flow.0);
                logging::warn(&reason);
                errors.push(reason);
                None
            })
        };
        access.playback_default = current(eRender, eConsole);
        access.capture_default = current(eCapture, eConsole);
        access.playback_media = current(eRender, eMultimedia);
        access.capture_media = current(eCapture, eMultimedia);
        Ok(access)
    }

    fn default_id(&self, kind: &str) -> Option<&str> {
        if kind == "capture" {
            self.capture_default.as_deref()
        } else {
            self.playback_default.as_deref()
        }
    }

    fn is_multimedia_default(&self, kind: &str, id: &str) -> bool {
        let current = if kind == "capture" {
            &self.capture_media
        } else {
            &self.playback_media
        };
        current
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(id))
    }

    fn is_default(&self, kind: &str, device_id: &str) -> bool {
        self.default_id(kind)
            .is_some_and(|id| id.eq_ignore_ascii_case(device_id))
    }

    fn enumerate(
        &self,
        flow: EDataFlow,
        kind: &str,
        devices: &mut Vec<AudioDevice>,
    ) -> Result<(), String> {
        let collection = unsafe {
            self.enumerator
                .as_ref()
                .ok_or_else(|| "audio_enumeration:interface_released".to_string())?
                .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
                .map_err(|error| format!("audio_enumeration:enum_failed:{error}"))?
        };
        let count = unsafe {
            collection
                .GetCount()
                .map_err(|error| format!("audio_enumeration:count_failed:{error}"))?
        };
        let mut first_failure = None;
        for index in 0..count {
            let result = unsafe { collection.Item(index) }
                .map_err(|e| format!("audio_enumeration:item_failed:{index}:{e}"))
                .and_then(|device| self.describe(device, index, kind));
            match result {
                Ok(device) => devices.push(device),
                Err(error) => {
                    first_failure.get_or_insert(error);
                }
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    fn describe(&self, device: IMMDevice, index: u32, kind: &str) -> Result<AudioDevice, String> {
        let id = endpoint_id(device.clone())
            .ok_or_else(|| format!("audio_enumeration:id_failed:{index}"))?;
        let store = unsafe {
            device
                .OpenPropertyStore(STGM_READ)
                .map_err(|error| format!("audio_enumeration:properties_failed:{error}"))?
        };
        let description = property_text(&store, &PKEY_DEVICE_DESCRIPTION);
        let container_name = property_text(&store, &PKEY_AUDIO_ENDPOINT_NAME);
        let name = property_text(&store, &PKEY_DEVICE_FRIENDLY_NAME)
            .or_else(|| endpoint_name(description, container_name))
            .ok_or_else(|| format!("audio_enumeration:name_missing:{index}"))?;
        let form_factor = unsafe { store.GetValue(&PKEY_AudioEndpoint_FormFactor) }
            .ok()
            .as_ref()
            .and_then(unsigned_property);
        let mode = if kind == "playback" {
            endpoint_mode(
                property_bool(&store, &PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE),
                property_bool(&store, &PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY),
            )
        } else {
            "shared"
        };
        let levels = self.levels(&id);
        Ok(AudioDevice {
            category: audio_category(kind, form_factor, &name).to_string(),
            is_default: self.is_default(kind, &id),
            multimedia_default: self.is_multimedia_default(kind, &id),
            registry_only: false,
            mapper_hint: false,
            volume_percent: levels.percent,
            volume_step: levels.step,
            is_muted: levels.muted,
            id,
            name,
            kind: kind.to_string(),
            mode: mode.to_string(),
        })
    }

    fn volume(&self, device_id: &str) -> Result<IAudioEndpointVolume, String> {
        Self::activate_volume(self.active_device(device_id)?)
    }

    fn activate_volume(device: IMMDevice) -> Result<IAudioEndpointVolume, String> {
        unsafe {
            device
                .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                .map_err(|error| format!("无法读取音频端点控制: {error}"))
        }
    }

    fn active_device(&self, device_id: &str) -> Result<IMMDevice, String> {
        if device_id.is_empty() || device_id.contains('\0') {
            return Err("audio_endpoint:invalid_id".into());
        }
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let device = self
                .enumerator
                .as_ref()
                .ok_or_else(|| "audio_endpoint:interface_released".to_string())?
                .GetDevice(PCWSTR(wide.as_ptr()))
                .map_err(|error| format!("未找到音频端点: {error}"))?;
            let state = device
                .GetState()
                .map_err(|error| format!("无法核实音频端点状态: {error}"))?;
            if state != DEVICE_STATE_ACTIVE {
                return Err("audio_endpoint:not_active".into());
            }
            if !endpoint_id(device.clone()).is_some_and(|id| id.eq_ignore_ascii_case(device_id)) {
                return Err("audio_endpoint:target_changed".into());
            }
            Ok(device)
        }
    }

    fn endpoint_for_flow(&self, device_id: &str, flow: EDataFlow) -> Result<IMMDevice, String> {
        let device = self.active_device(device_id)?;
        let endpoint = device.cast::<IMMEndpoint>().map_err(|e| e.to_string())?;
        let actual = unsafe { endpoint.GetDataFlow() }.map_err(|e| e.to_string())?;
        if actual != flow {
            return Err("audio_endpoint:kind_mismatch".into());
        }
        Ok(device)
    }

    fn levels(&self, device_id: &str) -> EndpointLevels {
        let Ok(endpoint) = self.volume(device_id) else {
            return EndpointLevels::default();
        };
        let mut levels = EndpointLevels::from_readings(
            unsafe { endpoint.GetMasterVolumeLevelScalar() }.ok(),
            unsafe { endpoint.GetMute() }
                .ok()
                .map(|value| value.as_bool()),
        );
        levels.step = VolumeStep::read(&endpoint);
        levels
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
struct EndpointLevels {
    percent: Option<u8>,
    muted: Option<bool>,
    step: Option<VolumeStep>,
}

impl EndpointLevels {
    // A driver can expose only one control. Invalid scalars must not turn
    // into a real zero or full volume through a saturating cast.
    fn from_readings(scalar: Option<f32>, muted: Option<bool>) -> Self {
        Self {
            percent: scalar.and_then(volume_percent),
            muted,
            step: None,
        }
    }
}

fn volume_percent(scalar: f32) -> Option<u8> {
    if !(0.0..=1.0).contains(&scalar) {
        return None;
    }
    // Zero is also used as diagnostic evidence of silent output.
    Some(if scalar == 0.0 {
        0
    } else {
        ((scalar * 100.0).round() as u8).max(1)
    })
}

fn endpoint_id(device: IMMDevice) -> Option<String> {
    unsafe {
        let value = device.GetId().ok()?;
        if value.is_null() {
            return None;
        }
        let text = value.to_string().ok().filter(|id| !id.is_empty());
        CoTaskMemFree(Some(value.0.cast()));
        text
    }
}

fn property_text(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe { store.GetValue(key) }
        .ok()
        .map(|value| value.to_string().trim().to_string())
        .filter(|value| !value.is_empty())
}

// GetValue can succeed with VT_EMPTY. A coercion to zero would turn a
// missing driver property into evidence of a disabled feature.
fn unsigned_property(value: &PROPVARIANT) -> Option<u32> {
    match value.vt() {
        VT_UI1 | VT_UI2 | VT_UI4 | VT_UI8 | VT_UINT | VT_I1 | VT_I2 | VT_I4 | VT_I8 | VT_INT => {
            u32::try_from(value).ok()
        }
        _ => None,
    }
}

fn exclusive_value(value: &PROPVARIANT) -> Option<u32> {
    if value.vt() == VT_BOOL {
        bool::try_from(value).ok().map(u32::from)
    } else {
        unsigned_property(value)
    }
}

fn read_exclusive_value(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<u32> {
    unsafe { store.GetValue(key) }
        .ok()
        .as_ref()
        .and_then(exclusive_value)
}

fn property_bool(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<bool> {
    read_exclusive_value(store, key).and_then(property_flag)
}

fn property_flag(value: u32) -> Option<bool> {
    match value {
        0 => Some(false),
        1 | 2 => Some(true),
        _ => None,
    }
}

fn endpoint_mode(exclusive: Option<bool>, priority: Option<bool>) -> &'static str {
    match (exclusive, priority) {
        (Some(false), _) => "shared",
        (Some(true), Some(true)) => "exclusive_priority",
        (Some(true), Some(false)) => "exclusive",
        _ => "unknown",
    }
}

fn audio_category(kind: &str, form_factor: Option<u32>, name: &str) -> &'static str {
    use windows::Win32::Media::Audio as mm;
    // Prefer the driver's documented form factor over localized or
    // misleading display names. UnknownFormFactor is not a digital output.
    let capture = kind == "capture";
    match form_factor
        .and_then(|v| i32::try_from(v).ok())
        .map(mm::EndpointFormFactor)
    {
        Some(mm::LineLevel) => return "line",
        Some(mm::Headset | mm::Handset) => return if capture { "headset" } else { "headphones" },
        Some(mm::Speakers) if !capture => return "speakers",
        Some(mm::Microphone) if capture => return "microphone",
        Some(mm::Headphones) if !capture => return "headphones",
        Some(mm::UnknownDigitalPassthrough | mm::SPDIF | mm::DigitalAudioDisplayDevice) => {
            return if capture { "other" } else { "digital" }
        }
        _ => {}
    }
    let name = name.to_lowercase();
    let contains = |terms: &[&str]| terms.iter().any(|term| name.contains(term));
    let token = |term: &str| {
        name.split(|c: char| !c.is_alphanumeric())
            .any(|part| part == term)
    };
    if token("line") || contains(&["线路", "線路"]) {
        return "line";
    }
    if capture {
        if contains(&["headset", "耳麦", "耳麥"]) {
            return "headset";
        }
        if token("mic") || contains(&["microphone", "麦克风", "麥克風", "array"]) {
            return "microphone";
        }
    } else {
        if contains(&["speaker", "扬声器", "揚聲器", "喇叭"]) {
            return "speakers";
        }
        if contains(&["headphone", "headset", "耳机", "耳機"]) {
            return "headphones";
        }
        if token("dp")
            || contains(&[
                "hdmi", "spdif", "s/pdif", "digital", "数字", "display", "optical", "光纤",
            ])
        {
            return "digital";
        }
    }
    "other"
}

impl Drop for AudioEndpointAccess {
    fn drop(&mut self) {
        // Release COM interfaces before uninitializing the apartment that owns them.
        self.enumerator.take();
        if self.uninitialize_com {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStep {
    index: u32,
    count: u32,
}

impl VolumeStep {
    fn checked(index: u32, count: u32) -> Option<Self> {
        (count >= 2 && index < count).then_some(Self { index, count })
    }

    fn read(endpoint: &IAudioEndpointVolume) -> Option<Self> {
        let (mut index, mut count) = (0, 0);
        unsafe { endpoint.GetVolumeStepInfo(&mut index, &mut count) }.ok()?;
        Self::checked(index, count)
    }

    fn adjacent(self, increase: bool) -> Option<Self> {
        Self::checked(self.index, self.count)?;
        let index = if increase {
            self.index.checked_add(1)?
        } else {
            self.index.checked_sub(1)?
        };
        Self::checked(index, self.count)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct VolumeChange {
    percent: Option<u8>,
    step: Option<VolumeStep>,
    confirmed: bool,
}

// USB and Bluetooth controls can acknowledge a write before the new value
// settles. Retry only observations, never a write. Loss of the selected
// endpoint is fatal, while a missing sample breaks the confirmation pair.
fn verify_control<T: Copy + Eq>(
    read: impl FnMut() -> Result<Option<T>, String>,
    accepts: impl Fn(T) -> bool,
    failure: impl FnOnce(Option<T>) -> String,
    wait: impl FnMut(Duration),
) -> Result<T, String> {
    observe_control(read, accepts, |last, _| Err(failure(last)), wait)
}

fn observe_control<T: Copy + Eq>(
    mut read: impl FnMut() -> Result<Option<T>, String>,
    accepts: impl Fn(T) -> bool,
    finish: impl FnOnce(Option<T>, bool) -> Result<T, String>,
    mut wait: impl FnMut(Duration),
) -> Result<T, String> {
    let mut last = None;
    let mut stable = false;
    for delay in [0, 20, 40, 80, 120, 160, 200] {
        if delay != 0 {
            wait(Duration::from_millis(delay));
        }
        let actual = read()?;
        stable = actual.is_some() && last == actual;
        if let Some(value) = actual.filter(|value| stable && accepts(*value)) {
            return Ok(value);
        }
        last = actual;
    }
    finish(last, stable)
}

fn matches_volume(expected: u8, actual: u8) -> bool {
    (expected == 0) == (actual == 0) && actual.abs_diff(expected) <= 1
}

// A coarse control can settle at a different level. Return the observation
// without certifying the request or issuing another write to compensate.
fn observe_percent(
    expected: u8,
    read: impl FnMut() -> Result<Option<u8>, String>,
    wait: impl FnMut(Duration),
) -> Result<(u8, bool), String> {
    let actual = observe_control(
        read,
        |value| value == expected,
        |last, stable| {
            last.filter(|_| stable)
                .ok_or_else(|| "audio_volume:verification_unavailable".into())
        },
        wait,
    )?;
    Ok((actual, matches_volume(expected, actual)))
}

pub fn set_endpoint_volume(device_id: &str, expected: u8) -> Result<VolumeChange, String> {
    if expected > 100 {
        return Err("audio_volume:out_of_range".into());
    }
    let access = AudioEndpointAccess::new()?;
    let endpoint = access.volume(device_id)?;
    unsafe {
        endpoint
            .SetMasterVolumeLevelScalar(f32::from(expected) / 100.0, std::ptr::null())
            .map_err(|error| format!("设置端点音量失败: {error}"))?;
    }
    drop(endpoint);
    let mut step = None;
    let (percent, confirmed) = observe_percent(
        expected,
        || {
            let endpoint = access.volume(device_id)?;
            step = VolumeStep::read(&endpoint);
            Ok(unsafe { endpoint.GetMasterVolumeLevelScalar() }
                .ok()
                .and_then(volume_percent))
        },
        std::thread::sleep,
    )?;
    Ok(VolumeChange {
        percent: Some(percent),
        step,
        confirmed,
    })
}

type VolumeSample = (Option<VolumeStep>, Option<u8>);

fn sample_volume(endpoint: &IAudioEndpointVolume) -> VolumeSample {
    let percent = unsafe { endpoint.GetMasterVolumeLevelScalar() }
        .ok()
        .and_then(volume_percent);
    (VolumeStep::read(endpoint), percent)
}

fn change_one_step(
    displayed: VolumeStep,
    increase: bool,
    (before, initial_percent): VolumeSample,
    write: impl FnOnce() -> Result<(), String>,
    mut read: impl FnMut() -> Result<VolumeSample, String>,
    wait: impl FnMut(Duration),
) -> Result<VolumeChange, String> {
    let target = displayed.adjacent(increase).ok_or("audio_step:boundary")?;
    if before != Some(displayed) {
        return Err("audio_step:target_changed".into());
    }
    write()?;
    let (step, percent) =
        verify_control(
            || {
                let (step, percent) = read()?;
                if step.is_some_and(|s| s.count != displayed.count) {
                    return Err("audio_step:target_changed".into());
                }
                Ok(step.map(|s| (s, percent)))
            },
            |(step, percent)| {
                step == target
                    && initial_percent.zip(percent).is_none_or(|(a, b)| {
                        if increase {
                            b >= a
                        } else {
                            b <= a
                        }
                    })
            },
            |_| "audio_step:unconfirmed".into(),
            wait,
        )?;
    Ok(VolumeChange {
        percent,
        step: Some(step),
        confirmed: true,
    })
}

pub fn step_endpoint_volume(
    device_id: &str,
    kind: &str,
    displayed: VolumeStep,
    increase: bool,
) -> Result<VolumeChange, String> {
    let access = AudioEndpointAccess::new()?;
    let flow = defaults::flow_for(kind)?;
    let open = || AudioEndpointAccess::activate_volume(access.endpoint_for_flow(device_id, flow)?);
    // Bind the single write to the exact interface used for preflight.
    let endpoint = open()?;
    change_one_step(
        displayed,
        increase,
        sample_volume(&endpoint),
        || {
            unsafe {
                if increase {
                    endpoint.VolumeStepUp(std::ptr::null())
                } else {
                    endpoint.VolumeStepDown(std::ptr::null())
                }
            }
            .map_err(|error| format!("audio_step:write_failed:{error}"))
        },
        || Ok(sample_volume(&open()?)),
        std::thread::sleep,
    )
}

pub fn set_endpoint_mute(device_id: &str, muted: bool) -> Result<(), String> {
    let access = AudioEndpointAccess::new()?;
    let endpoint = access.volume(device_id)?;
    unsafe {
        endpoint
            .SetMute(muted, std::ptr::null())
            .map_err(|error| format!("设置端点静音失败: {error}"))?;
    }
    drop(endpoint);
    verify_control(
        || {
            let endpoint = access.volume(device_id)?;
            Ok(unsafe { endpoint.GetMute() }
                .ok()
                .map(|value| value.as_bool()))
        },
        |value| value == muted,
        |last| match last {
            Some(value) => format!("audio_mute:verify_failed:expected={muted};actual={value}"),
            None => "audio_mute:verification_unavailable".into(),
        },
        std::thread::sleep,
    )
    .map(|_| ())
}

pub fn set_device_mode(device_id: &str, kind: &str, mode: &str) -> Result<(), String> {
    if kind != "playback" {
        return Err("仅输出设备支持音频模式切换".into());
    }
    if !crate::utils::elevated::is_elevated() {
        return Err("audio_mode:admin_required".into());
    }
    let (exclusive, priority) = mode_property_values(mode)?;
    let access = AudioEndpointAccess::new()
        .map_err(|error| format!("audio_mode:interface_unavailable:{error}"))?;
    let device = access
        .endpoint_for_flow(device_id, eRender)
        .map_err(|error| format!("audio_mode:endpoint_not_found:{error}"))?;

    unsafe {
        let store = device
            .OpenPropertyStore(STGM_READWRITE)
            .map_err(audio_mode_store_error)?;
        let exclusive_value = PROPVARIANT::from(exclusive);
        let priority_value = PROPVARIANT::from(priority);

        store
            .SetValue(&PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE, &exclusive_value)
            .map_err(audio_mode_write_error)?;
        store
            .SetValue(&PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY, &priority_value)
            .map_err(audio_mode_write_error)?;
        store.Commit().map_err(audio_mode_write_error)?;
    }
    drop(device);

    // IPropertyStore::Commit ends the store's lifetime. Reopen a fresh
    // read-only view of the same active output, never the staged values.
    verify_control(
        || {
            let output = access
                .endpoint_for_flow(device_id, eRender)
                .map_err(|error| format!("audio_mode:endpoint_not_found:{error}"))?;
            let store =
                unsafe { output.OpenPropertyStore(STGM_READ) }.map_err(audio_mode_store_error)?;
            Ok(
                read_exclusive_value(&store, &PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE).zip(
                    read_exclusive_value(&store, &PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY),
                ),
            )
        },
        |value| value == (exclusive, priority),
        |last| format!("audio_mode:verify_failed:expected={exclusive},{priority};actual={last:?}"),
        std::thread::sleep,
    )
    .map(|_| ())
}

fn mode_property_values(mode: &str) -> Result<(u32, u32), String> {
    match mode {
        "shared" => Ok((0, 0)),
        "exclusive" => Ok((1, 0)),
        "exclusive_priority" => Ok((1, 1)),
        _ => Err(format!("不支持的音频模式: {mode}")),
    }
}

fn audio_mode_store_error(error: windows::core::Error) -> String {
    if error.code() == E_ACCESSDENIED || error.code() == STG_E_ACCESSDENIED {
        format!("audio_mode:access_denied:{error}")
    } else {
        format!("audio_mode:property_store_unavailable:{error}")
    }
}

fn audio_mode_write_error(error: windows::core::Error) -> String {
    if error.code() == E_ACCESSDENIED || error.code() == STG_E_ACCESSDENIED {
        format!("audio_mode:access_denied:{error}")
    } else {
        format!("audio_mode:write_failed:{error}")
    }
}

pub fn repair() -> (Vec<String>, Vec<String>) {
    // Keep Endpoint Builder running: stopping it would also disrupt dependent services.
    let (mut attempted, mut errors) = crate::repair::restart_services(&["AudioEndpointBuilder"]);
    if !errors.is_empty() {
        services::invalidate_diagnostic_cache();
        return (Vec::new(), errors);
    }
    match crate::repair::restart_audio_service() {
        Ok(()) => attempted.push("Audiosrv".into()),
        Err(error) => errors.push(error),
    }
    services::invalidate_diagnostic_cache();
    let completed = match services::diagnose_group_native(AUDIO) {
        Ok(report) => attempted
            .into_iter()
            .filter(|name| {
                if service_recovery_verified(&report, name) {
                    true
                } else {
                    errors.push(format!("{name}: 操作后未确认服务恢复运行"));
                    false
                }
            })
            .collect(),
        Err(error) => {
            errors.push(format!("音频服务恢复验证失败: {error}"));
            Vec::new()
        }
    };
    (completed, errors)
}

fn service_recovery_verified(report: &ServicesReport, name: &str) -> bool {
    report
        .services
        .iter()
        .any(|service| service.name == name && service.state.as_deref() == Some("Running"))
        && !report.issues.iter().any(|issue| issue.service_name == name)
}

fn sort_devices(mut devices: Vec<AudioDevice>) -> Vec<AudioDevice> {
    // Endpoint IDs, not display names, identify audio devices. Two physical headsets or
    // monitors may legitimately share the same friendly name; collapsing them would hide
    // real selectable endpoints from a diagnostics tool.
    devices.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| category_order(&a.category).cmp(&category_order(&b.category)))
            .then_with(|| b.is_default.cmp(&a.is_default))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    devices
}

fn category_order(category: &str) -> u8 {
    match category {
        "speakers" => 0,
        "headphones" => 1,
        "digital" => 2,
        "microphone" => 0,
        "headset" => 1,
        "other" => 9,
        _ => 8,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unreadable_exclusive_settings_are_not_positive_evidence() {
        assert_eq!(super::endpoint_mode(None, Some(true)), "unknown");
        assert_eq!(super::endpoint_mode(Some(true), None), "unknown");
        assert_eq!(super::endpoint_mode(Some(false), None), "shared");
    }

    use super::{
        audio_category, diagnose_with, exclusive_value, matches_volume, mode_property_values,
        property_flag, service_recovery_verified, sort_devices, unsigned_property, verify_control,
        volume_percent, AudioDevice, EndpointInventory, EndpointLevels,
        AUDIO_ENDPOINT_PROPERTY_SET, PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE,
        PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY, PROPVARIANT,
    };
    use crate::events::{ServiceEntry, ServiceIssue};
    use crate::services::ServicesReport;

    #[test]
    fn driver_properties_preserve_missing_values_and_native_boolean_encodings() {
        let exclusive_flag = |value: &PROPVARIANT| exclusive_value(value).and_then(property_flag);
        let absent = PROPVARIANT::default();
        assert_eq!(unsigned_property(&absent), None);
        assert_eq!(exclusive_flag(&absent), None);
        assert_eq!(exclusive_flag(&PROPVARIANT::from("0")), None);
        assert_eq!(exclusive_flag(&PROPVARIANT::from(3u32)), None);
        assert_eq!(exclusive_flag(&PROPVARIANT::from(-1i32)), None);
        for value in [false, true] {
            let boolean = PROPVARIANT::from(value);
            assert_eq!(unsigned_property(&boolean), None);
            assert_eq!(exclusive_flag(&boolean), Some(value));
            assert_eq!(
                exclusive_flag(&PROPVARIANT::from(u32::from(value))),
                Some(value)
            );
        }
        assert_eq!(exclusive_flag(&PROPVARIANT::from(2u32)), Some(true));
    }

    #[test]
    fn quiet_levels_are_not_zero_or_evidence_of_a_successful_zero_write() {
        for level in [f32::EPSILON, 0.001, 0.00499, 0.01] {
            let actual = volume_percent(level).unwrap();
            assert_eq!(actual, 1);
            assert!(!matches_volume(0, actual));
        }
        assert!(!matches_volume(1, 0));
        assert!(matches_volume(0, 0));
        assert!(matches_volume(42, 43));
        assert!(!matches_volume(42, 44));
    }

    #[test]
    fn coarse_percent_is_observed_without_inventing_a_taper_curve() {
        for (requested, actual, confirmed) in [
            (0, 1, false),
            (1, 0, false),
            (8, 14, false),
            (42, 38, false),
            (45, 46, true),
            (57, 57, true),
            (100, 94, false),
        ] {
            let mut elapsed = 0;
            let result = super::observe_percent(
                requested,
                || Ok(Some(actual)),
                |d| elapsed += d.as_millis(),
            );
            assert_eq!(result.unwrap(), (actual, confirmed));
            assert_eq!(elapsed, if requested == actual { 20 } else { 620 });
        }
        let mut samples = [
            Some(41),
            Some(41),
            None,
            Some(44),
            Some(43),
            Some(42),
            Some(42),
        ]
        .into_iter();
        assert_eq!(
            super::observe_percent(42, || Ok(samples.next().unwrap()), |_| {}).unwrap(),
            (42, true)
        );
        for last in [None, Some(41), Some(42)] {
            let mut samples = [None, Some(37), Some(37), None, None, Some(36), last].into_iter();
            assert!(super::observe_percent(42, || Ok(samples.next().unwrap()), |_| {}).is_err());
        }
    }

    #[test]
    fn stepping_uses_the_device_index_for_non_linear_and_sub_percent_controls() {
        use super::{change_one_step, VolumeStep};
        for (count, index, old, new) in [
            (2, 0, Some(0), Some(100)),
            (16, 4, Some(8), Some(17)),
            (33, 30, Some(91), Some(98)),
            (101, 48, Some(48), Some(49)),
            (256, 231, Some(91), Some(91)),
            (65536, 7, None, None),
            (u32::MAX, u32::MAX - 2, Some(100), Some(100)),
        ] {
            for up in [true, false] {
                let (start, end, from, to) = if up {
                    (index, index + 1, old, new)
                } else {
                    (index + 1, index, new, old)
                };
                let before = VolumeStep {
                    index: start,
                    count,
                };
                let after = VolumeStep { index: end, count };
                let mut reads = [
                    (Some(before), from),
                    (None, None),
                    (Some(after), to),
                    (Some(after), to),
                ]
                .into_iter();
                let mut writes = 0;
                let actual = change_one_step(
                    before,
                    up,
                    (Some(before), from),
                    || {
                        writes += 1;
                        Ok(())
                    },
                    || Ok(reads.next().unwrap()),
                    |_| {},
                )
                .unwrap();
                assert_eq!(writes, 1);
                assert_eq!(
                    (actual.step, actual.percent, actual.confirmed),
                    (Some(after), to, true)
                );
            }
        }
    }

    #[test]
    fn invalid_or_stale_step_controls_never_write() {
        use super::{change_one_step, VolumeStep};
        for (index, count, up) in [
            (0, 0, true),
            (0, 1, true),
            (0, 16, false),
            (15, 16, true),
            (16, 16, false),
            (u32::MAX, u32::MAX, true),
        ] {
            let displayed = VolumeStep { index, count };
            assert!(change_one_step(
                displayed,
                up,
                (Some(displayed), None),
                || panic!(),
                || panic!(),
                |_| panic!()
            )
            .is_err());
        }
        for live in [None, VolumeStep::checked(3, 16), VolumeStep::checked(4, 33)] {
            let old = VolumeStep {
                index: 4,
                count: 16,
            };
            assert!(change_one_step(
                old,
                true,
                (live, None),
                || panic!(),
                || panic!(),
                |_| panic!()
            )
            .is_err());
        }
    }

    #[test]
    fn rejected_driver_write_or_contradictory_step_readback_is_never_retried() {
        use super::{change_one_step, VolumeStep};
        let old = VolumeStep {
            index: 4,
            count: 16,
        };
        let preflight = (Some(old), Some(25));
        assert!(change_one_step(
            old,
            true,
            preflight,
            || Err("denied".into()),
            || panic!(),
            |_| panic!()
        )
        .is_err());
        for reading in [
            Ok(preflight),
            Ok((None, None)),
            Err("unplugged".into()),
            Ok((VolumeStep::checked(5, 16), Some(24))),
            Ok((VolumeStep::checked(5, 32), Some(32))),
            Ok((VolumeStep::checked(6, 16), Some(38))),
        ] {
            let mut writes = 0;
            let result = change_one_step(
                old,
                true,
                preflight,
                || {
                    writes += 1;
                    Ok(())
                },
                || reading.clone(),
                |_| {},
            );
            assert!(result.is_err());
            assert_eq!(writes, 1);
        }
    }

    #[test]
    fn delayed_usb_levels_require_two_stable_readings_of_the_same_step() {
        for settled in [41, 42, 43] {
            let mut samples = [
                None,
                Some(12),
                Some(43),
                None,
                Some(41),
                Some(settled),
                Some(settled),
            ]
            .into_iter();
            let mut elapsed = std::time::Duration::ZERO;
            let value = verify_control(
                || Ok(samples.next().unwrap()),
                |actual| matches_volume(42, actual),
                |_| panic!("missing confirmation"),
                |delay| elapsed += delay,
            );
            assert_eq!(value, Ok(settled));
            assert!(elapsed.as_millis() <= 620);
        }
    }

    #[test]
    fn stale_or_partial_mode_and_unplugged_mute_cannot_confirm() {
        let mut samples = [
            Some((1, 1)),
            None,
            Some((1, 0)),
            Some((1, 1)),
            Some((2, 1)),
            Some((2, 1)),
            Some((1, 1)),
        ]
        .into_iter();
        let mode = verify_control(
            || Ok(samples.next().unwrap()),
            |actual| actual == (1, 1),
            |_| "unverified".to_owned(),
            |_| {},
        );
        assert_eq!(mode, Err("unverified".to_owned()));
        let mut mute = [Ok(Some(true)), Err("disconnected".to_owned())].into_iter();
        let result = verify_control(
            || mute.next().unwrap(),
            |value| value,
            |_| panic!("endpoint removal must stop verification"),
            |_| {},
        );
        assert_eq!(result.unwrap_err(), "disconnected");
    }

    #[test]
    fn audio_service_recovery_requires_current_running_evidence_without_issues() {
        let mut report = ServicesReport::default();
        assert!(!service_recovery_verified(&report, "Audiosrv"));
        report.services.push(ServiceEntry {
            name: "Audiosrv".into(),
            label_id: "audio".into(),
            state: Some("Stopped".into()),
            start_mode: Some("Auto".into()),
            expected_stopped: false,
        });
        assert!(!service_recovery_verified(&report, "Audiosrv"));
        report.services[0].state = Some("Running".into());
        assert!(service_recovery_verified(&report, "Audiosrv"));
        report.issues.push(ServiceIssue {
            id: "disabled".into(),
            service_name: "Audiosrv".into(),
            label_id: "audio".into(),
            state: Some("Running".into()),
        });
        assert!(!service_recovery_verified(&report, "Audiosrv"));
    }

    #[test]
    fn exclusive_modes_map_to_windows_endpoint_values() {
        assert_eq!(mode_property_values("shared").unwrap(), (0, 0));
        assert_eq!(mode_property_values("exclusive").unwrap(), (1, 0));
        assert_eq!(mode_property_values("exclusive_priority").unwrap(), (1, 1));
        assert!(mode_property_values("invalid").is_err());
    }

    #[test]
    fn exclusive_mode_uses_correct_endpoint_property_keys() {
        assert_eq!(
            PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE.fmtid,
            AUDIO_ENDPOINT_PROPERTY_SET
        );
        assert_eq!(PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE.pid, 3);
        assert_eq!(
            PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY.fmtid,
            AUDIO_ENDPOINT_PROPERTY_SET
        );
        assert_eq!(PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY.pid, 4);
    }

    fn headset(id: &str) -> AudioDevice {
        AudioDevice {
            id: id.into(),
            name: "USB Headset".into(),
            kind: "playback".into(),
            category: "headphones".into(),
            is_default: false,
            multimedia_default: false,
            registry_only: false,
            mapper_hint: false,
            mode: "shared".into(),
            volume_percent: None,
            volume_step: None,
            is_muted: None,
        }
    }

    #[test]
    fn scan_end_role_changes_only_clear_the_affected_flow_and_role() {
        for live in [
            Ok(None),
            Ok(Some("new".to_string())),
            Err("driver reset".to_string()),
        ] {
            let mut devices = [headset("old"), headset("new"), headset("mic")];
            devices[2].kind = "capture".into();
            devices[2].is_default = true;
            devices[0].is_default = true;
            devices[0].multimedia_default = true;
            assert!(!super::confirm_role(&mut devices, "playback", false, &live));
            assert!(!devices[0].is_default && !devices[1].is_default);
            assert!(devices[2].is_default);
            assert!(super::confirm_role(
                &mut devices,
                "playback",
                true,
                &Ok(Some("OLD".into()))
            ));
            assert!(devices[0].multimedia_default);
            assert!(!super::confirm_role(
                &mut devices,
                "capture",
                true,
                &Ok(Some("missing".into()))
            ));
            assert!(super::confirm_role(
                &mut devices,
                "capture",
                true,
                &Ok(None)
            ));
        }
    }

    #[test]
    fn same_name_endpoints_remain_distinct() {
        let devices = sort_devices(vec![headset("endpoint-b"), headset("endpoint-a")]);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "endpoint-a");
        assert_eq!(devices[1].id, "endpoint-b");
    }

    #[test]
    fn endpoint_controls_are_independent_and_invalid_values_stay_unknown() {
        for scalar in [
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(1.01),
            Some(-0.01),
        ] {
            let levels = EndpointLevels::from_readings(scalar, Some(true));
            assert_eq!(
                levels,
                EndpointLevels {
                    percent: None,
                    step: None,
                    muted: Some(true)
                }
            );
        }
        for (value, percent) in [(0.0, 0), (0.416, 42), (1.0, 100)] {
            let levels = EndpointLevels::from_readings(Some(value), None);
            assert_eq!(
                levels,
                EndpointLevels {
                    percent: Some(percent),
                    step: None,
                    muted: None
                }
            );
        }
    }

    #[test]
    fn service_failure_keeps_independent_endpoint_and_role_evidence() {
        let report = diagnose_with(
            || Err("service provider offline".into()),
            || {
                Ok(EndpointInventory {
                    devices: vec![AudioDevice {
                        id: "usb".into(),
                        name: "USB Audio".into(),
                        kind: "capture".into(),
                        category: "other".into(),
                        mode: "unknown".into(),
                        is_default: true,
                        multimedia_default: false,
                        registry_only: false,
                        mapper_hint: false,
                        volume_percent: None,
                        volume_step: None,
                        is_muted: Some(false),
                    }],
                    role_errors: vec!["denied".into()],
                    ..Default::default()
                })
            },
        )
        .unwrap();
        assert_eq!(
            report.service_error.as_deref(),
            Some("service provider offline")
        );
        assert_eq!(report.role_errors, ["denied"]);
        assert_eq!(report.capture.len(), 1);
        assert!(report.capture[0].is_default);
        assert_eq!(report.capture[0].is_muted, Some(false));
        assert!(report.playback.is_empty());
    }

    #[test]
    fn native_endpoint_categories_preserve_device_meaning() {
        assert_eq!(audio_category("playback", Some(1), "Generic"), "speakers");
        assert_eq!(audio_category("playback", Some(5), "Generic"), "headphones");
        assert_eq!(audio_category("playback", Some(8), "Generic"), "digital");
        assert_eq!(audio_category("capture", Some(6), "Generic"), "headset");
        assert_eq!(audio_category("capture", None, "Line In"), "line");
        assert_eq!(audio_category("capture", None, "USB Array"), "microphone");
        for factor in [7, 8, 9] {
            assert_eq!(
                audio_category("playback", Some(factor), "Dock Speakers"),
                "digital"
            );
        }
        for factor in [10, 13, 14, u32::MAX] {
            assert_eq!(audio_category("playback", Some(factor), "A2DP"), "other");
        }
        assert_eq!(audio_category("capture", Some(2), "Mikrofon"), "line");
        assert_eq!(audio_category("capture", Some(4), "Headset"), "microphone");
        assert_eq!(audio_category("capture", None, "Virtual Cable"), "other");
        assert_eq!(audio_category("playback", None, "DP (monitor)"), "digital");
        assert_eq!(audio_category("playback", None, "Online Audio"), "other");
        assert_eq!(
            audio_category("playback", Some(3), "HDMI Speaker"),
            "headphones"
        );
    }
}
