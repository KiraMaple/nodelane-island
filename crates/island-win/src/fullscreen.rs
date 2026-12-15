//! Event-driven fullscreen observations for the Island's current monitor.
use crate::{Error, monitor::external_window, native::Window};
use std::{
    cell::OnceCell,
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicPtr, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::Threading::GetCurrentThreadId,
        UI::{Accessibility::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{Owned, w},
};

const CHECK: u32 = WM_APP + 12;
const APPBAR_CALLBACK: u32 = WM_APP + 13;
const REGISTER_APPBAR: u32 = WM_APP + 14;

#[derive(Default)]
struct HookState {
    pending: AtomicBool,
    // Only compare HWND identity; a hide or destroy callback can arrive after it is gone.
    sampled_foreground: AtomicPtr<c_void>,
}

thread_local! {
    static DESTINATION: OnceCell<(HWND, Arc<HookState>)> = const { OnceCell::new() };
}

fn covers(window: RECT, monitor: RECT) -> bool {
    monitor.left < monitor.right
        && monitor.top < monitor.bottom
        && window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

struct Foreground {
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    layered_attributes: Option<(LAYERED_WINDOW_ATTRIBUTES_FLAGS, u8)>,
    frame: RECT,
    client: RECT,
}

impl Foreground {
    fn fullscreen(
        &self,
        target: HMONITOR,
        bounds: RECT,
        state: Option<QUERY_USER_NOTIFICATION_STATE>,
    ) -> bool {
        if self.ex_style.contains(WS_EX_LAYERED | WS_EX_TRANSPARENT)
            || matches!(self.layered_attributes, Some((flags, 0)) if flags.contains(LWA_ALPHA))
            || target.is_invalid()
            || !covers(self.frame, bounds)
        {
            return false;
        }
        // With no taskbar, even a maximized framed window can draw its client
        // across the whole monitor. Borderless games can also carry WS_MAXIMIZE.
        let framed_maximized =
            self.style.contains(WS_MAXIMIZE) && (self.style & (WS_CAPTION | WS_THICKFRAME)).0 != 0;
        matches!(
            state,
            Some(QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
        ) || !framed_maximized && covers(self.client, bounds)
    }
}

pub(super) fn observe(hwnd: HWND, bounds: RECT) -> bool {
    let Some(window) = external_window(hwnd) else {
        return false;
    };
    // SAFETY: All queries use caller-owned buffers on the PMv2 UI thread.
    // A disappearing foreground HWND can fail any individual query.
    unsafe {
        let target = MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL);
        if target.is_invalid() {
            return false;
        }
        let mut frame = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut frame).cast(),
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            frame = window.rcWindow;
        }
        if !covers(frame, bounds) {
            return false;
        }
        Foreground {
            style: window.dwStyle,
            ex_style: window.dwExStyle,
            layered_attributes: if window.dwExStyle.contains(WS_EX_LAYERED) {
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
                let mut alpha = 0;
                GetLayeredWindowAttributes(hwnd, None, Some(&raw mut alpha), Some(&raw mut flags))
                    .ok()
                    .map(|()| (flags, alpha))
            } else {
                None
            },
            frame,
            client: window.rcClient,
        }
        .fullscreen(target, bounds, SHQueryUserNotificationState().ok())
    }
}

const EVENTS: [u32; 10] = [
    EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MOVESIZEEND,
    EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_OBJECT_CLOAKED,
    EVENT_OBJECT_UNCLOAKED,
    EVENT_OBJECT_HIDE,
    EVENT_OBJECT_SHOW,
    EVENT_OBJECT_DESTROY,
];

fn window_event(
    event: u32,
    object: i32,
    child: i32,
    hwnd: HWND,
    sampled_foreground: HWND,
    foreground_root: impl FnOnce() -> bool,
) -> bool {
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return false;
    }
    match event {
        // The UI re-reads GetForegroundWindow even if the event HWND was NULL
        // or has already lost activation by the time this callback runs.
        EVENT_SYSTEM_FOREGROUND => true,
        _ if hwnd.is_invalid() => false,
        EVENT_OBJECT_LOCATIONCHANGE => foreground_root(),
        EVENT_OBJECT_DESTROY => hwnd == sampled_foreground,
        EVENT_OBJECT_HIDE
        | EVENT_OBJECT_SHOW
        | EVENT_OBJECT_CLOAKED
        | EVENT_OBJECT_UNCLOAKED
        | EVENT_SYSTEM_MINIMIZESTART
        | EVENT_SYSTEM_MINIMIZEEND
        | EVENT_SYSTEM_MOVESIZEEND => hwnd == sampled_foreground || foreground_root(),
        _ => false,
    }
}

