//! Present storage nodes and their physical ancestry, including UASP disks
//! enumerated as SCSI. A disk's ancestry alone never authorizes a wider eject.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::mem::{size_of, size_of_val};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Child, CM_Get_DevNode_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_IDW,
    CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, CM_Get_Parent, CM_Get_Sibling,
    CM_Locate_DevNodeW, CM_DEVNODE_STATUS_FLAGS, CM_GETIDLIST_FILTER_PRESENT,
    CM_LOCATE_DEVNODE_NORMAL, CM_PROB, CR_BUFFER_SMALL, CR_NO_SUCH_DEVNODE, CR_SUCCESS,
    DN_HAS_PROBLEM, DN_STARTED, MAX_DEVICE_ID_LEN,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_Children, DEVPKEY_Device_ContainerId,
    DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName, DEVPKEY_Device_Service, DEVPROPTYPE,
    DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST,
};
use windows::Win32::Foundation::DEVPROPKEY;

#[derive(Clone, Debug)]
pub(super) struct Node {
    pub id: String,
    pub uasp: bool,
    pub problem: Option<u32>,
    pub container: Option<String>,
    pub names: Vec<String>,
    pub ancestors: Vec<String>,
    pub eject_id: String,
    pub usb: bool,
}

fn string_property(dev: u32, key: &DEVPROPKEY) -> Option<String> {
    read_text(dev, key, DEVPROP_TYPE_STRING, |units| {
        let end = units.iter().position(|&unit| unit == 0)?;
        let value = String::from_utf16(&units[..end]).ok()?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

fn read_text<T>(
    dev: u32,
    key: &DEVPROPKEY,
    expected: DEVPROPTYPE,
    parse: impl FnOnce(&[u16]) -> Option<T>,
) -> Option<T> {
    let mut kind = DEVPROPTYPE::default();
    let mut local = [0u16; 256];
    let mut bytes = size_of_val(&local) as u32;
    let mut extended;
    let mut buffer = &mut local[..];
    for _ in 0..2 {
        let result = unsafe {
            CM_Get_DevNode_PropertyW(
                dev,
                key,
                &mut kind,
                Some(buffer.as_mut_ptr().cast()),
                &mut bytes,
                0,
            )
        };
        if result == CR_SUCCESS && kind == expected && bytes % 2 == 0 {
            let units = buffer.get(..bytes as usize / 2)?;
            return parse(units);
        }
        if result != CR_BUFFER_SMALL || bytes > 65536 || bytes % 2 != 0 {
            break;
        }
        extended = vec![0u16; bytes as usize / 2];
        buffer = &mut extended;
    }
    None
}

fn container_key(guid: GUID) -> Option<String> {
    // The machine-wide system container is shared by unrelated built-in devices.
    match guid.to_u128() {
        0 | 0x00000000_0000_0000_ffff_ffffffffffff | u128::MAX => None,
        _ => Some(format!("{guid:?}").to_ascii_uppercase()),
    }
}

fn container_id(dev: u32) -> Option<String> {
    let mut guid = GUID::zeroed();
    let mut bytes = size_of::<GUID>() as u32;
    let mut kind = DEVPROPTYPE::default();
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            dev,
            &DEVPKEY_Device_ContainerId,
            &mut kind,
            Some((&raw mut guid).cast()),
            &mut bytes,
            0,
        )
    };
    if result == CR_SUCCESS && kind == DEVPROP_TYPE_GUID && bytes as usize == size_of::<GUID>() {
        container_key(guid)
    } else {
        None
    }
}

fn device_id(dev: u32) -> Option<String> {
    let mut buffer = [0u16; MAX_DEVICE_ID_LEN as usize];
    if unsafe { CM_Get_Device_IDW(dev, &mut buffer, 0) } != CR_SUCCESS {
        return None;
    }
    let end = buffer.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&buffer[..end])
        .ok()
        .map(|s| s.to_ascii_uppercase())
}

