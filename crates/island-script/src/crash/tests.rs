#[path = "../../cargo_profile.rs"]
mod cargo_profile;
use super::*;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    ffi::c_void,
    os::windows::ffi::OsStrExt,
    process::Command,
    sync::{atomic::AtomicUsize, mpsc},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, FreeLibrary, HMODULE},
        System::{
            Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, GetErrorInfo, SetErrorInfo,
            },
            Diagnostics::Debug::{EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, EXCEPTION_RECORD},
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
    },
    core::{Error, HRESULT, PCWSTR, s},
};

// Count Rust heap operations only while the current thread calls the filter.
// Other tests and the harness continue using the system allocator.
struct CountHeap;
thread_local! { static HEAP: Cell<Option<usize>> = const { Cell::new(None) }; }

fn heap_call() {
    let _ = HEAP.try_with(|n| {
        if let Some(count) = n.get() {
            n.set(Some(count.saturating_add(1)));
        }
    });
}

// SAFETY: The wrapper forwards each allocation and deallocation to the same allocator.
unsafe impl GlobalAlloc for CountHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        heap_call();
        // SAFETY: Forward the caller's layout without modification.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        heap_call();
        // SAFETY: The pointer and layout came from this System allocator.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        heap_call();
        // SAFETY: Forward the caller's layout without modification.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        heap_call();
        // SAFETY: Forward the original System allocation and requested size.
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountHeap = CountHeap;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("Island Safe Mode {}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("creating Safe Mode fixture: {e}"),
            }
        }
    }

    fn open(&self) -> io::Result<CrashState> {
        CrashState::open(&self.0.join("state"), &self.0.join("shadow"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::fs_retry::transient(|| fs::remove_dir_all(&self.0))
            .expect("fixture must have released its Native Modules and state files");
    }
}

// Win32 has one process-wide top-level filter. Each test owns it from open to final drop.
static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn poisoned_installation_lock_does_not_leave_a_dangling_thread_binding() {
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let host = f.open().unwrap();
    let registration = host.enter("test").unwrap();
    let index = registration.index;
    let poisoned = std::panic::catch_unwind(|| {
        let _lock = PROCESS.lock().unwrap();
        panic!("simulate installation unwind");
    });
    assert!(poisoned.is_err());
    drop(registration);
    assert!(THREAD_SLOT.get().is_none());
    assert!(host.target.threads[index].load(Ordering::Acquire).is_null());
    drop(host);
    PROCESS.clear_poison();
}

fn fault(address: *const c_void) {
    let mut record = EXCEPTION_RECORD {
        ExceptionAddress: address.cast_mut(),
        ..Default::default()
    };
    let pointers = EXCEPTION_POINTERS {
        ExceptionRecord: &mut record,
        ContextRecord: ptr::null_mut(),
    };
    HEAP.set(Some(0));
    // SAFETY: The records are valid for the entire callback. It only inspects the
    // instruction address, which is never executed or dereferenced by this fixture.
    let action = unsafe { filter::exception(&pointers) };
    let calls = HEAP.replace(None);
    assert_eq!(action, EXCEPTION_CONTINUE_SEARCH);
    assert_eq!(calls, Some(0), "Rust heap operation in the crash filter");
}

#[test]
fn startup_consumes_only_complete_records_once() {
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let state = f.0.join("state");
    fs::create_dir(&state).unwrap();
    for (crash, init, expected) in [
        (&b"fault\n"[..], &b"another\n"[..], Some("fault")),
        (b"faul", b"pending\n", Some("pending")),
        (b"", b"partial", None),
        (b"", b"wrong\nid\n", None),
        (b"\xff\n", b"host\n", None),
    ] {
        fs::write(state.join(CRASHED), crash).unwrap();
        fs::write(state.join(INITIALIZING), init).unwrap();
        let session = f.open().unwrap();
        assert_eq!(session.suspect(), expected);
        assert!(fs::read(state.join(CRASHED)).unwrap().is_empty());
        assert!(fs::read(state.join(INITIALIZING)).unwrap().is_empty());
        drop(session);
        assert!(f.open().unwrap().suspect().is_none());
    }
}

#[test]
fn initialization_survives_process_exit_and_is_cleared_on_clean_shutdown() {
    const CHILD: &str = "ISLAND_TEST_CRASH_INITIALIZATION";
    if let Some(dir) = std::env::var_os(CHILD) {
        let f = Fixture(dir.into());
        let host = f.open().unwrap();
        host.mark_initializing("earlier-generation").unwrap();
        host.mark_initializing("p-2").unwrap();
        std::process::exit(0);
    }
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "crash::tests::initialization_survives_process_exit_and_is_cleared_on_clean_shutdown",
        ])
        .env(CHILD, &f.0)
        .status()
        .unwrap();
    assert!(status.success());
    let host = f.open().unwrap();
    assert_eq!(host.suspect(), Some("p-2"));
    for bad in ["", "host", "a/b", "OK", "x\n"] {
        assert_eq!(
            host.mark_initializing(bad).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            host.enter(bad).err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    host.mark_initializing("healthy").unwrap();
    host.clear_initializing().unwrap();
    assert!(
        fs::read(f.0.join("state").join(INITIALIZING))
            .unwrap()
            .is_empty()
    );
    host.mark_initializing("quitting").unwrap();
    drop(host);
    assert!(f.open().unwrap().suspect().is_none());
}

struct Image(HMODULE);
impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: This fixture owns exactly one LoadLibraryW reference.
        unsafe { FreeLibrary(self.0).unwrap() };
    }
}

