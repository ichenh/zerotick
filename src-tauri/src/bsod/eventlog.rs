//! Read Windows Event Log records on their owning thread. Only the caller
//! that starts a query spawns a worker. Concurrent scans share that result.
use super::{event_evidence, is_bugcheck_event_source, parse_bugcheck_code, BugcheckEvent};
use crate::utils::logging;
use chrono::{DateTime, Utc};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{w, Owned, HRESULT, PCWSTR};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS};
use windows::Win32::System::EventLog::{
    EvtCreateRenderContext, EvtFormatMessage, EvtFormatMessageEvent, EvtNext,
    EvtOpenPublisherMetadata, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection, EvtRender,
    EvtRenderContextSystem, EvtRenderContextUser, EvtRenderEventValues, EvtSystemEventRecordId,
    EvtSystemProviderName, EvtSystemTimeCreated, EvtVarTypeFileTime, EvtVarTypeString,
    EvtVarTypeUInt64, EVT_HANDLE, EVT_VARIANT,
};

type QueryResult = Result<BugcheckEvent, String>;
struct InFlight {
    deadline: Instant,
    clients: Vec<mpsc::Sender<QueryResult>>,
}

static CURRENT: Mutex<Option<InFlight>> = Mutex::new(None);

pub(super) fn latest() -> QueryResult {
    let (send, receive) = mpsc::channel();
    let deadline = {
        let mut current = CURRENT.lock().map_err(|_| "Event Log worker unavailable")?;
        if let Some(query) = current.as_mut() {
            // A publisher may still be blocked after the caller's timeout.
            // Do not queue new work behind it or accept a stale result.
            if Instant::now() >= query.deadline {
                return Err("Event Log provider still busy".into());
            }
            query.clients.push(send);
            query.deadline
        } else {
            let timeout = Duration::from_secs(crate::settings::get().system_query_timeout_secs);
            let deadline = Instant::now() + timeout;
            std::thread::Builder::new()
                .name("zerotick-bugcheck".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(|| read_latest(deadline))
                        .unwrap_or_else(|_| Err("Event Log worker stopped".into()));
                    let query = CURRENT.lock().ok().and_then(|mut current| current.take());
                    if let Some(query) = query {
                        for client in query.clients {
                            let _ = client.send(result.clone());
                        }
                    }
                })
                .map_err(|e| format!("Event Log worker: {e}"))?;
            *current = Some(InFlight {
                deadline,
                clients: vec![send],
            });
            deadline
        }
    };
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|e| format!("Event Log: {e}"))?
}

fn read_latest(deadline: Instant) -> QueryResult {
    // Filter sources in Rust to handle provider casing differences. Do not
    // impose an arbitrary limit on unrelated records with the same event ID.
    let query = unsafe {
        EvtQuery(
            None,
            w!("System"),
            w!("*[System[EventID=1001]]"),
            EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
        )
    }
    .map_err(|e| format!("EvtQuery: {e}"))?;
    let query = unsafe { Owned::new(query) };
    let system = context(EvtRenderContextSystem.0)?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Event Log timeout".into());
        }
        let mut raw = [0isize];
        let mut count = 0;
        match unsafe {
            EvtNext(
                *query,
                &mut raw,
                remaining.as_millis().max(1) as u32,
                0,
                &mut count,
            )
        } {
            Ok(()) if count == 1 && raw[0] != 0 => {}
            Ok(()) => return Err("EvtNext: missing record".into()),
            Err(e) if e.code() == HRESULT::from_win32(ERROR_NO_MORE_ITEMS.0) => {
                return Ok(BugcheckEvent::default())
            }
            Err(e) => return Err(format!("EvtNext: {e}")),
        }
        let event = unsafe { Owned::new(EVT_HANDLE(raw[0])) };
        let fields = render(*system, *event)?;
        let source = fields
            .string(EvtSystemProviderName.0 as usize)
            .ok_or("Event Log: missing provider name")?;
        if !is_bugcheck_event_source(Some(&source)) {
            continue;
        }
        let time = fields
            .headers()
            .get(EvtSystemTimeCreated.0 as usize)
            .filter(|v| v.Type == EvtVarTypeFileTime.0 as u32)
            .and_then(|v| from_filetime(unsafe { v.Anonymous.FileTimeVal }))
            .ok_or("Event Log: missing creation time")?;
        let record_id = fields
            .headers()
            .get(EvtSystemEventRecordId.0 as usize)
            .filter(|field| field.Type == EvtVarTypeUInt64.0 as u32)
            .and_then(|field| u32::try_from(unsafe { field.Anonymous.UInt64Val }).ok());
        let message = format_message(*event, &source)
            .map_err(|err| {
                logging::warn(format!("BugCheck event text unavailable: {err}"));
            })
            .ok();
        let raw = if message.as_deref().and_then(parse_bugcheck_code).is_none() {
            context(EvtRenderContextUser.0)
                .and_then(|cx| render(*cx, *event))
                .map(|data| {
                    (0..data.count)
                        .filter_map(|i| data.string(i))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .map_err(|err| logging::warn(format!("BugCheck raw parameters unavailable: {err}")))
                .ok()
        } else {
            None
        };
        return Ok(event_evidence(record_id, Some(time), message, raw));
    }
}

fn context(flags: u32) -> Result<Owned<EVT_HANDLE>, String> {
    let handle = unsafe { EvtCreateRenderContext(None, flags) }
        .map_err(|e| format!("EvtCreateRenderContext: {e}"))?;
    Ok(unsafe { Owned::new(handle) })
}

