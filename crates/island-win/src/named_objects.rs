//! Named kernel objects and interruptible event waits.

use crate::Error;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_FAILED, WAIT_OBJECT_0},
        System::Threading::{
            CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForMultipleObjects,
        },
    },
    core::{HSTRING, PCWSTR},
};

fn object_name(name: &str) -> Result<HSTRING, Error> {
    if name.is_empty() || name.contains('\0') {
        return Err(Error::Check(
            "expected a nonempty kernel object name without NUL",
        ));
    }
    Ok(HSTRING::from(name))
}

/// Returns a handle only to the creator. The mutex has no owning thread.
pub fn create_named_mutex(name: &str) -> Result<Option<OwnedHandle>, Error> {
    let name = object_name(name)?;
    // SAFETY: The name is terminated and live. Each successful call returns an
    // owned handle. Read the thread's last error before making another OS call.
    let (handle, existed) = unsafe {
        let handle = CreateMutexW(None, false, &name)?;
        let existed = GetLastError() == ERROR_ALREADY_EXISTS;
        (OwnedHandle::from_raw_handle(handle.0), existed)
    };
    Ok((!existed).then_some(handle))
}

pub struct Event(OwnedHandle);

impl Event {
    pub fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    /// Creates an initially clear auto-reset event, or opens the existing named event.
    pub fn auto_reset(name: Option<&str>) -> Result<Self, Error> {
        Self::create(name, false)
    }

    pub fn create(name: Option<&str>, manual_reset: bool) -> Result<Self, Error> {
        let name = name.map(object_name).transpose()?;
        let ptr = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
        // SAFETY: The optional name remains live through the call. OwnedHandle
        // takes the one non-inheritable handle returned by CreateEventW.
        let handle = unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, manual_reset, false, ptr)?.0)
        };
        Ok(Self(handle))
    }

    pub fn signal(&self) -> Result<(), Error> {
        // SAFETY: self owns this event throughout the call.
        Ok(unsafe { SetEvent(self.handle()) }?)
    }

    /// Returns true for this event, false for cancellation. Cancellation wins a tie.
    pub fn wait_or_cancel(&self, cancel: &Self) -> Result<bool, Error> {
        if std::ptr::eq(self, cancel) {
            return Err(Error::Check("an event cannot cancel its own wait"));
        }
        let handles = [cancel.handle(), self.handle()];
        // SAFETY: Both distinct event handles stay live for the entire wait.
        let status = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        match status {
            WAIT_OBJECT_0 => Ok(false),
            status if status.0 == WAIT_OBJECT_0.0 + 1 => Ok(true),
            WAIT_FAILED => Err(windows::core::Error::from_thread().into()),
            _ => Err(Error::Check("unexpected event wait result")),
        }
    }
}
