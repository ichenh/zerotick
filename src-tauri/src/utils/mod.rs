//! 基础设施模块：日志、GUID 常量、设备路径解析。

pub mod command;
pub mod device_name;
pub mod device_path;
pub mod elevated;
pub mod guid;
pub mod logging;
pub mod process;
pub(crate) mod windows_host;
pub mod wmi_runner;

/// Stage next to the destination. A failed write must leave the old JSON intact.
pub(crate) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::fs;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut file;
    let staging = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), id));
        match fs::File::create_new(&tmp) {
            Ok(handle) => {
                file = handle;
                break tmp;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let write = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = write.and_then(|_| fs::rename(&staging, path));
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result
}
