//! Run Windows utilities directly, with a shared deadline for exit and pipe EOF.

use crate::utils::process::CommandExt;
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn run_command_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<Output, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .hide_window()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program} 启动失败: {e}"))?;
    let started = Instant::now();
    // A descendant can inherit either pipe. Bound waiting for EOF as well as the
    // direct child, and drain both streams concurrently to prevent pipe deadlocks.
    fn drain(
        mut pipe: impl Read + Send + 'static,
    ) -> std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = sender.send(result);
        });
        receiver
    }
    let stdout = drain(child.stdout.take().ok_or("标准输出管道不可用")?);
    let stderr = drain(child.stderr.take().ok_or("标准错误管道不可用")?);
    let timeout_error = || {
        format!(
            "{program} 超时（{} 秒），操作结果尚未确认",
            timeout.as_secs()
        )
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(25));
            }
            result => {
                if child.kill().is_ok() {
                    let _ = child.wait();
                }
                return Err(match result {
                    Err(error) => format!("{program} 状态读取失败: {error}"),
                    _ => timeout_error(),
                });
            }
        }
    };
    let read = |stream: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>| {
        stream
            .recv_timeout(timeout.saturating_sub(started.elapsed()))
            .map_err(|error| match error {
                std::sync::mpsc::RecvTimeoutError::Timeout => timeout_error(),
                std::sync::mpsc::RecvTimeoutError::Disconnected => {
                    format!("{program} 输出读取线程异常终止")
                }
            })?
            .map_err(|e| format!("{program} 输出读取失败: {e}"))
    };
    Ok(Output {
        status,
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
}

#[cfg(windows)]
pub(crate) fn decode_os_text(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP};
    unsafe {
        let len = MultiByteToWideChar(CP_ACP, Default::default(), bytes, None);
        if len == 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; len as usize];
        let written = MultiByteToWideChar(CP_ACP, Default::default(), bytes, Some(&mut wide));
        if written == 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        String::from_utf16_lossy(&wide)
    }
}

#[cfg(not(windows))]
pub(crate) fn decode_os_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
