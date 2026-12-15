//! Diagnostic UI-thread scheduled CPU time. ETW and frame boundaries share the QPC clock.
use crate::Error;
use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::CoCreateGuid,
            Diagnostics::Etw::*,
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::GetCurrentThreadId,
        },
    },
    core::{PCWSTR, PWSTR},
};

pub(super) fn counter() -> Result<i64, Error> {
    let mut ticks = 0;
    // SAFETY: QPC writes one i64 into the caller's stack.
    unsafe {
        QueryPerformanceCounter(&mut ticks)?;
    }
    Ok(ticks)
}

struct Switches {
    tid: u32,
    events: Vec<(i64, bool)>,
}

unsafe extern "system" fn switched(record: *mut EVENT_RECORD) {
    // SAFETY: ProcessTrace calls this on its single consumer thread. The payload
    // of a Thread/CSwitch starts with two ULONGs, NewThreadId and OldThreadId.
    // The boxed consumer context and the record both outlive this callback.
    unsafe {
        let e = &*record;
        if e.EventHeader.ProviderId != ThreadGuid
            || e.EventHeader.EventDescriptor.Opcode != 36
            || e.UserDataLength < 8
        {
            return;
        }
        let state = &mut *e.UserContext.cast::<Switches>();
        let ids = e.UserData.cast::<u32>();
        let entering = ids.read_unaligned() == state.tid;
        if entering || ids.add(1).read_unaligned() == state.tid {
            state.events.push((e.EventHeader.TimeStamp, entering));
        }
    }
}

#[repr(C)]
struct Properties {
    header: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
    file: [u16; 260],
}
impl Properties {
    fn new() -> Self {
        Self {
            header: EVENT_TRACE_PROPERTIES {
                Wnode: WNODE_HEADER {
                    BufferSize: size_of::<Self>() as u32,
                    ClientContext: 1,
                    Flags: WNODE_FLAG_TRACED_GUID,
                    ..Default::default()
                },
                BufferSize: 64,
                FlushTimer: 1,
                LogFileMode: EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_SYSTEM_LOGGER_MODE,
                EnableFlags: EVENT_TRACE_FLAG_CSWITCH,
                LoggerNameOffset: std::mem::offset_of!(Self, name) as u32,
                ..Default::default()
            },
            name: [0; 128],
            file: [0; 260],
        }
    }
}

