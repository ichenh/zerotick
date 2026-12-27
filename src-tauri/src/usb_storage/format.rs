//! Invoke Storage Management on a single volume instance. Never retry Format:
//! losing a WMI reply does not imply that Windows did not start the operation.

use super::{disk_instance_id, storage_device_number, volume_matches};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;
use windows::Win32::Globalization::{MultiByteToWideChar, WideCharToMultiByte, CP_OEMCP};
use wmi::{IWbemClassWrapper, WMIConnection};

const CHANGED: &str = "usb_format:volume_not_found:target_changed";
const PROTECTED: &str = "usb_format:system_volume_forbidden";
const NOT_USB: &str = "usb_format:not_usb_storage";
const UNKNOWN: &str = "usb_format:outcome_unknown";
const REPLACED: &str = "usb_format:verification_failed:target_changed";
const USB_BUS: u16 = 7;
const FORMAT_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const VERIFY_ATTEMPTS: usize = 20;

type VolumeState = (String, String, u32);

static ACTIVE: AtomicBool = AtomicBool::new(false);

// A lost reply can leave a provider job running. Ordinary scans never
// release the interlock, even when the old file system remains readable.
#[derive(Clone)]
struct Pending {
    id: String,
    disk: String,
    instance: String,
    prior_serial: u32,
    filesystem: String,
    label: String,
}

static UNCONFIRMED: std::sync::Mutex<Vec<Pending>> = std::sync::Mutex::new(Vec::new());

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StorageJob {
    job_state: Option<u16>,
}

// JobState 7..10 are terminal, including failures. Earlier failed jobs do
// not signal a current conflict, but unknown and pending states must block.
fn jobs_idle(jobs: &[StorageJob]) -> bool {
    jobs.iter().all(|job| matches!(job.job_state, Some(7..=10)))
}

fn associated_jobs(
    storage: &WMIConnection,
    instance: &str,
) -> Result<Vec<StorageJob>, wmi::WMIError> {
    storage.raw_query(format!(
        "ASSOCIATORS OF {{{instance}}} WHERE AssocClass=MSFT_StorageJobToAffectedStorageObject ResultClass=MSFT_StorageJob"
    ))
}

impl Pending {
    fn matches_state(&self, (fs, label, serial): &VolumeState) -> bool {
        self.prior_serial != *serial
            && fs.eq_ignore_ascii_case(&self.filesystem)
            && label_matches(&self.filesystem, label, &self.label)
    }

    fn settled(&self, jobs: &[StorageJob], state: Option<VolumeState>) -> bool {
        // Even a completed job may belong to an unrelated operation.
        jobs_idle(jobs) && state.as_ref().is_some_and(|s| self.matches_state(s))
    }

    // A remount can temporarily hide a device. A different GUID or physical
    // disk, even briefly, invalidates the verification attempt immediately.
    fn check_identity(
        &self,
        id: Option<String>,
        disk: impl FnOnce() -> Option<String>,
    ) -> Result<bool, String> {
        let Some(id) = id else { return Ok(false) };
        if !id.eq_ignore_ascii_case(&self.id) {
            return Err(REPLACED.into());
        }
        let Some(disk) = disk() else { return Ok(false) };
        if !disk.eq_ignore_ascii_case(&self.disk) {
            return Err(REPLACED.into());
        }
        Ok(true)
    }

    fn same_target(&self, letter: &str) -> Result<bool, String> {
        self.check_identity(super::volume_identity(letter), || {
            storage_device_number(&format!(r"\\.\{letter}:")).and_then(disk_instance_id)
        })
    }

    fn verify(
        &self,
        mut same_target: impl FnMut() -> Result<bool, String>,
        mut read_state: impl FnMut() -> Option<VolumeState>,
        mut wait: impl FnMut(),
    ) -> Result<(), String> {
        let mut failure = "unreadable";
        let mut previous_serial = None;
        for attempt in 0..VERIFY_ATTEMPTS {
            let mut fresh_serial = None;
            if same_target()? {
                let state = read_state();
                if let (true, Some(state)) = (same_target()?, state) {
                    if self.matches_state(&state) {
                        // A driver can expose the new filesystem briefly while
                        // remounting. Require the same new serial twice.
                        if previous_serial == Some(state.2) {
                            return Ok(());
                        }
                        fresh_serial = Some(state.2);
                        failure = "unstable";
                    } else {
                        failure = "mismatch";
                    }
                }
            }
            previous_serial = fresh_serial;
            if attempt + 1 < VERIFY_ATTEMPTS {
                wait();
            }
        }
        Err(format!("usb_format:verification_failed:{failure}"))
    }
}

// A temporarily dismounted partition may be absent from a disk's letter list.
pub(super) fn ensure_disk_idle(disk: &str) -> Result<(), String> {
    let pending = UNCONFIRMED.lock().map_err(|_| UNKNOWN)?;
    if pending.iter().any(|p| p.disk.eq_ignore_ascii_case(disk)) {
        return Err(UNKNOWN.into());
    }
    Ok(())
}

