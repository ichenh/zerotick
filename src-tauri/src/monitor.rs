//! Task 1：硬件与蓝牙断连实时监控 — 捕获 WM_DEVICECHANGE 并通过 Tauri Event 推送

use crate::events::DeviceEvent;
use crate::notify;
use crate::settings;
use crate::tray::{self, TrayLevel};
use crate::usb_storage;
use crate::utils::device_name;
use crate::utils::device_path::{is_transient_disconnect, parse_device_path, DeviceCategory};
use crate::utils::guid::{DEVINTERFACE_BLUETOOTH, DEVINTERFACE_USB_DEVICE};
use crate::utils::logging;
use chrono::Local;
use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PostQuitMessage,
    RegisterClassW, RegisterDeviceNotificationW, TranslateMessage, UnregisterClassW,
    UnregisterDeviceNotification, CS_HREDRAW, CS_VREDRAW, DBT_DEVICEARRIVAL,
    DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE, DEVICE_NOTIFY_WINDOW_HANDLE,
    DEV_BROADCAST_DEVICEINTERFACE_W, DEV_BROADCAST_HDR, HDEVNOTIFY, HWND_MESSAGE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_DESTROY, WM_DEVICECHANGE, WNDCLASSW,
};

const CLASS_NAME: PCWSTR = windows::core::w!("ZeroTickDeviceMonitor");

static TRACKER: OnceLock<Mutex<DisconnectTracker>> = OnceLock::new();
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

struct DisconnectTracker {
    pending: HashMap<String, Instant>,
}

impl DisconnectTracker {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }

    fn record_disconnect(&mut self, path: &str, now: Instant) {
        // Retain ordinary reconnect durations but don't keep unplugged devices forever.
        self.pending
            .retain(|_, when| now.saturating_duration_since(*when) < Self::RETENTION);
        // Case and duplicate notifications must not shorten the interval
        // and turn a long disconnect into a transient fault.
        self.pending.entry(path.to_ascii_uppercase()).or_insert(now);
    }

    const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

    fn record_arrival(&mut self, path: &str, now: Instant) -> Option<Duration> {
        self.pending
            .remove(&path.to_ascii_uppercase())
            .and_then(|then| now.checked_duration_since(then))
            .filter(|elapsed| *elapsed < Self::RETENTION)
    }
}

pub fn spawn(app: AppHandle) -> windows::core::Result<JoinHandle<()>> {
    let _ = TRACKER.set(Mutex::new(DisconnectTracker::new()));
    let _ = APP_HANDLE.set(app);

    thread::Builder::new()
        .name("zerotick-device-monitor".into())
        .spawn(run_message_loop)
        .map_err(|e| {
            windows::core::Error::new(
                windows::core::HRESULT::from_win32(windows::Win32::Foundation::ERROR_GEN_FAILURE.0),
                format!("无法创建设备监控线程: {e}"),
            )
        })
}

fn emit_device_event(payload: DeviceEvent) {
    if let Some(app) = APP_HANDLE.get() {
        if let Err(e) = app.emit("device-event", &payload) {
            logging::error(format!("emit device-event 失败: {e}"));
        }
    }
}

fn push_event(
    event_type: &str,
    category: DeviceCategory,
    vid_pid: Option<String>,
    device_path: String,
    disconnect_ms: Option<u64>,
    tray_level: TrayLevel,
    tray_reason_id: &str,
) {
    if category == DeviceCategory::Usb {
        usb_storage::invalidate_diagnostic_cache();
    }
    // An external Bluetooth adapter can arrive on the USB interface first.
    if matches!(category, DeviceCategory::Usb | DeviceCategory::Bluetooth) {
        crate::bluetooth::invalidate_diagnostic_cache();
    }
    let category_code = category.as_str().to_string();
    let friendly_name = device_name::resolve(&device_path, vid_pid.as_deref());
    let message = build_message(
        event_type,
        &category_code,
        &friendly_name,
        &vid_pid,
        disconnect_ms,
    );

    if let Some(app) = APP_HANDLE.get() {
        tray::set_level(app, tray_level, tray_reason_id);
    }

    let event = DeviceEvent {
        timestamp: Local::now().to_rfc3339(),
        event_type: event_type.to_string(),
        category: category_code,
        vid_pid,
        device_path,
        disconnect_ms,
        message,
        friendly_name,
    };

    emit_device_event(event.clone());
    crate::history::append(&event);

    if let Some(app) = APP_HANDLE.get() {
        let locale = settings::get().locale;
        let (title, body) = match event_type {
            "transient_reconnect" => (
                crate::i18n::notify_transient_title(&locale),
                crate::i18n::format_device_notify(&locale, event_type, &event),
            ),
            "remove" => (
                crate::i18n::notify_disconnect_title(&locale),
                crate::i18n::format_device_notify(&locale, event_type, &event),
            ),
            _ => return,
        };
        notify::send_if_background(app, &title, &body);
    }
}