struct Session(Option<CONTROLTRACE_HANDLE>);
impl Session {
    fn stop(&mut self) -> Result<(), Error> {
        if let Some(handle) = self.0 {
            let mut p = Properties::new();
            p.header.LogFileNameOffset = std::mem::offset_of!(Properties, file) as u32;
            // SAFETY: The unique handle identifies only the session started here.
            unsafe {
                ControlTraceW(
                    handle,
                    PCWSTR::null(),
                    &mut p.header,
                    EVENT_TRACE_CONTROL_STOP,
                )
                .ok()?;
            }
            self.0 = None;
            if p.header.EventsLost != 0 || p.header.RealTimeBuffersLost != 0 {
                return Err(Error::Check("CSwitch events lost during cluster spike"));
            }
        }
        Ok(())
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub(super) struct CpuTrace {
    session: Session,
    reader: Option<JoinHandle<Result<Switches, Error>>>,
}

impl CpuTrace {
    pub fn start() -> Result<Option<Self>, Error> {
        let mut name: Vec<_> = format!("Island cluster CPU {}", std::process::id())
            .encode_utf16()
            .chain([0])
            .collect();
        let mut p = Properties::new();
        let mut handle = CONTROLTRACE_HANDLE::default();
        // SAFETY: StartTraceW copies the name and self-contained property block.
        let status = unsafe {
            p.header.Wnode.Guid = CoCreateGuid()?;
            StartTraceW(&mut handle, PCWSTR(name.as_ptr()), &mut p.header)
        };
        if matches!(status, ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD) {
            return Ok(None);
        }
        status.ok()?;
        let session = Session(Some(handle));
        // SAFETY: Read the calling UI thread's ID before starting the consumer.
        let tid = unsafe { GetCurrentThreadId() };
        let (tx, rx) = mpsc::sync_channel(1);
        let reader = thread::Builder::new()
            .name("cluster CSwitch".into())
            .spawn(move || {
                let mut events = Box::new(Switches {
                    tid,
                    events: Vec::new(),
                });
                let mut log = EVENT_TRACE_LOGFILEW {
                    LoggerName: PWSTR(name.as_mut_ptr()),
                    Anonymous1: EVENT_TRACE_LOGFILEW_0 {
                        ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME
                            | PROCESS_TRACE_MODE_EVENT_RECORD
                            | PROCESS_TRACE_MODE_RAW_TIMESTAMP,
                    },
                    Anonymous2: EVENT_TRACE_LOGFILEW_1 {
                        EventRecordCallback: Some(switched),
                    },
                    Context: std::ptr::from_mut(events.as_mut()).cast(),
                    ..Default::default()
                };
                // SAFETY: The name, callback and boxed context remain valid until
                // ProcessTrace returns on this thread after the controller stops it.
                unsafe {
                    let handle = OpenTraceW(&mut log);
                    if handle.Value == u64::MAX {
                        return Err(windows::core::Error::from_thread().into());
                    }
                    let _ = tx.send(());
                    let result = ProcessTrace(&[handle], None, None);
                    CloseTrace(handle).ok()?;
                    result.ok()?;
                }
                Ok(*events)
            })?;
        let mut trace = Self {
            session,
            reader: Some(reader),
        };
        if rx.recv().is_err() {
            return Err(trace
                .reader
                .take()
                .expect("reader just started")
                .join()
                .ok()
                .and_then(Result::err)
                .unwrap_or(Error::Check("CSwitch consumer unavailable")));
        }
        Ok(Some(trace))
    }

    pub fn samples(mut self, frames: &[(i64, i64)]) -> Result<Vec<Duration>, Error> {
        self.session.stop()?;
        let mut switches = self
            .reader
            .take()
            .expect("single trace consumer")
            .join()
            .map_err(|_| Error::Check("CSwitch consumer interrupted"))??
            .events;
        switches.sort_unstable();
        if switches.is_empty() {
            return Err(Error::Check("UI thread produced no CSwitch events"));
        }
        let mut hz = 0;
        // SAFETY: This is the frequency of the QPC clock used by the ETW session.
        unsafe {
            QueryPerformanceFrequency(&mut hz)?;
        }
        let mut result = Vec::with_capacity(frames.len());
        for &(begin, end) in frames {
            let mut ticks = end - begin;
            let first = switches.partition_point(|&(at, _)| at < begin);
            let mut away = None;
            // Both counter reads execute on the UI thread. Within them each
            // switch out must pair with a subsequent switch in on some processor.
            for &(at, entering) in switches[first..].iter().take_while(|&&(at, _)| at < end) {
                if entering {
                    if let Some(out) = away.take() {
                        ticks -= at - out;
                    }
                } else {
                    away = Some(at);
                }
            }
            if away.is_some() || ticks < 0 {
                return Err(Error::Check("incomplete CSwitch interval in UI frame"));
            }
            result.push(Duration::from_secs_f64(ticks as f64 / hz as f64));
        }
        Ok(result)
    }
}
impl Drop for CpuTrace {
    fn drop(&mut self) {
        let _ = self.session.stop();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;

    #[test]
    fn abandoning_trace_waits_for_the_consumer_to_finish() {
        let (allow, wait) = mpsc::sync_channel(0);
        let (enter, dropping) = mpsc::sync_channel(0);
        let (exit, done) = mpsc::sync_channel(0);
        // This models an already stopped ETW session whose consumer is still
        // unwinding. It also exercises Drop on a machine without CSwitch privileges.
        let reader = thread::spawn(move || {
            wait.recv().unwrap();
            Ok(Switches {
                tid: 0,
                events: Vec::new(),
            })
        });
        let trace = CpuTrace {
            session: Session(None),
            reader: Some(reader),
        };
        let dropper = thread::spawn(move || {
            enter.send(()).unwrap();
            drop(trace);
            exit.send(()).unwrap();
        });
        dropping.recv().unwrap();
        assert_eq!(
            done.recv_timeout(Duration::from_millis(40)),
            Err(RecvTimeoutError::Timeout)
        );
        allow.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(3)).unwrap();
        dropper.join().unwrap();
    }
}