#[test]
fn shadow_export_beats_thread_registration_and_identifies_native_background_threads() {
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let mut dir = f.0.join("shadow").join("MODULE-2/17");
    let exe = std::env::current_exe().unwrap();
    for long in [false, true] {
        if long {
            while dir.as_os_str().encode_wide().count() <= 520 {
                dir.push("长路径-abcdefghijklmnopqr");
            }
        }
        fs::create_dir_all(&dir).unwrap();
        let dll = dir.join("safe-mode-fixture.dll");
        fs::copy(cargo_profile::profile(&exe).join("lua51.dll"), &dll).unwrap();
        let wide: Vec<_> = fs::canonicalize(&dll)
            .unwrap()
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: This is the workspace's trusted LuaJIT DLL at a terminated absolute path.
        let image = Image(unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }.unwrap());
        // SAFETY: The module stays loaded until both synthetic faults return.
        let address = unsafe { GetProcAddress(image.0, s!("lua_gettop")) }.unwrap() as usize;
        let host = f.open().unwrap();
        host.mark_initializing("starting").unwrap();
        let registration = host.enter("other-thread-owner").unwrap();
        fault(address as *const c_void);
        drop(registration);
        drop(host);
        let host = f.open().unwrap();
        assert_eq!(host.suspect(), Some("module-2"));
        assert!(
            matches!(host.quarantine(), Some((_, island_core::prefs::PluginHealth::SafeMode {
            module_path: Some(path), ..
        })) if fs::canonicalize(&path).unwrap() == fs::canonicalize(&dll).unwrap())
        );
        thread::spawn(move || fault(address as *const c_void))
            .join()
            .unwrap();
        drop(host);
        assert_eq!(f.open().unwrap().suspect(), Some("module-2"));
        drop(image);
        fs::remove_file(dll).expect("the address lookup must not add a loader reference");
    }
}

#[test]
fn private_address_misses_preserve_com_error_info_and_use_only_the_registered_thread() {
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let host = f.open().unwrap();
    let private = 42;
    let address = ptr::from_ref(&private).cast();
    fault(address);
    assert!(
        fs::read(f.0.join("state").join(CRASHED))
            .unwrap()
            .is_empty()
    );
    let large_id = "plugin-".repeat(80);
    let registered = host.enter(&large_id).unwrap();
    assert_eq!(
        host.enter("nested").err().unwrap().kind(),
        io::ErrorKind::AlreadyExists
    );

    // SAFETY: This harness thread owns its COM apartment and error object. Set, inspect,
    // and release IErrorInfo on the same thread, then balance CoInitializeEx.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let _: HRESULT = Error::new(E_FAIL, "preserve Safe Mode fixture").into();
        let info = GetErrorInfo(0).unwrap();
        SetErrorInfo(0, &info).unwrap();
        fault(address);
        assert_eq!(GetErrorInfo(0).unwrap(), info);
        drop(info);
        CoUninitialize();
    }
    drop(registered);
    drop(host);
    let host = f.open().unwrap();
    assert_eq!(host.suspect(), Some(large_id.as_str()));
    fault(address);
    drop(host);
    assert!(f.open().unwrap().suspect().is_none());
}

