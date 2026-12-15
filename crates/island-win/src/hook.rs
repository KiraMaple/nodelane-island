use crate::Error;
use std::{
    cell::{Cell, OnceCell},
    num::NonZeroU32,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateEventW, GetCurrentProcessId, GetCurrentThreadId, INFINITE, OpenThread,
                SetEvent, THREAD_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_LWIN, VK_MENU,
                VK_RETURN, VK_RWIN, VK_SHIFT, VK_SPACE, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
    core::Owned,
};

pub(crate) const MOVE: u32 = WM_APP + 2;
pub(crate) const DOWN: u32 = WM_APP + 3;
pub(crate) const POINTER_INTERACTION: u32 = WM_APP + 9;
pub(crate) const WINDOW_INTERACTION: u32 = WM_APP + 10;
const READING_CURSOR: u32 = WM_APP + 16;
pub(super) const INSTALLED: u32 = WM_APP + 17;
pub(super) const MENU_KEY: u32 = WM_APP + 18;
pub(super) const HOST_FOREGROUND: u32 = WM_APP + 20;
const _: () = assert!(isize::BITS == 64, "hook points require a 64-bit LPARAM");
const INTERACTION_EVENTS: [u32; 5] = [
    EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_CAPTURESTART,
    EVENT_SYSTEM_MOVESIZESTART,
    EVENT_SYSTEM_MENUSTART,
    EVENT_SYSTEM_MENUPOPUPSTART,
];
const MENU_KEYS: [VIRTUAL_KEY; 5] = [VK_RETURN, VK_SPACE, VK_ESCAPE, VK_UP, VK_DOWN];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyScope {
    Menu,
    Escape,
}

struct KeyTarget {
    foreground: usize,
    scope: KeyScope,
    state: Arc<MenuState>,
}

// 菜单、更多和滑块共享归属。新钩子在链首，必须把旧键交给原钩子排空。0 表示未占用。
struct MenuState {
    owners: [AtomicUsize; MENU_KEYS.len()],
    shutdown: OwnedHandle,
}

#[derive(Default)]
pub(super) struct MenuKeys(Option<Arc<MenuState>>);

impl MenuKeys {
    fn open(&mut self, foreground: HWND, scope: KeyScope) -> Result<KeyTarget, Error> {
        let state = match &self.0 {
            Some(state) => state,
            None => self.0.insert(Arc::new(MenuState {
                owners: Default::default(),
                // SAFETY: 私有手动复位事件由同一 UI 的所有菜单持有，销毁时一次唤醒全部排空线程。
                shutdown: unsafe {
                    OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0)
                },
            })),
        };
        Ok(KeyTarget {
            foreground: foreground.0 as usize,
            scope,
            state: Arc::clone(state),
        })
    }
}

impl Drop for MenuKeys {
    fn drop(&mut self) {
        if let Some(state) = &self.0 {
            // SAFETY: UI 退出后即使没有收到松开，也要让工作线程自行卸钩。
            unsafe {
                let _ = SetEvent(HANDLE(state.shutdown.as_raw_handle()));
            }
        }
    }
}

thread_local! {
    static DESTINATION: OnceCell<Arc<HookMessages>> = const { OnceCell::new() };
    static FOREGROUND_KEYS: [Cell<bool>; MENU_KEYS.len()] =
        const { [const { Cell::new(false) }; MENU_KEYS.len()] };
}

fn remember_held_keys(down: impl Fn(VIRTUAL_KEY) -> bool) {
    // 打开菜单前已按住的键，连发和松开都仍属于前台应用。
    FOREGROUND_KEYS.with(|keys| {
        for (key, held) in MENU_KEYS.into_iter().zip(keys) {
            held.set(down(key));
        }
    });
}

// SAFETY: USER32 owns the hook payload for this synchronous callback.
unsafe extern "system" fn menu_key(code: i32, kind: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: HC_ACTION carries a live KBDLLHOOKSTRUCT for this invocation.
        let key = VIRTUAL_KEY(unsafe { (*(data.0 as *const KBDLLHOOKSTRUCT)).vkCode } as u16);
        let up = matches!(kind.0 as u32, WM_KEYUP | WM_SYSKEYUP);
        let handled = DESTINATION.with(|dest| {
            dest.get().is_some_and(|messages| {
                messages.forward_menu_key(key, up, crate::keyboard::foreground_window(), || {
                    [VK_MENU, VK_CONTROL, VK_SHIFT, VK_LWIN, VK_RWIN]
                        .iter()
                        .any(|modifier| {
                            // SAFETY: Read the current modifier state on this hook's desktop.
                            unsafe { GetAsyncKeyState(i32::from(modifier.0)) < 0 }
                        })
                })
            })
        });
        if handled {
            return LRESULT(1);
        }
    }
    // SAFETY: Forward untouched arguments for all other keyboard input.
    unsafe { CallNextHookEx(None, code, kind, data) }
}

fn pack_point(point: POINT) -> u64 {
    u64::from(point.x as u32) | (u64::from(point.y as u32) << 32)
}

fn unpack_point(packed: u64) -> POINT {
    POINT {
        x: packed as i32,
        y: (packed >> 32) as i32,
    }
}

#[derive(Debug, PartialEq)]
enum HookInput {
    Move(POINT),
    Down(POINT),
    PointerInteraction(POINT),
    WindowInteraction(POINT),
    HostForeground(HWND),
    ReadingCursor,
}

