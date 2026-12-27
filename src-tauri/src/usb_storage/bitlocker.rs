//! Read-only BitLocker evidence for inaccessible volumes with media.

use super::{normalize_drive_letter, valid_volume_id, volume_identity, UsbDrive};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::QueryDosDeviceW;
use wmi::{AuthLevel, WMIConnection, WMIError};

const NAMESPACE: &str = r"ROOT\CIMV2\Security\MicrosoftVolumeEncryption";

#[derive(Deserialize)]
struct Volume {
    #[serde(rename = "DeviceID")]
    id: String,
    #[serde(rename = "DriveLetter")]
    letter: String,
}

impl Volume {
    // DeviceID is the documented key. Use the verified GUID in this local
    // namespace even if WMI omits __PATH or reports an obsolete object path.
    fn instance(&self) -> Option<String> {
        valid_volume_id(&self.id).then(|| {
            format!(
                r#"Win32_EncryptableVolume.DeviceID="{}""#,
                self.id.replace('\\', r"\\")
            )
        })
    }
}

#[derive(Deserialize)]
struct LockStatus {
    #[serde(rename = "ReturnValue")]
    result: u32,
    #[serde(rename = "LockStatus")]
    status: Option<u32>,
}

impl LockStatus {
    fn locked(self) -> Result<bool, String> {
        match (self.result, self.status) {
            (0, Some(1)) => Ok(true),
            (0, Some(0)) => Ok(false),
            (0, _) => Err("GetLockStatus returned no recognized lock state".into()),
            (code, _) => Err(format!("GetLockStatus failed (0x{code:08X})")),
        }
    }
}

fn provider_error(error: WMIError) -> String {
    match error {
        WMIError::HResultError { hres } => {
            let reason = match hres as u32 {
                0x80070005 | 0x80041003 => "access denied",
                0x8004100E | 0x80041010 | 0x80041011 => "provider unavailable",
                _ => "provider query failed",
            };
            format!("BitLocker {reason} (0x{hres:08X})")
        }
        _ => "BitLocker provider returned invalid data".into(),
    }
}

// QueryDosDevice returns a multi-string. Only the first mapping is current.
fn dos_target(name: &str) -> Option<String> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut buffer = [0u16; 1024];
    let size = unsafe { QueryDosDeviceW(PCWSTR(wide.as_ptr()), Some(&mut buffer)) };
    let end = buffer[..size as usize].iter().position(|&unit| unit == 0)?;
    String::from_utf16(&buffer[..end])
        .ok()
        .filter(|path| !path.is_empty())
}

fn volume_alias(id: &str) -> &str {
    id.trim_start_matches(r"\\?\").trim_end_matches('\\')
}

pub(super) fn unlock_target_matches(letter: &str, expected: &str) -> bool {
    matches_unlock_binding(
        &format!("{letter}:"),
        expected,
        volume_identity(letter),
        dos_target,
    )
}

fn matches_unlock_binding(
    letter: &str,
    expected: &str,
    current: Option<String>,
    resolve: impl Fn(&str) -> Option<String>,
) -> bool {
    if !valid_volume_id(expected) {
        return false;
    }
    if let Some(id) = current {
        return id.eq_ignore_ascii_case(expected);
    }
    // Only for opening Explorer. Destructive actions still require an
    // independently readable Mount Manager identity.
    resolve(volume_alias(expected))
        .is_some_and(|path| !path.is_empty() && resolve(letter).as_ref() == Some(&path))
}

fn select_volume<'a>(
    volumes: &'a [Volume],
    letter: &str,
    expected_id: Option<&str>,
) -> Result<&'a Volume, String> {
    let mut rows = volumes
        .iter()
        .filter(|v| v.letter.eq_ignore_ascii_case(letter));
    let volume = rows.next().ok_or("no matching BitLocker volume")?;
    if rows.next().is_some() {
        return Err("ambiguous BitLocker volume".into());
    }
    if !valid_volume_id(&volume.id)
        || expected_id.is_some_and(|id| !volume.id.eq_ignore_ascii_case(id))
    {
        return Err("BitLocker volume identity changed or unavailable".into());
    }
    Ok(volume)
}

#[derive(Debug, Eq, PartialEq)]
enum Binding {
    Guid(String),
    Native { alias: String, path: String },
}

impl Binding {
    fn matches(&self, letter: &str) -> bool {
        self.matches_snapshot(letter, volume_identity(letter).as_deref(), dos_target)
    }