unsafe extern "system" fn win_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    DESTINATION.with(|destination| {
        let Some((window, state)) = destination.get() else {
            return;
        };
        let sampled = HWND(state.sampled_foreground.load(Ordering::Acquire));
        if window_event(event, object, child, hwnd, sampled, || {
            // SAFETY: Both queries read USER32 handles without sending to the source window.
            unsafe { GetForegroundWindow() == hwnd && GetAncestor(hwnd, GA_ROOT) == hwnd }
        }) && !state.pending.swap(true, Ordering::AcqRel)
        {
            // SAFETY: The UI keeps the AppBar HWND until the hook thread has exited.
            if unsafe { PostMessageW(Some(*window), CHECK, WPARAM(0), LPARAM(0)) }.is_err() {
                state.pending.store(false, Ordering::Release);
            }
        }
    });
}

unsafe extern "system" fn appbar_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    taskbar_created: usize,
) -> LRESULT {
    // SAFETY: Defer shell calls until its synchronous notification has returned.
    // WM_ACTIVATEAPP covers our own activation, skipped by the WinEvent hooks.
    unsafe {
        if msg == APPBAR_CALLBACK && w.0 == ABN_FULLSCREENAPP as usize || msg == WM_ACTIVATEAPP {
            let _ = PostMessageW(Some(hwnd), CHECK, WPARAM(0), LPARAM(0));
        } else if msg as usize == taskbar_created {
            let _ = PostMessageW(Some(hwnd), REGISTER_APPBAR, WPARAM(0), LPARAM(0));
        } else {
            return DefSubclassProc(hwnd, msg, w, l);
        }
        LRESULT(0)
    }
}

struct AppBar {
    window: Window,
}

impl AppBar {
    fn new() -> Result<Self, Error> {
        let window = Window::new(w!("Island fullscreen"), WINDOW_EX_STYLE(0), RECT::default())?;
        // SAFETY: Only a scalar registered message ID is passed to the static subclass.
        unsafe {
            let restart = RegisterWindowMessageW(w!("TaskbarCreated"));
            if restart == 0 {
                return Err(windows::core::Error::from_thread().into());
            }
            SetWindowSubclass(window.0, Some(appbar_proc), 0, restart as usize).ok()?;
        }
        let bar = Self { window };
        bar.register();
        Ok(bar)
    }

    fn message(&self, message: u32) -> usize {
        let mut data = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            hWnd: self.window.0,
            uCallbackMessage: APPBAR_CALLBACK,
            ..Default::default()
        };
        // SAFETY: This zero-sized hidden popup owns the registration and stays
        // alive through ABM_REMOVE. No edge or work area is reserved.
        unsafe { SHAppBarMessage(message, &mut data) }
    }

    fn register(&self) {
        if self.message(ABM_NEW) == 0 {
            tracing::debug!("fullscreen AppBar unavailable; waiting for TaskbarCreated");
        }
    }
}

impl Drop for AppBar {
    fn drop(&mut self) {
        self.message(ABM_REMOVE);
        // SAFETY: Remove this window's own subclass on the thread that installed it.
        unsafe {
            let _ = RemoveWindowSubclass(self.window.0, Some(appbar_proc), 0);
        }
    }
}

