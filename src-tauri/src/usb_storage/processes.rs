//! Path/command-line correlation only. A match is not proof of an open handle.
use super::{volume_matches, LockingProcess, UsbCloseProcessResult};
use crate::utils::{logging, wmi_runner};
use serde::Deserialize;
use windows::core::{Owned, BOOL, PWSTR};
use windows::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, FILETIME, HANDLE, HWND, LPARAM, WAIT_EVENT, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    GetProcessTimes, IsProcessCritical, OpenProcess, QueryFullProcessImageNameW,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetShellWindow, GetWindowLongW, GetWindowThreadProcessId,
    IsWindowVisible, PostMessageW, GA_ROOTOWNER, GWL_STYLE, HWND_BROADCAST, WM_CLOSE, WS_CHILD,
    WS_DISABLED, WS_VISIBLE,
};

// Do not log or return command lines, which may contain credentials.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Row {
    process_id: u32,
    parent_process_id: Option<u32>,
    name: String,
    creation_date: Option<String>,
    executable_path: Option<String>,
    command_line: Option<String>,
}

fn query(pid: Option<u32>) -> Result<Vec<Row>, String> {
    wmi_runner::run(move |wmi| {
        let mut sql = "SELECT ProcessId, ParentProcessId, Name, CreationDate, ExecutablePath, CommandLine FROM Win32_Process".to_string();
        if let Some(pid) = pid {
            sql.push_str(&format!(" WHERE ProcessId={pid}"));
        }
        wmi.raw_query(&sql)
    })
}

fn drive_root(path: &str) -> Option<u8> {
    match path.strip_prefix(r"\\?\").unwrap_or(path).as_bytes() {
        [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic() => {
            Some(drive.to_ascii_uppercase())
        }
        _ => None,
    }
}

fn on_volume(path: &str, letter: &str, id: &str) -> bool {
    if !id.is_empty()
        && path
            .get(..id.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(id))
    {
        return true;
    }
    drive_root(path).is_some_and(|drive| letter.as_bytes().eq_ignore_ascii_case(&[drive]))
}

fn mentions(command: &str, letter: &str, id: &str) -> bool {
    on_volume(command, letter, id)
        || command.char_indices().any(|(index, c)| {
            (c.is_whitespace() || matches!(c, '"' | '\'' | '=' | ',' | ':'))
                && on_volume(&command[index + c.len_utf8()..], letter, id)
        })
}

impl Row {
    // A cached WMI path can name the previous mount of a portable program.
    // Keep the hint, but never authorize WM_CLOSE from conflicting roots.
    fn image_agrees(&self, image: Option<&str>) -> bool {
        image
            .and_then(drive_root)
            .zip(self.executable_path.as_deref().and_then(drive_root))
            .is_none_or(|(native, provider)| native == provider)
    }

    // CIM_DATETIME has microsecond precision. Some providers retain only
    // milliseconds. The exact native FILETIME is checked again on dispatch.
    fn same_process(&self, native_started: u64) -> bool {
        self.creation_date
            .as_deref()
            .and_then(cim_filetime)
            .is_some_and(|wmi| {
                let unit = if wmi % 10_000 == 0 { 10_000 } else { 10 };
                native_started != 0 && native_started / unit == wmi / unit
            })
    }

    fn excluded(&self) -> bool {
        self.parent_process_id == Some(std::process::id())
            && matches!(
                self.name.to_ascii_lowercase().as_str(),
                "powershell.exe" | "pwsh.exe"
            )
    }

    fn related(&self, image: Option<&str>, letter: &str, id: &str) -> bool {
        image
            .into_iter()
            .chain(self.executable_path.as_deref())
            .any(|path| on_volume(path, letter, id))
            || self
                .command_line
                .as_deref()
                .is_some_and(|cmd| mentions(cmd, letter, id))
    }
}

fn protected(pid: u32, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    pid <= 4
        || pid == std::process::id()
        || matches!(
            name.strip_suffix(".exe").unwrap_or(&name),
            "system"
                | "registry"
                | "smss"
                | "csrss"
                | "wininit"
                | "services"
                | "lsass"
                | "svchost"
                | "winlogon"
        )
}

// CIM DATETIME uses microseconds and a signed UTC offset in minutes.
// Retain time evidence even when the native handle cannot be opened.
fn cim_filetime(value: &str) -> Option<u64> {
    if !value.is_ascii() || value.len() != 25 || !matches!(value.as_bytes()[21], b'+' | b'-') {
        return None;
    }
    let local = chrono::NaiveDateTime::parse_from_str(&value[..21], "%Y%m%d%H%M%S%.6f").ok()?;
    let offset = value[21..].parse::<i32>().ok()?;
    let utc = local
        .and_local_timezone(chrono::FixedOffset::east_opt(offset * 60)?)
        .single()?;
    u64::try_from(utc.timestamp_micros() + 11_644_473_600_000_000)
        .ok()?
        .checked_mul(10)
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

struct Process {
    handle: Owned<HANDLE>,
    started: u64,
}

impl Process {
    fn open(pid: u32) -> windows::core::Result<Self> {
        // Keep the same process object across revalidation and dispatch.
        let handle = unsafe {
            Owned::new(OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?)
        };
        let mut created = FILETIME::default();
        unsafe {
            GetProcessTimes(
                *handle,
                &mut created,
                &mut FILETIME::default(),
                &mut FILETIME::default(),
                &mut FILETIME::default(),
            )?;
        }
        let started = ticks(created);
        Ok(Self { handle, started })
    }

    fn image(&self) -> Option<String> {
        let mut path = vec![0_u16; 32768];
        let mut len = path.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                *self.handle,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut len,
            )
        }
        .ok()?;
        String::from_utf16(path.get(..len as usize)?)
            .ok()
            .filter(|s| !s.is_empty())
    }

    fn running(&self) -> Result<bool, String> {
        running_from_wait(unsafe { WaitForSingleObject(*self.handle, 0) })
    }

    fn allowed(&self, pid: u32) -> bool {
        let mut critical = BOOL::default();
        let mut shell = 0;
        unsafe {
            let shell_window = GetShellWindow();
            !shell_window.is_invalid()
                && GetWindowThreadProcessId(shell_window, Some(&mut shell)) != 0
                && shell != 0
                && shell != pid
                && IsProcessCritical(*self.handle, &mut critical).is_ok()
                && !critical.as_bool()
                && self.running() == Ok(true)
        }
    }
}

