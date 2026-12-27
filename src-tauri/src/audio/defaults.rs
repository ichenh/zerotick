//! Core Audio default role queries and verified switch dispatch.
//! No private interface is needed to inspect defaults or use Settings.
use super::{endpoint_id, AudioEndpointAccess};
use std::time::{Duration, Instant};
use windows::core::HRESULT;
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eMultimedia, eRender, EDataFlow, ERole, IMMDeviceEnumerator,
};
pub(super) fn read_default(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    role: ERole,
) -> Result<Option<String>, String> {
    match unsafe { enumerator.GetDefaultAudioEndpoint(flow, role) } {
        Ok(device) => endpoint_id(device)
            .map(Some)
            .ok_or_else(|| "audio_default:missing_id".into()),
        Err(error) if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => Ok(None),
        Err(error) => Err(format!("audio_default:read_failed:{}:{error}", role.0)),
    }
}

pub(super) fn flow_for(kind: &str) -> Result<EDataFlow, String> {
    match kind {
        "playback" => Ok(eRender),
        "capture" => Ok(eCapture),
        _ => Err("audio_default:invalid_kind".into()),
    }
}

pub(super) fn one_click_available() -> bool {
    #[cfg(feature = "audio-switch-compat")]
    {
        super::compat::available()
    }
    #[cfg(not(feature = "audio-switch-compat"))]
    {
        false
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RoleSnapshot {
    pub console: Option<String>,
    pub media: Option<String>,
}

impl RoleSnapshot {
    pub fn read<E>(mut query: impl FnMut(ERole) -> Result<Option<String>, E>) -> Result<Self, E> {
        Ok(Self {
            console: query(eConsole)?,
            media: query(eMultimedia)?,
        })
    }

    pub fn matches(&self, id: &str) -> bool {
        [&self.console, &self.media].iter().all(|current| {
            current
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(id))
        })
    }
}

fn current_roles(
    access: &AudioEndpointAccess,
    id: &str,
    flow: EDataFlow,
) -> Result<RoleSnapshot, String> {
    access.endpoint_for_flow(id, flow)?;
    let enumerator = access
        .enumerator
        .as_ref()
        .ok_or("audio_endpoint:interface_released")?;
    RoleSnapshot::read(|role| read_default(enumerator, flow, role))
}

fn dispatch(id: &str, kind: &str, before: &RoleSnapshot, deadline: Instant) -> Result<(), String> {
    #[cfg(feature = "audio-switch-compat")]
    {
        super::compat::launch(id, kind, before, deadline)
    }
    #[cfg(not(feature = "audio-switch-compat"))]
    {
        let _ = (id, kind, before, deadline);
        Err("audio_default:unsupported".into())
    }
}

fn verify_after_switch(
    deadline: Instant,
    mut matches: impl FnMut() -> Result<bool, String>,
    now: impl Fn() -> Instant,
    mut wait: impl FnMut(Duration),
) -> Result<(), String> {
    // Require two consecutive observations to reject a transient match
    // during endpoint reselection, without repeating the write.
    const INTERVAL: Duration = Duration::from_millis(75);
    let mut previous = false;
    while now() < deadline {
        let current = matches()?;
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            break;
        }
        if current && previous {
            return Ok(());
        }
        if remaining <= INTERVAL {
            break;
        }
        previous = current;
        wait(INTERVAL);
    }
    Err("audio_default:verify_failed".into())
}