pub(super) fn ensure_confirmed(letter: &str, id: &str) -> Result<(), String> {
    let pending = UNCONFIRMED
        .lock()
        .map_err(|_| UNKNOWN)?
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(id))
        .cloned();
    let Some(pending) = pending else {
        return Ok(());
    };
    if !pending.same_target(letter)? {
        return Err(UNKNOWN.into());
    }
    let instance = pending.instance.clone();
    let jobs = crate::utils::wmi_runner::run(move |_| {
        let storage = WMIConnection::with_namespace_path(r"ROOT\Microsoft\Windows\Storage")?;
        associated_jobs(&storage, &instance)
    })
    .map_err(|error| format!("{UNKNOWN}:{error}"))?;
    if !pending.settled(&jobs, super::read_volume_format_state(letter).ok())
        || !pending.same_target(letter)?
    {
        return Err(UNKNOWN.into());
    }
    release_pending(id)
}

fn release_pending(id: &str) -> Result<(), String> {
    UNCONFIRMED
        .lock()
        .map_err(|_| UNKNOWN)?
        .retain(|p| !p.id.eq_ignore_ascii_case(id));
    Ok(())
}

fn label_matches(filesystem: &str, actual: &str, expected: &str) -> bool {
    if actual == expected {
        return true;
    }
    if filesystem != "FAT32" || actual.is_empty() || expected.is_empty() {
        return false;
    }
    use windows::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
    let a: Vec<_> = actual.encode_utf16().collect();
    let b: Vec<_> = expected.encode_utf16().collect();
    unsafe { CompareStringOrdinal(&a, &b, true) == CSTR_EQUAL }
}

pub(super) fn in_progress() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

// The worker keeps its own guard even if the caller times out and releases
// USB_OPERATION. Other destructive actions must wait for ExecMethod to return.
struct ActiveFormat;