fn build_message(
    event_type: &str,
    category: &str,
    friendly_name: &Option<String>,
    vid_pid: &Option<String>,
    disconnect_ms: Option<u64>,
) -> String {
    let label = friendly_name
        .as_deref()
        .or(vid_pid.as_deref())
        .unwrap_or("unknown");

    match event_type {
        "transient_reconnect" => {
            format!(
                "[transient] [{category}] {label} — {}",
                crate::i18n::format_duration_ms(disconnect_ms.unwrap_or(0))
            )
        }
        "arrival" if disconnect_ms.is_some() => {
            format!(
                "[{category}] {label} — reconnect {}",
                crate::i18n::format_duration_ms(disconnect_ms.unwrap_or(0))
            )
        }
        "arrival" => format!("[{category}] {label} — arrival"),
        "remove" => format!("[{category}] {label} — remove"),
        _ => format!("[{category}] {label}"),
    }
}

fn run_message_loop() {
    if let Err(e) = run_message_loop_inner() {
        logging::error(format!("设备监控线程异常退出: {e}"));
    }
}

fn run_message_loop_inner() -> windows::core::Result<()> {
    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(device_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: CLASS_NAME,
            style: CS_HREDRAW | CS_VREDRAW,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            windows::core::w!("ZeroTick Device Monitor"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )?;

        let subscriptions = subscribe_interfaces(|guid| register_device_notification(hwnd, guid))?;
        logging::info(format!(
            "硬件断连监控已启动，已注册 {} 类设备接口",
            subscriptions.len()
        ));

        let mut msg = std::mem::zeroed();
        let result = loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => break Err(windows::core::Error::from_thread()),
                0 => break Ok(()),
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        };
        for subscription in subscriptions {
            let _ = UnregisterDeviceNotification(subscription);
        }
        result?;
        UnregisterClassW(CLASS_NAME, Some(hinstance.into()))?;
    }
    Ok(())
}

fn subscribe_interfaces<T>(
    mut register: impl FnMut(windows::core::GUID) -> windows::core::Result<T>,
) -> windows::core::Result<Vec<T>> {
    let usb = register(DEVINTERFACE_USB_DEVICE)
        .inspect_err(|e| logging::warn(format!("USB notification unavailable: {e}")));
    let bt = register(DEVINTERFACE_BLUETOOTH)
        .inspect_err(|e| logging::warn(format!("Bluetooth notification unavailable: {e}")));
    match (usb, bt) {
        (Ok(usb), Ok(bt)) => Ok(vec![usb, bt]),
        (Ok(active), Err(_)) | (Err(_), Ok(active)) => Ok(vec![active]),
        (Err(error), Err(_)) => Err(error),
    }
}

unsafe fn register_device_notification(
    hwnd: HWND,
    class_guid: windows::core::GUID,
) -> windows::core::Result<HDEVNOTIFY> {
    let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
        dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
        dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
        dbcc_classguid: class_guid,
        ..Default::default()
    };
    RegisterDeviceNotificationW(
        HANDLE(hwnd.0),
        std::ptr::from_ref(&filter).cast(),
        DEVICE_NOTIFY_WINDOW_HANDLE,
    )
}

