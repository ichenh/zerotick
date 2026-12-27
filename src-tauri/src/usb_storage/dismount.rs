//! One-shot UAC helper. The elevated process only operates on a freshly resolved target.
use super::{
    resolve_eject_target, revalidate_target, safely_dismount_data_volumes, valid_volume_id,
    EjectTarget,
};
use crate::utils::elevated::{is_elevated, run_elevated_and_wait};
use std::ffi::OsString;
use std::fmt::Write;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

const COMMAND: &str = "--safe-dismount";
// Leave room for the command, drive letter and volume GUID in the Windows command line.
const MAX_IDENTITY: usize = 30_000;
// A normal app exit, a crash or a mismatched helper version must never indicate success.
const DONE: i32 = 0x5a10;
const CHANGED: i32 = 0x5a11;
const DENIED: i32 = 0x5a12;
const FLUSH: i32 = 0x5a13;
const LOCK: i32 = 0x5a14;
const DISMOUNT: i32 = 0x5a15;
const FAILED: i32 = 0x5a16;
const OPEN: i32 = 0x5a17;

type Outcome = Result<(), &'static str>;

pub(super) fn open_failure(code: windows::core::HRESULT) -> &'static str {
    use windows::core::HRESULT;
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_DEVICE_IN_USE, ERROR_DEVICE_NOT_CONNECTED, ERROR_DEVICE_REMOVED,
        ERROR_DEV_NOT_EXIST, ERROR_DRIVE_LOCKED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DRIVE,
        ERROR_LOCK_VIOLATION, ERROR_MEDIA_CHANGED, ERROR_NOT_READY, ERROR_NO_MEDIA_IN_DRIVE,
        ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    };
    if code == HRESULT::from_win32(ERROR_ACCESS_DENIED.0) {
        "permission_required"
    } else if [
        ERROR_LOCK_VIOLATION,
        ERROR_SHARING_VIOLATION,
        ERROR_DEVICE_IN_USE,
        ERROR_DRIVE_LOCKED,
    ]
    .iter()
    .any(|error| code == HRESULT::from_win32(error.0))
    {
        "lock"
    } else if [
        ERROR_FILE_NOT_FOUND,
        ERROR_PATH_NOT_FOUND,
        ERROR_DEVICE_NOT_CONNECTED,
        ERROR_DEVICE_REMOVED,
        ERROR_DEV_NOT_EXIST,
        ERROR_MEDIA_CHANGED,
        ERROR_NO_MEDIA_IN_DRIVE,
        ERROR_INVALID_DRIVE,
        ERROR_NOT_READY,
    ]
    .iter()
    .any(|error| code == HRESULT::from_win32(error.0))
    {
        "target_changed"
    } else {
        "open"
    }
}

// Pin the GUID handles and verify their actual owners before flushing any
// volume. A late mount-point reassignment must not redirect a dismount.
pub(super) fn lock_and_dismount<H>(
    target: &EjectTarget,
    mut check_time: impl FnMut() -> Outcome,
    mut open: impl FnMut(&str) -> Result<(H, String), &'static str>,
    verify_mounts: impl FnOnce() -> Outcome,
    mut flush: impl FnMut(&H) -> Outcome,
    mut lock: impl FnMut(&H) -> Outcome,
    mut dismount: impl FnMut(&H) -> Outcome,
) -> Outcome {
    if target.volume_ids.is_empty()
        || target.volume_ids.len() != target.volume_device_ids.len()
        || !target.volume_ids.iter().all(|id| valid_volume_id(id))
    {
        return Err("target_changed");
    }
    let mut handles = Vec::with_capacity(target.volume_ids.len());
    for (id, expected) in target.volume_ids.iter().zip(&target.volume_device_ids) {
        check_time()?;
        let (handle, owner) = open(id)?;
        if owner.is_empty() || !owner.eq_ignore_ascii_case(expected) {
            return Err("target_changed");
        }
        handles.push(handle);
    }
    check_time()?;
    verify_mounts()?;
    for handle in &handles {
        check_time()?;
        flush(handle)?;
        check_time()?;
        lock(handle)?;
    }
    // All locks remain held through the final dismount, including cleanup
    // after any error. A partial dismount has an unconfirmed outcome.
    for (index, handle) in handles.iter().enumerate() {
        check_time()?;
        if let Err(stage) = dismount(handle) {
            return Err(if index == 0 { stage } else { "helper_failed" });
        }
    }
    Ok(())
}