impl HookInput {
    fn from_mouse(key: u32, point: POINT) -> Option<Self> {
        match key {
            WM_MOUSEMOVE => Some(Self::Move(point)),
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                Some(Self::Down(point))
            }
            _ => None,
        }
    }

    fn post(self) {
        DESTINATION.with(|destination| {
            if let Some(messages) = destination.get() {
                messages.forward(self, |msg, w, l| messages.post(msg, w, l));
            }
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InteractionEvent {
    Foreground,
    CaptureOrMoveSize,
    Menu,
}

impl InteractionEvent {
    fn decode(event: u32, object: OBJECT_IDENTIFIER, child: i32) -> Option<Self> {
        if child != CHILDID_SELF as i32 {
            return None;
        }
        match (event, object) {
            (EVENT_SYSTEM_FOREGROUND, OBJID_WINDOW) => Some(Self::Foreground),
            (EVENT_SYSTEM_CAPTURESTART | EVENT_SYSTEM_MOVESIZESTART, OBJID_WINDOW) => {
                Some(Self::CaptureOrMoveSize)
            }
            (
                EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART,
                OBJID_WINDOW | OBJID_MENU | OBJID_SYSMENU,
            ) => Some(Self::Menu),
            _ => None,
        }
    }

    fn accepts_source(
        self,
        source_pid: NonZeroU32,
        host_pid: u32,
        escape_only: bool,
        is_top_level: impl FnOnce() -> bool,
    ) -> bool {
        // SKIPOWNPROCESS 只过滤事件发起者，外部进程仍能引用本进程的 HWND。
        (source_pid.get() != host_pid || escape_only && self == Self::Foreground)
            && (self != Self::Foreground || is_top_level())
    }

    fn at_cursor(
        self,
        point: POINT,
        source_pid: NonZeroU32,
        root_pid: Option<NonZeroU32>,
        is_current_foreground: impl FnOnce() -> bool,
    ) -> Option<HookInput> {
        match (self, root_pid == Some(source_pid)) {
            (Self::Foreground | Self::CaptureOrMoveSize, true) => {
                Some(HookInput::PointerInteraction(point))
            }
            (Self::Menu, true) => Some(HookInput::WindowInteraction(point)),
            (Self::Foreground, false) if is_current_foreground() => {
                Some(HookInput::WindowInteraction(point))
            }
            _ => None,
        }
    }

    fn input(self, hwnd: HWND, escape_only: bool) -> Option<HookInput> {
        #[cfg(test)]
        tests::window_query(hwnd);
        let source_pid = visible_window_pid(hwnd)?;
        // SAFETY: USER32 validates these window handles. All calls query window state or
        // write the current screen coordinates to local storage on the hook thread.
        unsafe {
            let host = GetCurrentProcessId();
            if !self.accepts_source(source_pid, host, escape_only, || {
                GetAncestor(hwnd, GA_ROOT) == hwnd
            }) {
                return None;
            }
            // 二次启动可直接激活偏好窗口，无须鼠标位移，也不能把它当作岛外按下。
            if source_pid.get() == host {
                return Some(HookInput::HostForeground(hwnd));
            }
            let mut point = POINT::default();
            GetCursorPos(&mut point).ok()?;
            let root_pid = visible_window_pid(GetAncestor(WindowFromPoint(point), GA_ROOT));
            self.at_cursor(point, source_pid, root_pid, || {
                GetAncestor(GetForegroundWindow(), GA_ROOT) == hwnd
            })
        }
    }
}

fn visible_window_pid(hwnd: HWND) -> Option<NonZeroU32> {
    let mut pid = 0;
    // SAFETY: USER32 checks the opaque handle and writes the owner PID to local storage.
    if unsafe {
        !IsWindowVisible(hwnd).as_bool() || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0
    } {
        return None;
    }
    NonZeroU32::new(pid)
}

struct HookMessages {
    activation: usize,
    ui: u32,
    keyboard: Option<KeyTarget>,
    _ui_thread: OwnedHandle,
    stop: OwnedHandle,
    stopped: AtomicBool,
    reading: AtomicBool,
    latest_move: AtomicU64,
    pending: AtomicBool,
    reading_pending: AtomicBool,
}

impl HookMessages {
    fn new() -> Result<Self, Error> {
        static NEXT_ACTIVATION: AtomicUsize = AtomicUsize::new(1);
        let activation = NEXT_ACTIVATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Check("outside hook activation IDs exhausted"))?;
        // SAFETY: Pin the calling UI thread object while its ID is a post target. The unnamed
        // stop event belongs to this activation, including before the worker has a queue.
        let (ui, thread, stop) = unsafe {
            let ui = GetCurrentThreadId();
            let thread = OwnedHandle::from_raw_handle(
                OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, ui)?.0,
            );
            let stop = OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0);
            (ui, thread, stop)
        };
        Ok(Self {
            activation,
            ui,
            keyboard: None,
            _ui_thread: thread,
            stop,
            stopped: AtomicBool::new(false),
            reading: AtomicBool::new(false),
            latest_move: AtomicU64::new(0),
            pending: AtomicBool::new(false),
            reading_pending: AtomicBool::new(false),
        })
    }

    fn post(&self, msg: u32, w: WPARAM, l: LPARAM) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        // SAFETY: Only scalar thread messages are posted. No UI HWND or borrowed data can
        // outlive the expansion. The receiver checks the activation before accepting input.
        unsafe { PostThreadMessageW(self.ui, msg, w, l) }.is_ok()
    }

    fn escape_only(&self) -> bool {
        self.keyboard
            .as_ref()
            .is_some_and(|k| k.scope == KeyScope::Escape)
    }

    fn forward(&self, input: HookInput, post: impl FnOnce(u32, WPARAM, LPARAM) -> bool) {
        fn post_once(pending: &AtomicBool, post: impl FnOnce() -> bool) {
            if !pending.swap(true, Ordering::AcqRel) && !post() {
                pending.store(false, Ordering::Release);
            }
        }
        let (kind, data) = match input {
            HookInput::Move(point) => {
                self.latest_move.store(pack_point(point), Ordering::Relaxed);
                post_once(&self.pending, || {
                    post(MOVE, WPARAM(self.activation), LPARAM(0))
                });
                return;
            }
            HookInput::ReadingCursor => {
                // The UI consumes the flag after draining its queue. Keep it set even
                // if the wake could not be posted because the queue was already full.
                if self.reading.load(Ordering::Acquire)
                    && !self.reading_pending.swap(true, Ordering::AcqRel)
                {
                    post(READING_CURSOR, WPARAM(self.activation), LPARAM(0));
                }
                return;
            }
            HookInput::Down(p) => (DOWN, pack_point(p) as isize),
            HookInput::PointerInteraction(p) => (POINTER_INTERACTION, pack_point(p) as isize),
            HookInput::WindowInteraction(p) => (WINDOW_INTERACTION, pack_point(p) as isize),
            HookInput::HostForeground(hwnd) => (HOST_FOREGROUND, hwnd.0 as isize),
        };
        post(kind, WPARAM(self.activation), LPARAM(data));
    }

    fn matches(&self, msg: &MSG, kind: u32) -> bool {
        msg.message == kind && msg.wParam.0 == self.activation
    }

    fn forward_menu_key(
        &self,
        key: VIRTUAL_KEY,
        up: bool,
        foreground: HWND,
        modified: impl FnOnce() -> bool,
    ) -> bool {
        let Some(target) = &self.keyboard else {
            return false;
        };
        let post = |key: VIRTUAL_KEY, up: bool| {
            self.post(
                MENU_KEY,
                WPARAM(self.activation),
                LPARAM(key.0 as isize | ((up as isize) << 16)),
            )
        };
        let active =
            !self.stopped.load(Ordering::Acquire) && foreground.0 as usize == target.foreground;
        if foreground.0 as usize != target.foreground {
            // 前台切换可早于 WinEvent；此后只吞掉已接管按键的后续消息。
            post(VK_ESCAPE, false);
        }
        // 鼠标打开的更多和滑块只接管 Esc，其他键放行到原钩子或前台窗口。
        if target.scope == KeyScope::Escape && key != VK_ESCAPE {
            return false;
        }
        let Some(index) = MENU_KEYS.iter().position(|&k| k == key) else {
            return false;
        };
        let slot = &target.state.owners[index];
        let held = slot.load(Ordering::Acquire);
        if up {
            FOREGROUND_KEYS.with(|keys| keys[index].set(false));
        }
        if held != 0 {
            if held != self.activation {
                return false;
            }
            if up {
                slot.store(0, Ordering::Release);
            }
            if active && (up || matches!(key, VK_UP | VK_DOWN) && !modified()) {
                post(key, up);
            }
            return true;
        }
        if !active || up || FOREGROUND_KEYS.with(|keys| keys[index].get()) {
            return false;
        }
        // 低级键盘钩子按事件串行调用，只有首次按下成功投递后才接管。
        if !modified() && post(key, false) {
            slot.store(self.activation, Ordering::Release);
            true
        } else {
            FOREGROUND_KEYS.with(|keys| keys[index].set(true));
            false
        }
    }

    fn take_move(&self, msg: &MSG) -> Option<POINT> {
        if !self.matches(msg, MOVE) {
            return None;
        }
        // Clear first so a move racing this read can post its own wake-up.
        if !self.pending.swap(false, Ordering::Acquire) {
            return None;
        }
        Some(unpack_point(self.latest_move.load(Ordering::Relaxed)))
    }

    fn take_reading_cursor(&self) -> bool {
        self.reading_pending.swap(false, Ordering::Acquire) && self.reading.load(Ordering::Acquire)
    }

    fn take_down(&self, msg: &MSG) -> Option<POINT> {
        self.matches(msg, DOWN)
            .then(|| unpack_point(msg.lParam.0 as u64))
    }

    fn take_window_interaction(&self, msg: &MSG) -> Option<POINT> {
        (self.matches(msg, POINTER_INTERACTION) || self.matches(msg, WINDOW_INTERACTION))
            .then(|| unpack_point(msg.lParam.0 as u64))
    }
}