unsafe extern "system" fn device_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DEVICECHANGE => {
            handle_device_change(wparam, lparam);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn handle_device_change(wparam: WPARAM, lparam: LPARAM) {
    let event = wparam.0 as u32;
    if event != DBT_DEVICEARRIVAL && event != DBT_DEVICEREMOVECOMPLETE {
        return;
    }
    if lparam.0 == 0 {
        return;
    }

    let hdr = &*(lparam.0 as *const DEV_BROADCAST_HDR);
    if hdr.dbch_devicetype != DBT_DEVTYP_DEVICEINTERFACE {
        return;
    }

    let offset = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
    let Some(bytes) = (hdr.dbch_size as usize).checked_sub(offset) else {
        return;
    };
    let units = bytes / size_of::<u16>();
    if !(2..=32768).contains(&units) {
        return;
    }
    // The trailing UTF-16 array belongs to the notification buffer. Never
    // search for its terminator beyond the size declared by Windows.
    let start = (lparam.0 as *const u8).add(offset).cast::<u16>();
    let path = read_device_interface_path(std::slice::from_raw_parts(start, units));
    if path.is_empty() {
        return;
    }

    let (category, vid_pid) = parse_device_path(&path);
    let tracker = match TRACKER.get() {
        Some(t) => t,
        None => return,
    };

    match event {
        DBT_DEVICEARRIVAL => {
            let mut guard = match tracker.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let elapsed = guard.record_arrival(&path, Instant::now());
            drop(guard);
            if let Some(elapsed) = elapsed {
                let ms = elapsed.as_millis() as u64;
                let threshold = Duration::from_millis(settings::get().transient_threshold_ms);
                if is_transient_disconnect(elapsed, threshold) {
                    logging::critical(format!("[瞬断] {path} — {ms}ms"));
                    push_event(
                        "transient_reconnect",
                        category,
                        vid_pid,
                        path,
                        Some(ms),
                        TrayLevel::Critical,
                        "transient_hw",
                    );
                } else {
                    logging::warn(format!("Reconnect {path} — {ms}ms"));
                    push_event(
                        "arrival",
                        category,
                        vid_pid,
                        path,
                        Some(ms),
                        TrayLevel::Warning,
                        "device_reconnect",
                    );
                }
            } else {
                logging::info(format!("Arrival {path}"));
                push_event(
                    "arrival",
                    category,
                    vid_pid,
                    path,
                    None,
                    TrayLevel::Normal,
                    "device_arrival",
                );
            }
        }
        DBT_DEVICEREMOVECOMPLETE => {
            let mut guard = match tracker.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            guard.record_disconnect(&path, Instant::now());
            drop(guard);
            logging::warn(format!("Remove {path}"));
            push_event(
                "remove",
                category,
                vid_pid,
                path,
                None,
                TrayLevel::Warning,
                "device_remove",
            );
        }
        _ => {}
    }
}

fn read_device_interface_path(units: &[u16]) -> String {
    let Some(end) = units.iter().position(|unit| *unit == 0) else {
        return String::new();
    };
    String::from_utf16(&units[..end]).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_interface_does_not_stop_the_other_monitor() {
        for supported in [DEVINTERFACE_USB_DEVICE, DEVINTERFACE_BLUETOOTH] {
            let active = subscribe_interfaces(|guid| {
                if guid == supported {
                    Ok(guid)
                } else {
                    Err(windows::core::Error::empty())
                }
            })
            .unwrap();
            assert_eq!(active, [supported]);
        }
        assert!(subscribe_interfaces::<()>(|_| Err(windows::core::Error::empty())).is_err());
    }

    #[test]
    fn reconnects_are_case_insensitive_but_specific_and_never_stale() {
        let mut tracker = DisconnectTracker::new();
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        tracker.record_disconnect("USB#1", start);
        tracker.record_disconnect("usb#1", later);
        assert_eq!(tracker.record_arrival("USB#2", later), None);
        assert_eq!(
            tracker.record_arrival("Usb#1", later),
            Some(Duration::from_secs(5))
        );
        assert_eq!(tracker.record_arrival("USB#1", later), None);
        tracker.record_disconnect("USB#1", start);
        assert_eq!(
            tracker.record_arrival("usb#1", start + DisconnectTracker::RETENTION),
            None
        );
    }

    #[test]
    fn reads_only_a_terminated_device_name_within_the_notification() {
        assert_eq!(read_device_interface_path(&[65, 0, 66]), "A");
        assert!(read_device_interface_path(&[65, 66]).is_empty());
        assert!(read_device_interface_path(&[0xd800, 0]).is_empty());
    }
}