    fn matches_snapshot(
        &self,
        letter: &str,
        current: Option<&str>,
        resolve: impl Fn(&str) -> Option<String>,
    ) -> bool {
        match self {
            Self::Guid(id) => current.is_some_and(|now| now.eq_ignore_ascii_case(id)),
            Self::Native { alias, path } => {
                // The GUID can become readable while WMI is busy. Do not
                // trust old DOS links over a new, conflicting mount.
                current.is_none_or(|now| volume_alias(now).eq_ignore_ascii_case(alias))
                    && resolve(alias).as_ref() == Some(path)
                    && resolve(letter).as_ref() == Some(path)
            }
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Reading {
    binding: Binding,
    locked: bool,
}

type Readings = BTreeMap<String, Reading>;

fn read_lock(
    wmi: &WMIConnection,
    volumes: &[Volume],
    letter: &str,
    expected: Option<&str>,
    original_path: Option<&str>,
) -> Result<Reading, String> {
    let volume = select_volume(volumes, letter, expected)?;
    // A locked mount can lack a volume GUID in the initial Win32 snapshot.
    // In that case the WMI GUID and the drive letter must both resolve to the
    // same NT device captured before the query, never just the same letter.
    let binding = if let Some(id) = expected {
        Binding::Guid(id.to_owned())
    } else {
        let alias = volume_alias(&volume.id);
        Binding::Native {
            alias: alias.to_owned(),
            path: original_path
                .ok_or("volume device path unavailable")?
                .to_owned(),
        }
    };
    if !binding.matches(letter) {
        return Err("volume changed or identity could not be verified".into());
    }
    let object = volume
        .instance()
        .ok_or("invalid BitLocker volume identity")?;
    let result: LockStatus = wmi
        .exec_method(&object, "GetLockStatus", None)
        .map_err(provider_error)?
        .ok_or("GetLockStatus did not return a result")?
        .into_desr()
        .map_err(provider_error)?;
    let locked = result.locked()?;
    if !binding.matches(letter) {
        return Err("volume changed while reading BitLocker lock status".into());
    }
    Ok(Reading { binding, locked })
}

type Targets = BTreeMap<String, Option<String>>;

enum Evidence {
    Volume(String, Result<Reading, String>),
    Incomplete(String),
    Failed(String),
}

fn query(
    targets: Targets,
    sender: &mpsc::Sender<Evidence>,
    deadline: Instant,
) -> Result<(), String> {
    let check_time = || {
        if Instant::now() < deadline {
            Ok(())
        } else {
            Err("BitLocker query timed out")
        }
    };
    check_time()?;
    // A blocked COM call can outlive its caller. Never accumulate workers or
    // stall other WMI namespaces while a previous provider call is hung.
    static BUSY: Mutex<()> = Mutex::new(());
    let _guard = BUSY.try_lock().map_err(|_| "BitLocker provider busy")?;
    let original: BTreeMap<_, _> = targets
        .iter()
        .filter(|(_, id)| id.is_none())
        .filter_map(|(letter, _)| dos_target(letter).map(|path| (letter.clone(), path)))
        .collect();
    check_time()?;
    let wmi = WMIConnection::with_namespace_path(NAMESPACE).map_err(provider_error)?;
    check_time()?;
    wmi.set_proxy_blanket(AuthLevel::PktPrivacy)
        .map_err(provider_error)?;
    let filter = targets
        .keys()
        .map(|letter| format!("DriveLetter='{letter}'"))
        .collect::<Vec<_>>()
        .join(" OR ");
    check_time()?;
    let rows = wmi
        .exec_query(format!(
            "SELECT DeviceID, DriveLetter FROM Win32_EncryptableVolume WHERE {filter}"
        ))
        .map_err(provider_error)?;
    check_time()?;
    let mut volumes = Vec::new();
    let mut row_error = None;
    for row in rows {
        check_time()?;
        let item = match row {
            Ok(item) => item,
            Err(error) => {
                // WMI may keep returning the same HRESULT on Next().
                row_error = Some(provider_error(error));
                break;
            }
        };
        match item.into_desr::<Volume>() {
            Ok(volume) => volumes.push(volume),
            Err(error) => {
                row_error.get_or_insert_with(|| provider_error(error));
            }
        }
    }
    // A late enumeration error must survive even when all requested letters
    // appeared before it. Keep independently verified results for other rows.
    if row_error.is_some_and(|error| sender.send(Evidence::Incomplete(error)).is_err()) {
        return Ok(());
    }
    for (letter, expected) in targets {
        check_time()?;
        let state = read_lock(
            &wmi,
            &volumes,
            &letter,
            expected.as_deref(),
            original.get(&letter).map(String::as_str),
        );
        check_time()?;
        if sender.send(Evidence::Volume(letter, state)).is_err() {
            break;
        }
    }
    Ok(())
}

fn inspect(targets: Targets, timeout: Duration) -> (Readings, Vec<String>) {
    let count = targets.len();
    if count == 0 {
        return Default::default();
    }
    let start = Instant::now();
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("bitlocker-query".into())
        .spawn(move || {
            if let Err(error) = query(targets, &sender, start + timeout) {
                let _ = sender.send(Evidence::Failed(error));
            }
        });
    if let Err(error) = worker {
        return (
            Readings::new(),
            vec![format!("BitLocker worker unavailable: {error}")],
        );
    }
    collect_evidence(receiver, count, timeout.saturating_sub(start.elapsed()))
}

fn collect_evidence(
    receiver: mpsc::Receiver<Evidence>,
    count: usize,
    timeout: Duration,
) -> (Readings, Vec<String>) {
    let start = Instant::now();
    let mut readings = Readings::new();
    let mut errors = Vec::new();
    let mut remaining = count;
    while remaining != 0 {
        match receiver.recv_timeout(timeout.saturating_sub(start.elapsed())) {
            Ok(Evidence::Volume(letter, result)) => {
                remaining -= 1;
                match result {
                    Ok(reading) => {
                        readings.insert(letter, reading);
                    }
                    Err(error) => errors.push(format!("{letter} {error}")),
                }
            }
            Ok(Evidence::Incomplete(error)) => {
                errors.push(format!("BitLocker enumeration incomplete: {error}"))
            }
            Ok(Evidence::Failed(error)) => {
                errors.push(error);
                break;
            }
            Err(error) => {
                errors.push(match error {
                    mpsc::RecvTimeoutError::Timeout => "BitLocker query timed out".into(),
                    mpsc::RecvTimeoutError::Disconnected => "BitLocker worker stopped".into(),
                });
                break;
            }
        }
    }
    (readings, errors)
}

pub(super) fn refresh(drives: &mut [UsbDrive], candidates: &[String]) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let targets = drives
        .iter()
        .filter(|drive| drive.access_state == "unavailable")
        .filter_map(|drive| {
            let letter = normalize_drive_letter(&drive.letter).ok()?;
            candidates
                .contains(&letter)
                .then(|| (format!("{letter}:"), drive.volume_id.clone()))
        })
        .collect();
    let timeout = Duration::from_secs(crate::settings::get().system_query_timeout_secs);
    let (readings, errors) = inspect(targets, timeout);
    apply_readings(drives, readings, errors, Binding::matches)
}

fn apply_readings(
    drives: &mut [UsbDrive],
    readings: Readings,
    mut errors: Vec<String>,
    is_current: impl Fn(&Binding, &str) -> bool,
) -> Option<String> {
    for drive in drives {
        if drive.access_state != "unavailable" {
            continue;
        }
        drive.unlock_volume_id = None;
        let Some(reading) = readings.get(&drive.letter.to_ascii_uppercase()) else {
            continue;
        };
        // Another volume may have stalled the provider after this row arrived.
        let same_snapshot = match (&reading.binding, &drive.volume_id) {
            (Binding::Guid(id), Some(snapshot)) => id.eq_ignore_ascii_case(snapshot),
            (Binding::Native { .. }, None) => true,
            _ => false,
        };
        if !same_snapshot || !is_current(&reading.binding, &drive.letter) {
            drive.volume_id = None;
            errors.push(format!(
                "{} changed while waiting for BitLocker evidence",
                drive.letter
            ));
        } else if reading.locked {
            // An unlocked volume can still be unavailable for unrelated reasons.
            drive.access_state = "locked".into();
            drive.unlock_volume_id = Some(match &reading.binding {
                Binding::Guid(id) => id.clone(),
                Binding::Native { alias, .. } => format!(r"\\?\{alias}\"),
            });
        }
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = r"\\?\Volume{11111111-2222-3333-4444-555555555555}\";

    fn reading(locked: bool) -> Reading {
        Reading {
            binding: Binding::Guid(ID.into()),
            locked,
        }
    }

    fn inaccessible(letter: &str) -> UsbDrive {
        UsbDrive {
            letter: letter.into(),
            volume_id: Some(ID.into()),
            unlock_volume_id: None,
            format_snapshot: None,
            label: String::new(),
            size_gb: 0.0,
            free_gb: 0.0,
            filesystem: String::new(),
            access_state: "unavailable".into(),
            disk_number: None,
        }
    }

    #[test]
    fn unlock_requires_the_displayed_guid_or_matching_live_dos_links() {
        let mut drives = [inaccessible("E:"), inaccessible("F:")];
        drives[1].volume_id = None;
        let binding = Binding::Native {
            alias: volume_alias(ID).into(),
            path: "nt-volume".into(),
        };
        let readings = BTreeMap::from([(
            "F:".into(),
            Reading {
                binding,
                locked: true,
            },
        )]);
        assert!(apply_readings(&mut drives, readings, vec![], |_, _| true).is_none());
        assert_eq!(drives[0].unlock_volume_id, None);
        assert_eq!(drives[1].unlock_volume_id.as_deref(), Some(ID));
        assert_eq!(drives[1].volume_id, None);
        let links =
            |name: &str| (name == "F:" || name == volume_alias(ID)).then(|| "nt-volume".to_owned());
        assert!(matches_unlock_binding("F:", ID, None, links));
        assert!(!matches_unlock_binding("E:", ID, None, links));
        assert!(!matches_unlock_binding("F:", ID, None, |_| None));
        assert!(!matches_unlock_binding("F:", ID, None, |n| Some(
            n.to_owned()
        )));
        assert!(!matches_unlock_binding("F:", "F:", None, |_| panic!()));
        assert!(!matches_unlock_binding(
            "F:",
            ID,
            Some(ID.replace('1', "9")),
            links
        ));
        assert!(matches_unlock_binding(
            "F:",
            ID,
            Some(ID.into()),
            |_| panic!()
        ));
    }

    #[test]
    fn only_successful_lock_status_is_evidence() {
        let read = |result, status| LockStatus { result, status }.locked();
        assert_eq!(read(0, Some(1)), Ok(true));
        assert_eq!(read(0, Some(0)), Ok(false));
        assert!(read(0, None).is_err());
        assert!(read(0, Some(2)).is_err());
        assert!(read(0x80070005, Some(1)).is_err());
    }

    #[test]
    fn lock_query_uses_only_the_local_validated_device_key() {
        for path in [
            None,
            Some(r"\\stale-host\root:Win32_EncryptableVolume.DeviceID=other"),
        ] {
            let mut row = serde_json::json!({"DriveLetter":"E:", "DeviceID":ID});
            if let Some(path) = path {
                row["__PATH"] = serde_json::json!(path);
            }
            let mut volume: Volume = serde_json::from_value(row).unwrap();
            assert_eq!(
                volume.instance().unwrap(),
                r#"Win32_EncryptableVolume.DeviceID="\\\\?\\Volume{11111111-2222-3333-4444-555555555555}\\""#
            );
            for invalid in ["", "E:", r"\\server\other", &format!("{ID}\"")] {
                volume.id = invalid.to_owned();
                assert!(volume.instance().is_none());
            }
        }
    }

    #[test]
    fn rejects_absent_ambiguous_or_reassigned_letters() {
        let row = || Volume {
            id: ID.into(),
            letter: "E:".into(),
        };
        assert!(select_volume(&[row()], "e:", Some(ID)).is_ok());
        assert!(select_volume(&[row()], "F:", None).is_err());
        assert!(select_volume(&[row(), row()], "E:", Some(ID)).is_err());
        assert!(select_volume(&[row()], "E:", Some(&ID.replace('1', "9"))).is_err());
    }

    #[test]
    fn already_expired_query_stops_before_device_or_provider_access() {
        let (tx, rx) = mpsc::channel();
        let targets = Targets::from([("E:".into(), None)]);
        let issue = query(targets, &tx, Instant::now()).unwrap_err();
        assert_eq!(issue, "BitLocker query timed out");
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn timeout_keeps_completed_volumes_and_access_errors() {
        let (tx, rx) = mpsc::channel();
        tx.send(Evidence::Volume("E:".into(), Ok(reading(true))))
            .unwrap();
        tx.send(Evidence::Volume("F:".into(), Ok(reading(false))))
            .unwrap();
        tx.send(Evidence::Volume("G:".into(), Err("access denied".into())))
            .unwrap();
        let (readings, errors) = collect_evidence(rx, 4, Duration::ZERO);
        assert_eq!(
            readings,
            Readings::from([("E:".into(), reading(true)), ("F:".into(), reading(false))])
        );
        assert_eq!(errors, ["G: access denied", "BitLocker query timed out"]);
    }

    #[test]
    fn enumeration_error_is_visible_even_with_a_complete_set_of_replies() {
        let (tx, rx) = mpsc::channel();
        tx.send(Evidence::Incomplete("invalid row".into())).unwrap();
        tx.send(Evidence::Volume("E:".into(), Ok(reading(true))))
            .unwrap();
        let (readings, errors) = collect_evidence(rx, 1, Duration::ZERO);
        let mut drives = [inaccessible("E:")];
        let issue = apply_readings(&mut drives, readings, errors, |_, _| true);
        assert!(issue.unwrap().contains("invalid row"));
        assert_eq!(drives[0].access_state, "locked");
    }

    #[test]
    fn provider_or_worker_failure_keeps_the_previous_reply_and_failed_drives_unknown() {
        for disconnected in [true, false] {
            let (tx, rx) = mpsc::channel();
            tx.send(Evidence::Volume("E:".into(), Ok(reading(true))))
                .unwrap();
            if !disconnected {
                tx.send(Evidence::Failed("provider unavailable".into()))
                    .unwrap();
            }
            drop(tx);
            let (readings, errors) = collect_evidence(rx, 2, Duration::from_secs(1));
            let mut drives = [inaccessible("E:"), inaccessible("F:")];
            let issue = apply_readings(&mut drives, readings, errors, |_, _| true);
            let expected = if disconnected {
                "worker stopped"
            } else {
                "provider unavailable"
            };
            assert!(issue.unwrap().contains(expected));
            assert_eq!(drives[0].access_state, "locked");
            assert_eq!(drives[1].access_state, "unavailable");
        }
    }

    #[test]
    fn lock_replies_require_both_snapshot_and_current_identity_even_if_unlocked() {
        for locked in [false, true] {
            for (same_snapshot, current) in [(true, false), (false, true), (true, true)] {
                let mut drives = [inaccessible("e:")];
                if !same_snapshot {
                    drives[0].volume_id = Some(ID.replace('1', "9"));
                }
                let readings = Readings::from([("E:".into(), reading(locked))]);
                let issue = apply_readings(&mut drives, readings, vec![], |_, _| current);
                let verified = same_snapshot && current;
                assert_eq!(issue.is_none(), verified);
                assert_eq!(drives[0].volume_id.is_some(), verified);
                assert_eq!(
                    drives[0].access_state,
                    if locked && verified {
                        "locked"
                    } else {
                        "unavailable"
                    }
                );
            }
        }
    }

    #[test]
    fn stale_letter_or_alias_cannot_inherit_lock_evidence() {
        let binding = Binding::Native {
            alias: "volume".into(),
            path: "original".into(),
        };
        assert!(binding.matches_snapshot("E:", None, |_| Some("original".into())));
        for changed in ["E:", "volume"] {
            assert!(
                !binding.matches_snapshot("E:", None, |name| (name != changed)
                    .then(|| "original".into()))
            );
            assert!(!binding.matches_snapshot("E:", None, |name| Some(
                if name == changed {
                    "replacement"
                } else {
                    "original"
                }
                .into()
            )));
        }
    }

    #[test]
    fn new_mount_manager_identity_overrides_stale_dos_links() {
        let native = Binding::Native {
            alias: volume_alias(ID).into(),
            path: "same-nt-path".into(),
        };
        let links = |_: &str| Some("same-nt-path".into());
        let replacement = ID.replace('1', "9");
        assert!(native.matches_snapshot("E:", None, links));
        assert!(native.matches_snapshot("E:", Some(ID), links));
        assert!(!native.matches_snapshot("E:", Some(&replacement), links));
        assert!(!native.matches_snapshot("E:", Some(ID), |_| None));
        let guid = Binding::Guid(ID.into());
        assert!(guid.matches_snapshot("E:", Some(ID), links));
        assert!(!guid.matches_snapshot("E:", Some(&replacement), links));
        assert!(!guid.matches_snapshot("E:", None, links));
    }

    #[test]
    #[ignore = "read-only local BitLocker provider probe"]
    fn native_read_only_smoke() {
        // Windows cannot be running from a locked volume. This is a read-only
        // probe of the provider contract, not a claim about attached USB media.
        let system = normalize_drive_letter(&std::env::var("SystemDrive").unwrap()).unwrap();
        let letter = format!("{system}:");
        let id = super::super::volume_identity(&letter);
        let (readings, errors) = inspect(
            Targets::from([(letter.clone(), id)]),
            Duration::from_secs(20),
        );
        assert!(
            !readings.values().any(|reading| reading.locked),
            "provider classified the running system volume as locked"
        );
        if let Some(error) = errors.first() {
            if error.contains("access denied") || error.contains("provider unavailable") {
                eprintln!("BitLocker smoke: {error}; live lock evidence unavailable");
                return;
            }
            panic!("BitLocker smoke incomplete: {error}");
        }
        assert!(readings.contains_key(&letter));
        eprintln!("BitLocker smoke: GetLockStatus succeeded");
    }
}
