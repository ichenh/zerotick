//! Development only. Cargo examples are not bundled with the desktop application.
#[path = "../src/utils/elevated.rs"]
pub mod elevated;

use std::path::Path;
use std::process::Command;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;

const CHILD: &str = "--dev-elevated";

fn launch_mode(elevated: bool, child: bool) -> Result<bool, &'static str> {
    if child && !elevated {
        return Err("管理员权限未生效，已停止启动。");
    }
    Ok(!elevated)
}

fn dev_command(node: &Path, npm: &Path, root: &Path) -> Result<Command, &'static str> {
    if !node.is_absolute()
        || !npm.is_absolute()
        || !root.is_absolute()
        || !node
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("node.exe"))
        || !npm
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("npm-cli.js"))
    {
        return Err("无法确认本机的 Node.js 和 npm 路径。");
    }
    let mut cmd = Command::new(node);
    cmd.current_dir(root)
        .env("ZEROTICK_ELEVATED", "1")
        .arg(npm)
        .args(["run", "tauri", "dev"]);
    Ok(cmd)
}

fn run() -> Result<i32, &'static str> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let child = match args.as_slice() {
        [] => false,
        [arg] if arg == CHILD => true,
        _ => return Err("此开发入口不接受额外参数。"),
    };
    // Preserve npm's exact tools across UAC. No commands or paths from the
    // project are interpolated into a command line or an elevation request.
    let node = option_env!("npm_node_execpath").ok_or("请通过 npm run tauri:dev:admin 启动。")?;
    let npm = option_env!("npm_execpath").ok_or("请通过 npm run tauri:dev:admin 启动。")?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("无法定位项目根目录。")?;
    let mut cmd = dev_command(Path::new(node), Path::new(npm), root)?;
    if launch_mode(elevated::is_elevated(), child)? {
        return elevated::run_elevated_and_wait(CHILD, SW_SHOW).map_err(|e| match e {
            "permission_required" => "用户取消了 UAC 提升或未获得管理员权限。",
            _ => "无法确认管理员开发进程的退出状态。",
        });
    }
    cmd.status()
        .map_err(|_| "无法启动本机 npm 开发进程。")?
        .code()
        .ok_or("开发进程异常终止。")
}

fn main() {
    std::process::exit(run().unwrap_or_else(|error| {
        eprintln!("{error}");
        1
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uac_is_requested_only_once_and_only_if_needed() {
        assert_eq!(launch_mode(false, false), Ok(true));
        assert!(launch_mode(false, true).is_err());
        assert_eq!(launch_mode(true, false), Ok(false));
        assert_eq!(launch_mode(true, true), Ok(false));
    }

    #[test]
    fn dev_arguments_never_go_through_a_shell() {
        let node = Path::new(r"C:\Tools & Apps\node.exe");
        let npm = Path::new(r"C:\Tools & Apps\中文 %PATH%\npm-cli.js");
        let root = Path::new(r"D:\Test's (Dev)\%项目% & more");
        let cmd = dev_command(node, npm, root).unwrap();
        assert_eq!(cmd.get_program(), node.as_os_str());
        assert_eq!(cmd.get_current_dir(), Some(root));
        assert!(cmd.get_args().eq([
            npm.as_os_str(),
            "run".as_ref(),
            "tauri".as_ref(),
            "dev".as_ref()
        ]));
        assert!(dev_command(Path::new("node.exe"), npm, root).is_err());
        assert!(dev_command(node, Path::new(r"C:\unsafe.cmd"), root).is_err());
    }
}
