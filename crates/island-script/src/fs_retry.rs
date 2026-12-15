use std::{
    io, thread,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    WIN32_ERROR,
};

pub(crate) const WINDOW: Duration = Duration::from_millis(500);

/// A writer, linker or scanner can release a handle without another directory event.
/// Retry only the failed operation and only while it reports a transient condition.
pub(crate) fn transient<T>(operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    until(Instant::now() + WINDOW, operation)
}

pub(crate) fn until<T>(
    deadline: Instant,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut delay = Duration::from_millis(10);
    loop {
        let error = match operation() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let locked = error.raw_os_error().is_some_and(|code| {
            matches!(
                WIN32_ERROR(code as u32),
                ERROR_LOCK_VIOLATION
                    | ERROR_SHARING_VIOLATION
                    | ERROR_ACCESS_DENIED
                    | ERROR_DIR_NOT_EMPTY
            )
        });
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || !(locked || error.kind() == io::ErrorKind::WouldBlock) {
            return Err(error);
        }
        thread::sleep(delay.min(left));
        delay = (delay * 2).min(Duration::from_millis(80));
    }
}