// SAFETY: USER32 invokes this low-level mouse hook on its installing thread.
unsafe extern "system" fn mouse(code: i32, key: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: USER32 supplies a live MSLLHOOKSTRUCT for the duration of HC_ACTION.
        let point = unsafe { (*(data.0 as *const MSLLHOOKSTRUCT)).pt };
        if let Some(input) = HookInput::from_mouse(key.0 as u32, point) {
            input.post();
        }
    }
    // SAFETY: Forward the original hook arguments for this synchronous invocation.
    unsafe { CallNextHookEx(None, code, key, data) }
}

// SAFETY: OUTOFCONTEXT delivers these scalar WinEvent arguments to the installing thread.
unsafe extern "system" fn window_interaction(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if let Some(event) = InteractionEvent::decode(event, OBJECT_IDENTIFIER(object), child) {
        DESTINATION.with(|dest| {
            if let Some(messages) = dest.get()
                && let Some(input) = event.input(hwnd, messages.escape_only())
            {
                messages.forward(input, |msg, w, l| messages.post(msg, w, l));
            }
        });
    }
}

// SAFETY: Only scalar cursor identities from the OUTOFCONTEXT callback are inspected.
unsafe extern "system" fn reading_cursor(
    _: HWINEVENTHOOK,
    event: u32,
    _: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if event == EVENT_OBJECT_LOCATIONCHANGE
        && object == OBJID_CURSOR.0
        && child == CHILDID_SELF as i32
    {
        HookInput::ReadingCursor.post();
    }
}

fn reading_cursor_hook() -> Result<Owned<HWINEVENTHOOK>, Error> {
    // SAFETY: This static callback runs on the pumping hook thread. The Owned guard
    // unhooks there. A host process can move the system cursor, so include its events.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(reading_cursor),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook.is_invalid() {
        return Err(Error::Check(
            "SetWinEventHook failed for the reading cursor",
        ));
    }
    // SAFETY: The successful registration transfers its unique hook to Owned.
    Ok(unsafe { Owned::new(hook) })
}

