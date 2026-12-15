//! Safe Mode persistence and thread registration for the single-instance host.
mod filter;
mod image;
#[cfg(test)]
mod tests;

use island_core::activity::HOST_ALERT_CHANNEL;
use std::{
    cell::Cell,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    marker::PhantomData,
    os::windows::{
        ffi::OsStringExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FlushFileBuffers, WriteFile},
    System::{
        Diagnostics::Debug::LPTOP_LEVEL_EXCEPTION_FILTER,
        Threading::{CreateEventW, GetCurrentThreadId},
    },
};

const MAX_THREADS: usize = 256;
const CRASHED: &str = "crashed.plugin";
const INITIALIZING: &str = "initializing.plugin";

// Native const TLS on Windows x64. A new OS thread cannot inherit the old
// thread's table index even if Windows gives it the same thread ID.
thread_local! { static THREAD_SLOT: Cell<Option<usize>> = const { Cell::new(None) }; }

// ExitProcess 只在发起退出的线程上运行 TLS 析构，不能等待已终止的其他线程释放锁。
pub(crate) fn watch_exit(pending: Option<Weak<str>>, registration: &ThreadRegistration) {
    struct Interrupted {
        pending: Option<Weak<str>>,
        thread: Weak<Binding>,
    }
    impl Drop for Interrupted {
        fn drop(&mut self) {
            // 顶层返回后普通回调仍有线程归属；正常退出则在 TLS 析构前注销。
            let Some(thread) = self.thread.upgrade() else {
                return;
            };
            filter::with_target(|target, _| {
                if let Ok(mut file) = target.initializing.try_lock() {
                    // 回调只纠正唯一候选。空文件表示健康窗已关，单独的换行表示没有候选。
                    if self.pending.as_ref().is_none_or(|p| p.strong_count() == 0)
                        && file.metadata().is_ok_and(|m| m.len() <= 1)
                    {
                        return;
                    }
                    if file.set_len(0).is_ok()
                        && file.rewind().is_ok()
                        && file.write_all(thread.line.as_bytes()).is_ok()
                    {
                        return;
                    }
                }
                target.record_thread();
            });
        }
    }
    thread_local! { static INIT: Cell<Option<Interrupted>> = const { Cell::new(None) }; }
    INIT.set(Some(Interrupted {
        pending,
        thread: Arc::downgrade(&registration.binding),
    }));
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id != HOST_ALERT_CHANNEL
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn line(id: &str) -> io::Result<String> {
    if !valid_id(id) || id.len() >= u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid plugin ID for Safe Mode",
        ));
    }
    let mut line = id.to_owned();
    line.push('\n');
    Ok(line)
}

fn record_file(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_WRITE_THROUGH.0)
        .open(path)
}

fn read_record(mut file: &File) -> io::Result<Option<String>> {
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes
        .strip_suffix(b"\n")
        .and_then(|s| str::from_utf8(s).ok())
        .filter(|id| valid_id(id))
        .map(str::to_owned))
}

struct Suspect {
    id: String,
    reason: &'static str,
    module_path: Option<PathBuf>,
}

fn read_crash(mut file: &File) -> io::Result<Option<Suspect>> {
    file.rewind()?;
    let mut record = Vec::new();
    file.read_to_end(&mut record)?;
    let Some(end) = record.iter().position(|&b| b == b'\n') else {
        return Ok(None);
    };
    let Some(id) = str::from_utf8(&record[..end])
        .ok()
        .filter(|id| valid_id(id))
    else {
        return Ok(None);
    };
    // Older records end at the LF. A partial optional path never obscures a complete ID.
    let tail = &record[end + 1..];
    let module_path = tail.split_first_chunk::<4>().and_then(|(length, bytes)| {
        let units = u32::from_le_bytes(*length) as usize;
        if units == 0 || units > 32768 || bytes.len() != units * 2 {
            return None;
        }
        let wide: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| u16::from_le_bytes(b))
            .collect();
        Some(PathBuf::from(OsString::from_wide(&wide)))
    });
    Ok(Some(Suspect {
        id: id.to_owned(),
        reason: "上次原生崩溃归因到此插件",
        module_path,
    }))
}

struct Binding {
    tid: u32,
    line: String,
}

struct Target {
    state_dir: PathBuf,
    shadow: image::ShadowRoot,
    crash: File,
    initializing: Mutex<File>,
    recorded: AtomicBool,
    threads: [AtomicPtr<Binding>; MAX_THREADS],
    released: OwnedHandle,
}