fn running_from_wait(state: WAIT_EVENT) -> Result<bool, String> {
    match state {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(format!("usb_close:process_state_unknown:{}", state.0)),
    }
}

fn same_image(path: Option<&str>, name: &str) -> bool {
    path.and_then(|p| p.rsplit(['\\', '/']).next())
        .is_some_and(|basename| basename.eq_ignore_ascii_case(name))
}

#[derive(Clone, Copy)]
struct Window {
    hwnd: HWND,
    pid: u32,
    tid: u32,
}

impl Window {
    fn main(hwnd: HWND) -> Option<Self> {
        if hwnd.is_invalid() || hwnd == HWND_BROADCAST {
            return None;
        }
        let mut pid = 0;
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd {
                return None;
            }
            let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            (tid != 0 && pid != 0).then_some(Self { hwnd, pid, tid })
        }
    }

    fn ready(&self) -> bool {
        let style = unsafe { GetWindowLongW(self.hwnd, GWL_STYLE) } as u32;
        style & (WS_VISIBLE.0 | WS_CHILD.0 | WS_DISABLED.0) == WS_VISIBLE.0
            && Self::main(self.hwnd).is_some_and(|now| now.pid == self.pid && now.tid == self.tid)
    }
}

// Z order does not identify which document is on this volume.
fn sole_window(windows: &[Window], pid: u32) -> Option<Window> {
    let mut candidates = windows.iter().filter(|w| w.pid == pid);
    let first = *candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn windows() -> Result<Vec<Window>, String> {
    unsafe extern "system" fn visit(hwnd: HWND, state: LPARAM) -> BOOL {
        // EnumWindows is synchronous and never retains the callback data.
        if let Some(window) = Window::main(hwnd) {
            unsafe { &mut *(state.0 as *mut Vec<Window>) }.push(window);
        }
        true.into()
    }
    let mut list = Vec::new();
    unsafe { EnumWindows(Some(visit), LPARAM(std::ptr::from_mut(&mut list) as isize)) }
        .map_err(|err| format!("usb_close:enumerate_windows:{err}"))?;
    Ok(list)
}

pub(super) fn find(letter: &str, expected_volume_id: &str) -> Result<Vec<LockingProcess>, String> {
    find_many(&[(letter, expected_volume_id)])
}

fn verify(volumes: &[(&str, &str)]) -> Result<(), String> {
    if volumes.is_empty()
        || !volumes
            .iter()
            .all(|&(letter, id)| volume_matches(letter, id))
    {
        return Err("usb_close:target_changed".into());
    }
    Ok(())
}

pub(super) fn find_many(volumes: &[(&str, &str)]) -> Result<Vec<LockingProcess>, String> {
    verify(volumes)?;
    let snapshot_start = ticks(unsafe { GetSystemTimeAsFileTime() });
    let rows = query(None)?;
    if rows.is_empty() {
        return Err("usb_close:process_query_empty".into());
    }
    // Window enumeration is supplementary. Keep all evidence even if it
    // fails, but never offer to close a window we could not identify.
    let windows = windows().unwrap_or_else(|error| {
        logging::warn(format!("USB process correlation: {error}"));
        Vec::new()
    });
    let mut result = Vec::new();
    for row in rows {
        let pid = row.process_id;
        if row.excluded() {
            continue;
        }
        let mut matches: Vec<_> = volumes
            .iter()
            .copied()
            .filter(|&(letter, id)| row.related(None, letter, id))
            .collect();
        let missing_image = row
            .executable_path
            .as_deref()
            .unwrap_or_default()
            .is_empty();
        if matches.is_empty() && !missing_image {
            continue;
        }
        // Never combine a stale WMI row with an identity born during the scan.
        // Preserve the original row as a manual-only hint if in doubt.
        let process = Process::open(pid)
            .ok()
            .filter(|p| p.started < snapshot_start);
        if process.as_ref().is_some_and(|p| p.running() == Ok(false)) {
            continue;
        }
        let created = row.creation_date.as_deref().and_then(cim_filetime);
        // If both clocks are available and contradict each other, keep the
        // WMI hint separate from the replacement process's image and time.
        let process = process.filter(|p| created.is_none() || row.same_process(p.started));
        let image = process.as_ref().and_then(Process::image);
        // WMI omits ExecutablePath for some callers. Supplement its evidence
        // with the query-limited handle without dropping command-line hits.
        if missing_image {
            if let Some(path) = image.as_deref() {
                for &(letter, id) in volumes {
                    if on_volume(path, letter, id) && !matches.contains(&(letter, id)) {
                        matches.push((letter, id));
                    }
                }
            }
        }
        if matches.is_empty() {
            continue;
        }
        let started = process.as_ref().map(|p| p.started).or(created);
        let can_close = !protected(pid, &row.name)
            && same_image(image.as_deref(), &row.name)
            && row.image_agrees(image.as_deref())
            && process
                .as_ref()
                .is_some_and(|p| created.is_some() && p.allowed(pid))
            && sole_window(&windows, pid).is_some_and(|window| window.ready());
        let path = image.or(row.executable_path);
        for (letter, id) in matches {
            result.push(LockingProcess {
                drive_letter: letter.into(),
                volume_id: id.into(),
                pid,
                started_at: started.map(|s| s.to_string()).unwrap_or_default(),
                name: row.name.clone(),
                path: path.clone(),
                confidence: "possible".into(),
                can_close,
            });
        }
    }
    verify(volumes)?;
    Ok(result)
}

fn status(status: &str) -> UsbCloseProcessResult {
    UsbCloseProcessResult {
        status: status.into(),
    }
}

pub(super) fn request_close(
    pid: u32,
    letter: &str,
    expected_process_name: &str,
    expected_started_at: &str,
    expected_volume_id: &str,
) -> Result<UsbCloseProcessResult, String> {
    let name = expected_process_name.trim();
    if protected(pid, name) {
        return Ok(status("protected"));
    }
    if name.is_empty() || name.len() > 260 || name.contains(['\r', '\n', '\0', '\\', '/']) {
        return Err("usb_close:invalid_process_name".into());
    }
    let started = expected_started_at
        .parse::<u64>()
        .ok()
        .filter(|t| *t != 0)
        .ok_or("usb_close:target_changed")?;
    verify(&[(letter, expected_volume_id)])?;
    let process = match Process::open(pid) {
        Ok(process) => process,
        Err(error)
            if error.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
        {
            return Ok(status("not_found"))
        }
        Err(error) => return Err(format!("usb_close:open_process:{error}")),
    };
    if !process.running()? {
        return Ok(status("not_found"));
    }
    let image = process.image();
    if process.started != started || !same_image(image.as_deref(), name) {
        return Err("usb_close:target_changed".into());
    }
    let rows = query(Some(pid))?;
    if !process.running()? {
        return Ok(status("not_found"));
    }
    let row = confirmed_row(&rows, pid, name, started)?;
    if !row.image_agrees(image.as_deref()) {
        return Err("usb_close:target_changed".into());
    }
    if row.excluded() || protected(pid, &row.name) || !process.allowed(pid) {
        return Ok(status("protected"));
    }
    if !row.related(image.as_deref(), letter, expected_volume_id) {
        return Err("usb_close:not_related_to_volume".into());
    }
    let windows = windows()?;
    queue_close(
        pid,
        &windows,
        || {
            verify(&[(letter, expected_volume_id)])?;
            process.running()
        },
        Window::ready,
        |window| {
            // Applications may prompt, ignore or veto this request. Never wait
            // on their UI thread or claim a handle has been released.
            unsafe { PostMessageW(Some(window.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }
                .map_err(|error| format!("usb_close:post_message:{error}"))
        },
    )
}

fn confirmed_row<'a>(
    rows: &'a [Row],
    pid: u32,
    name: &str,
    started: u64,
) -> Result<&'a Row, String> {
    match rows {
        [] => Err("usb_close:process_query_empty".into()),
        [row]
            if row.process_id == pid
                && row.name.eq_ignore_ascii_case(name)
                && row.same_process(started) =>
        {
            Ok(row)
        }
        _ => Err("usb_close:target_changed".into()),
    }
}

fn queue_close(
    pid: u32,
    windows: &[Window],
    still_running: impl FnOnce() -> Result<bool, String>,
    ready: impl FnOnce(&Window) -> bool,
    post: impl FnOnce(Window) -> Result<(), String>,
) -> Result<UsbCloseProcessResult, String> {
    let Some(window) = sole_window(windows, pid) else {
        return Ok(status("no_window"));
    };
    if !still_running()? {
        return Ok(status("not_found"));
    }
    if !ready(&window) {
        return Ok(status("no_window"));
    }
    post(window)?;
    Ok(status("requested"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = r"\\?\Volume{11111111-2222-3333-4444-555555555555}\";

    #[test]
    fn path_hints_are_bounded_and_case_insensitive() {
        for cmd in [
            r"e:\tool.exe",
            r#"app "E:/目录/文件""#,
            r"app 'e:\folder'",
            r"app --source=E:\a",
            r"app /file:E:\a",
            r"app a,E:\a",
            "app\u{3000}E:/a",
            r"app \\?\E:\file",
            ID,
        ] {
            assert!(mentions(cmd, "E", ID), "{cmd}");
        }
        for cmd in [
            r"app EE:\file",
            "app E:",
            "app e:local",
            "app /e:/",
            r"app F:\file",
        ] {
            assert!(!mentions(cmd, "E", ID), "{cmd}");
        }
        assert!(!on_volume(r"C:\app E:\other", "E", ID));
        assert!(!on_volume(
            r"\\?\Volume{11111111-2222-3333-4444-555555555556}\",
            "E",
            ID
        ));
    }

    #[test]
    fn reassigned_portable_app_keeps_a_hint_without_authorizing_close() {
        let mut row = Row {
            process_id: 1234,
            parent_process_id: None,
            name: "Editor.exe".into(),
            creation_date: None,
            executable_path: Some(r"\\?\E:\App\Editor.exe".into()),
            command_line: Some(r"Editor.exe G:\Notes".into()),
        };
        let moved = Some(r"C:\App\Editor.exe");
        assert!(same_image(moved, &row.name));
        assert!(row.related(moved, "E", ID));
        assert!(!row.image_agrees(moved));
        assert!(row.image_agrees(Some("e:/app/editor.exe")));
        row.executable_path = None;
        assert!(row.image_agrees(moved));
        assert!(row.related(moved, "G", ID));
    }

    #[test]
    fn evidence_retains_volume_binding_and_excludes_own_helpers() {
        let mut row = Row {
            process_id: u32::MAX,
            parent_process_id: Some(std::process::id()),
            name: "PwSh.ExE".into(),
            creation_date: None,
            executable_path: Some(r"F:\app.exe".into()),
            command_line: Some(r"app E:\file".into()),
        };
        assert!(row.excluded());
        row.parent_process_id = None;
        assert!(!row.excluded());
        assert!(row.related(None, "F", ID));
        assert!(row.related(None, "E", ID));
        assert!(!row.related(None, "G", ID));
        assert!(row.related(Some(r"G:\app.exe"), "G", ID));
    }

    #[test]
    fn denies_protected_or_unverified_targets() {
        assert!(protected(4, "app.exe"));
        assert!(protected(std::process::id(), "app.exe"));
        assert!(protected(u32::MAX, "SvChOsT.EXE"));
        assert!(protected(u32::MAX, "LSASS"));
        assert!(!protected(u32::MAX, "myapp.exe"));
        assert!(same_image(Some(r"E:\myapp.exe"), "MYAPP.EXE"));
        assert!(!same_image(None, "myapp.exe"));
        assert!(!same_image(Some(r"E:\notmyapp.exe"), "myapp.exe"));
    }

    #[test]
    fn cim_time_preserves_offset_and_fraction() {
        let expected = Some(116_444_736_001_234_560);
        assert_eq!(cim_filetime("19700101080000.123456+480"), expected);
        assert_eq!(cim_filetime("19691231190000.123456-300"), expected);
        assert_eq!(cim_filetime("19700101000000.******+000"), None);
        assert_eq!(cim_filetime("missing"), None);
    }

    #[test]
    fn wmi_hints_cannot_authorize_a_recycled_pid_or_ambiguous_query() {
        let row = || Row {
            process_id: 50,
            parent_process_id: None,
            name: "Editor.exe".into(),
            creation_date: Some("19700101080000.123456+480".into()),
            executable_path: None,
            command_line: None,
        };
        let start = 116_444_736_001_234_567;
        let check = |rows: &[Row]| confirmed_row(rows, 50, "EDITOR.EXE", start).is_ok();
        assert!(check(&[row()]));
        assert!(!check(&[]));
        assert!(!check(&[row(), row()]));
        assert!(!check(&[Row {
            process_id: 51,
            ..row()
        }]));
        assert!(!check(&[Row {
            name: "Other.exe".into(),
            ..row()
        }]));
        assert!(!check(&[Row {
            creation_date: None,
            ..row()
        }]));
        for (fraction, accepted) in [
            ("123000", true),
            ("123455", false),
            ("124000", false),
            ("******", false),
        ] {
            let creation_date = Some(format!("19700101000000.{fraction}+000"));
            assert_eq!(
                check(&[Row {
                    creation_date,
                    ..row()
                }]),
                accepted
            );
        }
    }

    #[test]
    fn close_simulation_refuses_ambiguous_stale_or_inaccessible_windows() {
        let one = Window {
            hwnd: HWND::default(),
            pid: 41,
            tid: 71,
        };
        let other = Window { pid: 42, ..one };
        let second = Window { tid: 70, ..one };
        let denied = || -> Result<bool, String> { Err("usb_close:target_changed".into()) };
        let no_post = |_: Window| -> Result<(), String> { panic!("unexpected WM_CLOSE") };
        for windows in [&[][..], &[other], &[one, second], &[second, other, one]] {
            assert_eq!(
                queue_close(41, windows, || Ok(true), |_| true, no_post)
                    .unwrap()
                    .status,
                "no_window"
            );
        }
        assert!(queue_close(41, &[one], denied, |_| true, no_post).is_err());
        assert!(queue_close(
            41,
            &[one],
            || running_from_wait(windows::Win32::Foundation::WAIT_FAILED),
            |_| true,
            no_post
        )
        .is_err());
        assert_eq!(
            queue_close(
                41,
                &[one],
                || running_from_wait(WAIT_OBJECT_0),
                |_| true,
                no_post
            )
            .unwrap()
            .status,
            "not_found"
        );
        assert_eq!(
            queue_close(41, &[one], || Ok(true), |_| false, no_post)
                .unwrap()
                .status,
            "no_window"
        );
        assert!(queue_close(41, &[one], || Ok(true), |_| true, |_| Err("UIPI".into())).is_err());
        let mut sent = Vec::new();
        let result = queue_close(
            41,
            &[other, one],
            || running_from_wait(WAIT_TIMEOUT),
            |_| true,
            |window| {
                sent.push(window.tid);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sent, [71]);
        assert_eq!(result.status, "requested");
    }

    #[test]
    #[ignore = "Windows read-only integration: local WMI, process and volume metadata"]
    fn read_only_process_smoke() {
        let me = Process::open(std::process::id()).expect("open current process");
        assert!(me.running() == Ok(true) && me.started != 0 && me.image().is_some());
        let snapshot = query(Some(std::process::id())).unwrap();
        assert!(matches!(snapshot.as_slice(), [row] if row.same_process(me.started)));
        let letter =
            super::super::normalize_drive_letter(&std::env::var("SystemDrive").unwrap()).unwrap();
        let id = super::super::volume_identity(&letter).expect("system volume GUID");
        let rows = find(&letter, &id).expect("read-only process correlation");
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|p| {
            p.drive_letter == letter
                && p.volume_id == id
                && p.confidence == "possible"
                && (!p.can_close || (!protected(p.pid, &p.name) && !p.started_at.is_empty()))
        }));
    }
}
