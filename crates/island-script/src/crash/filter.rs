//! ACTIVE contains an installed Target, a single outstanding filter borrow, or null.
//! Only the supervisor-side installation lock can install or retire a Target.
use super::{Target, image};
use std::{
    cell::UnsafeCell,
    os::windows::io::AsRawHandle,
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::{
        Diagnostics::Debug::{
            EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, LPTOP_LEVEL_EXCEPTION_FILTER,
            SetUnhandledExceptionFilter,
        },
        Threading::{INFINITE, SetEvent, WaitForSingleObject},
    },
};

const BORROWED: *mut Target = ptr::without_provenance_mut(1);
static ACTIVE: AtomicPtr<Target> = AtomicPtr::new(ptr::null_mut());

struct ModulePath(UnsafeCell<[u16; 32768]>);
// SAFETY: Only the successful borrower of ACTIVE accesses this Win32 long-path
// buffer. Nested and concurrent faults return without touching it.
unsafe impl Sync for ModulePath {}
static MODULE_PATH: ModulePath = ModulePath(UnsafeCell::new([0; 32768]));

pub(super) unsafe extern "system" fn exception(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows lends both exception records until the filter returns.
    let Some(record) = (unsafe { info.as_ref().and_then(|p| p.ExceptionRecord.as_ref()) }) else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    with_target(|target, buffer| {
        let mut short_path = [0; 520];
        let mut line = [0; image::COMPONENT_CAPACITY + 1];
        if let Some(path) = image::module_path(
            record.ExceptionAddress.cast_const(),
            &mut short_path,
            buffer,
        ) && let Some(line) = target.shadow.plugin_line(path, &mut line)
        {
            target.write_crash(line, path);
        } else {
            target.record_thread();
        }
    });
    EXCEPTION_CONTINUE_SEARCH
}

pub(super) fn with_target(report: impl FnOnce(&Target, &mut [u16; 32768])) {
    let Ok(active) = ACTIVE.try_update(Ordering::AcqRel, Ordering::Acquire, |p| {
        (!p.is_null() && p != BORROWED).then_some(BORROWED)
    }) else {
        return;
    };
    // SAFETY: uninstall keeps the target and event alive until this borrow is
    // returned. Only this borrower can use the shared long-path buffer.
    let (target, buffer) = unsafe { (&*active, &mut *MODULE_PATH.0.get()) };
    let event = HANDLE(target.released.as_raw_handle());
    report(target, buffer);
    if ACTIVE
        .compare_exchange(BORROWED, active, Ordering::Release, Ordering::Relaxed)
        .is_err()
    {
        // SAFETY: The sole uninstaller owns the event until this signal. No
        // target or path buffer is accessed after returning the pointer.
        let _ = unsafe { SetEvent(event) };
    }
}

pub(super) fn install(target: &Target) -> LPTOP_LEVEL_EXCEPTION_FILTER {
    ACTIVE.store(ptr::from_ref(target).cast_mut(), Ordering::Release);
    // SAFETY: The callback is process-lifetime code. Its target is fully published.
    unsafe { SetUnhandledExceptionFilter(Some(exception)) }
}

pub(super) fn uninstall(target: &Target, previous: LPTOP_LEVEL_EXCEPTION_FILTER) {
    if ACTIVE.swap(ptr::null_mut(), Ordering::AcqRel) == BORROWED {
        // SAFETY: Only teardown racing an actual fault waits. The owned event
        // signals after the filter's last access. No session can install in between.
        let wait =
            unsafe { WaitForSingleObject(HANDLE(target.released.as_raw_handle()), INFINITE) };
        assert_eq!(
            wait, WAIT_OBJECT_0,
            "owned Safe Mode event must be waitable"
        );
    }
    // SAFETY: No callback can borrow the withdrawn target. Preserve any filter
    // installed independently since this host took ownership.
    unsafe {
        let displaced = SetUnhandledExceptionFilter(previous);
        if !displaced
            .is_some_and(|f| ptr::fn_addr_eq(f, exception as unsafe extern "system" fn(_) -> _))
        {
            SetUnhandledExceptionFilter(displaced);
        }
    }
}
