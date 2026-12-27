//! Join Storage Management, legacy disk and live Configuration Manager evidence.

use super::{
    disk_instance_id, group_physical_devices, is_detached_storage_node, normalize_drive_letter,
    pnp, query_drive_disk_number, storage_device_number, volume_identity, EjectTarget,
    UsbStorageDevice, UsbStorageSlot,
};
use crate::utils::{logging, wmi_runner};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use wmi::WMIConnection;

const USB_BUS: u16 = 7;
const NOT_READY: u16 = 0xd011;
const NO_MEDIA: u16 = 0xd012;
const OFFLINE: u16 = 0xd013;
const FAILED: u16 = 0xd014;
const STORAGE: &str = r"ROOT\Microsoft\Windows\Storage";

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Disk {
    number: Option<u32>,
    bus_type: Option<u16>,
    friendly_name: Option<String>,
    size: Option<u64>,
    number_of_partitions: Option<u32>,
    is_offline: Option<bool>,
    is_system: Option<bool>,
    is_boot: Option<bool>,
    health_status: Option<u16>,
    operational_status: Option<serde_json::Value>,
}

impl Disk {
    fn has_status(&self, code: u16) -> bool {
        self.operational_status.as_ref().is_some_and(|value| {
            let matches = |v: &serde_json::Value| v.as_u64() == Some(u64::from(code));
            matches(value)
                || value
                    .as_array()
                    .is_some_and(|items| items.iter().any(matches))
        })
    }

    fn no_media(&self) -> bool {
        self.has_status(NO_MEDIA)
    }

    fn warning(&self) -> Option<String> {
        // A predictive failure can coexist with a readable volume.
        let abnormal = [3, 4, 5, 6, 7, 12, 13, 14, 16, FAILED]
            .into_iter()
            .any(|v| self.has_status(v));
        (abnormal || matches!(self.health_status, Some(1 | 2))).then(|| {
            format!(
                "MSFT_Disk HealthStatus={} OperationalStatus={}",
                self.health_status
                    .map_or_else(|| "?".into(), |v| v.to_string()),
                self.operational_status
                    .as_ref()
                    .map_or_else(|| "?".into(), |v| v.to_string())
            )
        })
    }