impl Drop for ActiveFormat {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

enum Event {
    Dispatch,
    Finished(Result<(), String>),
}

pub(super) fn run(
    letter: &str,
    filesystem: &str,
    label: &str,
    full: bool,
    expected_volume_id: &str,
    snapshot: super::FormatSnapshot,
) -> Result<(), String> {
    if !valid_label(filesystem, label) {
        return Err("invalid_volume_label".into());
    }
    if ACTIVE.swap(true, Ordering::AcqRel) {
        return Err("usb:busy".into());
    }
    let guard = ActiveFormat;
    let letter = letter.to_owned();
    let filesystem = filesystem.to_owned();
    let label = label.to_owned();
    let expected = expected_volume_id.to_owned();
    let timeout = Duration::from_secs(crate::settings::get().system_query_timeout_secs);
    // Zero capacity is essential. Once the caller leaves during preflight,
    // the worker cannot hand off Dispatch and therefore cannot start Format.
    let (send, receive) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("usb-format".into())
        .spawn(move || {
            let result = execute(
                &letter,
                &filesystem,
                &label,
                full,
                &expected,
                &snapshot,
                &send,
            );
            if matches!(&result, Err(error) if error.starts_with(UNKNOWN)) {
                super::invalidate_diagnostic_cache();
            }
            drop(guard);
            if send.send(Event::Finished(result)).is_err() {
                super::invalidate_diagnostic_cache();
            }
        })
        .map_err(preflight)?;
    wait_for_result(receive, timeout, FORMAT_TIMEOUT)
}

fn wait_for_result(
    receive: mpsc::Receiver<Event>,
    timeout: Duration,
    format_timeout: Duration,
) -> Result<(), String> {
    match receive.recv_timeout(timeout).map_err(preflight)? {
        Event::Finished(result) => result,
        Event::Dispatch => match receive.recv_timeout(format_timeout) {
            Ok(Event::Finished(result)) => result,
            _ => Err(UNKNOWN.into()),
        },
    }
}

fn valid_label(filesystem: &str, label: &str) -> bool {
    let units = label.encode_utf16().count();
    if units > 32 || label.contains(['\0', '\n', '\r']) {
        return false;
    }
    if filesystem == "NTFS" {
        return true;
    }
    if units > 11 || label.chars().any(|c| c < ' ' || r#""*/:<>?\|"#.contains(c)) {
        return false;
    }
    match filesystem {
        "exFAT" => true,
        "FAT32" => !label.chars().any(|c| "+,.;=[]".contains(c)) && fits_oem_label(label),
        _ => false,
    }
}

// FAT32 has eleven on-disk OEM bytes. Reject substitution or truncation
// before formatting, including on double-byte code pages.
fn fits_oem_label(label: &str) -> bool {
    if label.is_empty() {
        return true;
    }
    let input: Vec<_> = label.encode_utf16().collect();
    let mut bytes = [0u8; 11];
    let mut decoded = [0u16; 11];
    let length = unsafe { WideCharToMultiByte(CP_OEMCP, 0, &input, Some(&mut bytes), None, None) };
    if length <= 0 {
        return false;
    }
    let units = unsafe {
        MultiByteToWideChar(
            CP_OEMCP,
            Default::default(),
            &bytes[..length as usize],
            Some(&mut decoded),
        )
    };
    units > 0 && decoded[..units as usize] == input[..]
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Disk {
    number: u32,
    bus_type: Option<u16>,
    is_system: Option<bool>,
    is_boot: Option<bool>,
    is_read_only: Option<bool>,
    is_offline: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LegacyDisk {
    index: u32,
    #[serde(rename = "PNPDeviceID")]
    pnp_id: String,
    interface_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Partition {
    #[serde(rename = "__RELPATH")]
    instance: String,
    disk_number: u32,
    drive_letter: Option<String>,
    is_system: Option<bool>,
    is_boot: Option<bool>,
    is_read_only: Option<bool>,
    is_offline: Option<bool>,
    is_hidden: Option<bool>,
    is_shadow_copy: Option<bool>,
    gpt_type: Option<String>,
    mbr_type: Option<u16>,
}

impl Partition {
    // IsBoot and IsSystem refer to this running Windows installation. An
    // attached recovery disk can have its own EFI and recovery partitions.
    fn check_data_partition(&self) -> Result<(), String> {
        use windows::Win32::System::Ioctl::{
            PARTITION_FAT32, PARTITION_FAT32_XINT13, PARTITION_FAT_12, PARTITION_FAT_16,
            PARTITION_HUGE, PARTITION_IFS, PARTITION_XINT13,
        };
        const BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
        if self.is_hidden == Some(true) || self.is_shadow_copy == Some(true) {
            return Err(preflight("hidden_or_shadow_copy"));
        }
        // Missing optional flags are common on older providers. A data
        // partition with a manually assigned letter is still supported.
        let gpt = self
            .gpt_type
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let mbr = self.mbr_type.filter(|&kind| kind != 0);
        match (gpt, mbr) {
            (Some(_), Some(_)) => Err(preflight("conflicting_partition_types")),
            (Some(guid), None) => {
                let guid = guid
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                    .unwrap_or(guid);
                if guid.eq_ignore_ascii_case(BASIC_DATA) {
                    Ok(())
                } else {
                    Err(preflight("not_basic_data_partition"))
                }
            }
            (None, Some(kind))
                if !matches!(
                    u32::from(kind),
                    PARTITION_FAT_12
                        | PARTITION_FAT_16
                        | PARTITION_HUGE
                        | PARTITION_IFS
                        | PARTITION_FAT32
                        | PARTITION_FAT32_XINT13
                        | PARTITION_XINT13
                ) =>
            {
                Err(preflight("not_data_mbr_partition"))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Volume {
    #[serde(rename = "__RELPATH")]
    instance: String,
    drive_letter: Option<String>,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reply {
    return_value: u32,
    extended_status: Option<String>,
}

fn preflight(error: impl std::fmt::Display) -> String {
    format!("usb_format:preflight_failed:{error}")
}

fn single<T>(rows: Vec<T>) -> Result<T, String> {
    let [value] = <[T; 1]>::try_from(rows).map_err(|_| CHANGED)?;
    Ok(value)
}

// Only accept a local, keyed instance returned by the Storage provider.
fn local_instance(path: &str, class: &str) -> bool {
    path.split_once('.').is_some_and(|(name, key)| {
        name.eq_ignore_ascii_case(class) && key.contains('=') && !path.contains('\0')
    })
}

fn check_partition(disk: &Disk, partition: &Partition, number: u32) -> Result<(), String> {
    if disk.number != number
        || partition.disk_number != number
        || !local_instance(&partition.instance, "MSFT_Partition")
    {
        return Err(CHANGED.into());
    }
    if disk.is_system != Some(false)
        || disk.is_boot != Some(false)
        || partition.is_system != Some(false)
        || partition.is_boot != Some(false)
    {
        return Err(PROTECTED.into());
    }
    if disk.is_read_only == Some(true) || partition.is_read_only == Some(true) {
        return Err(preflight("read_only"));
    }
    if disk.is_offline == Some(true) || partition.is_offline == Some(true) {
        return Err(preflight("offline"));
    }
    if disk.is_read_only.is_none()
        || partition.is_read_only.is_none()
        || disk.is_offline.is_none()
        || partition.is_offline.is_none()
    {
        return Err(preflight("access_state_unknown"));
    }
    partition.check_data_partition()
}

fn confirm_usb(disk: &Disk, pnp_id: &str) -> Result<(), String> {
    if !super::pnp::compatible_usb_bus(disk.bus_type) {
        return Err(NOT_USB.into());
    }
    if disk.bus_type == Some(USB_BUS) || pnp_id.to_ascii_uppercase().starts_with("USBSTOR\\") {
        return Ok(());
    }
    let cim = WMIConnection::new().map_err(preflight)?;
    let legacy: LegacyDisk = single(
        cim.raw_query(format!(
            "SELECT Index, PNPDeviceID, InterfaceType FROM Win32_DiskDrive WHERE Index={}",
            disk.number
        ))
        .map_err(preflight)?,
    )?;
    confirm_legacy_usb(disk.number, pnp_id, &legacy, || {
        super::pnp::verified_uasp_disk(pnp_id, disk.bus_type)
    })
}

fn confirm_legacy_usb(
    number: u32,
    pnp_id: &str,
    legacy: &LegacyDisk,
    verified_uasp: impl FnOnce() -> bool,
) -> Result<(), String> {
    if legacy.index != number || !legacy.pnp_id.eq_ignore_ascii_case(pnp_id) {
        return Err(CHANGED.into());
    }
    let interface = legacy.interface_type.as_deref();
    if interface.is_some_and(|bus| bus.eq_ignore_ascii_case("USB"))
        || (super::pnp::scsi_compatible(interface) && verified_uasp())
    {
        return Ok(());
    }
    Err(NOT_USB.into())
}

fn volume_instance(
    storage: &WMIConnection,
    letter: &str,
    number: u32,
    pnp_id: &str,
    expected: &str,
) -> Result<String, String> {
    let disk: Disk = single(
        storage
            .raw_query(format!(
                "SELECT Number, BusType, IsSystem, IsBoot, IsReadOnly, IsOffline \
                 FROM MSFT_Disk WHERE Number={number}"
            ))
            .map_err(preflight)?,
    )?;
    let mut partitions: Vec<Partition> = storage
        .raw_query(format!(
            "SELECT * FROM MSFT_Partition WHERE DiskNumber={number}"
        ))
        .map_err(preflight)?;
    partitions.retain(|p| {
        p.drive_letter
            .as_ref()
            .is_some_and(|s| s.eq_ignore_ascii_case(letter))
    });
    let partition = single(partitions)?;
    check_partition(&disk, &partition, number)?;
    confirm_usb(&disk, pnp_id)?;

    associated_volume(storage, &partition, letter, expected)
}

fn associated_volume(
    storage: &WMIConnection,
    partition: &Partition,
    letter: &str,
    expected: &str,
) -> Result<String, String> {
    // Resolve only the volume associated with this exact partition.
    // The user's letter and GUID never become WQL or an ExecMethod object path.
    let volume: Volume = single(
        storage
            .raw_query(format!(
                "ASSOCIATORS OF {{{}}} WHERE AssocClass=MSFT_PartitionToVolume ResultClass=MSFT_Volume",
                partition.instance
            ))
            .map_err(preflight)?,
    )?;
    checked_instance(volume, letter, expected)
}

fn checked_instance(volume: Volume, letter: &str, expected: &str) -> Result<String, String> {
    if !local_instance(&volume.instance, "MSFT_Volume")
        || !volume
            .drive_letter
            .is_some_and(|s| s.eq_ignore_ascii_case(letter))
        || !volume.path.eq_ignore_ascii_case(expected)
    {
        return Err(CHANGED.into());
    }
    Ok(volume.instance)
}

fn parameters(
    storage: &WMIConnection,
    filesystem: &str,
    label: &str,
    full: bool,
) -> Result<IWbemClassWrapper, String> {
    let input = storage
        .get_object("MSFT_Volume")
        .and_then(|class| class.get_method("Format"))
        .map_err(preflight)?
        .ok_or_else(|| preflight("missing_format_method"))?
        .spawn_instance()
        .map_err(preflight)?;
    let provider_name = if filesystem == "exFAT" {
        "ExFAT"
    } else {
        filesystem
    };
    input
        .put_property("FileSystem", provider_name)
        .map_err(preflight)?;
    input
        .put_property("FileSystemLabel", label)
        .map_err(preflight)?;
    input.put_property("Full", full).map_err(preflight)?;
    input.put_property("Force", false).map_err(preflight)?;
    Ok(input)
}

fn required_serial(state: Result<VolumeState, String>) -> Result<u32, String> {
    match state {
        Ok((filesystem, _, serial)) if !filesystem.trim().is_empty() => Ok(serial),
        Ok(_) => Err("usb_format:volume_not_found:unreadable".into()),
        Err(error) => Err(format!("usb_format:volume_not_found:unreadable:{error}")),
    }
}

fn execute(
    letter: &str,
    filesystem: &str,
    label: &str,
    full: bool,
    expected: &str,
    snapshot: &super::FormatSnapshot,
    send: &SyncSender<Event>,
) -> Result<(), String> {
    let system = std::env::var("SystemDrive").map_err(|_| PROTECTED)?;
    if !matches!(system.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic())
        || system.eq_ignore_ascii_case(&format!("{letter}:"))
    {
        return Err(PROTECTED.into());
    }
    if !volume_matches(letter, expected) {
        return Err(CHANGED.into());
    }
    let device = format!(r"\\.\{letter}:");
    let number = storage_device_number(&device).ok_or(CHANGED)?;
    let pnp_id = disk_instance_id(number)
        .filter(|s| !s.is_empty())
        .ok_or(CHANGED)?;
    ensure_disk_idle(&pnp_id)?;
    let storage =
        WMIConnection::with_namespace_path(r"ROOT\Microsoft\Windows\Storage").map_err(preflight)?;
    let input = parameters(&storage, filesystem, label, full)?;
    let instance = volume_instance(&storage, letter, number, &pnp_id, expected)?;

    // Inspect provider jobs even on a fresh launch with no in-memory guard.
    if !jobs_idle(&associated_jobs(&storage, &instance).map_err(preflight)?) {
        return Err("usb:busy".into());
    }
    let prior_serial = required_serial(super::read_volume_format_state(letter))?;
    if !snapshot.matches(prior_serial, number, &pnp_id)
        || !disk_instance_id(number).is_some_and(|id| id.eq_ignore_ascii_case(&pnp_id))
        || storage_device_number(&device) != Some(number)
        || !volume_matches(letter, expected)
    {
        return Err(CHANGED.into());
    }
    authorize_dispatch(send)?;
    // Arm before COM so that a disconnect or unwind cannot allow immediate reuse.
    let pending = Pending {
        id: expected.to_owned(),
        disk: pnp_id,
        instance: instance.clone(),
        prior_serial,
        filesystem: filesystem.to_owned(),
        label: label.to_owned(),
    };
    UNCONFIRMED
        .lock()
        .map_err(|_| UNKNOWN)?
        .push(pending.clone());
    let output = storage
        .exec_method(instance, "Format", Some(&input))
        .map_err(|e| format!("{UNKNOWN}:{e}"))?
        .ok_or(UNKNOWN)?;
    let reply: Reply = output.into_desr().map_err(|e| format!("{UNKNOWN}:{e}"))?;
    if let Err(error) = check_reply(reply) {
        if !error.starts_with(UNKNOWN) {
            release_pending(expected)?;
        }
        return Err(error);
    }
    // Do not clear the interlock on provider success alone. A stale readable
    // filesystem can survive for a while before the new volume is remounted.
    pending.verify(
        || pending.same_target(letter),
        || super::read_volume_format_state(letter).ok(),
        || std::thread::sleep(Duration::from_millis(250)),
    )?;
    release_pending(expected)
}

fn authorize_dispatch(send: &SyncSender<Event>) -> Result<(), String> {
    send.send(Event::Dispatch)
        .map_err(|_| preflight("cancelled"))
}

fn check_reply(reply: Reply) -> Result<(), String> {
    let code = reply.return_value;
    let reason = match code {
        0 => return Ok(()),
        3 | 4096 => UNKNOWN,
        40001 => "usb_format:access_denied",
        42010 => PROTECTED,
        _ => "usb_format:provider_failed",
    };
    let detail = reply.extended_status.unwrap_or_default();
    Err(format!("{reason}:{code}:{detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "read-only Windows Storage metadata and in-memory input schema"]
    fn read_only_storage_smoke() {
        let drive = std::env::var("SystemDrive").unwrap();
        let letter = drive.trim_end_matches(':');
        let expected = super::super::volume_identity(letter).unwrap();
        let number = storage_device_number(&format!(r"\\.\{drive}")).unwrap();
        let storage =
            WMIConnection::with_namespace_path(r"ROOT\Microsoft\Windows\Storage").unwrap();
        let disk: Disk = single(storage.raw_query(format!(
            "SELECT Number, BusType, IsSystem, IsBoot, IsReadOnly, IsOffline FROM MSFT_Disk WHERE Number={number}"
        )).unwrap()).unwrap();
        let rows: Vec<Partition> = storage
            .raw_query(format!(
                "SELECT * FROM MSFT_Partition WHERE DiskNumber={number}"
            ))
            .unwrap();
        let partition = rows
            .iter()
            .find(|p| p.drive_letter.as_deref() == Some(letter))
            .unwrap();
        assert_eq!(
            check_partition(&disk, partition, number).unwrap_err(),
            PROTECTED
        );
        let volume = associated_volume(&storage, partition, letter, &expected).unwrap();
        associated_jobs(&storage, &volume).unwrap();
        // Construct detached input objects only. Never call a provider method.
        for (fs, full) in [("exFAT", true), ("FAT32", false), ("NTFS", false)] {
            parameters(&storage, fs, "Test", full).unwrap();
        }
        eprintln!("smoke: system partition blocked, association and input schema verified");
    }

    #[test]
    fn labels_are_checked_as_encoded_before_formatting() {
        assert!(label_matches("FAT32", "CAFÉ", "café"));
        assert!(label_matches("exFAT", "", ""));
        assert!(!label_matches("NTFS", "WORK", "work"));
        assert!(!label_matches("FAT32", "A", "B"));
        assert!(valid_label("NTFS", &"😀".repeat(16)));
        assert!(!valid_label("NTFS", &"😀".repeat(17)));
        assert!(valid_label("NTFS", "O'Brien’s 备份"));
        assert!(!valid_label("NTFS", "a\0b"));
        assert!(valid_label("exFAT", "123456789😀"));
        assert!(!valid_label("exFAT", "1234567890😀"));
        assert!(!valid_label("exFAT", "a:b"));
        assert!(valid_label("FAT32", "ABCDEFGHIJK"));
        assert!(!valid_label("FAT32", "ABCDEFGHIJKL"));
        assert!(!valid_label("FAT32", "A+B"));
    }

    #[test]
    fn require_an_unambiguous_local_target() {
        assert!(single(Vec::<u8>::new()).is_err());
        assert!(single(vec![1, 1]).is_err());
        let volume = |instance: &str, letter: &str| Volume {
            instance: instance.into(),
            drive_letter: Some(letter.into()),
            path: "Expected".into(),
        };
        let local = "MSFT_Volume.ObjectId=\"id\"";
        assert!(checked_instance(volume(local, "e"), "E", "expected").is_ok());
        assert!(checked_instance(volume(local, "F"), "E", "expected").is_err());
        assert!(checked_instance(volume(local, "E"), "E", "replacement").is_err());
        let remote = r"\\host\root:MSFT_Volume.ObjectId=1";
        assert!(checked_instance(volume(remote, "E"), "E", "expected").is_err());
    }

    #[test]
    fn format_transport_fallback_requires_matching_disk_and_instance() {
        let id = r"SCSI\DISK&VEN_ABC\1";
        let mut row = LegacyDisk {
            index: 3,
            pnp_id: id.to_ascii_lowercase(),
            interface_type: Some("SCSI".into()),
        };
        let never = || -> bool { panic!("unexpected UASP fallback") };
        assert_eq!(confirm_legacy_usb(4, id, &row, never).unwrap_err(), CHANGED);
        assert_eq!(
            confirm_legacy_usb(3, r"SCSI\DISK&VEN_ABC\2", &row, never).unwrap_err(),
            CHANGED
        );
        assert_eq!(
            confirm_legacy_usb(3, id, &row, || false).unwrap_err(),
            NOT_USB
        );
        assert!(confirm_legacy_usb(3, id, &row, || true).is_ok());
        row.interface_type = Some("IDE".into());
        assert_eq!(confirm_legacy_usb(3, id, &row, never).unwrap_err(), NOT_USB);
        row.interface_type = Some("USB".into());
        assert!(confirm_legacy_usb(3, id, &row, never).is_ok());
    }

    #[test]
    fn disk_and_partition_must_each_be_proven_non_system() {
        let mut disk = Disk {
            number: 3,
            bus_type: Some(USB_BUS),
            is_system: Some(false),
            is_boot: Some(false),
            is_read_only: Some(false),
            is_offline: Some(false),
        };
        let mut part = Partition {
            instance: "MSFT_Partition.ObjectId=\"id\"".into(),
            disk_number: 3,
            drive_letter: Some("E".into()),
            is_system: Some(false),
            is_boot: Some(false),
            is_read_only: Some(false),
            is_offline: Some(false),
            is_hidden: None,
            is_shadow_copy: None,
            gpt_type: None,
            mbr_type: None,
        };
        assert!(check_partition(&disk, &part, 3).is_ok());
        assert!(check_partition(&disk, &part, 4).is_err());
        for bus in [3, 8, 11, 14, 17, u16::MAX] {
            disk.bus_type = Some(bus);
            assert_eq!(
                confirm_usb(&disk, r"USBSTOR\DISK\stale").unwrap_err(),
                NOT_USB
            );
        }
        disk.bus_type = Some(USB_BUS);
        disk.is_system = None;
        assert!(check_partition(&disk, &part, 3).is_err());
        disk.is_system = Some(false);
        part.is_boot = Some(true);
        assert!(check_partition(&disk, &part, 3).is_err());
        part.is_boot = None;
        assert!(check_partition(&disk, &part, 3).is_err());
        part.is_boot = Some(false);
        for blocked in [None, Some(true)] {
            part.is_read_only = blocked;
            assert!(check_partition(&disk, &part, 3).is_err());
            part.is_read_only = Some(false);
            disk.is_read_only = blocked;
            assert!(check_partition(&disk, &part, 3).is_err());
            disk.is_read_only = Some(false);
            part.is_offline = blocked;
            assert!(check_partition(&disk, &part, 3).is_err());
            part.is_offline = Some(false);
            disk.is_offline = blocked;
            assert!(check_partition(&disk, &part, 3).is_err());
            disk.is_offline = Some(false);
        }
        assert!(check_partition(&disk, &part, 3).is_ok());
    }

    fn partition_fields() -> serde_json::Value {
        serde_json::json!({
            "__RELPATH": "MSFT_Partition.ObjectId=\"usb\"",
            "DiskNumber": 7,
            "DriveLetter": "K",
            "IsBoot": false, "IsSystem": false,
            "IsReadOnly": false, "IsOffline": false,
            "NoDefaultDriveLetter": true
        })
    }

    #[test]
    fn portable_data_partition_formats_accept_older_and_newer_provider_shapes() {
        let mut row = partition_fields();
        for gpt in [
            None,
            Some(""),
            Some("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"),
            Some("{EBD0A0A2-B9E5-4433-87C0-68B6B72699C7}"),
        ] {
            row["GptType"] = serde_json::json!(gpt);
            let p: Partition = serde_json::from_value(row.clone()).unwrap();
            assert!(p.check_data_partition().is_ok(), "{row}");
        }
        row["GptType"] = serde_json::Value::Null;
        for mbr in [0, 1, 4, 6, 7, 11, 12, 14] {
            row["MbrType"] = serde_json::json!(mbr);
            let p: Partition = serde_json::from_value(row.clone()).unwrap();
            assert!(p.check_data_partition().is_ok(), "{row}");
        }
    }

    #[test]
    fn non_system_usb_disks_do_not_authorize_efi_recovery_or_shadow_partitions() {
        let mut row = partition_fields();
        let denied = |row: &serde_json::Value| {
            let p: Partition = serde_json::from_value(row.clone()).unwrap();
            assert!(p.check_data_partition().is_err(), "{row}");
        };
        for key in ["IsHidden", "IsShadowCopy"] {
            row[key] = serde_json::json!(true);
            denied(&row);
            row[key] = serde_json::json!(false);
        }
        for guid in [
            "{C12A7328-F81F-11D2-BA4B-00A0C93EC93B}",
            "e3c9e316-0b5c-4db8-817d-f92df00215ae",
            "de94bba4-06d1-4d40-a16a-bfd50179d6ac",
            "5808c8aa-7e8f-42e0-85d2-e1e90434cfb3",
            "invalid",
        ] {
            row["GptType"] = serde_json::json!(guid);
            denied(&row);
        }
        row["GptType"] = serde_json::Value::Null;
        for mbr in [5, 0x0f, 0x27, 0xee, 0xef, 0x107] {
            row["MbrType"] = serde_json::json!(mbr);
            denied(&row);
        }
        row["GptType"] = serde_json::json!("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7");
        row["MbrType"] = serde_json::json!(7);
        denied(&row);
    }

    fn pending_format() -> Pending {
        Pending {
            id: "id".into(),
            disk: "disk".into(),
            instance: "instance".into(),
            prior_serial: 1,
            filesystem: "NTFS".into(),
            label: "Data".into(),
        }
    }

    #[test]
    fn pending_format_requires_fresh_volume_evidence_and_no_busy_job() {
        let pending = pending_format();
        let state = |serial| Some(("NTFS".into(), "Data".into(), serial));
        let job = |job_state| StorageJob { job_state };
        assert!(!pending.settled(&[], state(1)));
        assert!(!pending.settled(&[], Some(("exFAT".into(), "Data".into(), 2))));
        assert!(pending.settled(&[], state(2)));
        for terminal in 7..=10 {
            let jobs = [job(Some(terminal))];
            assert!(jobs_idle(&jobs));
            assert!(!pending.settled(&jobs, None));
            assert!(!pending.settled(&jobs, state(1)));
            assert!(pending.settled(&jobs, state(2)));
        }
        for status in [
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            Some(11),
            Some(12),
            Some(99),
        ] {
            let jobs = [job(Some(7)), job(status)];
            assert!(!jobs_idle(&jobs));
            assert!(!pending.settled(&jobs, state(2)));
        }
    }

    #[test]
    fn readback_retries_only_the_observation_and_skips_stale_data() {
        let pending = pending_format();
        let mut mounted = [false, true, false].into_iter();
        let mut states = [
            Some(("NTFS".into(), "Data".into(), 2)), // disappeared during read
            None,                                    // still mounting
            Some(("NTFS".into(), "Data".into(), 1)), // old serial
            Some(("NTFS".into(), "Other".into(), 2)),
            Some(("ntfs".into(), "Data".into(), 2)),
            Some(("NTFS".into(), "Data".into(), 2)),
        ]
        .into_iter();
        let mut waits = 0;
        pending
            .verify(
                || Ok(mounted.next().unwrap_or(true)),
                || states.next().unwrap(),
                || waits += 1,
            )
            .unwrap();
        assert_eq!(waits, 6);
        assert!(states.next().is_none());
    }

    #[test]
    fn unstable_remount_never_confirms_format_even_when_all_labels_match() {
        let pending = pending_format();
        for gap in [None, Some(1), Some(3)] {
            let mut samples = [Some(2), gap].into_iter().cycle();
            let failure = pending
                .verify(
                    || Ok(true),
                    || {
                        samples
                            .next()
                            .unwrap()
                            .map(|sn| ("NTFS".into(), "Data".into(), sn))
                    },
                    || {},
                )
                .unwrap_err();
            assert!(failure.starts_with("usb_format:verification_failed:"));
        }
    }

    #[test]
    fn changed_guid_or_replaced_physical_disk_aborts_even_after_matching_readback() {
        let pending = pending_format();
        for (id, disk) in [("other", "disk"), ("id", "another-disk")] {
            let mut identities = [("ID", "DISK"), (id, disk)].into_iter();
            let result = pending.verify(
                || {
                    let (volume, disk) = identities.next().unwrap();
                    pending.check_identity(Some(volume.into()), || Some(disk.into()))
                },
                || Some(("NTFS".into(), "Data".into(), 2)),
                || panic!("must not retry after a target swap"),
            );
            assert_eq!(result.unwrap_err(), REPLACED);
        }
        assert!(!pending.check_identity(None, || unreachable!()).unwrap());
        assert!(!pending.check_identity(Some("id".into()), || None).unwrap());
    }

    #[test]
    fn permanent_remount_failures_are_bounded_and_never_report_success() {
        let pending = pending_format();
        for (state, reason) in [
            (None, "unreadable"),
            (Some(("NTFS".into(), "Data".into(), 1)), "mismatch"),
            (Some(("exFAT".into(), "Data".into(), 2)), "mismatch"),
        ] {
            let mut waits = 0;
            let result = pending.verify(|| Ok(true), || state.clone(), || waits += 1);
            assert_eq!(
                result.unwrap_err(),
                format!("usb_format:verification_failed:{reason}")
            );
            assert_eq!(waits, VERIFY_ATTEMPTS - 1);
        }
    }

    #[test]
    fn locked_removed_or_unreadable_volume_cannot_start_format() {
        for error in ["access denied", "not ready", "device disconnected"] {
            let reason = required_serial(Err(error.into())).unwrap_err();
            assert!(reason.starts_with("usb_format:volume_not_found:unreadable"));
            assert!(reason.contains(error));
        }
        assert!(required_serial(Ok((" ".into(), String::new(), 0))).is_err());
        assert_eq!(
            required_serial(Ok(("NTFS".into(), String::new(), 0))).unwrap(),
            0
        );
    }

    #[test]
    fn unmounted_pending_partition_blocks_only_its_own_physical_disk() {
        let mut pending = pending_format();
        pending.id = "mock-missing-volume".into();
        pending.disk = "mock-busy-disk".into();
        UNCONFIRMED.lock().unwrap().push(pending);
        let busy = ensure_disk_idle("MOCK-BUSY-DISK");
        let other = ensure_disk_idle("mock-other-disk");
        release_pending("MOCK-MISSING-VOLUME").unwrap();
        assert_eq!(busy.unwrap_err(), UNKNOWN);
        assert!(other.is_ok());
        assert!(ensure_disk_idle("mock-busy-disk").is_ok());
    }

    #[test]
    fn timeout_or_worker_loss_is_unknown_only_after_dispatch() {
        for dispatched in [false, true] {
            for disconnect in [false, true] {
                let (send, receive) = mpsc::sync_channel(1);
                if dispatched {
                    send.send(Event::Dispatch).unwrap();
                }
                if disconnect {
                    drop(send);
                }
                let error = wait_for_result(receive, Duration::ZERO, Duration::ZERO).unwrap_err();
                if dispatched {
                    assert_eq!(error, UNKNOWN);
                } else {
                    assert!(error.starts_with("usb_format:preflight_failed"));
                }
            }
        }
    }

    #[test]
    fn cancelled_preflight_cannot_dispatch_later() {
        let (send, receive) = mpsc::sync_channel(0);
        drop(receive);
        assert!(authorize_dispatch(&send).is_err());
    }

    #[test]
    fn only_explicit_completion_allows_post_verification() {
        let reply = |return_value| Reply {
            return_value,
            extended_status: None,
        };
        assert!(check_reply(reply(0)).is_ok());
        for code in [3, 4096] {
            assert!(check_reply(reply(code)).unwrap_err().starts_with(UNKNOWN));
        }
        for code in [1, 4, 5, 40001, 42010, 43002, 43006, u32::MAX] {
            assert!(check_reply(reply(code)).is_err());
        }
    }
}