fn exit_code(result: Outcome) -> i32 {
    match result {
        Ok(()) => DONE,
        Err("target_changed") => CHANGED,
        Err("permission_required") => DENIED,
        Err("flush") => FLUSH,
        Err("lock") => LOCK,
        Err("dismount") => DISMOUNT,
        Err("open") => OPEN,
        Err(_) => FAILED,
    }
}

fn outcome(code: i32) -> Outcome {
    match code {
        DONE => Ok(()),
        CHANGED => Err("target_changed"),
        DENIED => Err("permission_required"),
        FLUSH => Err("flush"),
        LOCK => Err("lock"),
        DISMOUNT => Err("dismount"),
        OPEN => Err("open"),
        _ => Err("helper_failed"),
    }
}

fn valid_letter(letter: &str) -> bool {
    matches!(letter.as_bytes(), [b'A'..=b'Z'])
}

// Encode the exact bindings as one shell-safe argument. The child never deserializes
// caller-controlled device IDs or uses them as paths. They only constrain its own inventory.
fn identity(target: &EjectTarget) -> Option<String> {
    let count = target.volume_letters.len();
    if !(1..=26).contains(&count)
        || target.volume_ids.len() != count
        || target.volume_device_ids.len() != count
        || target.pnp_device_id.trim().is_empty()
        || target.storage_device_id.trim().is_empty()
        || !target.volume_device_ids[0].eq_ignore_ascii_case(&target.storage_device_id)
    {
        return None;
    }
    let mut bindings = Vec::with_capacity(count);
    let mut seen = std::collections::BTreeSet::new();
    for ((drive, volume), device) in target
        .volume_letters
        .iter()
        .zip(&target.volume_ids)
        .zip(&target.volume_device_ids)
    {
        if !drive.strip_suffix(':').is_some_and(valid_letter)
            || !valid_volume_id(volume)
            || !seen.insert(volume.to_ascii_uppercase())
            || device.trim().is_empty()
        {
            return None;
        }
        bindings.push((
            drive,
            volume.to_ascii_uppercase(),
            device.to_ascii_uppercase(),
        ));
    }
    bindings.sort_unstable();
    if bindings.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    let bytes = serde_json::to_vec(&(
        target.pnp_device_id.to_ascii_uppercase(),
        target.storage_device_id.to_ascii_uppercase(),
        bindings,
    ))
    .ok()?;
    if bytes.len() > MAX_IDENTITY / 2 {
        return None;
    }
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(encoded, "{byte:02x}").ok()?;
    }
    Some(encoded)
}

// GetTickCount64 shares a monotonic origin across the UAC boundary.
pub(super) fn before_deadline(until: u64) -> Outcome {
    let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    if until <= now || until - now > 90_000 {
        return Err("helper_failed");
    }
    Ok(())
}

fn parse_request(args: &[OsString]) -> Option<(&str, String, &str, u64)> {
    let [command, letter, volume, expected, until] = args else {
        return None;
    };
    let letter = letter.to_str()?;
    let volume = format!("{}\\", volume.to_str()?);
    let expected = expected.to_str()?;
    if command != COMMAND
        || !valid_letter(letter)
        || !valid_volume_id(&volume)
        || expected.is_empty()
        || expected.len() > MAX_IDENTITY
        || expected.len() % 2 != 0
        || !expected.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some((letter, volume, expected, until.to_str()?.parse().ok()?))
}

pub fn run_safe_dismount_helper_if_requested() -> Option<i32> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !args.iter().any(|arg| arg == COMMAND) {
        return None;
    }
    let Some((letter, volume, expected, until)) = parse_request(&args) else {
        return Some(CHANGED);
    };
    if before_deadline(until).is_err() {
        return Some(FAILED);
    }
    if !is_elevated() {
        return Some(DENIED);
    }
    let Ok(target) = resolve_eject_target(letter, &volume) else {
        return Some(CHANGED);
    };
    if identity(&target).as_deref() != Some(expected) || revalidate_target(&target).is_err() {
        return Some(CHANGED);
    }
    Some(exit_code(safely_dismount_data_volumes(&target, until)))
}

