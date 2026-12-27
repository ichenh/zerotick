//! Read-only compatibility inventory. A registry record does not prove that
//! an endpoint can play audio. Only Core Audio can supply live volume/mute.
use super::{
    audio_category, endpoint_mode, endpoint_name, logging, property_flag, AudioDevice,
    AudioEndpointAccess, PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE,
    PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY, PKEY_AUDIO_ENDPOINT_NAME, PKEY_DEVICE_DESCRIPTION,
    PKEY_DEVICE_FRIENDLY_NAME,
};
use windows::core::{Owned, HSTRING, PWSTR};
use windows::Win32::Foundation::{
    ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, PROPERTYKEY,
};
use windows::Win32::Media::Audio::{PKEY_AudioEndpoint_FormFactor, DEVICE_STATE_ACTIVE};
use windows::Win32::System::Registry::{
    RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, KEY_WOW64_64KEY, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

fn property(key: PROPERTYKEY) -> String {
    format!("{{{:?}}},{}", key.fmtid, key.pid)
}

fn number(key: HKEY, path: &str, value: &str) -> Option<u32> {
    let mut data = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            key,
            &HSTRING::from(path),
            &HSTRING::from(value),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut data).cast()),
            Some(&mut bytes),
        )
    };
    (status == ERROR_SUCCESS && bytes == 4).then_some(data)
}

