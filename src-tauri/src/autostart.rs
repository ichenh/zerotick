//! 登录自启：普通模式使用当前用户启动项，管理员模式使用最高权限计划任务。

use crate::utils::{elevated, logging};
use std::sync::{Mutex, OnceLock};
use tauri::AppHandle;
use tauri_plugin_autostart::ManagerExt;
use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, RPC_E_CHANGED_MODE, VARIANT_BOOL};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, ITaskFolder, ITaskService, TaskScheduler, TASK_ACTION_EXEC,
    TASK_CREATE, TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_INTERACTIVE_TOKEN, TASK_RUNLEVEL_HIGHEST,
    TASK_TRIGGER_LOGON, TASK_UPDATE,
};
use windows::Win32::System::Variant::VARIANT;

const ELEVATED_TASK_PREFIX: &str = "ZeroTick Elevated Startup";
const BACKGROUND_ARG: &str = "--background";

static LAST_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// 启动后同步自启状态。错误保留给设置页读取，不弹终端或系统脚本窗口。
pub fn sync_on_startup(app: &AppHandle, enabled: bool, run_as_admin: bool) {
    let result = sync(app, enabled, run_as_admin);
    if let Err(error) = &result {
        logging::warn(format!("登录自启同步失败: {error}"));
    }
    set_last_error(result.err());
}

/// 用户保存设置时同步。管理员自启必须由已提升进程创建，以免形成每次登录都弹 UAC 的循环。
pub fn sync(app: &AppHandle, enabled: bool, run_as_admin: bool) -> Result<(), String> {
    if enabled && run_as_admin {
        if !elevated::is_elevated() {
            return Err(
                "AUTOSTART_ADMIN_REQUIRED: 需要先确认一次管理员权限，才能建立静默的管理员自启任务"
                    .into(),
            );
        }
        enable_elevated_startup(app)
    } else if enabled {
        disable_elevated_task()?;
        enable_standard_startup(app)
    } else {
        disable_standard_startup(app)?;
        disable_elevated_task()
    }
}

pub fn take_last_error() -> Option<String> {
    LAST_ERROR
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|mut error| error.take())
}

fn set_last_error(error: Option<String>) {
    if let Ok(mut slot) = LAST_ERROR.get_or_init(|| Mutex::new(None)).lock() {
        *slot = error;
    }
}

fn enable_elevated_startup(app: &AppHandle) -> Result<(), String> {
    let created = register_elevated_task().map_err(|error| {
        format!("AUTOSTART_TASK_FAILED: Windows 无法建立最高权限登录任务: {error}")
    })?;
    finish_elevated_startup(
        created,
        disable_standard_startup(app),
        disable_elevated_task,
    )
}

fn finish_elevated_startup(
    created: bool,
    removal: Result<(), String>,
    rollback: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let Err(error) = removal else {
        return Ok(());
    };
    // Never remove an existing logon task after a failed sync.
    let outcome = if created {
        match rollback() {
            Ok(()) => "已移除本次新建的管理员自启任务".to_owned(),
            Err(reason) => format!("无法撤销新建的管理员自启任务（{reason}）"),
        }
    } else {
        "已保留现有管理员自启任务".to_owned()
    };
    Err(format!(
        "AUTOSTART_TASK_FAILED: 无法移除旧的普通自启项，{outcome}: {error}"
    ))
}

fn enable_standard_startup(app: &AppHandle) -> Result<(), String> {
    let manager = app.autolaunch();
    manager.enable().map_err(|error| {
        format!("AUTOSTART_STANDARD_FAILED: Windows 无法建立当前用户启动项: {error}")
    })?;
    match manager.is_enabled() {
        Ok(true) => Ok(()),
        Ok(false) => Err("AUTOSTART_STANDARD_FAILED: Windows 未启用当前用户启动项".into()),
        Err(error) => Err(format!(
            "AUTOSTART_STANDARD_FAILED: 无法确认当前用户启动项: {error}"
        )),
    }
}

fn disable_standard_startup(app: &AppHandle) -> Result<(), String> {
    let manager = app.autolaunch();
    match manager.is_enabled() {
        Ok(true) => {
            let removed = manager.disable().map_err(|error| error.to_string());
            let enabled = manager.is_enabled().map_err(|error| error.to_string());
            confirm_standard_removal(removed, enabled)
        }
        Ok(false) => Ok(()),
        Err(error) => Err(format!(
            "AUTOSTART_STANDARD_FAILED: Windows 无法读取当前用户启动项: {error}"
        )),
    }
}

fn confirm_standard_removal(
    result: Result<(), String>,
    enabled: Result<bool, String>,
) -> Result<(), String> {
    if matches!(enabled, Ok(false)) {
        if let Err(error) = result {
            logging::warn(format!("普通自启移除时返回错误，但已复核未启用: {error}"));
        }
        return Ok(());
    }
    let cause = enabled.err().unwrap_or_else(|| "启动项仍然启用".to_owned());
    let detail = result
        .err()
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    Err(format!(
        "AUTOSTART_STANDARD_FAILED: 无法确认普通自启已停用: {cause}{detail}"
    ))
}

fn with_task_scheduler<T>(
    operation: impl FnOnce(&ITaskService, &ITaskFolder) -> windows::core::Result<T>,
) -> Result<T, String> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uninitialize = if init.is_ok() {
            true
        } else if init == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(format!("COM 初始化失败: {init:?}"));
        };

        let result = (|| {
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            service.Connect(&empty, &empty, &empty, &empty)?;
            let root = service.GetFolder(&BSTR::from("\\"))?;
            operation(&service, &root)
        })()
        .map_err(|error| error.to_string());

        if uninitialize {
            CoUninitialize();
        }
        result
    }
}