pub(super) fn safely_dismount_with_elevation(
    target: &EjectTarget,
    deadline: std::time::Instant,
) -> Outcome {
    let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    let until = now.saturating_add(
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u64,
    );
    before_deadline(until)?;
    let expected = identity(target).ok_or("target_changed")?;
    revalidate_target(target).map_err(|_| "target_changed")?;
    match safely_dismount_data_volumes(target, until) {
        Err("permission_required") if !is_elevated() => (),
        result => return result,
    }
    let letter = target.volume_letters[0].trim_end_matches(':');
    let volume = target.volume_ids[0].trim_end_matches('\\');
    before_deadline(until)?;
    // Hold the mutation lock until the confirmed helper exits, even after UI timeout.
    let args = format!("{COMMAND} {letter} {volume} {expected} {until}");
    outcome(run_elevated_and_wait(&args, SW_HIDE)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> EjectTarget {
        EjectTarget {
            scope: None,
            pnp_device_id: "USB\\Enclosure".into(),
            storage_device_id: "USBSTOR\\Disk1".into(),
            auxiliary_device_ids: vec![],
            volume_letters: vec!["G:".into(), "E:".into()],
            volume_ids: vec![
                r"\\?\Volume{12345678-1234-4321-abcd-123456789012}\".into(),
                r"\\?\Volume{12345678-1234-4321-abcd-123456789013}\".into(),
            ],
            volume_device_ids: vec!["USBSTOR\\Disk1".into(), "USBSTOR\\Disk2".into()],
        }
    }

    #[test]
    fn busy_or_missing_volumes_do_not_request_elevation() {
        use windows::core::HRESULT;
        use windows::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_DEVICE_IN_USE, ERROR_DEVICE_NOT_CONNECTED,
            ERROR_DEVICE_REMOVED, ERROR_DEV_NOT_EXIST, ERROR_DRIVE_LOCKED, ERROR_IO_DEVICE,
            ERROR_LOCK_VIOLATION, ERROR_MEDIA_CHANGED, ERROR_NOT_READY, ERROR_NO_MEDIA_IN_DRIVE,
            ERROR_SHARING_VIOLATION,
        };
        for (error, expected) in [
            (ERROR_ACCESS_DENIED, "permission_required"),
            (ERROR_SHARING_VIOLATION, "lock"),
            (ERROR_LOCK_VIOLATION, "lock"),
            (ERROR_DEVICE_IN_USE, "lock"),
            (ERROR_DRIVE_LOCKED, "lock"),
            (ERROR_DEV_NOT_EXIST, "target_changed"),
            (ERROR_DEVICE_REMOVED, "target_changed"),
            (ERROR_MEDIA_CHANGED, "target_changed"),
            (ERROR_NO_MEDIA_IN_DRIVE, "target_changed"),
            (ERROR_DEVICE_NOT_CONNECTED, "target_changed"),
            (ERROR_NOT_READY, "target_changed"),
            (ERROR_IO_DEVICE, "open"),
        ] {
            let reason = open_failure(HRESULT::from_win32(error.0));
            assert_eq!(reason, expected);
            assert_eq!(outcome(exit_code(Err(reason))), Err(expected));
        }
    }

    #[test]
    fn multi_volume_failures_stop_before_the_next_step_and_release_all_handles() {
        use std::{cell::RefCell, rc::Rc};
        let target = target();
        let steps = [
            "open",
            "open",
            "target_changed",
            "flush",
            "lock",
            "flush",
            "lock",
            "dismount",
            "dismount",
        ];
        // Fail or time out at every boundary, including the final dismount.
        for stop in 0..=steps.len() {
            for timeout in [false, true] {
                let live = Rc::new(());
                let trace = RefCell::new(Vec::new());
                let step = |stage| {
                    let mut events = trace.borrow_mut();
                    events.push(stage);
                    if !timeout && events.len() == stop + 1 {
                        Err(stage)
                    } else {
                        Ok(())
                    }
                };
                let result = lock_and_dismount(
                    &target,
                    || {
                        if timeout && trace.borrow().len() == stop {
                            Err("helper_failed")
                        } else {
                            Ok(())
                        }
                    },
                    |id| {
                        let index = trace.borrow().len();
                        assert_eq!(id, target.volume_ids[index]);
                        step("open")?;
                        Ok((
                            live.clone(),
                            target.volume_device_ids[index].to_ascii_lowercase(),
                        ))
                    },
                    || step("target_changed"),
                    |_| step("flush"),
                    |_| step("lock"),
                    |_| {
                        assert_eq!(Rc::strong_count(&live), 3);
                        step("dismount")
                    },
                );
                assert_eq!(Rc::strong_count(&live), 1);
                let count = (stop + usize::from(!timeout)).min(steps.len());
                assert_eq!(*trace.borrow(), steps[..count]);
                let expected = if stop == steps.len() {
                    Ok(())
                } else if timeout || stop == steps.len() - 1 {
                    Err("helper_failed")
                } else {
                    Err(steps[stop])
                };
                assert_eq!(result, expected);
            }
        }
    }

    #[test]
    fn actual_handle_owner_mismatch_prevents_all_writes() {
        let target = target();
        let result = lock_and_dismount(
            &target,
            || Ok(()),
            |_| Ok(((), target.storage_device_id.clone())),
            || panic!("second disk has been replaced"),
            |_| panic!("flush"),
            |_| panic!("lock"),
            |_| panic!("dismount"),
        );
        assert_eq!(result, Err("target_changed"));
    }

    #[test]
    fn helper_rejects_changed_bindings_even_with_the_same_first_volume() {
        let mut changed = target();
        let expected = identity(&changed).unwrap();
        changed.volume_device_ids[1].make_ascii_lowercase();
        assert_eq!(identity(&changed).unwrap(), expected);
        changed.volume_device_ids[1] = "USBSTOR\\OtherDisk".into();
        assert_ne!(identity(&changed).unwrap(), expected);
        changed = target();
        changed.volume_ids.swap(0, 1);
        assert_ne!(identity(&changed).unwrap(), expected);
        changed = target();
        changed.pnp_device_id.push('2');
        assert_ne!(identity(&changed).unwrap(), expected);
        changed = target();
        changed.volume_letters[1] = "G:".into();
        assert!(identity(&changed).is_none());
        changed = target();
        changed.volume_ids[1] = changed.volume_ids[0].clone();
        assert!(identity(&changed).is_none());
        changed = target();
        changed.volume_ids.pop();
        assert!(identity(&changed).is_none());
        changed.volume_letters.pop();
        changed.volume_device_ids.pop();
        assert_ne!(identity(&changed).unwrap(), expected);
    }

    #[test]
    fn helper_accepts_only_the_exact_argument_shape() {
        let target = target();
        let expected = identity(&target).unwrap();
        let volume = target.volume_ids[0].trim_end_matches('\\');
        assert!(before_deadline(0).is_err());
        assert!(before_deadline(u64::MAX).is_err());
        let args = [COMMAND, "G", volume, &expected, "98765"].map(OsString::from);
        let parsed = parse_request(&args).unwrap();
        assert_eq!(
            parsed,
            ("G", target.volume_ids[0].clone(), expected.as_str(), 98765)
        );
        assert!(parse_request(&args[..3]).is_none());
        let mut extra = args.to_vec();
        extra.push("--eject-result".into());
        assert!(parse_request(&extra).is_none());
        for (index, value) in [
            (0, "other"),
            (1, "G:"),
            (2, r"\\.\G:"),
            (3, "abc"),
            (3, "zz"),
            (4, "-1"),
        ] {
            let mut invalid = args.clone();
            invalid[index] = value.into();
            assert!(parse_request(&invalid).is_none());
        }
    }

    #[test]
    fn helper_requires_an_explicit_completion_code() {
        assert_eq!(outcome(exit_code(Ok(()))), Ok(()));
        for stage in [
            "lock",
            "flush",
            "permission_required",
            "dismount",
            "target_changed",
        ] {
            assert_eq!(outcome(exit_code(Err(stage))), Err(stage));
        }
        for code in [0, 1, -1, 259, FAILED] {
            assert_eq!(outcome(code), Err("helper_failed"));
        }
    }
}