fn node_status(dev: u32) -> Option<(CM_DEVNODE_STATUS_FLAGS, u32)> {
    let mut flags = CM_DEVNODE_STATUS_FLAGS::default();
    let mut code = CM_PROB::default();
    let result = unsafe { CM_Get_DevNode_Status(&mut flags, &mut code, dev, 0) };
    if result != CR_SUCCESS || (flags.0 & DN_HAS_PROBLEM.0 != 0 && code.0 == 0) {
        return None;
    }
    Some((flags, code.0))
}

fn problem_code(dev: u32) -> Option<u32> {
    node_status(dev).map(|(_, code)| code)
}

fn collect_names(dev: u32, names: &mut Vec<String>) {
    for key in [
        DEVPKEY_Device_FriendlyName,
        DEVPKEY_Device_BusReportedDeviceDesc,
        DEVPKEY_Device_DeviceDesc,
    ] {
        if let Some(value) = string_property(dev, &key) {
            if !names.iter().any(|name| name.eq_ignore_ascii_case(&value)) {
                names.push(value);
            }
        }
    }
}

fn storage_service(service: &str) -> bool {
    matches!(service, "USBSTOR" | "UASPSTOR")
}

// A legacy USB hint can explain an unknown or SCSI bridge. It cannot
// override a positive identification of another bus (e.g. SATA or NVMe).
pub(super) fn compatible_usb_bus(bus_type: Option<u16>) -> bool {
    matches!(bus_type, None | Some(0 | 1 | 7))
}

pub(super) fn scsi_compatible(interface: Option<&str>) -> bool {
    let interface = interface.unwrap_or_default().trim();
    interface.is_empty()
        || interface.eq_ignore_ascii_case("Unknown")
        || interface.eq_ignore_ascii_case("SCSI")
}

// Some USB attached SCSI bridges report a SCSI bus to both storage providers.
// Only a live direct attachment to the Windows UAS driver can bridge that gap.
// The more permissive ancestry used by diagnostics is not an action permit.
struct TransportNode {
    id: String,
    service: String,
}

fn active_transport(dev: u32) -> Option<TransportNode> {
    let (flags, code) = node_status(dev)?;
    if flags.0 & DN_STARTED.0 == 0 || code != 0 {
        return None;
    }
    Some(TransportNode {
        id: device_id(dev)?,
        service: string_property(dev, &DEVPKEY_Device_Service)?,
    })
}

fn direct_uasp(
    id: &str,
    bus_type: Option<u16>,
    lookup: impl FnOnce() -> Option<(TransportNode, TransportNode)>,
) -> bool {
    // MSFT_Disk.BusType 0 = unknown, 1 = SCSI. Never override a conflicting bus.
    if !matches!(bus_type, None | Some(0 | 1)) {
        return false;
    }
    let Some((disk, controller)) = lookup() else {
        return false;
    };
    disk.id.starts_with(r"SCSI\DISK")
        && disk.id.eq_ignore_ascii_case(id)
        && disk.service.eq_ignore_ascii_case("disk")
        && controller.id.starts_with(r"USB\VID_")
        && controller.service.eq_ignore_ascii_case("UASPSTOR")
}

pub(super) fn verified_uasp_disk(id: &str, bus_type: Option<u16>) -> bool {
    direct_uasp(id, bus_type, || {
        let dev = locate(id)?;
        let disk = active_transport(dev)?;
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, dev, 0) } != CR_SUCCESS {
            return None;
        }
        Some((disk, active_transport(parent)?))
    })
}

fn parent_allowed(id: &str, service: &str) -> bool {
    // USB hubs can have ordinary VID/PID paths as well. Require positive
    // storage/composite service evidence before considering a parent target.
    if id.starts_with("USB\\VID_") {
        return storage_service(service) || service == "USBCCGP";
    }
    (id.starts_with("USBSTOR\\") || id.starts_with("SCSI\\"))
        && (storage_service(service) || service == "DISK")
}

// A USBCCGP parent may also expose a keyboard, camera or NIC. A shared
// container alone cannot authorize ejecting those unrelated functions.
fn storage_children(
    units: &[u16],
    current: &str,
    mut is_storage: impl FnMut(&str) -> bool,
) -> Option<()> {
    let children = units.strip_suffix(&[0, 0])?;
    let mut found = false;
    for raw in children.split(|&unit| unit == 0) {
        let id = String::from_utf16(raw).ok()?.to_ascii_uppercase();
        if !id.starts_with("USB\\VID_") || !is_storage(&id) {
            return None;
        }
        found |= id == current;
    }
    found.then_some(())
}