// EvtRender appends string data behind its array of EVT_VARIANT headers.
// Keep the full aligned buffer alive until all references have been copied.
struct Values {
    buffer: Vec<EVT_VARIANT>,
    count: usize,
}

impl Values {
    fn headers(&self) -> &[EVT_VARIANT] {
        &self.buffer[..self.count]
    }

    fn string(&self, index: usize) -> Option<String> {
        let field = self.headers().get(index)?;
        if field.Type != EvtVarTypeString.0 as u32 {
            return None;
        }
        // Only scalar string variants returned by EvtRender are read here.
        let value = unsafe { field.Anonymous.StringVal };
        if value.is_null() {
            return None;
        }
        unsafe { value.to_string() }.ok()
    }
}

fn render(context: EVT_HANDLE, event: EVT_HANDLE) -> Result<Values, String> {
    let mut used = 0;
    let mut count = 0;
    let render_into = |size, buffer, used: &mut u32, count: &mut u32| unsafe {
        EvtRender(
            Some(context),
            event,
            EvtRenderEventValues.0,
            size,
            buffer,
            used,
            count,
        )
    };
    match render_into(0, None, &mut used, &mut count) {
        Err(e) if e.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) => {}
        Err(e) => return Err(format!("EvtRender size: {e}")),
        Ok(()) => return Err("EvtRender: empty properties".into()),
    }
    if !(1..=4 * 1024 * 1024).contains(&used) {
        return Err("EvtRender: invalid property size".into());
    }
    let capacity = used;
    let mut buffer =
        vec![EVT_VARIANT::default(); (capacity as usize).div_ceil(size_of::<EVT_VARIANT>())];
    render_into(
        capacity,
        Some(buffer.as_mut_ptr().cast()),
        &mut used,
        &mut count,
    )
    .map_err(|e| format!("EvtRender: {e}"))?;
    if used > capacity || count as usize > used as usize / size_of::<EVT_VARIANT>() {
        return Err("EvtRender: invalid property count".into());
    }
    Ok(Values {
        buffer,
        count: count as usize,
    })
}

fn format_message(event: EVT_HANDLE, source: &str) -> Result<String, String> {
    let name: Vec<_> = source.encode_utf16().chain([0]).collect();
    let metadata =
        unsafe { EvtOpenPublisherMetadata(None, PCWSTR(name.as_ptr()), PCWSTR::null(), 0, 0) }
            .map_err(|e| format!("EvtOpenPublisherMetadata: {e}"))?;
    let metadata = unsafe { Owned::new(metadata) };
    let mut used = 0;
    let format_into = |dest: &mut [u16], used: &mut u32| unsafe {
        EvtFormatMessage(
            Some(*metadata),
            Some(event),
            0,
            None,
            EvtFormatMessageEvent.0,
            Some(dest),
            used,
        )
    };
    // EvtFormatMessage counts UTF-16 units. EvtRender above counts bytes.
    let mut text = vec![0u16; 1024];
    match format_into(&mut text, &mut used) {
        Ok(()) => {}
        Err(e)
            if e.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
                && used <= 2 * 1024 * 1024 =>
        {
            text.resize(used as usize, 0);
            format_into(&mut text, &mut used).map_err(|e| format!("EvtFormatMessage: {e}"))?;
        }
        Err(e) => return Err(format!("EvtFormatMessage: {e}")),
    }
    let text = text
        .get(..used as usize)
        .ok_or("EvtFormatMessage: truncated message")?;
    Ok(String::from_utf16_lossy(
        text.strip_suffix(&[0]).unwrap_or(text),
    ))
}

fn from_filetime(ticks: u64) -> Option<DateTime<Utc>> {
    let ticks = ticks.checked_sub(116_444_736_000_000_000)?;
    DateTime::from_timestamp(
        (ticks / 10_000_000) as i64,
        ((ticks % 10_000_000) * 100) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_keeps_utc_subseconds_and_rejects_absent_values() {
        assert!(from_filetime(0).is_none());
        let time = from_filetime(116_444_736_012_345_678).unwrap();
        assert_eq!(time.timestamp(), 1);
        assert_eq!(time.timestamp_subsec_nanos(), 234_567_800);
    }

    #[test]
    #[ignore = "Windows read-only Event Log metadata and System channel query"]
    fn remaining_native_read_only_smoke() {
        // Force the render path even on a PC with no recorded bugchecks.
        let events = unsafe {
            EvtQuery(
                None,
                w!("System"),
                w!("*"),
                EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
            )
        }
        .unwrap();
        let events = unsafe { Owned::new(events) };
        let mut raw = [0isize];
        let mut count = 0;
        unsafe { EvtNext(*events, &mut raw, 5000, 0, &mut count) }.unwrap();
        assert_eq!(count, 1);
        let event = unsafe { Owned::new(EVT_HANDLE(raw[0])) };
        let system = context(EvtRenderContextSystem.0).unwrap();
        let fields = render(*system, *event).unwrap();
        assert!(fields.string(EvtSystemProviderName.0 as usize).is_some());
        assert_eq!(
            fields.headers()[EvtSystemTimeCreated.0 as usize].Type,
            EvtVarTypeFileTime.0 as u32
        );
        let result = latest().unwrap();
        assert!(result.code.is_none() || result.occurred_at.is_some());
        eprintln!("smoke: Windows Event Log properties and BugCheck query succeeded");
    }
}