fn watch(ready: &mpsc::SyncSender<Result<u32, Error>>) -> Result<(), Error> {
    let mut msg = MSG::default();
    let mut hooks = Vec::with_capacity(EVENTS.len());
    // SAFETY: Each exact registration uses a static callback on this thread. Owned
    // unhooks on this same thread, including if a later registration fails.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        for event in EVENTS {
            let hook = SetWinEventHook(
                event,
                event,
                None,
                Some(win_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            if hook.is_invalid() {
                return Err(Error::Check(
                    "SetWinEventHook failed for fullscreen detection",
                ));
            }
            hooks.push(Owned::new(hook));
        }
        if ready.send(Ok(GetCurrentThreadId())).is_ok() {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

pub(super) struct FullscreenMonitor {
    bar: AppBar,
    hooks: Arc<HookState>,
    fullscreen: bool,
    id: u32,
    thread: Option<thread::JoinHandle<()>>,
    #[cfg(test)]
    pub(super) sampled_bounds: Option<RECT>,
}

impl FullscreenMonitor {
    pub fn start() -> Result<Self, Error> {
        let bar = AppBar::new()?;
        let window = bar.window.0.0 as usize;
        let hooks = Arc::new(HookState::default());
        let state = hooks.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("Island fullscreen".into())
            .spawn(move || {
                DESTINATION.with(|dest| {
                    dest.get_or_init(|| (HWND(window as *mut _), state));
                });
                if let Err(error) = watch(&ready) {
                    tracing::warn!(%error, "fullscreen listener stopped");
                    let _ = ready.send(Err(error));
                }
            })?;
        let id = started
            .recv()
            .map_err(|_| Error::Check("fullscreen listener failed to start"))??;
        Ok(Self {
            bar,
            hooks,
            fullscreen: false,
            id,
            thread: Some(thread),
            #[cfg(test)]
            sampled_bounds: None,
        })
    }

    pub fn message(&mut self, msg: &MSG) -> bool {
        if msg.hwnd != self.bar.window.0 {
            return false;
        }
        match msg.message {
            CHECK => self.hooks.pending.store(false, Ordering::Release),
            REGISTER_APPBAR => self.bar.register(),
            _ => return false,
        }
        true
    }

    pub fn sample(&mut self, bounds: RECT) -> Option<bool> {
        #[cfg(test)]
        {
            self.sampled_bounds = Some(bounds);
        }
        // SAFETY: This HWND is queried by USER32/DWM and never dereferenced.
        let hwnd = unsafe { GetForegroundWindow() };
        // Publish before reading visibility and geometry so invalidation during
        // this sample can enqueue a second check even if the HWND disappears.
        self.hooks
            .sampled_foreground
            .store(hwnd.0, Ordering::Release);
        let full = observe(hwnd, bounds);
        (std::mem::replace(&mut self.fullscreen, full) != full).then_some(full)
    }
}

impl Drop for FullscreenMonitor {
    fn drop(&mut self) {
        // SAFETY: The ID is published only once the worker has a message queue.
        // It owns no HWNDs, calls no shell APIs and only posts asynchronously
        // to the UI. AppBar deregistration runs on the UI after the join.
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A target above and to the left of the primary monitor in physical pixels.
    const BOUNDS: RECT = RECT {
        left: -2560,
        top: -200,
        right: 0,
        bottom: 1240,
    };
    const TARGET: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(1));
    const OTHER: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(2));
    const PRIMARY: RECT = RECT {
        left: 0,
        top: 0,
        right: 3840,
        bottom: 2160,
    };

    fn borderless() -> Foreground {
        Foreground {
            style: WS_VISIBLE | WS_POPUP,
            ex_style: WINDOW_EX_STYLE::default(),
            layered_attributes: None,
            frame: BOUNDS,
            client: BOUNDS,
        }
    }

    #[test]
    fn a_spanning_window_covers_each_monitor_independently_in_physical_pixels() {
        let desktop = RECT {
            left: BOUNDS.left,
            top: BOUNDS.top,
            ..PRIMARY
        };
        let spanning = Foreground {
            frame: desktop,
            client: desktop,
            ..borderless()
        };
        assert!(spanning.fullscreen(TARGET, BOUNDS, None));
        assert!(spanning.fullscreen(OTHER, PRIMARY, None));
        for (bounds, target, other_bounds, other_target) in [
            (BOUNDS, TARGET, PRIMARY, OTHER),
            (PRIMARY, OTHER, BOUNDS, TARGET),
        ] {
            let single = Foreground {
                frame: bounds,
                client: bounds,
                ..borderless()
            };
            let exclusive = Some(QUNS_RUNNING_D3D_FULL_SCREEN);
            assert!(single.fullscreen(target, bounds, exclusive));
            assert!(!single.fullscreen(other_target, other_bounds, exclusive));
        }
        let partial = RECT { top: 0, ..desktop };
        let partial = Foreground {
            frame: partial,
            client: partial,
            ..borderless()
        };
        assert!(!partial.fullscreen(TARGET, BOUNDS, Some(QUNS_BUSY)));
        assert!(partial.fullscreen(OTHER, PRIMARY, None));
        let partial_client = Foreground {
            frame: desktop,
            ..partial
        };
        assert!(!partial_client.fullscreen(TARGET, BOUNDS, None));
        assert!(partial_client.fullscreen(TARGET, BOUNDS, Some(QUNS_BUSY)));
        assert!(!spanning.fullscreen(HMONITOR::default(), PRIMARY, Some(QUNS_BUSY)));
    }

    #[test]
    fn transparent_overlays_are_excluded_without_rejecting_visible_layered_windows() {
        for (ex_style, layered_attributes, visible) in [
            (WS_EX_LAYERED | WS_EX_TRANSPARENT, None, false),
            (
                WS_EX_LAYERED | WS_EX_TRANSPARENT,
                Some((LWA_ALPHA, 255)),
                false,
            ),
            (WS_EX_LAYERED, Some((LWA_ALPHA, 0)), false),
            (WS_EX_LAYERED, Some((LWA_ALPHA | LWA_COLORKEY, 0)), false),
            (WS_EX_LAYERED, Some((LWA_COLORKEY, 0)), true),
            (WS_EX_LAYERED, Some((LWA_ALPHA, 1)), true),
            (WS_EX_LAYERED, Some((LWA_ALPHA, 255)), true),
            (WS_EX_LAYERED, None, true),
            (WS_EX_TRANSPARENT, None, true),
        ] {
            let window = Foreground {
                ex_style,
                layered_attributes,
                ..borderless()
            };
            for shell in [None, Some(QUNS_RUNNING_D3D_FULL_SCREEN)] {
                assert_eq!(
                    window.fullscreen(TARGET, BOUNDS, shell),
                    visible,
                    "style={ex_style:?} attributes={layered_attributes:?} shell={shell:?}"
                );
            }
        }
    }

    #[test]
    fn borderless_video_and_games_cover_the_entire_target_even_without_shell_confirmation() {
        let window = borderless();
        for state in [None, Some(QUNS_ACCEPTS_NOTIFICATIONS), Some(QUNS_BUSY)] {
            assert!(window.fullscreen(TARGET, BOUNDS, state));
        }
        for frame in [
            RECT {
                bottom: BOUNDS.bottom - 48,
                ..BOUNDS
            }, // maximized to rcWork
            RECT {
                left: BOUNDS.left + 1,
                ..BOUNDS
            },
            RECT {
                top: BOUNDS.top + 1,
                ..BOUNDS
            },
            RECT {
                right: BOUNDS.right - 1,
                ..BOUNDS
            },
        ] {
            let window = Foreground {
                frame,
                client: frame,
                ..window
            };
            assert!(!window.fullscreen(TARGET, BOUNDS, Some(QUNS_BUSY)));
        }
    }

    #[test]
    fn a_framed_maximized_full_client_needs_shell_confirmation_on_a_taskbar_free_monitor() {
        let borderless_maximized = Foreground {
            style: WS_VISIBLE | WS_POPUP | WS_MAXIMIZE,
            ..borderless()
        };
        for state in [None, Some(QUNS_ACCEPTS_NOTIFICATIONS)] {
            assert!(borderless_maximized.fullscreen(TARGET, BOUNDS, state));
        }
        for frame_style in [WS_CAPTION, WS_THICKFRAME, WS_OVERLAPPEDWINDOW, WS_BORDER] {
            let window = Foreground {
                style: WS_VISIBLE | WS_MAXIMIZE | frame_style,
                ..borderless()
            };
            for state in [
                None,
                Some(QUNS_ACCEPTS_NOTIFICATIONS),
                Some(QUNS_QUIET_TIME),
            ] {
                assert!(!window.fullscreen(TARGET, BOUNDS, state));
            }
            for state in [
                QUNS_RUNNING_D3D_FULL_SCREEN,
                QUNS_PRESENTATION_MODE,
                QUNS_BUSY,
            ] {
                assert!(window.fullscreen(TARGET, BOUNDS, Some(state)));
                assert!(!window.fullscreen(OTHER, PRIMARY, Some(state)));
            }
        }
    }

    #[test]
    fn exclusive_and_presentation_signals_corroborate_only_a_covering_window_on_target() {
        let window = Foreground {
            client: RECT {
                top: BOUNDS.top + 28,
                ..BOUNDS
            },
            ..borderless()
        };
        for state in [
            QUNS_RUNNING_D3D_FULL_SCREEN,
            QUNS_PRESENTATION_MODE,
            QUNS_BUSY,
        ] {
            assert!(window.fullscreen(TARGET, BOUNDS, Some(state)));
            assert!(!window.fullscreen(OTHER, PRIMARY, Some(state)));
        }
        for state in [
            None,
            Some(QUNS_ACCEPTS_NOTIFICATIONS),
            Some(QUNS_QUIET_TIME),
            Some(QUNS_APP),
            Some(QUNS_NOT_PRESENT),
        ] {
            assert!(!window.fullscreen(TARGET, BOUNDS, state));
        }
    }

    #[test]
    fn only_window_self_events_request_a_check_and_location_requires_the_current_root() {
        let hwnd = HWND(std::ptr::without_provenance_mut(1));
        for event in EVENTS {
            for (object, child) in [(OBJID_CARET, 0), (OBJID_CLIENT, 0), (OBJID_WINDOW, 1)] {
                assert!(!window_event(
                    event,
                    object.0,
                    child,
                    hwnd,
                    hwnd,
                    || panic!("queried an unrelated HWND")
                ));
            }
            if event != EVENT_SYSTEM_FOREGROUND {
                assert!(!window_event(
                    event,
                    OBJID_WINDOW.0,
                    0,
                    HWND::default(),
                    HWND::default(),
                    || panic!("queried a null HWND")
                ));
            }
        }
        assert!(window_event(
            EVENT_OBJECT_LOCATIONCHANGE,
            OBJID_WINDOW.0,
            0,
            hwnd,
            HWND::default(),
            || true
        ));
        assert!(!window_event(
            EVENT_OBJECT_LOCATIONCHANGE,
            OBJID_WINDOW.0,
            0,
            hwnd,
            hwnd,
            || false
        ));
        assert!(!window_event(
            EVENT_OBJECT_FOCUS,
            OBJID_WINDOW.0,
            0,
            hwnd,
            hwnd,
            || true
        ));
    }

    #[test]
    fn visibility_changes_invalidate_the_sample_even_if_its_window_has_already_disappeared() {
        let previous = HWND(std::ptr::without_provenance_mut(1));
        let next = HWND(std::ptr::without_provenance_mut(2));
        for event in [
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_SHOW,
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_MOVESIZEEND,
        ] {
            assert!(EVENTS.contains(&event));
            assert!(window_event(
                event,
                OBJID_WINDOW.0,
                0,
                previous,
                previous,
                || panic!("queried a retired HWND")
            ));
            assert!(window_event(
                event,
                OBJID_WINDOW.0,
                0,
                next,
                previous,
                || true
            ));
            assert!(!window_event(
                event,
                OBJID_WINDOW.0,
                0,
                next,
                previous,
                || false
            ));
        }
        assert!(EVENTS.contains(&EVENT_OBJECT_DESTROY));
        for (hwnd, accepted) in [(previous, true), (next, false)] {
            assert_eq!(
                window_event(
                    EVENT_OBJECT_DESTROY,
                    OBJID_WINDOW.0,
                    0,
                    hwnd,
                    previous,
                    || panic!("queried a destroyed HWND")
                ),
                accepted
            );
        }
    }

    #[test]
    fn null_stale_and_rapid_foreground_changes_post_one_fresh_check() -> Result<(), Error> {
        // Feed only synthetic callbacks on a fresh thread with a private destination.
        thread::spawn(|| -> Result<(), Error> {
            let _desktop = crate::native::init_desktop()?;
            let receiver = Window::new(
                w!("Island fullscreen test"),
                WINDOW_EX_STYLE(0),
                RECT::default(),
            )?;
            let state = Arc::new(HookState::default());
            let previous = HWND(std::ptr::without_provenance_mut(1));
            let next = HWND(std::ptr::without_provenance_mut(2));
            state
                .sampled_foreground
                .store(previous.0, Ordering::Release);
            DESTINATION.with(|dest| assert!(dest.set((receiver.0, state.clone())).is_ok()));
            let mut msg = MSG::default();
            for first in [HWND::default(), previous, next] {
                for (event, source) in [
                    (EVENT_SYSTEM_FOREGROUND, first),
                    (EVENT_OBJECT_DESTROY, previous),
                    (EVENT_SYSTEM_FOREGROUND, next),
                ] {
                    // SAFETY: The callback receives scalar test identities and only posts to our HWND.
                    unsafe {
                        win_event(
                            HWINEVENTHOOK::default(),
                            event,
                            source,
                            OBJID_WINDOW.0,
                            CHILDID_SELF as i32,
                            0,
                            0,
                        )
                    };
                    assert!(state.pending.load(Ordering::Acquire));
                }
                // SAFETY: Only drain CHECK messages for this thread's own receiver.
                unsafe {
                    assert!(
                        PeekMessageW(&mut msg, Some(receiver.0), CHECK, CHECK, PM_REMOVE).as_bool()
                    );
                    assert_eq!((msg.wParam, msg.lParam), (WPARAM(0), LPARAM(0)));
                    assert!(
                        !PeekMessageW(&mut msg, Some(receiver.0), CHECK, CHECK, PM_REMOVE)
                            .as_bool()
                    );
                }
                state.pending.store(false, Ordering::Release);
            }
            Ok(())
        })
        .join()
        .unwrap()
    }
}