fn storage_composite(parent: u32, dev: u32, container: &str) -> bool {
    let Some(current) = device_id(dev) else {
        return false;
    };
    read_text(
        parent,
        &DEVPKEY_Device_Children,
        DEVPROP_TYPE_STRING_LIST,
        |units| {
            storage_children(units, &current, |id| {
                let Some(child) = locate(id) else {
                    return false;
                };
                let mut actual_parent = 0;
                (unsafe { CM_Get_Parent(&mut actual_parent, child, 0) == CR_SUCCESS })
                    && actual_parent == parent
                    && container_id(child).as_deref() == Some(container)
                    && string_property(child, &DEVPKEY_Device_Service)
                        .is_some_and(|service| storage_service(&service.to_ascii_uppercase()))
            })
        },
    )
    .is_some()
}

fn locate(id: &str) -> Option<u32> {
    if id.is_empty() || id.contains('\0') {
        return None;
    }
    let wide: Vec<_> = id.encode_utf16().chain([0]).collect();
    let mut dev = 0;
    (unsafe { CM_Locate_DevNodeW(&mut dev, PCWSTR(wide.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) }
        == CR_SUCCESS)
        .then_some(dev)
}

fn inspect_present(id: String, storage_only: bool) -> Option<Node> {
    let mut dev = locate(&id)?;
    let service = string_property(dev, &DEVPKEY_Device_Service)
        .unwrap_or_default()
        .to_ascii_uppercase();
    if storage_only && id.starts_with("USB\\VID_") && !storage_service(&service) {
        return None;
    }
    let problem = problem_code(dev);
    if matches!(problem, Some(45 | 47)) {
        return None;
    }
    let mut node = Node {
        usb: id.starts_with("USBSTOR\\") || storage_service(&service),
        eject_id: id.clone(),
        id,
        uasp: service == "UASPSTOR",
        problem,
        container: container_id(dev),
        names: Vec::new(),
        ancestors: Vec::new(),
    };
    collect_names(dev, &mut node.names);
    let mut contiguous = node.container.is_some();
    for _ in 0..8 {
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, dev, 0) } != CR_SUCCESS {
            break;
        }
        let Some(parent_id) = device_id(parent) else {
            break;
        };
        if parent_id == node.id
            || node.ancestors.contains(&parent_id)
            || !(parent_id.starts_with("USB\\VID_")
                || parent_id.starts_with("USBSTOR\\")
                || parent_id.starts_with("SCSI\\"))
        {
            break;
        }
        let service = string_property(parent, &DEVPKEY_Device_Service)
            .unwrap_or_default()
            .to_ascii_uppercase();
        node.uasp |= service == "UASPSTOR";
        node.usb |= parent_id.starts_with("USBSTOR\\")
            || parent_id.starts_with("USB\\VID_")
            || storage_service(&service);
        // An unknown or different container permanently ends the eject chain.
        // Continue walking for diagnostic association only.
        contiguous = contiguous
            && parent_allowed(&parent_id, &service)
            && container_id(parent) == node.container
            && (service != "USBCCGP"
                || node
                    .container
                    .as_deref()
                    .is_some_and(|container| storage_composite(parent, dev, container)));
        if contiguous {
            node.eject_id.clone_from(&parent_id);
            collect_names(parent, &mut node.names);
        }
        node.ancestors.push(parent_id);
        dev = parent;
    }
    (!storage_only || node.usb).then_some(node)
}

pub(super) fn inspect(id: &str) -> Option<Node> {
    inspect_present(id.to_ascii_uppercase(), false)
}

// WMI can omit a LUN entirely. Before asking PnP to eject an ancestor,
// account for every child under each intervening controller, stopping at
// the verified disk/optical leaves (volumes are checked separately).
#[derive(Debug)]
pub(super) struct RemovalScope {
    root: String,
    container: String,
    children: BTreeMap<String, BTreeSet<String>>,
}