impl Target {
    fn new(state_dir: PathBuf, shadow: image::ShadowRoot) -> io::Result<Self> {
        // SAFETY: The unnamed auto-reset event is owned and closed exactly once.
        let released =
            unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None)?.0) };
        Ok(Self {
            crash: record_file(&state_dir.join(CRASHED))?,
            initializing: Mutex::new(record_file(&state_dir.join(INITIALIZING))?),
            state_dir,
            shadow,
            released,
            recorded: AtomicBool::new(false),
            threads: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_THREADS],
        })
    }

    // An abandoned thread can still fault during a same-process restart. An
    // unpublished write stays in the file for the next session to consume.
    fn consume(&self, fresh: bool) -> io::Result<Option<Suspect>> {
        let init = self
            .initializing
            .lock()
            .expect("initialization record lock");
        let pending = read_record(&init)?;
        let completed = fresh || self.recorded.load(Ordering::Acquire);
        let crash = if completed {
            read_crash(&self.crash)?
        } else {
            None
        };
        // Clear weaker evidence first. An interrupted open cannot replace a
        // known crash with the ID of an unrelated plugin that was starting.
        init.set_len(0)?;
        if completed {
            (&self.crash).rewind()?;
            self.crash.set_len(0)?;
            self.recorded.store(false, Ordering::Release);
        }
        Ok(crash.or_else(|| {
            pending.map(|id| Suspect {
                id,
                reason: "上次初始化健康窗中断",
                module_path: None,
            })
        }))
    }

    fn record_thread(&self) {
        let Some(index) = THREAD_SLOT.try_with(Cell::get).ok().flatten() else {
            return;
        };
        let Some(slot) = self.threads.get(index) else {
            return;
        };
        // SAFETY: Only the registering thread obtains this TLS index, clears the
        // slot, and drops its Binding. It cannot do so during its own filter.
        let Some(binding) = (unsafe { slot.load(Ordering::Acquire).as_ref() }) else {
            return;
        };
        // SAFETY: Reads the calling OS thread's ID without acquiring a handle.
        if binding.tid == unsafe { GetCurrentThreadId() } {
            self.write_crash(binding.line.as_bytes(), &[]);
        }
    }

    fn write_crash(&self, line: &[u8], path: &[u16]) {
        if self.recorded.load(Ordering::Acquire) {
            return;
        }
        let handle = HANDLE(self.crash.as_raw_handle());
        let mut written = 0;
        // SAFETY: The filter pins this synchronous handle and is the only crash
        // writer. Both forms of line fit a DWORD and have a final LF, so partial
        // writes cannot be read as another plugin. Both buffers outlive the call.
        unsafe {
            if WriteFile(handle, Some(line), Some(&mut written), None).is_ok()
                && written as usize == line.len()
                && !path.is_empty()
            {
                // The loader path is bounded to 32768 UTF-16 units on Windows (little-endian).
                let length = (path.len() as u32).to_le_bytes();
                let bytes = std::slice::from_raw_parts(path.as_ptr().cast(), size_of_val(path));
                if WriteFile(handle, Some(&length), Some(&mut written), None).is_ok()
                    && written == 4
                {
                    let _ = WriteFile(handle, Some(bytes), Some(&mut written), None);
                }
            }
            let _ = FlushFileBuffers(handle);
        }
        self.recorded.store(true, Ordering::Release);
    }
}

struct Installed {
    target: Arc<Target>,
    supervised: bool,
    previous: LPTOP_LEVEL_EXCEPTION_FILTER,
}
static PROCESS: Mutex<Option<Installed>> = Mutex::new(None);

fn retire(process: &mut Option<Installed>) {
    if let Some(host) = process
        && !host.supervised
        && host
            .target
            .threads
            .iter()
            .all(|s| s.load(Ordering::Acquire).is_null())
    {
        filter::uninstall(&host.target, host.previous);
        *process = None;
    }
}

/// The process permits one supervisor. An abandoned generation keeps its own
/// state and shadow roots registered until it exits or the process terminates.
pub struct CrashState {
    target: Arc<Target>,
    suspect: Option<Suspect>,
    cleared: AtomicBool,
}

