//! 检测当前进程是否以管理员权限运行，并请求 UAC 提升重启

use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::core::{w, Owned};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, WAIT_OBJECT_0};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{SHOW_WINDOW_CMD, SW_SHOW};

/// 当前进程是否已提升（管理员 / UAC 已授权）
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }

        let token = Owned::new(token);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            *token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();

        ok && elevation.TokenIsElevated != 0
    }
}

/// Relaunch only the current executable, wait for its result, and close its process handle.
/// The caller supplies fixed switches and validated arguments, never a shell command.
pub fn run_elevated_and_wait(parameters: &str, show: SHOW_WINDOW_CMD) -> Result<i32, &'static str> {
    let exe = std::env::current_exe().map_err(|_| "permission_required")?;
    let path: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    let args: Vec<_> = parameters.encode_utf16().chain([0]).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(path.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: show.0,
        ..Default::default()
    };
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        if init.is_err() && init != RPC_E_CHANGED_MODE {
            return Err("helper_failed");
        }
        let launched = ShellExecuteExW(&mut info);
        if init.is_ok() {
            CoUninitialize();
        }
        launched.map_err(|_| "permission_required")?;
        let handle = info.hProcess;
        if handle.is_invalid() {
            return Err("helper_failed");
        }
        let process = Owned::new(handle);
        if WaitForSingleObject(*process, INFINITE) != WAIT_OBJECT_0 {
            return Err("helper_failed");
        }
        let mut code = 0;
        GetExitCodeProcess(*process, &mut code).map_err(|_| "helper_failed")?;
        Ok(code as i32)
    }
}

/// 以管理员身份重新启动当前可执行文件（触发 UAC）
pub fn relaunch_as_admin(background: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
    let wide: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let background_arg: Vec<u16> = "--background\0".encode_utf16().collect();
    let parameters = if background {
        PCWSTR(background_arg.as_ptr())
    } else {
        PCWSTR::null()
    };

    unsafe {
        let result = ShellExecuteW(
            None,
            windows::core::w!("runas"),
            PCWSTR(wide.as_ptr()),
            parameters,
            PCWSTR::null(),
            SW_SHOW,
        );
        if result.0 as isize <= 32 {
            return Err("用户取消了 UAC 提升或未获得管理员权限".into());
        }
    }
    Ok(())
}