fn text(key: HKEY, path: &str, value: &str) -> Option<String> {
    let path = HSTRING::from(path);
    let value = HSTRING::from(value);
    let mut buf = vec![0u16; 256];
    // A malformed or concurrently changing property cannot allocate
    // unbounded memory or leak a truncated name into the device list.
    for _ in 0..2 {
        let mut bytes = (buf.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                key,
                &path,
                &value,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status == ERROR_MORE_DATA && bytes <= 65536 {
            buf.resize(bytes as usize / 2 + 1, 0);
            continue;
        }
        if status != ERROR_SUCCESS || bytes % 2 != 0 {
            return None;
        }
        let data = buf.get(..bytes as usize / 2)?.strip_suffix(&[0])?;
        if data.contains(&0) {
            return None;
        }
        let result = String::from_utf16(data).ok()?.trim().to_string();
        return (!result.is_empty()).then_some(result);
    }
    None
}

fn endpoint_id(kind: &str, key: &str) -> String {
    let direction = if kind == "capture" { 1 } else { 0 };
    format!("{{0.0.{direction}.00000000}}.{key}")
}

fn is_default(default_id: Option<&str>, key: &str, id: &str) -> bool {
    default_id
        .is_some_and(|value| value.eq_ignore_ascii_case(id) || value.eq_ignore_ascii_case(key))
}

// Add only missing identities. Keep all successful native measurements,
// including when another endpoint in the same direction was unreadable.
pub(super) fn supplement(
    devices: &mut Vec<AudioDevice>,
    kind: &str,
    access: Option<&AudioEndpointAccess>,
) -> Result<(), String> {
    let (subkey, mapper) = if kind == "capture" {
        ("Capture", "Record")
    } else {
        ("Render", "Playback")
    };
    let path = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\{subkey}");
    let mut key = HKEY::default();
    unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(path),
            None,
            KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE | KEY_WOW64_64KEY,
            &mut key,
        )
    }
    .ok()
    .map_err(|error| format!("audio_registry:open:{kind}:{error}"))?;
    let root = unsafe { Owned::new(key) };
    // A live default in one direction says nothing about the other.
    // Sound Mapper preferences are only hints, never proof of a live role.
    let default_id = if access.and_then(|a| a.default_id(kind)).is_none() {
        text(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Multimedia\Sound Mapper",
            mapper,
        )
    } else {
        None
    };
    let mut unreadable = 0;
    for index in 0u32.. {
        // Windows registry key components are limited to 255 UTF-16
        // characters. RegEnumKeyExW excludes the final NUL in the result.
        let mut name_buf = [0u16; 256];
        let mut len = name_buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                *root,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        status
            .ok()
            .map_err(|error| format!("audio_registry:enumerate:{kind}:{error}"))?;
        let key_name = String::from_utf16(&name_buf[..len as usize])
            .map_err(|_| "audio_registry:invalid_id")?;
        let id = endpoint_id(kind, &key_name);
        if let Some(existing) = devices
            .iter_mut()
            .find(|item| item.id.eq_ignore_ascii_case(&id))
        {
            existing.mapper_hint = is_default(default_id.as_deref(), &key_name, &id);
            continue;
        }
        let Some(state) = number(*root, &key_name, "DeviceState") else {
            unreadable += 1;
            continue;
        };
        if state != DEVICE_STATE_ACTIVE.0 {
            continue;
        }
        let props = format!(r"{key_name}\Properties");
        let Some(name) = text(*root, &props, &property(PKEY_DEVICE_FRIENDLY_NAME)).or_else(|| {
            endpoint_name(
                text(*root, &props, &property(PKEY_DEVICE_DESCRIPTION)),
                text(*root, &props, &property(PKEY_AUDIO_ENDPOINT_NAME)),
            )
        }) else {
            unreadable += 1;
            continue;
        };
        let read = |p| number(*root, &props, &property(p));
        let form_factor = read(PKEY_AudioEndpoint_FormFactor);
        let mode = if kind == "playback" {
            endpoint_mode(
                read(PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE).and_then(property_flag),
                read(PKEY_AUDIO_ENDPOINT_EXCLUSIVE_PRIORITY).and_then(property_flag),
            )
        } else {
            "shared"
        };
        let verified = access.is_some_and(|a| {
            a.endpoint_for_flow(
                &id,
                if kind == "playback" {
                    super::eRender
                } else {
                    super::eCapture
                },
            )
            .is_ok()
        });
        let live = access
            .filter(|_| verified)
            .map(|a| a.levels(&id))
            .unwrap_or_default();
        devices.push(AudioDevice {
            is_default: verified && access.is_some_and(|a| a.is_default(kind, &id)),
            multimedia_default: verified
                && access.is_some_and(|a| a.is_multimedia_default(kind, &id)),
            mapper_hint: is_default(default_id.as_deref(), &key_name, &id),
            registry_only: !verified,
            category: audio_category(kind, form_factor, &name).to_owned(),
            kind: kind.to_owned(),
            name,
            id,
            mode: mode.to_owned(),
            volume_percent: live.percent,
            volume_step: live.step,
            is_muted: live.muted,
        });
    }
    if unreadable != 0 {
        logging::warn(format!(
            "Audio registry: {unreadable} {kind} records missing state or name"
        ));
        if !devices.iter().any(|d| d.kind == kind) {
            return Err(format!("audio_registry:unreadable:{kind}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_endpoint_directions_and_identities_are_distinct() {
        let key = "{aa000000-0000-0000-0000-000000000000}";
        let render = endpoint_id("playback", key);
        let capture = endpoint_id("capture", key);
        assert_eq!(render, format!("{{0.0.0.00000000}}.{key}"));
        assert_eq!(capture, format!("{{0.0.1.00000000}}.{key}"));
        assert!(is_default(Some(&key.to_uppercase()), key, &render));
        assert!(is_default(Some(&render), key, &render));
        assert!(!is_default(Some(&render), key, &capture));
        assert!(!is_default(Some("Headphones"), key, &render));
        assert!(!is_default(None, key, &render));
    }

    #[test]
    fn registry_uses_same_property_ids_and_flags_as_core_audio() {
        assert_eq!(
            property(PKEY_AUDIO_ENDPOINT_ALLOW_EXCLUSIVE),
            "{B3F8FA53-0004-438E-9003-51A46E139BFC},3"
        );
        assert_eq!(
            property(PKEY_AudioEndpoint_FormFactor),
            "{1DA5D803-D492-4EDD-8C23-E0C0FFEE7F0E},0"
        );
        assert_eq!(property_flag(2), Some(true));
        assert_eq!(property_flag(3), None);
        assert_eq!(
            endpoint_name(Some("USB".into()), Some("usb".into())).as_deref(),
            Some("USB")
        );
        assert_eq!(endpoint_name(None, None), None);
    }
}
