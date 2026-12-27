//! Shared Windows build evidence and fixed, non-elevating system settings routes.
use windows::core::{w, PCWSTR};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::SystemInformation::{OSVERSIONINFOEXW, OSVERSIONINFOW};
use windows::Win32::UI::Shell::{
    IOpenControlPanel, OpenControlPanel, ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC,
    SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowsVersion {
    pub build: u32,
    pub product: u32,
}

pub(crate) fn version() -> Option<WindowsVersion> {
    static VERSION: std::sync::OnceLock<WindowsVersion> = std::sync::OnceLock::new();
    if let Some(known) = VERSION.get() {
        return Some(*known);
    }
    let mut raw = OSVERSIONINFOEXW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOEXW>() as u32,
        ..Default::default()
    };
    // SAFETY: the documented size selects the extended structure. Cache only
    // successful reads, and never infer an undocumented audio ABI from this.
    unsafe { RtlGetVersion((&raw mut raw).cast::<OSVERSIONINFOW>()) }
        .ok()
        .ok()?;
    if raw.dwMajorVersion < 10 || raw.dwBuildNumber == 0 {
        return None;
    }
    Some(*VERSION.get_or_init(|| WindowsVersion {
        build: raw.dwBuildNumber,
        product: u32::from(raw.wProductType),
    }))
}

#[derive(Clone, Copy)]
pub(crate) enum SettingsPage {
    Sound,
    Bluetooth,
}

fn open_sound_page(
    build: Option<u32>,
    settings: impl FnOnce() -> Result<(), String>,
    panel: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    // Before the 1803 release (17134), ShellExecute on ms-settings:sound
    // can succeed but only open the Settings home page.
    match build {
        Some(0..=17133) => panel().map_err(|e| format!("audio_settings:panel={e}")),
        Some(_) => settings()
            .or_else(|e| panel().map_err(|p| format!("audio_settings:settings={e},panel={p}"))),
        // With no reliable version, prefer a page shared by older systems.
        None => panel()
            .or_else(|p| settings().map_err(|e| format!("audio_settings:panel={p},settings={e}"))),
    }
}

pub(crate) fn open_settings(page: SettingsPage) -> Result<(), String> {
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() }
            }
        }
    }
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    if init.is_err() && init != RPC_E_CHANGED_MODE {
        return Err(format!("windows_settings:init:{init:?}"));
    }
    let _apartment = Apartment(init.is_ok());
    // Both targets are fixed, non-elevating Windows UI entry points. Launch
    // success is never reported as a change to the current default device.
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: match page {
            SettingsPage::Sound => w!("ms-settings:sound"),
            SettingsPage::Bluetooth => w!("ms-settings:bluetooth"),
        },
        nShow: SW_SHOW.0,
        ..Default::default()
    };
    if matches!(page, SettingsPage::Bluetooth) {
        return unsafe { ShellExecuteExW(&mut info) }
            .map_err(|e| format!("bluetooth_settings:{e}"));
    }
    open_sound_page(
        version().map(|v| v.build),
        || unsafe { ShellExecuteExW(&mut info) }.map_err(|e| e.to_string()),
        || {
            let panel: windows::core::Result<IOpenControlPanel> =
                unsafe { CoCreateInstance(&OpenControlPanel, None, CLSCTX_INPROC_SERVER) };
            panel
                .and_then(|p| unsafe { p.Open(w!("Microsoft.Sound"), PCWSTR::null(), None) })
                .map_err(|e| e.to_string())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    #[test]
    fn public_sound_page_routes_windows_10_and_11_without_opening_a_window() {
        // Older Windows 10 releases and the last build below the URI boundary.
        for build in [10240, 10586, 14393, 15063, 16299, 17133] {
            open_sound_page(
                Some(build),
                || panic!("unsupported Settings page"),
                || Ok(()),
            )
            .unwrap();
            assert!(open_sound_page(Some(build), || panic!(), || Err("blocked".into())).is_err());
        }
        // Windows 10 1803/1809/22H2 and Windows 11 21H2 through 25H2.
        for build in [
            17134,
            17763,
            18362,
            18363,
            19041,
            19042,
            19043,
            19044,
            19045,
            22000,
            22621,
            22631,
            26100,
            26200,
            26300,
            u32::MAX,
        ] {
            open_sound_page(Some(build), || Ok(()), || panic!("unnecessary fallback")).unwrap();
            let calls = Cell::new(0);
            open_sound_page(
                Some(build),
                || {
                    calls.set(1);
                    Err("blocked".into())
                },
                || {
                    assert_eq!(calls.get(), 1);
                    calls.set(2);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(calls.get(), 2);
        }
        open_sound_page(None, || panic!("uncertain URI support"), || Ok(())).unwrap();
        open_sound_page(None, || Ok(()), || Err("panel disabled".into())).unwrap();
        let err = open_sound_page(None, || Err("no handler".into()), || Err("no panel".into()))
            .unwrap_err();
        assert!(err.contains("no handler") && err.contains("no panel"));
    }
}
