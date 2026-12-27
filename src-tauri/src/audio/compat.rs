//! The Core Audio API exposes current defaults but no public system-wide
//! setter. Retain the existing PolicyConfig COM contract for this explicit
//! action only. An unsupported class or IID fails closed.
use super::defaults::{flow_for, read_default, RoleSnapshot};
use super::AudioEndpointAccess;
use crate::utils::command::run_command_with_timeout;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, ERROR_NOT_SUPPORTED, E_NOINTERFACE, E_NOTIMPL, REGDB_E_CLASSNOTREG,
    REGDB_E_IIDNOTREG, S_OK,
};
use windows::Win32::Media::Audio::{eConsole, eMultimedia, ERole};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::SystemInformation::GetTickCount64;

const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

// IPolicyConfig (not IPolicyConfigVista). The ten method slots before
// SetDefaultEndpoint, from GetMixFormat through SetPropertyValue, are only
// for layout. No method with an unknown signature can be invoked.
#[repr(C)]
struct PolicyConfigVtbl {
    _base: IUnknown_Vtbl,
    _unused: [usize; 10],
    set_default: unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, ERole) -> HRESULT,
}

#[repr(transparent)]
#[derive(Clone)]
struct PolicyConfig(IUnknown);

// SAFETY: repr(transparent) delegates AddRef/Release to IUnknown. Only the
// exact IID matching the vtable above is requested from CoCreateInstance.
unsafe impl Interface for PolicyConfig {
    type Vtable = PolicyConfigVtbl;
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
}

fn policy() -> windows::core::Result<PolicyConfig> {
    unsafe { CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_INPROC_SERVER) }
}

// Only the short-lived worker instantiates PolicyConfig.
const SWITCH: &str = "--zerotick-audio-default";
const TARGET: &str = "ZEROTICK_AUDIO_ENDPOINT";
const INITIAL_ROLES: &str = "ZEROTICK_AUDIO_INITIAL_ROLES";
const APPLIED: i32 = 0x5b01;
const UNSUPPORTED: i32 = 0x5b02;
const CHANGED: i32 = 0x5b03;
const EXPIRED: i32 = 0x5b04;
const REJECTED: i32 = 0x5b05;
static DISABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn available() -> bool {
    !DISABLED.load(Ordering::Acquire)
}

fn classify(status: Option<i32>) -> Result<(), &'static str> {
    match status {
        Some(APPLIED) => Ok(()),
        Some(UNSUPPORTED) => Err("audio_default:unsupported"),
        Some(CHANGED) => Err("audio_default:target_changed"),
        Some(EXPIRED) => Err("audio_default:timeout"),
        Some(REJECTED) => Err("audio_default:rejected"),
        _ => Err("audio_default:worker_failed"),
    }
}

pub(super) fn launch(
    id: &str,
    kind: &str,
    before: &RoleSnapshot,
    deadline: Instant,
) -> Result<(), String> {
    if !available() {
        return Err("audio_default:unsupported".into());
    }
    let start = unsafe { GetTickCount64() };
    let timeout = deadline.saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return Err("audio_default:timeout".into());
    }
    let until = start.saturating_add(timeout.as_millis() as u64);
    let exe = std::env::current_exe().map_err(|e| format!("audio_default:current_exe:{e}"))?;
    let initial =
        serde_json::to_string(before).map_err(|e| format!("audio_default:snapshot:{e}"))?;
    let output = run_command_with_timeout(
        Command::new(exe)
            .args([SWITCH, kind])
            .arg(until.to_string())
            .env(TARGET, id)
            .env(INITIAL_ROLES, initial),
        timeout,
    )
    .map_err(|e| {
        // A worker timeout or failure to start is not a safe invitation
        // to keep retrying an undocumented interface in this session.
        DISABLED.store(true, Ordering::Release);
        format!("audio_default:worker:{e}")
    })?;
    let code = output.status.code();
    match classify(code) {
        Ok(()) => Ok(()),
        Err(reason) => {
            if matches!(
                reason,
                "audio_default:unsupported"
                    | "audio_default:worker_failed"
                    | "audio_default:timeout"
            ) {
                DISABLED.store(true, Ordering::Release);
            }
            Err(format!("{reason}:{code:?}"))
        }
    }
}