fn run_hook_thread(messages: &HookMessages, installed: impl FnOnce()) -> Result<(), Error> {
    if messages.stopped.load(Ordering::Acquire) {
        return Ok(());
    }
    // SAFETY: All registrations and their callbacks belong to this pumping thread. Every
    // successful registration has an Owned guard, including on partial setup failure.
    unsafe {
        let module = GetModuleHandleW(None)?;
        let mouse = Owned::new(SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(mouse),
            Some(module.into()),
            0,
        )?);
        #[cfg(test)]
        if tests::FAIL_INSTALL.take() {
            return Err(Error::Check("simulated partial hook installation failure"));
        }
        let _keys = if messages.keyboard.is_some() {
            let hook = Owned::new(SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(menu_key),
                Some(module.into()),
                0,
            )?);
            remember_held_keys(|key| GetAsyncKeyState(i32::from(key.0)) < 0);
            Some(hook)
        } else {
            None
        };
        let mut events = Vec::with_capacity(INTERACTION_EVENTS.len());
        for event in INTERACTION_EVENTS {
            let flags = if event == EVENT_SYSTEM_FOREGROUND && messages.escape_only() {
                WINEVENT_OUTOFCONTEXT
            } else {
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS
            };
            let hook = SetWinEventHook(event, event, None, Some(window_interaction), 0, 0, flags);
            if hook.is_invalid() {
                return Err(Error::Check(
                    "SetWinEventHook failed for outside interaction",
                ));
            }
            events.push(Owned::new(hook));
        }
        let mut outside = Some((mouse, events, reading_cursor_hook()?));
        installed();
        let mut msg = MSG::default();
        let mut stop = HANDLE(messages.stop.as_raw_handle());
        loop {
            if outside.is_none() {
                let Some(target) = &messages.keyboard else {
                    break;
                };
                if !target
                    .state
                    .owners
                    .iter()
                    .any(|key| key.load(Ordering::Acquire) == messages.activation)
                {
                    break;
                }
                // 普通停止事件已置位，改等 UI 销毁或最后一个松开，避免空转。
                stop = HANDLE(target.state.shutdown.as_raw_handle());
                #[cfg(test)]
                if let Some(probe) = tests::DRAINING.take() {
                    probe();
                }
            }
            match MsgWaitForMultipleObjectsEx(
                Some(&[stop]),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            ) {
                WAIT_OBJECT_0 if outside.is_some() => outside = None,
                WAIT_OBJECT_0 => break,
                WAIT_FAILED => return Err(windows::core::Error::from_thread().into()),
                _ => {
                    if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_QUIT {
                            break;
                        }
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct OutsideHook {
    messages: Arc<HookMessages>,
    installation: mpsc::Receiver<Result<(), Error>>,
}

impl OutsideHook {
    #[cfg(test)]
    pub fn activation(&self) -> usize {
        self.messages.activation
    }

    pub fn start(scope: Option<KeyScope>, keys: &mut MenuKeys) -> Result<Self, Error> {
        let messages = Arc::new(HookMessages {
            keyboard: scope
                .map(|scope| keys.open(crate::keyboard::foreground_window(), scope))
                .transpose()?,
            ..HookMessages::new()?
        });
        let worker = Arc::clone(&messages);
        let (status, installation) = mpsc::channel();
        #[cfg(test)]
        let desktop = tests::WorkerDesktop::current()?;
        #[cfg(test)]
        let before_install = tests::BEFORE_INSTALL.take();
        thread::Builder::new()
            .name("Island outside click".into())
            .spawn(move || {
                DESTINATION.with(|dest| {
                    dest.get_or_init(|| Arc::clone(&worker));
                });
                let report = |result| {
                    // Publish before waking. Even a full posted-message queue already wakes
                    // the UI, which drains the active installation's status after its batch.
                    if status.send(result).is_ok() {
                        worker.post(INSTALLED, WPARAM(worker.activation), LPARAM(0));
                    }
                };
                let run = || run_hook_thread(&worker, || report(Ok(())));
                #[cfg(test)]
                let run = || {
                    desktop.enter(|| {
                        if let Some(before) = before_install {
                            before();
                        }
                        run()
                    })
                };
                let result = run();
                if let Some(target) = &worker.keyboard {
                    // WM_QUIT 或等待失败时也要撤销本代的占用，不得覆盖新菜单。
                    for key in &target.state.owners {
                        let _ = key.compare_exchange(
                            worker.activation,
                            0,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        );
                    }
                }
                if let Err(error) = result {
                    report(Err(error));
                }
            })?;
        Ok(Self {
            messages,
            installation,
        })
    }

    pub fn reading_cursor(&self) -> bool {
        self.messages.reading.load(Ordering::Acquire)
    }

    pub fn key_scope(&self) -> Option<KeyScope> {
        self.messages.keyboard.as_ref().map(|target| target.scope)
    }

    pub fn foreground(&self) -> Option<HWND> {
        self.messages
            .keyboard
            .as_ref()
            .map(|target| HWND(target.foreground as *mut _))
    }

    pub fn foreground_changed(&self, msg: &MSG, input: HWND) -> bool {
        if !self.messages.escape_only() || msg.wParam.0 != self.messages.activation {
            return false;
        }
        // 安装完成时补查订阅前的切换。异步事件到达时则只认仍在前台的那个顶层窗。
        let hwnd = crate::keyboard::foreground_window();
        !hwnd.is_invalid()
            && hwnd != input
            && Some(hwnd) != self.foreground()
            && (msg.message == INSTALLED
                || msg.message == HOST_FOREGROUND && msg.lParam.0 == hwnd.0 as isize)
    }

    pub fn take_menu_key(&self, msg: &MSG) -> Option<(VIRTUAL_KEY, bool)> {
        (self.messages.keyboard.is_some() && self.messages.matches(msg, MENU_KEY))
            .then_some((VIRTUAL_KEY(msg.lParam.0 as u16), msg.lParam.0 >> 16 != 0))
    }

    pub fn set_reading_cursor(&self, enabled: bool) {
        self.messages.reading.store(enabled, Ordering::Release);
    }

    pub fn take_cursor_update(&self) -> Result<bool, Error> {
        let mut sample = self.messages.take_reading_cursor();
        for result in self.installation.try_iter() {
            result?;
            sample = true;
        }
        Ok(sample)
    }

    /// Consumes this installation's MOVE and returns the latest signed screen coordinates.
    pub fn take_move(&self, msg: &MSG) -> Option<POINT> {
        self.messages.take_move(msg)
    }

    /// Returns the coordinates carried by a DOWN from this hook installation.
    pub fn take_down(&self, msg: &MSG) -> Option<POINT> {
        self.messages.take_down(msg)
    }

    /// Returns the sampled screen point for either WinEvent message from this installation.
    pub fn take_window_interaction(&self, msg: &MSG) -> Option<POINT> {
        self.messages.take_window_interaction(msg)
    }
}

impl Drop for OutsideHook {
    fn drop(&mut self) {
        self.messages.stopped.store(true, Ordering::Release);
        // SAFETY: Both ends retain this event until the worker's RAII unhooks are done.
        unsafe {
            let _ = SetEvent(HANDLE(self.messages.stop.as_raw_handle()));
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::native::{Window, init_desktop};
    use std::cell::Cell;
    use windows::{
        Win32::System::{
            StationsAndDesktops::*,
            Threading::{GetCurrentProcess, THREAD_SYNCHRONIZE, WaitForSingleObject},
        },
        core::w,
    };

    type Probe = Box<dyn FnOnce() + Send>;
    thread_local! {
        pub(crate) static BEFORE_INSTALL: Cell<Option<Probe>> = const { Cell::new(None) };
        pub(super) static DRAINING: Cell<Option<Probe>> = const { Cell::new(None) };
        pub(crate) static FAIL_INSTALL: Cell<bool> = const { Cell::new(false) };
        pub(crate) static WINDOW_QUERY: Cell<Option<(usize, Probe)>> = const { Cell::new(None) };
    }

    pub(super) fn window_query(hwnd: HWND) {
        if let Some((source, query)) = WINDOW_QUERY.take() {
            if source == hwnd.0 as usize {
                query();
            } else {
                WINDOW_QUERY.set(Some((source, query)));
            }
        }
    }

    pub(crate) fn current_worker() -> OwnedHandle {
        // SAFETY: This test observer takes its own synchronizable handle to the calling worker.
        unsafe {
            OwnedHandle::from_raw_handle(
                OpenThread(THREAD_SYNCHRONIZE, false, GetCurrentThreadId())
                    .unwrap()
                    .0,
            )
        }
    }

    pub(crate) fn assert_exited(worker: OwnedHandle) {
        // SAFETY: The test controller owns the thread handle throughout this bounded wait.
        assert_eq!(
            unsafe { WaitForSingleObject(HANDLE(worker.as_raw_handle()), 5000) },
            WAIT_OBJECT_0
        );
    }

    pub(super) struct WorkerDesktop(Owned<HDESK>);

    // SAFETY: This unique duplicate is transferred to one fresh thread. The worker
    // restores its original desktop before closing the duplicate.
    unsafe impl Send for WorkerDesktop {}

    impl WorkerDesktop {
        pub(super) fn current() -> Result<Self, Error> {
            // SAFETY: Duplicate this UI thread's desktop while it is still live. The
            // fixture may destroy its windows and close its own handle before setup runs.
            unsafe {
                let process = GetCurrentProcess();
                let desktop = GetThreadDesktop(GetCurrentThreadId())?;
                let mut copy = HANDLE::default();
                DuplicateHandle(
                    process,
                    HANDLE(desktop.0),
                    process,
                    &mut copy,
                    0,
                    false,
                    DUPLICATE_SAME_ACCESS,
                )?;
                Ok(Self(Owned::new(HDESK(copy.0))))
            }
        }

        pub(super) fn enter(self, run: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
            // SAFETY: The fresh thread owns no windows or hooks yet. run releases all its
            // registrations on return, before restoring this thread's original desktop.
            unsafe {
                let previous = GetThreadDesktop(GetCurrentThreadId())?;
                SetThreadDesktop(*self.0)?;
                let result = run();
                SetThreadDesktop(previous)?;
                result
            }
        }
    }

    #[test]
    fn reading_cursor_events_accept_only_cursor_self_and_coalesce_until_consumption()
    -> Result<(), Error> {
        let _desktop = init_desktop()?;
        let messages = Arc::new(HookMessages::new()?);
        messages.reading.store(true, Ordering::Release);
        DESTINATION.with(|dest| assert!(dest.set(Arc::clone(&messages)).is_ok()));
        let send = |event, object, child| {
            // SAFETY: Only scalar MSAA identities are supplied. The system cursor needs no source HWND.
            unsafe {
                reading_cursor(
                    HWINEVENTHOOK::default(),
                    event,
                    HWND::default(),
                    object,
                    child,
                    0,
                    0,
                )
            };
        };
        let take = || {
            let mut msg = MSG::default();
            // SAFETY: Drain only this fixture thread's private notification.
            unsafe { PeekMessageW(&mut msg, None, READING_CURSOR, READING_CURSOR, PM_REMOVE) }
                .as_bool()
                .then_some(msg)
        };
        send(EVENT_OBJECT_SHOW, OBJID_CURSOR.0, 0);
        send(EVENT_OBJECT_LOCATIONCHANGE, OBJID_CARET.0, 0);
        send(EVENT_OBJECT_LOCATIONCHANGE, OBJID_CURSOR.0, 1);
        assert!(take().is_none());
        for _ in 0..2 {
            for _ in 0..8 {
                send(
                    EVENT_OBJECT_LOCATIONCHANGE,
                    OBJID_CURSOR.0,
                    CHILDID_SELF as i32,
                );
            }
            let msg = take().expect("cursor motion posted a recheck");
            assert!(messages.matches(&msg, READING_CURSOR));
            assert!(take().is_none());
            assert!(messages.take_reading_cursor());
            assert!(!messages.take_reading_cursor());
        }
        Ok(())
    }

    fn posted_input(messages: &HookMessages, input: HookInput) -> Option<MSG> {
        let mut posted = None;
        messages.forward(input, |message, w, l| {
            posted = Some(MSG {
                message,
                wParam: w,
                lParam: l,
                ..MSG::default()
            });
            true
        });
        posted
    }

    fn posted_key() -> Option<(usize, VIRTUAL_KEY, bool)> {
        let mut msg = MSG::default();
        // SAFETY: 只取当前线程的按键投递，不向系统注入输入。
        unsafe { PeekMessageW(&mut msg, None, MENU_KEY, MENU_KEY, PM_REMOVE) }
            .as_bool()
            .then_some((
                msg.wParam.0,
                VIRTUAL_KEY(msg.lParam.0 as u16),
                msg.lParam.0 >> 16 != 0,
            ))
    }

    #[test]
    fn selector_passes_menu_keys_and_keeps_escape_with_its_original_hook() -> Result<(), Error> {
        let owner = HWND::default();
        let mut keys = MenuKeys::default();
        let mut open = |scope| {
            Ok::<_, Error>(HookMessages {
                keyboard: Some(keys.open(owner, scope)?),
                ..HookMessages::new()?
            })
        };
        assert!(posted_key().is_none());
        let menu = open(KeyScope::Menu)?;
        let selector = open(KeyScope::Escape)?;
        let send = |hook: &HookMessages, key, up| hook.forward_menu_key(key, up, owner, || false);
        assert!(send(&menu, VK_UP, false));
        assert_eq!(posted_key(), Some((menu.activation, VK_UP, false)));
        menu.stopped.store(true, Ordering::Release);
        for up in [false, true] {
            assert!(!send(&selector, VK_UP, up));
            assert!(send(&menu, VK_UP, up));
        }
        for key in [VK_UP, VK_DOWN, VK_RETURN, VK_SPACE] {
            assert!(!send(&selector, key, false));
            assert!(!send(&selector, key, true));
        }
        assert!(posted_key().is_none());
        assert!(send(&selector, VK_ESCAPE, false));
        assert_eq!(posted_key(), Some((selector.activation, VK_ESCAPE, false)));
        selector.stopped.store(true, Ordering::Release);
        let reopened = open(KeyScope::Menu)?;
        for up in [false, true] {
            assert!(!send(&reopened, VK_ESCAPE, up));
            assert!(send(&selector, VK_ESCAPE, up));
        }
        assert!(posted_key().is_none());
        assert!(send(&reopened, VK_ESCAPE, false));
        assert_eq!(posted_key(), Some((reopened.activation, VK_ESCAPE, false)));
        Ok(())
    }

    #[test]
    fn pointer_menu_forwards_only_its_keys_while_its_foreground_still_owns_them()
    -> Result<(), Error> {
        // These scalar handles are compared only. No HWND is dereferenced or activated.
        let owner = HWND::default();
        let other = HWND(std::ptr::dangling_mut());
        let mut keys = MenuKeys::default();
        let messages = HookMessages {
            keyboard: Some(keys.open(owner, KeyScope::Menu)?),
            ..HookMessages::new()?
        };
        assert!(posted_key().is_none()); // Also creates the thread message queue.
        assert!(!messages.forward_menu_key(VIRTUAL_KEY(b'A' as u16), false, owner, || false));
        remember_held_keys(|key| key == VK_SPACE);
        assert!(!messages.forward_menu_key(VK_SPACE, false, owner, || false));
        assert!(!messages.forward_menu_key(VK_SPACE, true, owner, || false));
        for key in MENU_KEYS {
            assert!(!messages.forward_menu_key(key, true, owner, || false));
            assert!(!messages.forward_menu_key(key, false, owner, || true));
            assert!(!messages.forward_menu_key(key, false, owner, || false));
            assert!(!messages.forward_menu_key(key, true, owner, || false));
        }
        assert!(posted_key().is_none());
        // 多键同时按住，先按下修饰键再逐一释放，不能相互覆盖。
        for up in [false, true] {
            for key in [VK_RETURN, VK_DOWN, VK_SPACE] {
                assert!(messages.forward_menu_key(key, up, owner, || up));
                assert_eq!(posted_key(), Some((messages.activation, key, up)));
            }
        }
        assert!(messages.forward_menu_key(VK_UP, false, owner, || false));
        assert_eq!(posted_key(), Some((messages.activation, VK_UP, false)));
        assert!(messages.forward_menu_key(VK_ESCAPE, false, owner, || false));
        assert_eq!(posted_key(), Some((messages.activation, VK_ESCAPE, false)));
        assert!(!messages.forward_menu_key(VK_DOWN, false, other, || false));
        assert_eq!(posted_key(), Some((messages.activation, VK_ESCAPE, false)));
        messages.stopped.store(true, Ordering::Release);
        // Esc 按下即关菜单。仅排空菜单已接管的连发和松开，不能再投递或接管新键。
        assert!(!messages.forward_menu_key(VK_RETURN, false, owner, || false));
        let reopened = HookMessages {
            keyboard: Some(keys.open(other, KeyScope::Menu)?),
            ..HookMessages::new()?
        };
        for key in [VK_ESCAPE, VK_UP] {
            // 后装的钩子先收到消息，即使前台已切换也不能抢走旧菜单的键。
            assert!(!reopened.forward_menu_key(key, false, other, || false));
            assert!(messages.forward_menu_key(key, false, owner, || false));
            assert!(!reopened.forward_menu_key(key, true, other, || false));
            assert!(messages.forward_menu_key(key, true, other, || true));
            assert!(!messages.forward_menu_key(key, false, owner, || false));
            assert!(!messages.forward_menu_key(key, true, owner, || false));
            assert!(posted_key().is_none());
            for up in [false, true] {
                assert!(reopened.forward_menu_key(key, up, other, || false));
                assert_eq!(posted_key(), Some((reopened.activation, key, up)));
            }
        }
        assert!(posted_key().is_none());
        Ok(())
    }

    pub(crate) fn check_key_drain() -> Result<(), Error> {
        use std::time::Duration;
        enum Finish {
            KeyUp,
            Shutdown,
            Quit,
        }
        let timeout = Duration::from_secs(5);
        for finish in [Finish::KeyUp, Finish::Shutdown, Finish::Quit] {
            let (tx, draining) = mpsc::channel();
            BEFORE_INSTALL.set(Some(Box::new(move || {
                DRAINING.set(Some(Box::new(move || {
                    // SAFETY: 只通知测试控制端当前工作线程的 ID 和等待句柄。
                    tx.send((unsafe { GetCurrentThreadId() }, current_worker()))
                        .unwrap();
                })));
            })));
            let mut keys = MenuKeys::default();
            let hook = OutsideHook::start(Some(KeyScope::Menu), &mut keys)?;
            let owner = hook.foreground().unwrap();
            hook.installation.recv_timeout(timeout).unwrap()?;
            let messages = Arc::clone(&hook.messages);
            assert!(messages.forward_menu_key(VK_ESCAPE, false, owner, || false));
            drop(hook);
            let (id, worker) = draining.recv_timeout(timeout).unwrap();
            match finish {
                Finish::Shutdown => drop(keys),
                Finish::KeyUp => {
                    assert!(messages.forward_menu_key(VK_ESCAPE, true, owner, || false));
                    // SAFETY: 私有桌面不注入键盘输入，用空消息替代低级钩子对工作线程的唤醒。
                    unsafe { PostThreadMessageW(id, WM_NULL, WPARAM(0), LPARAM(0))? };
                }
                Finish::Quit => {
                    // SAFETY: 仅要求此测试的工作线程在松开前退出。
                    unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0))? };
                }
            }
            assert_exited(worker);
            assert!(!messages.forward_menu_key(VK_ESCAPE, true, owner, || false));
        }
        Ok(())
    }

    fn posted(messages: &HookMessages, key: u32, point: POINT) -> Option<MSG> {
        posted_input(messages, HookInput::from_mouse(key, point)?)
    }

    #[test]
    fn hidden_and_invalid_event_windows_do_not_produce_input() -> Result<(), Error> {
        let _desktop = init_desktop()?;
        let window = Window::new(w!("Island hook test"), WINDOW_EX_STYLE(0), RECT::default())?;
        let hwnd = window.0;
        let check = |hwnd| {
            assert!(visible_window_pid(hwnd).is_none());
            for event in [
                InteractionEvent::Foreground,
                InteractionEvent::CaptureOrMoveSize,
                InteractionEvent::Menu,
            ] {
                assert!(event.input(hwnd, true).is_none());
            }
        };
        check(HWND::default());
        check(hwnd);
        drop(window);
        check(hwnd);
        Ok(())
    }

    #[test]
    fn events_accept_only_self_and_their_supported_objects() {
        use InteractionEvent::*;
        let window = [OBJID_WINDOW].as_slice();
        let menu = [OBJID_WINDOW, OBJID_MENU, OBJID_SYSMENU].as_slice();
        for (event, decoded, accepted) in [
            (EVENT_SYSTEM_FOREGROUND, Foreground, window),
            (EVENT_SYSTEM_CAPTURESTART, CaptureOrMoveSize, window),
            (EVENT_SYSTEM_MOVESIZESTART, CaptureOrMoveSize, window),
            (EVENT_SYSTEM_MENUSTART, Menu, menu),
            (EVENT_SYSTEM_MENUPOPUPSTART, Menu, menu),
        ] {
            for object in [
                OBJID_WINDOW,
                OBJID_MENU,
                OBJID_SYSMENU,
                OBJID_CLIENT,
                OBJID_CARET,
            ] {
                assert_eq!(
                    InteractionEvent::decode(event, object, CHILDID_SELF as i32),
                    accepted.contains(&object).then_some(decoded)
                );
                for child in [-1, 1] {
                    assert_eq!(InteractionEvent::decode(event, object, child), None);
                }
            }
        }
        assert_eq!(
            InteractionEvent::decode(EVENT_SYSTEM_MENUEND, OBJID_WINDOW, CHILDID_SELF as i32),
            None
        );
    }

    #[test]
    fn cursor_root_pid_and_current_foreground_determine_the_interaction() {
        use InteractionEvent::*;
        let point = POINT { x: -80_000, y: 19 };
        let source = NonZeroU32::new(11).unwrap();
        let other = NonZeroU32::new(21).unwrap();
        let unexpected_query = || panic!("unnecessary current foreground query");
        for event in [Foreground, CaptureOrMoveSize] {
            assert_eq!(
                event.at_cursor(point, source, Some(source), unexpected_query),
                Some(HookInput::PointerInteraction(point))
            );
        }
        assert_eq!(
            Menu.at_cursor(point, source, Some(source), unexpected_query),
            Some(HookInput::WindowInteraction(point))
        );
        for root in [Some(other), None] {
            for event in [CaptureOrMoveSize, Menu] {
                assert_eq!(event.at_cursor(point, source, root, unexpected_query), None);
            }
            assert_eq!(Foreground.at_cursor(point, source, root, || false), None);
            assert_eq!(
                Foreground.at_cursor(point, source, root, || true),
                Some(HookInput::WindowInteraction(point))
            );
        }
    }

    #[test]
    fn only_selector_accepts_a_host_foreground_root() {
        use InteractionEvent::*;
        let host = NonZeroU32::new(11).unwrap();
        let other = NonZeroU32::new(21).unwrap();
        let unexpected_query = || panic!("unnecessary ancestor query");
        for event in [Foreground, CaptureOrMoveSize, Menu] {
            assert!(!event.accepts_source(host, host.get(), false, unexpected_query));
        }
        for event in [CaptureOrMoveSize, Menu] {
            assert!(!event.accepts_source(host, host.get(), true, unexpected_query));
            assert!(event.accepts_source(other, host.get(), false, unexpected_query));
        }
        for (pid, selector) in [(host, true), (other, true), (other, false)] {
            assert!(!Foreground.accepts_source(pid, host.get(), selector, || false));
            assert!(Foreground.accepts_source(pid, host.get(), selector, || true));
        }
    }

    #[test]
    fn window_interactions_keep_their_point_and_activation_separate_from_down_and_move() {
        let messages = HookMessages::new().unwrap();
        let next = HookMessages::new().unwrap();
        let last_move = POINT { x: 42, y: 17 };
        let wake = posted(&messages, WM_MOUSEMOVE, last_move).unwrap();
        let first = POINT {
            x: i32::MIN,
            y: i32::MAX,
        };
        let second = POINT {
            x: i32::MAX,
            y: i32::MIN,
        };
        for (kind, input, point) in [
            (
                POINTER_INTERACTION,
                HookInput::PointerInteraction(first),
                first,
            ),
            (
                WINDOW_INTERACTION,
                HookInput::WindowInteraction(second),
                second,
            ),
        ] {
            let msg = posted_input(&messages, input).unwrap();
            assert_eq!(msg.message, kind);
            assert_eq!(messages.take_window_interaction(&msg), Some(point));
            assert_eq!(next.take_window_interaction(&msg), None);
            assert_eq!(messages.take_down(&msg), None);
            assert_eq!(messages.take_move(&msg), None);
        }
        let down = posted(&messages, WM_LBUTTONDOWN, first).unwrap();
        assert_eq!(messages.take_window_interaction(&down), None);
        assert_eq!(messages.take_window_interaction(&wake), None);
        assert_eq!(messages.take_down(&down), Some(first));
        assert_eq!(messages.take_move(&wake), Some(last_move));
    }

    #[test]
    fn move_burst_posts_once_and_rearms_after_consumption() {
        let messages = HookMessages::new().unwrap();
        let first = posted(&messages, WM_MOUSEMOVE, POINT::default()).unwrap();
        assert_eq!(first.message, MOVE);
        assert_eq!(first.lParam, LPARAM(0));
        for i in 1..1024 {
            assert!(posted(&messages, WM_MOUSEMOVE, POINT { x: -i, y: i }).is_none());
        }
        let latest = POINT {
            x: i32::MIN,
            y: i32::MAX,
        };
        assert!(posted(&messages, WM_MOUSEMOVE, latest).is_none());
        assert_eq!(messages.take_move(&first), Some(latest));
        assert_eq!(messages.take_move(&first), None);

        let next = POINT {
            x: i32::MAX,
            y: i32::MIN,
        };
        let wake = posted(&messages, WM_MOUSEMOVE, next).unwrap();
        assert_eq!(messages.take_move(&wake), Some(next));
    }

    #[test]
    fn failed_move_post_allows_the_next_move_to_retry() {
        let messages = HookMessages::new().unwrap();
        let mut attempts = 0;
        messages.forward(HookInput::Move(POINT::default()), |_, _, _| {
            attempts += 1;
            false
        });
        assert_eq!(attempts, 1);
        let point = POINT {
            x: -72_000,
            y: -60_000,
        };
        let wake = posted(&messages, WM_MOUSEMOVE, point).unwrap();
        assert_eq!(messages.take_move(&wake), Some(point));
    }

    #[test]
    fn queued_move_from_removed_hook_cannot_consume_new_activation() {
        let stale = {
            let previous = HookMessages::new().unwrap();
            posted(&previous, WM_MOUSEMOVE, POINT::default()).unwrap()
        };
        let current = HookMessages::new().unwrap();
        let point = POINT { x: 7, y: -20 };
        let wake = posted(&current, WM_MOUSEMOVE, point).unwrap();
        assert_eq!(current.take_move(&stale), None);
        assert_eq!(current.take_move(&wake), Some(point));
    }

    #[test]
    fn queued_down_from_removed_hook_cannot_reach_new_activation() {
        let point = POINT {
            x: i32::MAX,
            y: i32::MIN,
        };
        let stale = {
            let previous = HookMessages::new().unwrap();
            posted(&previous, WM_LBUTTONDOWN, point).unwrap()
        };
        let current = HookMessages::new().unwrap();
        let down = posted(&current, WM_LBUTTONDOWN, point).unwrap();
        assert_ne!(stale.wParam, down.wParam);
        assert_eq!(down.wParam.0, current.activation);
        assert_eq!(down.lParam.0 as u64, 0x8000_0000_7fff_ffff);
        assert_eq!(current.take_down(&stale), None);
        assert_eq!(current.take_down(&down), Some(point));
    }

    #[test]
    fn concurrent_consumer_gets_whole_points_and_the_final_move() {
        let messages = HookMessages::new().unwrap();
        let (send, wakes) = mpsc::channel();
        thread::scope(|scope| {
            let publisher = &messages;
            scope.spawn(move || {
                for x in 1..=10_000 {
                    publisher.forward(HookInput::Move(POINT { x, y: -x }), |_, id, _| {
                        send.send(id.0).is_ok()
                    });
                }
            });
            let mut last = None;
            for id in wakes {
                let wake = MSG {
                    message: MOVE,
                    wParam: WPARAM(id),
                    ..MSG::default()
                };
                let point = messages.take_move(&wake).unwrap();
                assert_eq!(point.y, -point.x);
                last = Some(point.x);
            }
            assert_eq!(last, Some(10_000));
        });
    }

    #[test]
    fn every_button_down_keeps_its_coordinates_while_a_move_is_pending() {
        let messages = HookMessages::new().unwrap();
        let wake = posted(&messages, WM_MOUSEMOVE, POINT::default()).unwrap();
        let mut queued = Vec::new();
        for (i, key) in [
            WM_LBUTTONDOWN,
            WM_LBUTTONDOWN,
            WM_RBUTTONDOWN,
            WM_MBUTTONDOWN,
            WM_XBUTTONDOWN,
        ]
        .into_iter()
        .enumerate()
        {
            let point = POINT {
                x: -80_000 + i as i32,
                y: -70_000 - i as i32,
            };
            queued.push((posted(&messages, key, point).unwrap(), point));
        }
        for (down, point) in queued {
            assert_eq!(down.message, DOWN);
            assert_eq!(messages.take_down(&down), Some(point));
            assert_eq!(messages.take_move(&down), None);
        }
        assert_eq!(messages.take_down(&wake), None);
        assert_eq!(messages.take_move(&wake), Some(POINT::default()));
    }
}