pub fn set_default_device(id: &str, kind: &str, deadline: Instant) -> Result<(), String> {
    let flow = flow_for(kind)?;
    if !one_click_available() {
        return Err("audio_default:unsupported".into());
    }
    if deadline <= Instant::now() {
        return Err("audio_default:timeout".into());
    }
    let access = AudioEndpointAccess::new()?;
    let before = current_roles(&access, id, flow)?;
    if !before.matches(id) {
        dispatch(id, kind, &before, deadline)?;
    }

    // Even an apparent no-op can be a transient match during a hotplug.
    // Windows can propagate a role change asynchronously. Only the parent
    // confirms both roles, with a fresh, active endpoint in the correct flow.
    verify_after_switch(
        deadline.min(Instant::now() + Duration::from_millis(2500)),
        || current_roles(&access, id, flow).map(|roles| roles.matches(id)),
        Instant::now,
        std::thread::sleep,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn delayed_roles_and_transient_matches_use_a_bounded_virtual_clock() {
        let start = Instant::now();
        for (samples, expected) in [
            (vec![true, true], true),
            (vec![false, true, false, true, true], true),
            (vec![false, false, false, false, true], false),
            (vec![true, false, true, false, false], false),
            (vec![false; 5], false),
        ] {
            let clock = Cell::new(start);
            let mut readings = samples.into_iter();
            let result = verify_after_switch(
                start + Duration::from_millis(350),
                || Ok(readings.next().expect("read after deadline")),
                || clock.get(),
                |delay| clock.set(clock.get() + delay),
            );
            assert_eq!(result.is_ok(), expected);
            assert!(readings.next().is_none());
            assert!(clock.get() < start + Duration::from_millis(350));
        }
    }

    #[test]
    fn late_read_or_unplug_during_confirmation_cannot_succeed() {
        let now = Cell::new(Instant::now());
        let deadline = now.get() + Duration::from_secs(1);
        let unplugged = verify_after_switch(
            deadline,
            || Err("removed".into()),
            || now.get(),
            |_| panic!(),
        );
        assert_eq!(unplugged.unwrap_err(), "removed");
        let mut count = 0;
        let result = verify_after_switch(
            deadline,
            || {
                count += 1;
                if count == 2 {
                    now.set(deadline);
                }
                Ok(true)
            },
            || now.get(),
            |d| now.set(now.get() + d),
        );
        assert!(result.is_err());
        assert_eq!(count, 2);
        assert!(verify_after_switch(deadline, || panic!(), || now.get(), |_| panic!()).is_err());
    }

    #[test]
    fn both_roles_must_match_in_the_requested_direction() {
        fn role_matches(
            id: &str,
            query: impl FnMut(ERole) -> Result<Option<String>, String>,
        ) -> Result<bool, String> {
            RoleSnapshot::read(query).map(|roles| roles.matches(id))
        }
        assert!(flow_for("communications").is_err());
        assert_eq!(flow_for("playback").unwrap(), eRender);
        assert_eq!(flow_for("capture").unwrap(), eCapture);
        let mut roles = Vec::new();
        assert!(role_matches("target", |role| {
            roles.push(role);
            Ok(Some("TARGET".into()))
        })
        .unwrap());
        assert_eq!(roles, [eConsole, eMultimedia]);
        for missing in [eConsole, eMultimedia] {
            assert!(
                !role_matches("id", |role| Ok((role != missing).then(|| "id".into()))).unwrap()
            );
            assert!(!role_matches("id", |role| Ok(Some(
                if role == missing { "other" } else { "id" }.into()
            )))
            .unwrap());
        }
        assert!(role_matches("id", |_| Err("read error".into())).is_err());
    }

    #[cfg(not(feature = "audio-switch-compat"))]
    #[test]
    fn public_build_disables_private_writes() {
        assert!(!one_click_available());
        assert_eq!(
            set_default_device("id", "playback", Instant::now()).unwrap_err(),
            "audio_default:unsupported"
        );
    }

    #[test]
    #[ignore = "read-only Windows endpoint inventory, registry and default roles"]
    fn remaining_native_read_only_smoke() {
        eprintln!(
            "smoke: Windows build {:?}, public audio route available for selection",
            crate::utils::windows_host::version().map(|v| v.build)
        );
        let mut role_errors = Vec::new();
        let access = AudioEndpointAccess::inventory(&mut role_errors).unwrap();
        assert!(role_errors.is_empty(), "{role_errors:?}");
        let mut native = Vec::new();
        let mut records = Vec::new();
        for (flow, kind) in [(eRender, "playback"), (eCapture, "capture")] {
            access.enumerate(flow, kind, &mut native).unwrap();
            super::super::registry::supplement(&mut records, kind, None).unwrap();
        }
        assert!(records.iter().all(|d| d.volume_percent.is_none()
            && d.volume_step.is_none()
            && d.is_muted.is_none()));
        let steps: Vec<_> = native.iter().filter_map(|d| d.volume_step).collect();
        assert!(steps.iter().all(|s| s.index < s.count && s.count >= 2));
        eprintln!(
            "smoke: endpoints with step data={}, counts={:?}",
            steps.len(),
            steps
                .iter()
                .map(|s| s.count)
                .collect::<std::collections::BTreeSet<_>>()
        );
        let common = native
            .iter()
            .filter(|d| records.iter().any(|r| r.id.eq_ignore_ascii_case(&d.id)))
            .count();
        assert!(records
            .iter()
            .all(|d| d.registry_only && !d.is_default && !d.multimedia_default));
        for (flow, kind) in [(eRender, "playback"), (eCapture, "capture")] {
            let devices: Vec<_> = native.iter().filter(|d| d.kind == kind).collect();
            for (role, flag) in [(eConsole, false), (eMultimedia, true)] {
                let id = read_default(access.enumerator.as_ref().unwrap(), flow, role).unwrap();
                assert!(devices.iter().all(|d| (if flag {
                    d.multimedia_default
                } else {
                    d.is_default
                }) == id
                    .as_ref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&d.id))));
            }
        }
        eprintln!(
            "smoke: audio live={}, registry={}, common={}, both roles checked",
            native.len(),
            records.len(),
            common
        );
        if !native.is_empty() {
            assert!(common > 0);
        }
    }
}