    fn offline(&self) -> bool {
        self.is_offline == Some(true) || self.has_status(OFFLINE)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Partition {
    disk_number: Option<u32>,
    partition_number: Option<u32>,
    drive_letter: Option<String>,
    access_paths: Option<Vec<String>>,
}

impl Partition {
    fn letters(&self) -> impl Iterator<Item = String> + '_ {
        self.drive_letter
            .iter()
            .chain(self.access_paths.iter().flatten())
            .filter_map(|value| {
                let name = value.strip_suffix('\\').unwrap_or(value);
                normalize_drive_letter(name)
                    .ok()
                    .map(|letter| format!("{letter}:"))
            })
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LegacyDisk {
    index: Option<u32>,
    #[serde(rename = "PNPDeviceID")]
    pnp_id: Option<String>,
    model: Option<String>,
    caption: Option<String>,
    interface_type: Option<String>,
    config_manager_error_code: Option<u32>,
    partitions: Option<u32>,
    media_loaded: Option<bool>,
    size: Option<u64>,
}

impl LegacyDisk {
    fn is_usb(&self) -> bool {
        self.interface_type
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("USB"))
            || self
                .pnp_id
                .as_deref()
                .is_some_and(|s| s.to_ascii_uppercase().starts_with("USBSTOR\\"))
    }
}

#[derive(Deserialize)]
struct OpticalDrive {
    #[serde(rename = "PNPDeviceID")]
    pnp_id: Option<String>,
}

#[derive(Default)]
struct Inventory {
    disks: BTreeMap<u32, Disk>,
    legacy: BTreeMap<u32, LegacyDisk>,
    partitions: Option<Vec<Partition>>,
    optical: Vec<String>,
    warnings: Vec<String>,
}

// Keep unrelated disks visible when a bridge returns a malformed record.
// Eject refuses any snapshot with warnings, even if that disk looks healthy.
fn disk_rows<T: serde::de::DeserializeOwned>(
    wmi: &WMIConnection,
    query: &str,
    class: &str,
    number: impl Fn(&T) -> Option<u32>,
    warnings: &mut Vec<String>,
) -> BTreeMap<u32, T> {
    let rows = match wmi.exec_query(query) {
        Ok(rows) => rows,
        Err(error) => {
            warnings.push(format!("{class}: {error}"));
            return BTreeMap::new();
        }
    };
    // Stop on an enumerator failure (Next may keep failing), but skip a
    // malformed object if the remaining rows can still be read.
    let mut enumeration_error = None;
    let records = rows.map_while(|row| match row {
        Ok(row) => Some(row.into_desr::<T>()),
        Err(error) => {
            enumeration_error = Some(error);
            None
        }
    });
    let result = index_disks(records, class, number, warnings);
    if let Some(error) = enumeration_error {
        warnings.push(format!("{class}: {error}"));
    }
    result
}

fn index_disks<T, E: std::fmt::Display>(
    rows: impl Iterator<Item = Result<T, E>>,
    class: &str,
    number: impl Fn(&T) -> Option<u32>,
    warnings: &mut Vec<String>,
) -> BTreeMap<u32, T> {
    let mut indexed = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let row = match row {
            Ok(row) => row,
            Err(error) => {
                warnings.push(format!("{class}: {error}"));
                continue;
            }
        };
        let Some(id) = number(&row).filter(|id| *id != u32::MAX) else {
            warnings.push(format!("{class}: missing disk number"));
            continue;
        };
        if seen.insert(id) {
            indexed.insert(id, row);
        } else {
            // Never let the last row win when a disk number is recycled.
            indexed.remove(&id);
            warnings.push(format!("{class}: duplicate disk number {id}"));
        }
    }
    indexed
}

fn inventory(include_optical: bool) -> Result<Inventory, String> {
    wmi_runner::run(move |cim| {
        let mut data = Inventory::default();
        data.legacy = disk_rows(
            cim,
            "SELECT Index, PNPDeviceID, Model, Caption, InterfaceType, ConfigManagerErrorCode, \
             Partitions, MediaLoaded, Size FROM Win32_DiskDrive",
            "Win32_DiskDrive",
            |row: &LegacyDisk| row.index,
            &mut data.warnings,
        );
        if include_optical {
            match cim.raw_query::<OpticalDrive>("SELECT PNPDeviceID FROM Win32_CDROMDrive") {
                Ok(rows) => data.optical = rows.into_iter().filter_map(|cd| cd.pnp_id).collect(),
                Err(error) => data.warnings.push(format!("Win32_CDROMDrive: {error}")),
            }
        }
        let storage = match WMIConnection::with_namespace_path(STORAGE) {
            Ok(connection) => connection,
            Err(error) => {
                data.warnings.push(format!("Storage namespace: {error}"));
                return Ok(data);
            }
        };
        data.disks = disk_rows(
            &storage,
            "SELECT Number, BusType, FriendlyName, Size, NumberOfPartitions, OperationalStatus, HealthStatus, \
             IsOffline, IsSystem, IsBoot FROM MSFT_Disk",
            "MSFT_Disk",
            |row: &Disk| row.number,
            &mut data.warnings,
        );
        // One query for all the partitions, including those without a drive letter.
        match storage.raw_query::<Partition>(
            "SELECT DiskNumber, PartitionNumber, DriveLetter, AccessPaths FROM MSFT_Partition",
        ) {
            Ok(rows) => data.partitions = Some(rows),
            Err(error) => data.warnings.push(format!("MSFT_Partition: {error}")),
        }
        Ok(data)
    })
}

fn is_card_reader(name: &str) -> bool {
    let compact = name.to_ascii_lowercase().replace([' ', '-', '_', '/'], "");
    [
        "cardreader",
        "multicard",
        "sdreader",
        "mmc",
        "memorystick",
        "compactflash",
        "smartmedia",
        "xdpicture",
        "msmspro",
        "读卡器",
    ]
    .iter()
    .any(|token| compact.contains(token))
}

fn generic(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name.is_empty()
        || matches!(
            name.as_str(),
            "usb composite device"
                | "usb mass storage device"
                | "usb storage device"
                | "disk drive"
                | "uas mass storage device"
                | "usb attached scsi (uas) mass storage device"
        )
        || (name.starts_with("generic") && name.ends_with(" device") && !is_card_reader(&name))
}

fn display_name(id: &str, names: &[&str]) -> String {
    if let Some(name) = names.iter().find(|s| !generic(s)) {
        return name.trim().to_owned();
    }
    let fields = id.split('\\').nth(1).unwrap_or_default();
    let identity = fields
        .split('&')
        .filter_map(|part| {
            part.strip_prefix("VEN_")
                .or_else(|| part.strip_prefix("PROD_"))
                .map(|part| part.replace('_', " ").trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .collect::<Vec<_>>()
        .join(" ");
    if !identity.is_empty() {
        return identity;
    }
    names
        .iter()
        .find(|s| !s.trim().is_empty())
        .copied()
        .unwrap_or("USB Storage Device")
        .trim()
        .into()
}

fn storage_state(
    disk: Option<&Disk>,
    legacy: Option<&LegacyDisk>,
    partitions: Option<usize>,
    has_letters: bool,
) -> &'static str {
    if disk.is_some_and(Disk::no_media) {
        return "no_media";
    }
    if disk.is_some_and(Disk::offline) {
        return "offline";
    }
    if disk.is_some_and(|d| {
        d.health_status == Some(2)
            || [7, 10, 12, 13, 14, NOT_READY, FAILED]
                .into_iter()
                .any(|v| d.has_status(v))
    }) {
        return "unavailable";
    }
    // Starting, stopping, servicing and dormant bridges can temporarily
    // expose empty partition / media fields while the hardware settles.
    if disk.is_some_and(|d| [8, 9, 11, 15].into_iter().any(|v| d.has_status(v))) {
        return "unknown";
    }
    let count = disk
        .and_then(|d| d.number_of_partitions)
        .or_else(|| legacy.and_then(|d| d.partitions));
    if partitions
        .zip(count)
        .is_some_and(|(n, expected)| n != expected as usize)
    {
        return "unknown";
    }
    // A zero-size disk may still be initializing or have a failed controller.
    if legacy.is_some_and(|d| d.media_loaded == Some(false) && d.size.unwrap_or(0) == 0)
        && disk.is_none_or(|d| d.size.unwrap_or(0) == 0 && d.warning().is_none())
        && partitions.unwrap_or(0) == 0
        && count.unwrap_or(0) == 0
    {
        return "no_media";
    }
    if disk.is_some_and(|d| d.size == Some(0)) {
        return "unknown";
    }
    // Mount and lock evidence is added in the volume pass.
    if has_letters {
        return "unknown";
    }
    match (partitions, count) {
        (Some(0) | None, Some(0)) => "unpartitioned",
        (Some(n), _) if n > 0 => "no_drive_letter",
        _ => "unknown",
    }
}

fn owned_letters(number: u32, rows: &[Partition]) -> BTreeSet<String> {
    rows.iter()
        .filter(|p| p.disk_number == Some(number))
        .flat_map(Partition::letters)
        .collect()
}

// A row count alone misses one missing partition plus one duplicate row.
// Include hidden and directory-only partitions when checking unique identities.
fn unique_partition_map(number: u32, rows: &[Partition]) -> bool {
    let mut partitions = BTreeSet::new();
    let mut letters = BTreeSet::new();
    for row in rows.iter().filter(|row| row.disk_number == Some(number)) {
        let Some(index) = row.partition_number else {
            return false;
        };
        if !partitions.insert(index) {
            return false;
        }
        // DriveLetter and AccessPaths commonly both name the same root.
        for letter in row.letters().collect::<BTreeSet<_>>() {
            if !letters.insert(letter) {
                return false;
            }
        }
    }
    !rows
        .iter()
        .filter(|row| row.disk_number != Some(number))
        .flat_map(Partition::letters)
        .any(|letter| letters.contains(&letter))
}

fn member(
    number: Option<u32>,
    disk: Option<&Disk>,
    legacy: Option<&LegacyDisk>,
    node: Option<&pnp::Node>,
    partitions: Option<&[Partition]>,
    warnings: &mut Vec<String>,
) -> UsbStorageDevice {
    let id = node
        .map(|n| n.id.clone())
        .or_else(|| legacy.and_then(|d| d.pnp_id.clone()))
        .unwrap_or_else(|| format!("disk:{}", number.unwrap_or(u32::MAX)));
    let names = [
        legacy.and_then(|d| d.model.as_deref()),
        disk.and_then(|d| d.friendly_name.as_deref()),
        legacy.and_then(|d| d.caption.as_deref()),
    ]
    .into_iter()
    .flatten()
    .chain(
        node.into_iter()
            .flat_map(|n| n.names.iter().map(String::as_str)),
    )
    .collect::<Vec<_>>();
    let name = display_name(&id, &names);
    let reader = names.iter().any(|s| is_card_reader(s)) || is_card_reader(&name);
    let problem = node
        .and_then(|n| n.problem)
        .or_else(|| legacy.and_then(|d| d.config_manager_error_code));
    if problem.is_none() {
        warnings.push("USB device status unavailable".into());
    }
    let mut letters = number
        .zip(partitions)
        .map(|(n, rows)| owned_letters(n, rows))
        .unwrap_or_default();
    let count = partitions.map(|rows| rows.iter().filter(|p| p.disk_number == number).count());
    let state = storage_state(disk, legacy, count, !letters.is_empty());
    if let Some(n) = number {
        if partitions.is_some_and(|rows| !unique_partition_map(n, rows)) {
            warnings.push(format!("Disk {n}: ambiguous partition mapping"));
        }
        if disk.is_none() {
            warnings.push(format!("Disk {n}: Storage Management record unavailable"));
        }
        if !matches!(state, "no_media" | "offline")
            && disk
                .and_then(|d| d.number_of_partitions)
                .zip(count)
                .is_some_and(|(expected, actual)| expected as usize != actual)
        {
            warnings.push(format!("Disk {n}: incomplete partition inventory"));
        }
        letters.retain(|letter| {
            if query_drive_disk_number(letter).is_some_and(|owner| owner != n) {
                warnings.push(format!("Disk {n}: changed volume mapping"));
                return false;
            }
            true
        });
    }
    let volume_letters: Vec<_> = letters.into_iter().collect();
    let slots = vec![UsbStorageSlot {
        storage_warning: disk.and_then(Disk::warning),
        name: name.clone(),
        instance_id: id.clone(),
        access_state: state.to_owned(),
        volume_letters: volume_letters.clone(),
        disk_number: number,
    }];
    let uasp = node.is_some_and(|n| n.uasp);
    UsbStorageDevice {
        name,
        physical_id: node
            .and_then(|n| n.container.clone())
            .unwrap_or_else(|| id.clone()),
        instance_id: id,
        bus_type: if uasp { "USB (UASP)" } else { "USB" }.into(),
        status: disk
            .and_then(|d| d.operational_status.as_ref())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Unknown".into()),
        problem_code: problem,
        access_state: state.to_owned(),
        volume_letters,
        device_kind: if reader {
            "card_reader"
        } else if number.is_some() {
            "external_disk"
        } else {
            "unknown"
        }
        .into(),
        disk_numbers: number.into_iter().collect(),
        slots,
    }
}

pub(super) fn list() -> (Vec<UsbStorageDevice>, Option<String>) {
    let Inventory {
        disks,
        legacy,
        partitions,
        mut warnings,
        ..
    } = inventory(false).unwrap_or_else(|error| Inventory {
        warnings: vec![error],
        ..Default::default()
    });
    let nodes = pnp::present_storage_nodes().unwrap_or_else(|error| {
        warnings.push(error);
        Vec::new()
    });
    let mut covered = BTreeSet::new();
    let mut devices = Vec::new();
    let numbers = disks
        .keys()
        .chain(legacy.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    for number in numbers {
        let disk = disks.get(&number);
        let old = legacy.get(&number);
        let usb = disk.is_some_and(|d| d.bus_type == Some(USB_BUS))
            || old.is_some_and(LegacyDisk::is_usb);
        let id = old
            .and_then(|d| d.pnp_id.as_deref())
            .map(str::to_ascii_uppercase)
            .or_else(|| {
                if usb {
                    disk_instance_id(number).map(|s| s.to_ascii_uppercase())
                } else {
                    None
                }
            });
        let present = nodes.iter().find(|n| Some(&n.id) == id.as_ref());
        if !usb && !present.is_some_and(|n| n.usb) {
            continue;
        }
        let extra = if present.is_none() {
            id.as_deref().and_then(pnp::inspect)
        } else {
            None
        };
        let node = present.or(extra.as_ref());
        if let Some(node) = node {
            covered.insert(node.id.clone());
            covered.extend(node.ancestors.iter().cloned());
        } else {
            warnings.push(format!("Disk {number}: live device node unavailable"));
        }
        let device = member(
            Some(number),
            disk,
            old,
            node,
            partitions.as_deref(),
            &mut warnings,
        );
        if !is_detached_storage_node(&device) {
            devices.push(device);
        }
    }
    // Reconcile every unrepresented present device, even when another healthy
    // disk has already been found. Suppress a transport parent of a known LUN.
    for node in &nodes {
        if covered.contains(&node.id)
            || nodes.iter().any(|child| child.ancestors.contains(&node.id))
        {
            continue;
        }
        let device = member(None, None, None, Some(node), None, &mut warnings);
        if !is_detached_storage_node(&device) {
            if node.problem.unwrap_or_default() == 0 {
                warnings.push("USB storage node without a disk record".into());
            }
            devices.push(device);
        }
    }
    warnings.sort();
    warnings.dedup();
    let error = (!warnings.is_empty()).then(|| warnings.join("; "));
    if let Some(error) = &error {
        logging::warn(format!("USB topology: {error}"));
    }
    (group_physical_devices(devices), error)
}

fn validate_member(disk: &Disk, legacy: &LegacyDisk) -> Result<(), String> {
    validate_transport(disk, legacy, pnp::verified_uasp_disk)
}

fn validate_transport(
    disk: &Disk,
    legacy: &LegacyDisk,
    verified_uasp: impl FnOnce(&str, Option<u16>) -> bool,
) -> Result<(), String> {
    if disk.is_system != Some(false) || disk.is_boot != Some(false) {
        return Err("usb_eject:system_disk_or_unknown".into());
    }
    if !pnp::compatible_usb_bus(disk.bus_type) {
        return Err("usb_eject:not_usb_storage".into());
    }
    if disk.bus_type == Some(USB_BUS) || legacy.is_usb() {
        return Ok(());
    }
    if !pnp::scsi_compatible(legacy.interface_type.as_deref())
        || !legacy
            .pnp_id
            .as_deref()
            .is_some_and(|id| verified_uasp(id, disk.bus_type))
    {
        return Err("usb_eject:not_usb_storage".into());
    }
    Ok(())
}

// A shared container alone does not authorize ejecting other USB functions.
fn shares_removal_root(node: &pnp::Node, other: &pnp::Node) -> bool {
    node.container.is_some()
        && node.container == other.container
        && node.eject_id != node.id
        && node.eject_id == other.eject_id
        && node.ancestors.contains(&node.eject_id)
        && other.ancestors.contains(&node.eject_id)
}

// Read a new, independent snapshot for actions. An incomplete snapshot may
// still be displayed by list(), but it cannot authorize a wider eject.
pub(super) fn eject_target(letter: &str) -> Result<(EjectTarget, Vec<String>), String> {
    let selected = format!("{letter}:");
    let number =
        storage_device_number(&format!(r"\\.\{selected}")).ok_or("usb_eject:target_changed")?;
    let data = inventory(true)?;
    if !data.warnings.is_empty() {
        return Err(data.warnings.join("; "));
    }
    let rows = data
        .partitions
        .as_deref()
        .ok_or("usb_eject:partitions_unavailable")?;
    let legacy = data.legacy.get(&number).ok_or("usb_eject:target_changed")?;
    let node = legacy
        .pnp_id
        .as_deref()
        .and_then(pnp::inspect)
        .ok_or("usb_eject:node_unavailable")?;
    let system = std::env::var("SystemDrive").map_err(|_| "usb_eject:system_disk_unknown")?;
    let mut selected_numbers = vec![number];
    let mut auxiliary_device_ids = Vec::new();
    let mut eject_id = node.id.clone();
    let mut scope = None;
    let reader = node
        .names
        .iter()
        .chain(legacy.model.iter())
        .chain(legacy.caption.iter())
        .chain(
            data.disks
                .get(&number)
                .and_then(|d| d.friendly_name.as_ref()),
        )
        .any(|s| is_card_reader(s) || s.to_ascii_lowercase().contains("massstorageclass"));
    if node.container.is_some() && !reader && node.eject_id != node.id {
        eject_id.clone_from(&node.eject_id);
        let mut siblings = Vec::new();
        for (&index, other) in &data.legacy {
            if index == number {
                continue;
            }
            let Some(other_node) = other.pnp_id.as_deref().and_then(pnp::inspect) else {
                continue;
            };
            if shares_removal_root(&node, &other_node) {
                selected_numbers.push(index);
                siblings.push(other_node);
            } else if other_node.ancestors.contains(&eject_id) {
                return Err("usb_eject:ambiguous_member".into());
            }
        }
        for cd in data.optical.iter().filter_map(|id| pnp::inspect(id)) {
            if shares_removal_root(&node, &cd) {
                auxiliary_device_ids.push(cd.id.clone());
                siblings.push(cd);
            }
        }
        scope = Some(
            pnp::RemovalScope::from_members(&node, &siblings)
                .ok_or("usb_eject:ambiguous_member")?,
        );
    }
    let mut volumes = BTreeMap::new();
    let mut disk_ids = Vec::with_capacity(selected_numbers.len());
    for index in selected_numbers {
        let disk = data.disks.get(&index).ok_or("usb_eject:incomplete_disk")?;
        let member = data
            .legacy
            .get(&index)
            .ok_or("usb_eject:incomplete_member")?;
        validate_member(disk, member)?;
        let owner = member
            .pnp_id
            .as_ref()
            .ok_or("usb_eject:incomplete_member")?;
        if !disk_instance_id(index).is_some_and(|id| id.eq_ignore_ascii_case(owner)) {
            return Err("usb_eject:target_changed".into());
        }
        disk_ids.push(owner.clone());
        let count = rows.iter().filter(|p| p.disk_number == Some(index)).count();
        if disk
            .number_of_partitions
            .is_none_or(|n| n as usize != count)
            || !unique_partition_map(index, rows)
        {
            return Err("usb_eject:partitions_changed".into());
        }
        for drive in owned_letters(index, rows) {
            if drive.eq_ignore_ascii_case(&system)
                || storage_device_number(&format!(r"\\.\{drive}")) != Some(index)
            {
                return Err("usb_eject:target_changed".into());
            }
            let id = volume_identity(&drive).ok_or("usb_eject:volume_identity_unavailable")?;
            if volumes.insert(drive, (id, owner.clone())).is_some() {
                return Err("usb_eject:ambiguous_volume".into());
            }
        }
    }
    if !volumes.contains_key(&selected) {
        return Err("usb_eject:target_changed".into());
    }
    let (volume_letters, identities): (Vec<_>, Vec<_>) = volumes.into_iter().unzip();
    let (volume_ids, volume_device_ids) = identities.into_iter().unzip();
    Ok((
        EjectTarget {
            scope,
            pnp_device_id: eject_id,
            storage_device_id: node.id,
            auxiliary_device_ids,
            volume_letters,
            volume_ids,
            volume_device_ids,
        },
        disk_ids,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shared_verified_ancestors_authorize_sibling_removal() {
        let member = |id: &str, root: &str| pnp::Node {
            id: id.into(),
            eject_id: root.into(),
            container: Some("container".into()),
            ancestors: vec![root.into()],
            names: vec![],
            usb: true,
            uasp: false,
            problem: Some(0),
        };
        let disk = member("disk", "storage");
        let mut cd = member("cd", "storage");
        assert!(shares_removal_root(&disk, &cd));
        assert!(!shares_removal_root(&disk, &member("disk2", "reader")));
        cd.ancestors.clear();
        assert!(!shares_removal_root(&disk, &cd));
        cd.ancestors.push("storage".into());
        cd.container = None;
        assert!(!shares_removal_root(&disk, &cd));
        assert!(!shares_removal_root(
            &member("storage", "storage"),
            &member("other", "storage")
        ));
    }

    #[test]
    fn a_zero_size_bridge_can_be_offline_initializing_or_failing() {
        let mut disk = Disk {
            size: Some(0),
            number_of_partitions: Some(0),
            ..Default::default()
        };
        assert_eq!(storage_state(Some(&disk), None, Some(0), false), "unknown");
        let empty = LegacyDisk {
            media_loaded: Some(false),
            ..Default::default()
        };
        assert_eq!(
            storage_state(Some(&disk), Some(&empty), None, false),
            "no_media"
        );
        for (code, expected) in [
            (NOT_READY, "unavailable"),
            (FAILED, "unavailable"),
            (13, "unavailable"),
            (OFFLINE, "offline"),
            (NO_MEDIA, "no_media"),
        ] {
            disk.operational_status = Some(serde_json::json!(code));
            assert_eq!(
                storage_state(Some(&disk), Some(&empty), None, false),
                expected
            );
        }
    }

    #[test]
    fn transient_bridge_states_are_not_empty_readers_or_unpartitioned_disks() {
        let reader = LegacyDisk {
            media_loaded: Some(false),
            ..Default::default()
        };
        let mut disk = Disk {
            number_of_partitions: Some(0),
            ..Default::default()
        };
        for status in [8, 9, 11, 15] {
            disk.operational_status = Some(serde_json::json!([2, status]));
            assert_eq!(
                storage_state(Some(&disk), Some(&reader), Some(0), false),
                "unknown"
            );
        }
        for status in [7, 10, 14] {
            disk.operational_status = Some(serde_json::json!([2, status]));
            assert_eq!(
                storage_state(Some(&disk), Some(&reader), Some(0), false),
                "unavailable"
            );
        }
        disk.operational_status = None;
        assert_eq!(
            storage_state(Some(&disk), Some(&reader), Some(1), false),
            "unknown"
        );
        disk.number_of_partitions = Some(2);
        assert_eq!(
            storage_state(Some(&disk), Some(&reader), Some(1), false),
            "unknown"
        );
    }

    #[test]
    fn storage_warnings_survive_normal_status_and_readable_partitions() {
        let mut disk = Disk {
            health_status: Some(0),
            operational_status: Some(serde_json::json!(2)),
            ..Default::default()
        };
        assert!(disk.warning().is_none());
        for code in [3, 4, 5, 6, 7, 12, 13, 14, 16, FAILED] {
            disk.operational_status = Some(serde_json::json!([2, code]));
            assert!(disk.warning().is_some());
        }
        disk.operational_status = None;
        for health in [None, Some(0), Some(1), Some(2), Some(5)] {
            disk.health_status = health;
            assert_eq!(disk.warning().is_some(), matches!(health, Some(1 | 2)));
        }
    }

    #[test]
    fn media_evidence_precedes_offline_and_missing_size_is_unknown() {
        let mut disk = Disk::default();
        assert_eq!(storage_state(Some(&disk), None, None, false), "unknown");
        disk.is_offline = Some(true);
        assert_eq!(storage_state(Some(&disk), None, Some(0), false), "offline");
        disk.operational_status = Some(serde_json::json!([NO_MEDIA, OFFLINE]));
        assert_eq!(storage_state(Some(&disk), None, Some(0), true), "no_media");
        disk.operational_status = Some(serde_json::json!(NO_MEDIA));
        assert!(disk.no_media());
    }

    #[test]
    fn partition_absence_needs_corroboration() {
        let mut disk = Disk {
            number_of_partitions: Some(1),
            ..Default::default()
        };
        assert_eq!(storage_state(Some(&disk), None, Some(0), false), "unknown");
        assert_eq!(
            storage_state(Some(&disk), None, Some(1), false),
            "no_drive_letter"
        );
        assert_eq!(storage_state(Some(&disk), None, Some(1), true), "unknown");
        disk.number_of_partitions = Some(0);
        assert_eq!(
            storage_state(Some(&disk), None, Some(0), false),
            "unpartitioned"
        );
    }

    #[test]
    fn duplicate_partition_rows_cannot_hide_a_missing_unlettered_partition() {
        let partition = |disk, index, root: &str| Partition {
            disk_number: Some(disk),
            partition_number: Some(index),
            drive_letter: Some(root.into()),
            ..Default::default()
        };
        let mut rows = [
            partition(3, 1, "E"),
            partition(3, 2, "\0"),
            partition(4, 1, "F"),
        ];
        rows[0].access_paths = Some(vec!["E:\\".into(), r"\\?\Volume{guid}\".into()]);
        rows[1].access_paths = Some(vec![r"C:\Media\Mount\".into()]);
        assert!(unique_partition_map(3, &rows));
        rows[1].partition_number = Some(1);
        assert!(!unique_partition_map(3, &rows));
        assert!(unique_partition_map(4, &rows));
        rows[1].partition_number = None;
        assert!(!unique_partition_map(3, &rows));
        rows[1].partition_number = Some(2);
        rows[1].access_paths = Some(vec!["e:\\".into()]);
        assert!(!unique_partition_map(3, &rows));
        rows[1].access_paths = Some(vec!["F:\\".into()]);
        assert!(!unique_partition_map(3, &rows));
        assert!(!unique_partition_map(4, &rows));
    }

    #[test]
    fn only_matching_partition_roots_are_drive_letters() {
        let rows = [
            Partition {
                disk_number: Some(3),
                partition_number: Some(1),
                drive_letter: Some("e".into()),
                access_paths: Some(vec![
                    "E:\\".into(),
                    "C:\\data\\".into(),
                    r"\\?\Volume{abc}\".into(),
                ]),
            },
            Partition {
                disk_number: Some(4),
                drive_letter: Some("F".into()),
                ..Default::default()
            },
            Partition {
                disk_number: Some(3),
                drive_letter: Some("\0".into()),
                ..Default::default()
            },
        ];
        assert_eq!(owned_letters(3, &rows), BTreeSet::from(["E:".into()]));
    }

    #[test]
    fn names_and_reader_identity_survive_generic_descriptions() {
        let id = r"USBSTOR\DISK&VEN_VENDOR&PROD_SD_READER&REV_1\X";
        assert_eq!(
            display_name(id, &["Disk drive", "USB Mass Storage Device"]),
            "VENDOR SD READER"
        );
        assert!(is_card_reader(&display_name(id, &[])));
        assert!(is_card_reader("Generic Multi-Card USB Device"));
        assert!(!is_card_reader("External USB SSD"));
    }

    #[test]
    fn malformed_and_recycled_disk_numbers_do_not_replace_unrelated_luns() {
        let rows = [
            Ok((Some(1), "first")),
            Ok((Some(2), "old")),
            Err("bad provider row"),
            Ok((None, "missing")),
            Ok((Some(u32::MAX), "unassigned")),
            Ok((Some(2), "duplicate")),
            Ok((Some(2), "new")),
            Ok((Some(3), "last")),
        ];
        let mut warnings = Vec::new();
        let indexed = index_disks(rows.into_iter(), "test", |v| v.0, &mut warnings);
        assert_eq!(indexed.keys().copied().collect::<Vec<_>>(), [1, 3]);
        assert_eq!(indexed[&3].1, "last");
        for reason in ["missing", "duplicate", "bad provider row"] {
            assert!(warnings.iter().any(|warning| warning.contains(reason)));
        }
    }

    #[test]
    fn scsi_eject_requires_verified_usb_transport_and_non_system_members() {
        let mut disk = Disk {
            bus_type: Some(1),
            is_boot: Some(false),
            is_system: Some(false),
            ..Default::default()
        };
        let mut legacy = LegacyDisk {
            interface_type: Some("SCSI".into()),
            pnp_id: Some(r"SCSI\DISK&VEN_SSD\1".into()),
            ..Default::default()
        };
        let verified = |id: &str, bus| id == r"SCSI\DISK&VEN_SSD\1" && bus == Some(1);
        assert!(validate_transport(&disk, &legacy, verified).is_ok());
        assert!(validate_transport(&disk, &legacy, |_, _| false).is_err());
        legacy.interface_type = Some("IDE".into());
        assert!(validate_transport(&disk, &legacy, verified).is_err());
        legacy.interface_type = None;
        assert!(validate_transport(&disk, &legacy, verified).is_ok());
        for flag in [Some(true), None] {
            disk.is_system = flag;
            assert!(validate_transport(&disk, &legacy, |_, _| panic!("system disk")).is_err());
        }
    }

    #[test]
    fn eject_checks_every_member_even_when_selected_disk_is_usb() {
        let legacy = LegacyDisk::default();
        let mut disk = Disk {
            bus_type: Some(USB_BUS),
            is_boot: Some(false),
            ..Default::default()
        };
        assert!(validate_member(&disk, &legacy).is_err());
        disk.is_system = Some(false);
        assert!(validate_member(&disk, &legacy).is_ok());
        disk.is_boot = Some(true);
        assert!(validate_member(&disk, &legacy).is_err());
        disk.is_boot = Some(false);
        disk.bus_type = Some(17);
        assert!(validate_member(&disk, &legacy).is_err());
        let stale = LegacyDisk {
            interface_type: Some("USB".into()),
            ..Default::default()
        };
        for bus in [3, 8, 11, 14, 17, u16::MAX] {
            disk.bus_type = Some(bus);
            assert!(validate_member(&disk, &stale).is_err());
        }
    }

    #[test]
    fn uasp_transport_is_not_inferred_from_scsi_name_alone() {
        let node = pnp::Node {
            id: r"SCSI\DISK&VEN_READER\1".into(),
            uasp: false,
            problem: Some(0),
            container: Some("valid".into()),
            names: vec!["SD Reader".into()],
            ancestors: vec![],
            eject_id: String::new(),
            usb: true,
        };
        let mut warnings = Vec::new();
        let disk = Disk {
            number: Some(2),
            bus_type: Some(USB_BUS),
            ..Default::default()
        };
        let device = member(Some(2), Some(&disk), None, Some(&node), None, &mut warnings);
        assert_eq!(device.bus_type, "USB");
        assert_eq!(device.device_kind, "card_reader");
        let node = pnp::Node {
            uasp: true,
            problem: None,
            ..node
        };
        let result = member(Some(2), Some(&disk), None, Some(&node), None, &mut warnings);
        assert_eq!(result.bus_type, "USB (UASP)");
        assert!(result.problem_code.is_none());
        assert!(!warnings.is_empty());
    }

    #[test]
    #[ignore = "Read-only correlation of the Windows volume. Never calls eject or repair."]
    fn native_read_only_smoke_system_mapping() {
        let letter = std::env::var("SystemDrive").unwrap();
        let data = inventory(true).expect("storage inventory unavailable");
        assert!(
            data.warnings.is_empty(),
            "provider failure: {:?}",
            data.warnings
        );
        let number = query_drive_disk_number(&letter).expect("system drive IOCTL");
        let disk = data.disks.get(&number).expect("MSFT_Disk mapping");
        let legacy = data.legacy.get(&number).expect("Win32_DiskDrive mapping");
        let partitions = data.partitions.as_deref().expect("MSFT_Partition mapping");
        assert!(owned_letters(number, partitions).contains(&letter.to_ascii_uppercase()));
        assert!(unique_partition_map(number, partitions));
        assert!(disk.is_boot == Some(true) || disk.is_system == Some(true));
        assert!(validate_member(disk, legacy).is_err());
        let node = legacy
            .pnp_id
            .as_deref()
            .and_then(pnp::inspect)
            .expect("PnP mapping");
        let live_disk = disk_instance_id(number).expect("disk device interface");
        assert!(node.id.eq_ignore_ascii_case(&live_disk));
        assert!(node.problem.is_some());
        assert!(disk.operational_status.is_some());
        eprintln!("Storage smoke: volume, partition, disk, live PnP identity and protected-disk guard verified");
    }

    #[test]
    #[ignore = "Read-only Windows inventory, explicitly run on a host"]
    fn native_read_only_smoke() {
        let report = super::super::diagnose_uncached().expect("USB diagnostic failed");
        eprintln!(
            "USB smoke: devices={} drives={} slots={} topology_error={:?} bitlocker_error={}",
            report.devices.len(),
            report.drives.len(),
            report.devices.iter().map(|d| d.slots.len()).sum::<usize>(),
            report.topology_error,
            report.bitlocker_error.is_some()
        );
        assert!(report.complete);
        assert!(
            report.service_error.is_none(),
            "USB service query incomplete"
        );
        assert!(
            report.topology_error.is_none(),
            "native topology incomplete"
        );
        for device in report.devices {
            assert!(!device.slots.is_empty());
            for letter in device.volume_letters {
                assert!(report.drives.iter().any(|d| d.letter == letter));
            }
        }
    }
}