#[test]
fn abandoned_thread_keeps_its_registration_across_a_supervisor_restart() {
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let other = Fixture::new();
    let host = Arc::new(f.open().unwrap());
    let worker = host.clone();
    let (step, resume) = mpsc::channel();
    let (done, reached) = mpsc::channel();
    let thread = thread::spawn(move || {
        let _guard = worker.enter("abandoned").unwrap();
        drop(worker);
        done.send(()).unwrap();
        for _ in 0..2 {
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            fault(ptr::null());
            done.send(()).unwrap();
        }
        resume.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        other.open().err().unwrap().kind(),
        io::ErrorKind::AlreadyExists
    );
    drop(host);
    assert_eq!(
        other.open().err().unwrap().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(other.0.read_dir().unwrap().next().is_none());
    step.send(()).unwrap();
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    let successor = f.open().unwrap();
    assert_eq!(successor.suspect(), Some("abandoned"));
    let guard = successor.enter("successor").unwrap();
    step.send(()).unwrap();
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    step.send(()).unwrap();
    thread.join().unwrap();
    fault(ptr::null()); // The first fault in this session retains ownership.
    drop(guard);
    drop(successor);
    assert_eq!(f.open().unwrap().suspect(), Some("abandoned"));
    let independent = other.open().unwrap();
    assert!(independent.suspect().is_none());
}

#[test]
fn a_full_thread_table_rejects_registration_without_displacing_a_binding() {
    let _serial = SERIAL.lock().unwrap();
    let f = Fixture::new();
    let host = f.open().unwrap();
    let lifetime = Arc::downgrade(&host.target);
    // Fill every slot with a live fixture binding without starting 256 OS
    // threads. This thread has no TLS index for any of these occupied slots.
    let occupied = Binding {
        tid: 0,
        line: "occupied\n".into(),
    };
    let pointer = ptr::from_ref(&occupied).cast_mut();
    for slot in &host.target.threads {
        slot.store(pointer, Ordering::Release);
    }
    let full = host.enter("overflow").err();
    let intact = host
        .target
        .threads
        .iter()
        .all(|s| s.load(Ordering::Acquire) == pointer);
    for slot in &host.target.threads {
        slot.store(ptr::null_mut(), Ordering::Release);
    }
    assert!(intact);
    assert_eq!(full.unwrap().kind(), io::ErrorKind::StorageFull);
    let guard = host.enter("reused").unwrap();
    drop(host);
    assert!(lifetime.upgrade().is_some());
    drop(guard);
    assert!(lifetime.upgrade().is_none());
}

#[test]
fn teardown_waits_for_an_in_flight_filter_and_restores_its_predecessor() {
    use windows::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
    unsafe extern "system" fn previous(_: *const EXCEPTION_POINTERS) -> i32 {
        EXCEPTION_CONTINUE_SEARCH
    }
    let _serial = SERIAL.lock().unwrap();
    // SAFETY: The fixture's previous callback has process lifetime. SERIAL
    // excludes competing installations until we restore the displaced filter.
    let displaced = unsafe { SetUnhandledExceptionFilter(Some(previous)) };
    let f = Fixture::new();
    let host = f.open().unwrap();
    let (entered, ready) = mpsc::channel();
    let (release, go) = mpsc::channel();
    let reader = thread::spawn(move || {
        filter::with_target(|target, _| {
            entered.send(()).unwrap();
            go.recv_timeout(Duration::from_secs(5)).unwrap();
            target.write_crash(b"still-live\n", &[]);
        })
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    // A nested/concurrent filter cannot overwrite the reader's path buffer.
    fault(ptr::null());
    let (closing, started) = mpsc::channel();
    let (closed, observed) = mpsc::channel();
    let closer = thread::spawn(move || {
        closing.send(()).unwrap();
        drop(host);
        closed.send(()).unwrap();
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        observed.recv_timeout(Duration::from_millis(30)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    release.send(()).unwrap();
    reader.join().unwrap();
    closer.join().unwrap();
    // SAFETY: All fixture filter users have returned. Restore the original process filter.
    let restored = unsafe { SetUnhandledExceptionFilter(displaced) }.unwrap();
    assert!(ptr::fn_addr_eq(
        restored,
        previous as unsafe extern "system" fn(_) -> _
    ));
    assert_eq!(f.open().unwrap().suspect(), Some("still-live"));
}