impl RemovalScope {
    pub(super) fn from_members(selected: &Node, others: &[Node]) -> Option<Self> {
        let root = &selected.eject_id;
        let container = selected.container.clone()?;
        let mut parents = BTreeMap::new();
        for member in std::iter::once(selected).chain(others) {
            if &member.eject_id != root
                || &member.id == root
                || member.container != selected.container
            {
                return None;
            }
            let mut child = &member.id;
            for parent in &member.ancestors {
                // A reused interface or contradictory snapshots must not form
                // two different removal paths for the same node.
                if child == parent
                    || parents
                        .insert(child, parent)
                        .is_some_and(|old| old != parent)
                {
                    return None;
                }
                child = parent;
                if child == root {
                    break;
                }
            }
            if child != root {
                return None;
            }
        }
        let mut children = BTreeMap::<String, BTreeSet<String>>::new();
        for (child, parent) in parents {
            children
                .entry(parent.clone())
                .or_default()
                .insert(child.clone());
        }
        Some(Self {
            root: root.clone(),
            container,
            children,
        })
    }

    // A controller can vanish along with its last successfully removed child.
    fn can_be_absent(&self, id: &str, removed: &HashSet<String>) -> bool {
        match self.children.get(id) {
            None => removed.contains(id),
            Some(children) => children
                .iter()
                .all(|child| self.can_be_absent(child, removed)),
        }
    }

    fn matches(
        &self,
        removed: &HashSet<String>,
        mut query: impl FnMut(&str) -> Option<BTreeSet<String>>,
    ) -> bool {
        let mut pending = vec![&self.root];
        while let Some(parent) = pending.pop() {
            let expected = &self.children[parent];
            let Some(actual) = query(parent) else {
                return false;
            };
            if !actual.is_subset(expected) {
                return false;
            }
            for child in expected {
                if !actual.contains(child) {
                    if !self.can_be_absent(child, removed) {
                        return false;
                    }
                } else if self.children.contains_key(child) {
                    pending.push(child);
                }
            }
        }
        true
    }

    pub(super) fn revalidate(&self, removed: &HashSet<String>) -> bool {
        self.matches(removed, |parent| live_children(parent, &self.container))
    }
}

fn live_children(parent_id: &str, container: &str) -> Option<BTreeSet<String>> {
    let parent = locate(parent_id)?;
    let service = string_property(parent, &DEVPKEY_Device_Service)?.to_ascii_uppercase();
    if !parent_allowed(parent_id, &service) || container_id(parent).as_deref() != Some(container) {
        return None;
    }
    let mut children = BTreeSet::new();
    let mut child = 0;
    let mut status = unsafe { CM_Get_Child(&mut child, parent, 0) };
    while status == CR_SUCCESS {
        let mut owner = 0;
        if unsafe { CM_Get_Parent(&mut owner, child, 0) } != CR_SUCCESS
            || owner != parent
            || container_id(child).as_deref() != Some(container)
            || !children.insert(device_id(child)?)
        {
            return None;
        }
        let previous = child;
        status = unsafe { CM_Get_Sibling(&mut child, previous, 0) };
    }
    (status == CR_NO_SUCH_DEVNODE && device_id(parent)?.eq_ignore_ascii_case(parent_id))
        .then_some(children)
}

fn possible_storage(id: &str) -> bool {
    id.starts_with("USBSTOR\\") || id.starts_with("USB\\VID_") || id.starts_with("SCSI\\DISK")
}