impl CrashState {
    /// Consume both records once. A second live supervisor, or a different root
    /// while an abandoned generation is still registered, gets `AlreadyExists`.
    pub fn open(state_dir: &Path, shadow_root: &Path) -> io::Result<Self> {
        let busy = || {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Safe Mode filter already in use",
            )
        };
        let mut process = PROCESS.lock().expect("Safe Mode installation lock");
        if let Some(host) = process.as_mut() {
            if host.supervised
                || !fs::canonicalize(state_dir).is_ok_and(|p| p == host.target.state_dir)
                || !host.target.shadow.matches_directory(shadow_root)
            {
                return Err(busy());
            }
            let suspect = host.target.consume(false)?;
            host.supervised = true;
            return Ok(Self {
                target: host.target.clone(),
                suspect,
                cleared: AtomicBool::new(false),
            });
        }
        fs::create_dir_all(state_dir)?;
        let state_dir = fs::canonicalize(state_dir)?;
        let shadow = image::ShadowRoot::new(shadow_root)?;
        let target = Arc::new(Target::new(state_dir, shadow)?);
        let suspect = target.consume(true)?;
        let previous = filter::install(&target);
        *process = Some(Installed {
            target: target.clone(),
            supervised: true,
            previous,
        });
        Ok(Self {
            target,
            suspect,
            cleared: AtomicBool::new(false),
        })
    }

    pub fn suspect(&self) -> Option<&str> {
        self.suspect
            .as_ref()
            .filter(|_| !self.cleared.load(Ordering::Acquire))
            .map(|s| s.id.as_str())
    }

    pub fn quarantine(&self) -> Option<(String, island_core::prefs::PluginHealth)> {
        let s = self.suspect.as_ref().filter(|_| self.suspect().is_some())?;
        Some((
            s.id.clone(),
            island_core::prefs::PluginHealth::SafeMode {
                reason: s.reason.into(),
                module_path: s.module_path.clone(),
            },
        ))
    }

    pub fn release(&self, id: &str) -> bool {
        self.suspect() == Some(id) && !self.cleared.swap(true, Ordering::AcqRel)
    }

    pub fn mark_initializing(&self, id: &str) -> io::Result<()> {
        self.write_initializing(line(id)?.as_bytes())
    }

    /// 多个入口仍在执行或都已返回时，保留健康窗标记，不猜测肇事插件。
    pub fn awaiting_health(&self) -> io::Result<()> {
        self.write_initializing(b"\n")
    }

    fn write_initializing(&self, record: &[u8]) -> io::Result<()> {
        let mut file = self
            .target
            .initializing
            .lock()
            .expect("initialization record lock");
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(record)?;
        file.sync_data()
    }

    pub fn clear_initializing(&self) -> io::Result<()> {
        self.target
            .initializing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_len(0)
    }

    /// Call on the plugin thread before entering Lua. The guard owns its data
    /// independently of the supervisor and remains valid through unload and lua_close.
    pub fn enter(&self, id: &str) -> io::Result<ThreadRegistration> {
        if THREAD_SLOT.get().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "plugin thread already registered",
            ));
        }
        // SAFETY: Queries the calling OS thread only.
        let tid = unsafe { GetCurrentThreadId() };
        let binding = Arc::new(Binding {
            tid,
            line: line(id)?,
        });
        let pointer = Arc::as_ptr(&binding).cast_mut();
        let index = self
            .target
            .threads
            .iter()
            .position(|slot| {
                slot.compare_exchange(
                    ptr::null_mut(),
                    pointer,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::StorageFull, "Safe Mode thread table full")
            })?;
        THREAD_SLOT.set(Some(index));
        Ok(ThreadRegistration {
            target: self.target.clone(),
            index,
            binding,
            owner_thread: PhantomData,
        })
    }
}

impl Drop for CrashState {
    fn drop(&mut self) {
        let mut process = PROCESS.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = self.clear_initializing() {
            tracing::error!(%error, "clearing the Safe Mode initialization record on shutdown");
        }
        if let Some(host) = process.as_mut() {
            host.supervised = false;
        }
        retire(&mut process);
    }
}

#[must_use = "keep the registration alive until the plugin thread has closed its VM"]
pub struct ThreadRegistration {
    target: Arc<Target>,
    index: usize,
    binding: Arc<Binding>,
    owner_thread: PhantomData<Rc<()>>,
}

impl Drop for ThreadRegistration {
    fn drop(&mut self) {
        // Withdraw the pointer while its Binding is still live, even during unwinding.
        THREAD_SLOT.set(None);
        self.target.threads[self.index].store(ptr::null_mut(), Ordering::Release);
        let mut process = PROCESS.lock().unwrap_or_else(|e| e.into_inner());
        retire(&mut process);
    }
}