// Share a monotonic deadline across processes. The maximum query setting is 120s.
fn timely(now: u64, until: u64) -> bool {
    matches!(until.checked_sub(now), Some(1..=120_000))
}

pub(crate) fn run_if_requested() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != SWITCH {
        return None;
    }
    let (Some(kind), Some(expiry), None) = (args.next(), args.next(), args.next()) else {
        return Some(REJECTED);
    };
    let Some(until) = expiry.to_str().and_then(|v| v.parse().ok()) else {
        return Some(REJECTED);
    };
    let Ok(id) = std::env::var(TARGET) else {
        return Some(REJECTED);
    };
    let Some(before) = std::env::var(INITIAL_ROLES)
        .ok()
        .and_then(|v| serde_json::from_str(&v).ok())
    else {
        return Some(REJECTED);
    };
    Some(
        apply(&id, kind.to_str().unwrap_or_default(), before, until)
            .err()
            .unwrap_or(APPLIED),
    )
}

fn policy_failure(code: HRESULT) -> i32 {
    if matches!(
        code,
        E_NOINTERFACE
            | REGDB_E_CLASSNOTREG
            | REGDB_E_IIDNOTREG
            | CLASS_E_CLASSNOTAVAILABLE
            | E_NOTIMPL
    ) || code == HRESULT::from_win32(ERROR_NOT_SUPPORTED.0)
    {
        UNSUPPORTED
    } else {
        REJECTED
    }
}

fn apply_roles(
    target: &str,
    mut before: RoleSnapshot,
    mut read: impl FnMut(ERole) -> Result<Option<String>, i32>,
    mut write: impl FnMut(ERole) -> Result<(), i32>,
    mut wait: impl FnMut(u64) -> Result<(), i32>,
) -> Result<(), i32> {
    let selected = |id: Option<&str>| id.is_some_and(|v| v.eq_ignore_ascii_case(target));
    let unchanged = |old: Option<&str>, new: Option<&str>| match (old, new) {
        (Some(old), Some(new)) => old.eq_ignore_ascii_case(new),
        (None, None) => true,
        _ => false,
    };
    // Compare both roles against the parent process' preflight, including
    // before the first write. Console can implicitly change multimedia.
    let mut observe = |before: &mut RoleSnapshot| {
        let now = RoleSnapshot::read(&mut read)?;
        for (prior, current) in [(&before.console, &now.console), (&before.media, &now.media)] {
            if !selected(current.as_deref()) && !unchanged(prior.as_deref(), current.as_deref()) {
                return Err(CHANGED);
            }
        }
        *before = now;
        Ok(())
    };
    observe(&mut before)?;
    let write_console = !selected(before.console.as_deref());
    if write_console {
        write(eConsole)?;
    }
    if selected(before.media.as_deref()) {
        return Ok(());
    }

    // Linked drivers sometimes publish the second role later. Observe a
    // short grace period, never issuing a second write to the same role.
    // If an observed target reverts, even to the original, stop immediately.
    for delay in [0, 30, 75, 150] {
        if delay != 0 {
            wait(delay)?;
        }
        observe(&mut before)?;
        if selected(before.media.as_deref()) {
            return Ok(());
        }
        if !write_console {
            break;
        }
    }
    write(eMultimedia)
}