pub(super) fn present_storage_nodes() -> Result<Vec<Node>, String> {
    let flags = CM_GETIDLIST_FILTER_PRESENT;
    // The list can grow between sizing and reading during a hot plug.
    for _ in 0..3 {
        let mut length = 0;
        let status = unsafe { CM_Get_Device_ID_List_SizeW(&mut length, PCWSTR::null(), flags) };
        if status != CR_SUCCESS || length == 0 {
            return Err(format!("CM_Get_Device_ID_List_SizeW failed: {}", status.0));
        }
        let mut list = vec![0u16; length as usize];
        let status = unsafe { CM_Get_Device_ID_ListW(PCWSTR::null(), &mut list, flags) };
        if status == CR_BUFFER_SMALL {
            continue;
        }
        if status != CR_SUCCESS {
            return Err(format!("CM_Get_Device_ID_ListW failed: {}", status.0));
        }
        let nodes = list
            .split(|&unit| unit == 0)
            .take_while(|id| !id.is_empty())
            .filter_map(|id| String::from_utf16(id).ok())
            .map(|id| id.to_ascii_uppercase())
            .filter(|id| possible_storage(id))
            .filter_map(|id| inspect_present(id, true))
            .collect();
        return Ok(nodes);
    }
    Err("USB device list changed repeatedly during enumeration".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_machine_wide_and_placeholder_containers() {
        for value in [0, 0x00000000_0000_0000_ffff_ffffffffffff, u128::MAX] {
            assert_eq!(container_key(GUID::from_u128(value)), None);
        }
        assert_eq!(
            container_key(GUID::from_u128(0x9aaabcde_1234_abcd_9876_123456789abc)).as_deref(),
            Some("9AAABCDE-1234-ABCD-9876-123456789ABC")
        );
    }

    #[test]
    fn storage_fallback_excludes_optical_and_root_nodes() {
        assert!(possible_storage(r"SCSI\DISK&VEN_SAMPLE\1"));
        assert!(possible_storage(r"USBSTOR\DISK&VEN_SAMPLE\2"));
        assert!(!possible_storage(r"SCSI\CDROM&VEN_SAMPLE\3"));
        assert!(!possible_storage(r"USB\ROOT_HUB30\1"));
        assert!(!possible_storage(r"PCI\VEN_1234\1"));
    }

    #[test]
    fn composite_eject_requires_a_complete_storage_only_function_list() {
        let disk = r"USB\VID_1234&PID_4321&MI_00\1";
        let sibling = r"USB\VID_1234&PID_4321&MI_01\2";
        let list: Vec<_> = format!("{disk}\0{sibling}\0\0").encode_utf16().collect();
        assert!(storage_children(&list, disk, |_| true).is_some());
        assert!(storage_children(&list, disk, |id| id != sibling).is_none());
        assert!(storage_children(&list, r"USB\VID_1234\STALE", |_| true).is_none());
        assert!(storage_children(&list[..list.len() - 1], disk, |_| true).is_none());
        for invalid in ["", "PCI\\VEN_DISK", "USB\\ROOT_HUB30", "\0USB\\VID_1"] {
            let malformed: Vec<_> = format!("{disk}\0{invalid}\0\0").encode_utf16().collect();
            assert!(storage_children(&malformed, disk, |_| true).is_none());
        }
        let mut corrupted = list;
        corrupted[0] = 0xd800;
        assert!(storage_children(&corrupted, disk, |_| true).is_none());
    }

    #[test]
    fn wider_eject_checks_each_transport_including_luns_missing_from_wmi() {
        let member = |id: &str, branch: &str| Node {
            id: id.into(),
            uasp: true,
            problem: Some(0),
            container: Some("BOX".into()),
            names: vec![],
            ancestors: vec![branch.into(), "ROOT".into(), "HUB".into()],
            eject_id: "ROOT".into(),
            usb: true,
        };
        let disk = member("DATA", "MI_00");
        let aux = [member("NO_LETTER", "MI_00"), member("CD", "MI_01")];
        let scope = RemovalScope::from_members(&disk, &aux).unwrap();
        let mut actual = scope.children.clone();
        assert!(!actual.contains_key("HUB"));
        assert_eq!(actual["MI_00"].len(), 2);
        let removed = HashSet::new();
        assert!(scope.matches(&removed, |id| actual.get(id).cloned()));
        assert!(!scope.matches(&removed, |id| {
            (id != "MI_01").then(|| actual[id].clone())
        }));
        for (branch, unexpected) in [("MI_00", "MISSING_LUN"), ("ROOT", "HID"), ("MI_01", "DISK")] {
            actual.get_mut(branch).unwrap().insert(unexpected.into());
            assert!(!scope.matches(&removed, |id| actual.get(id).cloned()));
            actual.get_mut(branch).unwrap().remove(unexpected);
        }
        // A volume letter represents a child volume only, never the parent disk.
        actual.get_mut("MI_00").unwrap().remove("NO_LETTER");
        assert!(!scope.matches(&HashSet::from(["F:".into()]), |id| actual.get(id).cloned()));
        actual.get_mut("MI_00").unwrap().insert("NO_LETTER".into());
        actual.get_mut("ROOT").unwrap().remove("MI_01");
        assert!(!scope.matches(&removed, |id| actual.get(id).cloned()));
        let removed = HashSet::from(["CD".into()]);
        assert!(scope.matches(&removed, |id| actual.get(id).cloned()));
        actual.get_mut("ROOT").unwrap().remove("MI_00");
        assert!(
            !scope.matches(&HashSet::from(["CD".into(), "DATA".into()]), |id| actual
                .get(id)
                .cloned())
        );
    }

    #[test]
    fn contradictory_ancestry_never_authorizes_parent_ejection() {
        let selected = Node {
            id: "LUN0".into(),
            uasp: false,
            problem: Some(0),
            container: Some("BOX".into()),
            names: vec![],
            ancestors: vec!["USBSTOR".into(), "ROOT".into()],
            eject_id: "ROOT".into(),
            usb: true,
        };
        for parents in [
            vec!["USBSTOR", "OTHER", "ROOT"],
            vec!["LUN1", "ROOT"],
            vec!["OTHER"],
        ] {
            let mut other = selected.clone();
            other.id = "LUN1".into();
            other.ancestors = parents.into_iter().map(String::from).collect();
            assert!(RemovalScope::from_members(&selected, &[other]).is_none());
        }
    }

    #[test]
    fn scsi_storage_actions_need_a_live_direct_usb_controller() {
        let id = r"SCSI\DISK&VEN_SSD&PROD_DRIVE\5&123&0&000000";
        let parent = r"USB\VID_1234&PID_5678\1";
        let pair = |disk: &str, service: &str, controller: &str, driver: &str| {
            Some((
                TransportNode {
                    id: disk.into(),
                    service: service.into(),
                },
                TransportNode {
                    id: controller.into(),
                    service: driver.into(),
                },
            ))
        };
        for bus in [None, Some(0), Some(1)] {
            assert!(direct_uasp(id, bus, || pair(
                id, "Disk", parent, "UASPStor"
            )));
            assert!(!direct_uasp(id, bus, || None));
            for invalid in [
                pair(r"SCSI\DISK&VEN_OTHER\X", "Disk", parent, "UASPSTOR"),
                pair(id, "cdrom", parent, "UASPSTOR"),
                pair(id, "Disk", r"PCI\VEN_1234\1", "UASPSTOR"),
                pair(id, "Disk", parent, "USBHUB3"),
                pair(id, "Disk", parent, "USBCCGP"),
                pair(id, "Disk", parent, ""),
            ] {
                assert!(!direct_uasp(id, bus, || invalid));
            }
        }
        for bus in [3, 9, 10, 11, 14, 15, 16, 17, u16::MAX] {
            assert!(!direct_uasp(id, Some(bus), || panic!("conflicting bus")));
        }
    }

    #[test]
    fn explicit_non_scsi_transport_is_never_overridden() {
        for value in [None, Some(""), Some("unknown"), Some("ScSi")] {
            assert!(scsi_compatible(value));
        }
        for value in ["IDE", "iSCSI", "SD", "NVMe", "SAS"] {
            assert!(!scsi_compatible(Some(value)));
        }
    }

    #[test]
    fn usb_hub_or_unverified_parent_cannot_extend_an_eject() {
        let id = r"USB\VID_0123&PID_4567\1";
        assert!(parent_allowed(id, "UASPSTOR"));
        assert!(parent_allowed(id, "USBSTOR"));
        for service in ["USBHUB3", "USBHUB", "USBXHCI", ""] {
            assert!(!parent_allowed(id, service));
        }
        assert!(!parent_allowed(r"PCI\VEN_0123\1", "USBSTOR"));
    }
}
