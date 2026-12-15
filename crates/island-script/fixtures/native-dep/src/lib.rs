//! One counter per loaded copy of the fixture's sibling DLL.
use std::sync::atomic::{AtomicU32, Ordering};

static COUNT: AtomicU32 = AtomicU32::new(0);

#[unsafe(no_mangle)]
extern "C" fn fixture_dep_next() -> u32 {
    COUNT.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}