fn apply(id: &str, kind: &str, before: RoleSnapshot, until: u64) -> Result<(), i32> {
    if !timely(unsafe { GetTickCount64() }, until) {
        return Err(EXPIRED);
    }
    let flow = flow_for(kind).map_err(|_| REJECTED)?;
    let access = AudioEndpointAccess::new().map_err(|_| REJECTED)?;
    let enumerator = access.enumerator.as_ref().ok_or(REJECTED)?;
    let policy = policy().map_err(|e| policy_failure(e.code()))?;
    apply_roles(
        id,
        before,
        |role| read_default(enumerator, flow, role).map_err(|_| REJECTED),
        |role| {
            access.endpoint_for_flow(id, flow).map_err(|_| CHANGED)?;
            let wide: Vec<_> = id.encode_utf16().chain([0]).collect();
            if !timely(unsafe { GetTickCount64() }, until) {
                return Err(EXPIRED);
            }
            // SAFETY: exact IID and matching vtable, live COM object, verified
            // active endpoint and NUL-terminated ID retained across the call.
            match unsafe {
                (policy.vtable().set_default)(policy.as_raw(), PCWSTR(wide.as_ptr()), role)
            } {
                S_OK => Ok(()),
                code => Err(policy_failure(code)),
            }
        },
        |delay| {
            let now = unsafe { GetTickCount64() };
            if !timely(now, until) || until - now <= delay {
                return Err(EXPIRED);
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simulate_switch(
        target: &str,
        mut read: impl FnMut(ERole) -> Result<Option<String>, i32>,
        write: impl FnMut(ERole) -> Result<(), i32>,
    ) -> Result<(), i32> {
        let before = RoleSnapshot::read(&mut read)?;
        apply_roles(target, before, read, write, |_| Ok(()))
    }

    #[test]
    fn startup_race_matrix_guards_both_roles_before_any_write() {
        let states = [None, Some(r"USB\音频\1"), Some("HDMI"), Some("TARGET")];
        let pairs = states.into_iter().flat_map(|a| states.map(|b| [a, b]));
        for prior in pairs.clone() {
            let initial = RoleSnapshot {
                console: prior[0].map(str::to_owned),
                media: prior[1].map(str::to_owned),
            };
            let serialized = serde_json::to_string(&initial).unwrap();
            for observed in pairs.clone() {
                let mut writes = Vec::new();
                let result = apply_roles(
                    "target",
                    serde_json::from_str(&serialized).unwrap(),
                    |role| Ok(observed[usize::from(role == eMultimedia)].map(str::to_owned)),
                    |role| {
                        writes.push(role);
                        Ok(())
                    },
                    |_| Ok(()),
                );
                let conflict =
                    (0..2).any(|i| prior[i] != observed[i] && observed[i] != Some("TARGET"));
                if conflict {
                    assert_eq!(result, Err(CHANGED));
                    assert!(writes.is_empty());
                } else {
                    assert!(result.is_ok());
                    let expected = [eConsole, eMultimedia]
                        .into_iter()
                        .zip(observed)
                        .filter_map(|(role, value)| (value != Some("TARGET")).then_some(role))
                        .collect::<Vec<_>>();
                    assert_eq!(writes, expected);
                }
            }
        }
    }

    #[test]
    fn delayed_linked_roles_and_direction_changes_are_observed_without_rewriting() {
        use std::cell::Cell;
        for (linked_at, reverse_at, expected) in [
            (Some(30), None, Ok(())),
            (Some(105), None, Ok(())),
            (Some(255), None, Ok(())),
            (None, Some(105), Err(CHANGED)),
            (None, Some(255), Err(CHANGED)),
        ] {
            let elapsed = Cell::new(0_u64);
            let mut writes = Vec::new();
            let mut rounds = 0;
            let result = apply_roles(
                "target",
                RoleSnapshot {
                    console: Some("old".into()),
                    media: Some("old".into()),
                },
                |role| {
                    let moved = if role == eConsole {
                        rounds += 1;
                        rounds > 1 && reverse_at.is_none_or(|when| elapsed.get() < when)
                    } else {
                        linked_at.is_some_and(|when| elapsed.get() >= when)
                    };
                    Ok(Some(if moved { "target" } else { "old" }.into()))
                },
                |role| {
                    writes.push(role);
                    Ok(())
                },
                |delay| {
                    elapsed.set(elapsed.get() + delay);
                    Ok(())
                },
            );
            assert_eq!(result, expected);
            assert_eq!(writes, [eConsole]);
            assert_eq!(Some(elapsed.get()), linked_at.or(reverse_at));
        }
    }

    #[test]
    fn expiry_during_linked_role_propagation_is_not_permission_to_retry() {
        let mut writes = Vec::new();
        let result = apply_roles(
            "target",
            RoleSnapshot {
                console: None,
                media: None,
            },
            |_| Ok(None),
            |role| {
                writes.push(role);
                Ok(())
            },
            |_| Err(EXPIRED),
        );
        assert_eq!(result, Err(EXPIRED));
        assert_eq!(writes, [eConsole]);
    }

    #[test]
    fn unavailable_policy_and_ordinary_endpoint_errors_are_distinct() {
        for hr in [
            E_NOINTERFACE,
            REGDB_E_CLASSNOTREG,
            REGDB_E_IIDNOTREG,
            CLASS_E_CLASSNOTAVAILABLE,
            E_NOTIMPL,
            HRESULT::from_win32(ERROR_NOT_SUPPORTED.0),
        ] {
            assert_eq!(policy_failure(hr), UNSUPPORTED);
        }
        for hr in [
            windows::Win32::Foundation::E_ACCESSDENIED,
            windows::Win32::Foundation::E_INVALIDARG,
        ] {
            assert_eq!(policy_failure(hr), REJECTED);
        }
    }

    #[test]
    fn linked_roles_and_concurrent_selections_never_cause_a_second_write() {
        for (observed, expected) in [
            (Some("TARGET"), Ok(())),
            (Some("headset"), Err(CHANGED)),
            (None, Err(CHANGED)),
        ] {
            let mut reads = [
                Some("source"),
                Some("source"),
                Some("source"),
                Some("source"),
                Some("target"),
                observed,
            ]
            .into_iter();
            let mut writes = vec![];
            let result = simulate_switch(
                "target",
                |_| Ok(reads.next().unwrap().map(str::to_owned)),
                |role| {
                    writes.push(role);
                    Ok(())
                },
            );
            assert_eq!(result, expected);
            assert_eq!(writes, [eConsole]);
        }
    }

    #[test]
    fn concurrent_default_changes_before_either_write_stop_the_switch() {
        for (samples, expected) in [
            (vec!["source", "headset"], vec![]),
            (vec!["source", "source", "headset"], vec![eConsole]),
            (vec!["target", "headset"], vec![]),
        ] {
            let mut consoles = samples.into_iter();
            let mut writes = vec![];
            let result = simulate_switch(
                "target",
                |role| {
                    let value = if role == eConsole {
                        consoles.next().unwrap()
                    } else {
                        "source"
                    };
                    Ok(Some(value.into()))
                },
                |role| {
                    writes.push(role);
                    Ok(())
                },
            );
            assert_eq!(result, Err(CHANGED));
            assert_eq!(writes, expected);
        }
    }

    #[test]
    fn failed_preflight_does_not_write_and_partial_failure_is_never_retried() {
        assert_eq!(
            simulate_switch(
                "target",
                |role| if role == eConsole {
                    Ok(None)
                } else {
                    Err(REJECTED)
                },
                |_| panic!("incomplete role snapshot")
            ),
            Err(REJECTED)
        );
        for failure in [UNSUPPORTED, EXPIRED, CHANGED, REJECTED] {
            let mut writes = vec![];
            let result = simulate_switch(
                "target",
                |_| Ok(None),
                |role| {
                    writes.push(role);
                    if role == eConsole {
                        Ok(())
                    } else {
                        Err(failure)
                    }
                },
            );
            assert_eq!(result, Err(failure));
            assert_eq!(writes, [eConsole, eMultimedia]);
        }
    }

    #[test]
    fn writes_only_missing_roles_and_stops_on_error() {
        let mut writes = Vec::new();
        simulate_switch(
            "target",
            |_| Ok(None),
            |role| {
                writes.push(role);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(writes, [eConsole, eMultimedia]);
        writes.clear();
        simulate_switch(
            "target",
            |role| Ok((role == eConsole).then(|| "TARGET".into())),
            |role| {
                writes.push(role);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(writes, [eMultimedia]);
        assert_eq!(
            simulate_switch(
                "target",
                |_| Ok(None),
                |role| {
                    assert_eq!(role, eConsole);
                    Err(REJECTED)
                }
            ),
            Err(REJECTED)
        );
        assert_eq!(
            simulate_switch("target", |_| Err(CHANGED), |_| panic!()),
            Err(CHANGED)
        );
        assert_eq!(
            std::mem::offset_of!(PolicyConfigVtbl, set_default),
            13 * size_of::<usize>()
        );
    }

    #[test]
    fn normal_exit_crash_expiry_or_a_lost_worker_cannot_confirm_a_switch() {
        assert!(classify(Some(APPLIED)).is_ok());
        for status in [
            None,
            Some(0),
            Some(-1),
            Some(UNSUPPORTED),
            Some(EXPIRED),
            Some(CHANGED),
            Some(REJECTED),
        ] {
            assert!(classify(status).is_err());
        }
        assert!(!timely(10, 10));
        assert!(!timely(11, 10));
        assert!(!timely(1, u64::MAX));
        assert!(timely(1, 120_001));
        let before = RoleSnapshot {
            console: None,
            media: None,
        };
        assert_eq!(apply("", "capture", before, 0), Err(EXPIRED));
    }
}
