//! 持久 WMI 工作线程 — COM 按 wmi crate 要求在同一线程单例初始化，避免 0x80010106

use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use wmi::{WMIConnection, WMIError};

type WmiJob = Box<dyn FnOnce(&mut Option<WMIConnection>) + Send>;

// Keep COM objects on their creating thread. A failed activation or stale
// provider must not permanently disable USB inventory and blocker checks.
// Discard the failed connection and only reconnect on a new request.
fn query_once<C, T, E>(
    cached: &mut Option<C>,
    connect: impl FnOnce() -> Result<C, E>,
    query: impl FnOnce(&C) -> Result<T, E>,
) -> Result<T, E> {
    let connection = match cached.take() {
        Some(connection) => connection,
        None => connect()?,
    };
    let value = query(&connection)?;
    *cached = Some(connection);
    Ok(value)
}

fn enqueue(job: WmiJob) -> Result<(), String> {
    static WORKER: Mutex<Option<SyncSender<WmiJob>>> = Mutex::new(None);
    let mut slot = WORKER.lock().map_err(|_| "WMI worker unavailable")?;
    let first = match slot.as_ref() {
        Some(tx) => match tx.try_send(job) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(_)) => return Err("WMI query queue is full".into()),
            Err(TrySendError::Disconnected(unsent)) => unsent,
        },
        None => job,
    };
    let (tx, rx) = mpsc::sync_channel::<WmiJob>(32);
    thread::Builder::new()
        .name("zerotick-wmi".into())
        .spawn(move || {
            let mut cached = None;
            for job in std::iter::once(first).chain(rx) {
                job(&mut cached);
            }
        })
        .map_err(|error| format!("WMI worker start failed: {error}"))?;
    *slot = Some(tx);
    Ok(())
}

/// 在专用 WMI 线程执行查询，失败时不重放请求。
pub fn run<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&WMIConnection) -> Result<T, WMIError> + Send + 'static,
{
    let (reply_tx, reply_rx) = mpsc::channel();
    let timeout = Duration::from_secs(crate::settings::get().system_query_timeout_secs);
    let started = Instant::now();
    let expired = move || format!("WMI query timed out after {} seconds", timeout.as_secs());
    enqueue(Box::new(move |cached| {
        if started.elapsed() >= timeout {
            let _ = reply_tx.send(Err(expired()));
            return;
        }
        let result = query_once(
            cached,
            || {
                WMIConnection::new().map_err(|e| {
                    let reason = format!("WMI connection failed: {e}");
                    crate::utils::logging::error(&reason);
                    reason
                })
            },
            |wmi| {
                if started.elapsed() >= timeout {
                    return Err(expired());
                }
                f(wmi).map_err(|e| e.to_string())
            },
        );
        let _ = reply_tx.send(result);
    }))?;
    let remaining = timeout.saturating_sub(started.elapsed());
    match reply_rx.recv_timeout(remaining) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(expired()),
        Err(RecvTimeoutError::Disconnected) => Err("WMI worker did not respond".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_initial_connection_does_not_poison_later_usb_queries() {
        let mut cache = None;
        let denied = query_once(
            &mut cache,
            || Err("denied"),
            |_| -> Result<u32, _> { panic!() },
        );
        assert_eq!(denied, Err("denied"));
        assert!(cache.is_none());
        assert_eq!(
            query_once(&mut cache, || Ok::<_, &str>(1), |c| Ok(*c)),
            Ok(1)
        );
        assert_eq!(
            query_once(&mut cache, || panic!(), |c| Ok::<_, &str>(*c)),
            Ok(1)
        );
    }

    #[test]
    fn stale_provider_is_discarded_without_replaying_the_failed_request() {
        let mut cache = Some(1);
        let mut attempts = 0;
        let lost = query_once(
            &mut cache,
            || panic!(),
            |_| {
                attempts += 1;
                Err::<(), _>("disconnected")
            },
        );
        assert_eq!(lost, Err("disconnected"));
        assert_eq!(attempts, 1);
        assert_eq!(
            query_once(&mut cache, || Ok::<_, &str>(2), |c| Ok(*c)),
            Ok(2)
        );
    }
}