fn current_task_user(service: &ITaskService) -> windows::core::Result<String> {
    unsafe {
        let user = service.ConnectedUser()?.to_string();
        let domain = service.ConnectedDomain()?.to_string();
        if user.trim().is_empty() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "无法确认当前登录用户",
            ));
        }
        if domain.is_empty() || user.contains('\\') {
            Ok(user)
        } else {
            Ok(format!("{domain}\\{user}"))
        }
    }
}

fn current_user_task_name(service: &ITaskService) -> windows::core::Result<String> {
    let user = current_task_user(service)?;
    let safe_user: String = user
        .chars()
        .map(|character| match character {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();
    Ok(format!("{ELEVATED_TASK_PREFIX} - {safe_user}"))
}

fn task_present(result: windows::core::Result<()>) -> windows::core::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error)
            if error.code() == windows::core::HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) =>
        {
            Ok(false)
        }
        // SCHED_E_ACCOUNT_INFORMATION_NOT_SET is not evidence of absence.
        Err(error) => Err(error),
    }
}

fn register_elevated_task() -> Result<bool, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("无法读取 ZeroTick 程序路径: {error}"))?;
    let executable = executable.to_string_lossy().into_owned();
    let working_directory = std::path::Path::new(&executable)
        .parent()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();

    with_task_scheduler(|service, root| unsafe {
        let user = current_task_user(service)?;
        let task_name = current_user_task_name(service)?;
        let name = BSTR::from(task_name.as_str());
        let existed = task_present(root.GetTask(&name).map(|_| ()))?;
        let definition = service.NewTask(0)?;

        let registration = definition.RegistrationInfo()?;
        registration.SetAuthor(&BSTR::from("ZeroTick"))?;
        registration.SetDescription(&BSTR::from(
            "Starts ZeroTick silently with administrator rights when this user signs in.",
        ))?;

        let principal = definition.Principal()?;
        principal.SetUserId(&BSTR::from(user.as_str()))?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;

        let settings = definition.Settings()?;
        settings.SetEnabled(VARIANT_BOOL(-1))?;
        settings.SetAllowDemandStart(VARIANT_BOOL(-1))?;
        settings.SetStartWhenAvailable(VARIANT_BOOL(-1))?;
        settings.SetDisallowStartIfOnBatteries(VARIANT_BOOL(0))?;
        settings.SetStopIfGoingOnBatteries(VARIANT_BOOL(0))?;
        settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
        // ZeroTick 是常驻托盘程序，不能使用任务计划程序默认的 72 小时上限。
        settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;

        let trigger = definition.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
        let logon_trigger: ILogonTrigger = trigger.cast()?;
        logon_trigger.SetUserId(&BSTR::from(user.as_str()))?;
        logon_trigger.SetDelay(&BSTR::from("PT5S"))?;

        let action = definition.Actions()?.Create(TASK_ACTION_EXEC)?;
        let exec_action: IExecAction = action.cast()?;
        exec_action.SetPath(&BSTR::from(executable.as_str()))?;
        exec_action.SetArguments(&BSTR::from(BACKGROUND_ARG))?;
        if !working_directory.is_empty() {
            exec_action.SetWorkingDirectory(&BSTR::from(working_directory.as_str()))?;
        }

        let empty = VARIANT::default();
        root.RegisterTaskDefinition(
            &name,
            &definition,
            // Refuse a create/update race instead of replacing another task
            // and mistaking it for one we can roll back.
            if existed {
                TASK_UPDATE.0
            } else {
                TASK_CREATE.0
            },
            &empty,
            &empty,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &empty,
        )?;
        Ok(!existed)
    })
}

fn disable_elevated_task() -> Result<(), String> {
    with_task_scheduler(|service, root| unsafe {
        let task_name = current_user_task_name(service)?;
        let name = BSTR::from(task_name.as_str());
        if task_present(root.GetTask(&name).map(|_| ()))? {
            root.DeleteTask(&name, 0)?;
        }
        Ok(())
    })
    .map_err(|error| format!("AUTOSTART_TASK_FAILED: Windows 无法移除最高权限登录任务: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_task_is_distinct_from_denied_or_broken_account() {
        use windows::core::{Error, HRESULT};
        assert!(task_present(Ok(())).unwrap());
        assert!(!task_present(Err(Error::from_hresult(HRESULT::from_win32(
            ERROR_FILE_NOT_FOUND.0
        ))))
        .unwrap());
        for hr in [
            windows::Win32::Foundation::E_ACCESSDENIED,
            HRESULT(0x8004_130f_u32 as i32),
        ] {
            assert_eq!(
                task_present(Err(Error::from_hresult(hr)))
                    .unwrap_err()
                    .code(),
                hr
            );
        }
    }

    #[test]
    fn rollback_only_applies_to_new_tasks_and_reports_secondary_failures() {
        assert!(finish_elevated_startup(false, Err("failed".into()), || panic!()).is_err());
        assert!(finish_elevated_startup(true, Ok(()), || panic!()).is_ok());
        let failure =
            finish_elevated_startup(true, Err("initial".into()), || Err("rollback".into()))
                .unwrap_err();
        assert!(failure.contains("initial") && failure.contains("rollback"));
    }

    #[test]
    fn localized_messages_never_substitute_for_a_readback() {
        assert!(confirm_standard_removal(Ok(()), Ok(true)).is_err());
        for message in ["not found", "找不到", "nicht gefunden"] {
            assert!(
                confirm_standard_removal(Err(message.into()), Err("access denied".into())).is_err()
            );
            assert!(confirm_standard_removal(Err(message.into()), Ok(false)).is_ok());
        }
    }
}
