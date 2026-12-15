mod transient;

#[cfg(any(test, debug_assertions, feature = "dev-tools"))]
use crate::probe::{self, Sample};
use crate::{
    DisplayCounts, Error, HotkeyStatus, InputSender, Options, Stats, fullscreen, hook,
    keyboard::{self, Hotkeys, KeyboardFocus, Registration},
    mailbox::{self, Message},
    monitor,
    native::*,
    region::InputRegion,
    render::{Renderer, TextLayouts, device_loss},
};
use island_core::{
    HotkeyConfig, IslandScale, MonitorPolicy, Stage,
    arbiter::Owner,
    geometry::Point,
    scene::{BlobId, Frame},
    stage::{Gesture, Input, NavigationKey, StageEvent},
};
use std::{
    os::windows::io::{AsRawHandle, OwnedHandle},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            DirectComposition::DCompositionWaitForCompositorClock,
            Dxgi::*,
            Gdi::{ClientToScreen, HMONITOR},
        },
        System::{
            SystemInformation::GetTickCount64,
            Threading::{GetCurrentThreadId, INFINITE},
        },
        UI::{
            Controls::WM_MOUSELEAVE,
            Input::{Ime::ImmDisableIME, KeyboardAndMouse::*},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

pub(crate) const CANCEL_PRESS: u32 = WM_APP + 4;
const WINDOW_BATCH: usize = 64;

fn input_time(msg: &MSG, start: Instant) -> Duration {
    if !matches!(
        msg.message,
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
    ) {
        return start.elapsed();
    }
    // 按下和松手都可能积压。MSG.time 只保留开机毫秒数低 32 位，按回绕差扣除排队时间。
    // 两个时钟要在同一系统刻度采样，避免线程在两次读取之间被抢占而多扣排队时间。
    // SAFETY: GetTickCount64 只读取系统运行时间，无参数和线程限制。
    let tick = || unsafe { GetTickCount64() as u32 };
    let mut before = tick();
    loop {
        let now = start.elapsed();
        let after = tick();
        if before == after {
            return now.saturating_sub(Duration::from_millis(after.wrapping_sub(msg.time).into()));
        }
        before = after;
    }
}

fn cursor_position() -> Option<POINT> {
    #[cfg(test)]
    if let Some(sample) = tests::cursor_override() {
        return sample;
    }
    let mut point = POINT::default();
    // SAFETY: USER32 writes a screen point when this thread can read the input desktop.
    unsafe { GetCursorPos(&mut point) }.ok().map(|()| point)
}

struct App {
    transient: Option<Box<transient::Transient>>,
    fullscreen: Option<fullscreen::FullscreenMonitor>,
    hook: Option<hook::OutsideHook>,
    menu_keys: hook::MenuKeys,
    unobserved_expansion: Option<Owner>,
    hotkeys: Option<Hotkeys<Registration>>,
    keyboard_focus: Option<KeyboardFocus>,
    tracker: monitor::Tracker,
    renderer: Option<Renderer>,
    _power: Option<DisplayPower>,
    render_window: Window,
    input_window: Window,
    target: HMONITOR,
    scale: IslandScale,
    system_scale: f32,
    display: Display,
    monitor_point: Arc<Mutex<(i32, i32)>>,
    inputs: Vec<Message>,
    region: InputRegion,
    stage: Stage<TextLayouts>,
    layouts: TextLayouts,
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    test: bool,
    windows_visible: bool,
    redraw: bool,
    captured: Option<Gesture>,
    tracking_leave: bool,
    #[cfg(test)]
    cursor_checked: Duration,
    stats: Stats,
    burst: Option<(usize, u32)>,
    displayed: Option<(u32, u32)>,
}

impl App {
    // 正式构建没有模拟输入模式，所有输入判断都走真实桌面路径。
    fn testing(&self) -> bool {
        std::cfg_select! {
            any(test, debug_assertions, feature = "dev-tools") => self.test,
            _ => false,
        }
    }

    fn new(test: bool) -> Result<Self, Error> {
        let target = primary_monitor();
        // SAFETY: Only this Island popup thread is affected. Its windows accept navigation
        // keys, never text composition. Disable the default IME before creating either HWND.
        unsafe {
            let _ = ImmDisableIME(GetCurrentThreadId());
        }
        let mut app = Self::on_monitor(test, target, IslandScale::default())?;
        app._power = Some(DisplayPower::subscribe(app.render_window.0)?);
        app.inputs.reserve(mailbox::CAPACITY);
        Ok(app)
    }

    fn on_monitor(test: bool, target: HMONITOR, scale: IslandScale) -> Result<Self, Error> {
        let system = Display::on(target)?;
        let display = system.for_island(scale);
        let render_window = Window::new(
            w!("NodeLane Island"),
            WS_EX_LAYERED | WS_EX_TRANSPARENT,
            display.rect,
        )?;
        let input_window = Window::new(
            w!("NodeLane Island input"),
            WINDOW_EX_STYLE(0),
            display.work,
        )?;
        // Cached text can retain selection content and device-specific Direct2D brushes.
        let layouts = TextLayouts::new()?;
        let stage = Stage::new(
            display.viewport(),
            !test && reduced_motion()?,
            layouts.clone(),
        );
        Ok(Self {
            transient: None,
            fullscreen: None,
            hook: None,
            menu_keys: hook::MenuKeys::default(),
            unobserved_expansion: None,
            hotkeys: None,
            keyboard_focus: None,
            tracker: monitor::Tracker::default(),
            renderer: None,
            _power: None,
            render_window,
            input_window,
            target,
            scale,
            system_scale: system.scale,
            display,
            monitor_point: Arc::new(Mutex::new((display.work.left, display.work.top))),
            inputs: Vec::new(),
            region: InputRegion::default(),
            stage,
            layouts,
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            test,
            windows_visible: false,
            redraw: true,
            captured: None,
            tracking_leave: false,
            #[cfg(test)]
            cursor_checked: Duration::ZERO,
            stats: Stats::default(),
            burst: None,
            displayed: None,
        })
    }

    fn set_scale(&mut self, scale: IslandScale, now: Duration) -> Result<(), Error> {
        if let Some(t) = &mut self.transient
            && let Err(error) = t.window.set_scale(scale, now)
        {
            self.transient_failed(error, now);
        }
        self.scale = scale;
        let mut system = self.display;
        system.scale = self.system_scale;
        self.apply_display(self.target, system, now)
    }

    fn apply_display(
        &mut self,
        target: HMONITOR,
        system: Display,
        now: Duration,
    ) -> Result<(), Error> {
        // 即使固定比例下画面没变，恢复跟随时也要用该屏最新的系统 DPI。
        self.system_scale = system.scale;
        let display = system.for_island(self.scale);
        let moved = target != self.target;
        let old = self.display;
        if !moved && old == display {
            return Ok(());
        }
        // 换屏或缩放都切换了 DIP 坐标系。先在原工作区结束拖动，避免旧抓取偏移改变停放位置。
        let rebase = moved || old.scale != display.scale;
        if rebase && self.captured.is_some() {
            self.release_capture()?;
        }
        if moved && let Some(renderer) = &mut self.renderer {
            self.redraw = true;
            if let Err(error) = renderer.detach_visuals() {
                tracing::warn!(%error, "rebuilding composition after a monitor change");
                self.discard_renderer();
            }
        }
        if moved || old.rect != display.rect {
            self.render_window.position(display.rect)?;
        }
        if moved || old.work != display.work {
            self.input_window.position(display.work)?;
        }
        if old.scale != display.scale
            && let Some(renderer) = &mut self.renderer
        {
            renderer.set_scale(display.scale);
        }
        self.target = target;
        self.display = display;
        *self.monitor_point.lock().unwrap_or_else(|e| e.into_inner()) =
            (display.work.left, display.work.top);
        if rebase {
            self.stage.move_to_monitor(display.viewport(), now);
        } else {
            self.stage.handle(Input::Viewport(display.viewport()), now);
        }
        self.burst = None;
        self.displayed = None;
        if rebase || old.rect != display.rect || old.work != display.work {
            self.region = InputRegion::default();
            self.redraw = true;
        }
        if moved {
            self.sample_fullscreen(now);
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        Ok(())
    }

    fn sample_fullscreen(&mut self, now: Duration) {
        if let Some(full) = self
            .fullscreen
            .as_mut()
            .and_then(|w| w.sample(self.display.rect))
        {
            self.stage.handle(Input::Fullscreen(full), now);
        }
        self.check_transient_fullscreen(now);
    }

    fn requested_monitor(&mut self, current: Option<HMONITOR>) -> Option<HMONITOR> {
        let blocked = self.transient.is_some()
            || self.captured.is_some()
            || self.stage.capturing()
            || self.stage.menu_open()
            || self.stage.navigating()
            || self.stage.arbiter().decision().expanded.is_some();
        self.tracker.target(
            current,
            blocked,
            || {
                self.stage
                    .frame()
                    .blobs
                    .iter()
                    .any(|b| matches!(b.id, BlobId::Expanded(_)))
            },
            cursor_position,
        )
    }

    fn follow_monitor(&mut self, now: Duration) -> Result<(), Error> {
        if let Some(target) = self.requested_monitor(Some(self.target))
            && let Ok(display) = Display::on(target)
        {
            self.apply_display(target, display, now)?;
        }
        Ok(())
    }

    fn environment(&mut self, msg: &MSG, now: Duration) -> Result<(), Error> {
        let reason = msg.wParam.0 as u32;
        if !self.testing() {
            match reduced_motion() {
                Ok(reduced) => self.stage.handle(Input::ReducedMotion(reduced), now),
                Err(error) => tracing::warn!(%error, "animation setting temporarily unavailable"),
            }
        }
        let previous = self.target;
        let current = Display::on(previous);
        // A temporarily unavailable mode or DPI does not retire a live HMONITOR.
        let attached = current.is_ok() || monitor_attached(previous);
        if self.tracker.policy() == MonitorPolicy::Primary
            || matches!(
                reason,
                WM_DISPLAYCHANGE | WM_WTSSESSION_CHANGE | WM_POWERBROADCAST
            )
        {
            self.tracker.request();
        }
        let next = self
            .requested_monitor(attached.then_some(previous))
            .and_then(|target| Display::on(target).ok().map(|display| (target, display)));
        let (target, display) = match next {
            Some(next) => next,
            None => (previous, current?),
        };
        self.apply_display(target, display, now)?;
        if previous == target {
            self.sample_fullscreen(now);
        }
        self.restore_positions(reason)
    }

    fn restore_positions(&self, reason: u32) -> Result<(), Error> {
        if matches!(reason, WM_MOVE | WM_DISPLAYCHANGE) {
            // Windows may reposition a popup itself while changing desktop topology.
            for (window, expected) in [
                (&self.render_window, self.display.rect),
                (&self.input_window, self.display.work),
            ] {
                let mut actual = RECT::default();
                // SAFETY: Both HWNDs are owned by this PMv2 thread.
                unsafe { GetWindowRect(window.0, &mut actual)? };
                if actual != expected {
                    window.position(expected)?;
                }
            }
        }
        Ok(())
    }

    fn messages(
        &mut self,
        rx: &mailbox::InputReceiver,
        start: Instant,
        dispatch: &mut impl FnMut(&mut Stage<TextLayouts>),
    ) -> Result<bool, Error> {
        if rx.quitting() {
            return Ok(false);
        }
        let mut inputs = std::mem::take(&mut self.inputs);
        rx.batch(&mut inputs)?;
        for input in inputs.drain(..) {
            if rx.quitting() {
                return Ok(false);
            }
            let now = start.elapsed();
            self.check_cursor_deadline(now)?;
            match input {
                Message::Input(Input::MonitorPolicy(policy)) => {
                    if let Err(error) = self.tracker.set_policy(policy, self.render_window.0) {
                        tracing::warn!(%error, "monitor policy subscription failed");
                    }
                }
                Message::Input(Input::Scale(scale)) => self.set_scale(scale, now)?,
                Message::Input(Input::Hotkey(config)) => {
                    self.configure_hotkey(config, rx);
                }
                Message::ApplyHotkey(config, reply) => {
                    let status = self
                        .configure_hotkey(config, rx)
                        .ok_or(Error::Check("global hotkey registration unavailable"));
                    // 每个请求独占一个容量为 1 的应答槽；后台退出也不阻塞 UI。
                    let _ = reply.try_send(status);
                }
                Message::Input(Input::BeginNavigation) => self.begin_navigation(now)?,
                Message::Input(Input::FullscreenHide(enabled)) => {
                    self.stage.handle(Input::FullscreenHide(enabled), now);
                    self.check_transient_fullscreen(now);
                }
                Message::Input(other) => self.stage.handle(other, now),
            }
            self.sync_hook(now)?;
            self.follow_monitor(now)?;
        }
        self.inputs = inputs;
        let mut cursor_moved = false;
        let mut msg = MSG::default();
        for i in 0..=WINDOW_BATCH {
            if rx.quitting() {
                return Ok(false);
            }
            // 满批只再取 WM_QUIT，避免持续投递拖住退出；余下消息由 MWMO_INPUTAVAILABLE 唤醒。
            let filter = if i == WINDOW_BATCH { WM_QUIT } else { 0 };
            // 查空后线程可能被抢占，期间入队的松手必须先于下一次长按判定。
            let checked_at = start.elapsed();
            // SAFETY: 只移除本线程即将处理的消息，MSG 在分发期间有效。
            if !unsafe { PeekMessageW(&mut msg, None, filter, filter, PM_REMOVE) }.as_bool() {
                // 满批仅查询了 WM_QUIT，下一批可能还有更早的松手。
                let through = if i == WINDOW_BATCH {
                    Duration::ZERO
                } else {
                    checked_at
                };
                self.stage.set_button_input_through(through);
                if let Some(t) = self.transient.as_mut() {
                    t.window.stage.set_button_input_through(through);
                }
                break;
            }
            if msg.message == WM_QUIT {
                return Ok(false);
            }
            let now = input_time(&msg, start);
            self.check_cursor_deadline(now)?;
            if self.fullscreen.as_mut().is_some_and(|w| w.message(&msg)) {
                self.sample_fullscreen(now);
            }
            if msg.hwnd == self.render_window.0 {
                cursor_moved |= self.tracker.message(&msg);
                if msg.message == ENVIRONMENT
                    && let Err(error) = self.environment(&msg, now)
                {
                    tracing::warn!(%error, "display transition deferred");
                }
            }
            if msg.message == CHECK_DEVICE
                && self.surfaces().any(|w| {
                    w.render_window.0 == msg.hwnd
                        && w.renderer
                            .as_ref()
                            .is_some_and(|r| !r.is_valid().unwrap_or(false))
                })
            {
                self.discard_renderer();
            }
            self.transient_message(&msg, now);
            if (msg.hwnd == self.input_window.0
                || msg.hwnd.is_invalid() && msg.message == hook::MENU_KEY)
                && self.keyboard_message(&msg, now)?
            {
                continue;
            }
            if msg.hwnd == self.input_window.0
                || msg.hwnd.is_invalid()
                    && matches!(
                        msg.message,
                        hook::MOVE
                            | hook::DOWN
                            | hook::POINTER_INTERACTION
                            | hook::WINDOW_INTERACTION
                            | hook::HOST_FOREGROUND
                            | hook::INSTALLED
                    )
            {
                self.pointer_message(&msg, now)?;
            }
            // SAFETY: MSG came from this thread's queue.
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        let now = start.elapsed();
        if let Some(hook) = &self.hook {
            // Only the current activation can contribute a sample or an installation error.
            match hook.take_cursor_update() {
                Ok(sample) => cursor_moved |= sample,
                Err(error) => self.hook_failed(error, now)?,
            }
        }
        if cursor_moved && self.user_expanded() {
            self.sync_cursor(now)?;
        }
        self.check_cursor_deadline(now)?;
        self.stage.expire(now);
        if let Some(t) = self.transient.as_mut() {
            t.window.stage.expire(now);
        }
        self.follow_monitor(now)?;
        self.sync_hook(now)?;
        dispatch(&mut self.stage);
        Ok(!rx.quitting())
    }

    fn discard_renderer(&mut self) {
        if let Some(t) = &mut self.transient {
            t.window.discard_renderer();
        }
        self.renderer = None;
        self.burst = None;
        self.displayed = None;
        self.redraw = true;
    }

    fn configure_hotkey(
        &mut self,
        config: HotkeyConfig,
        rx: &mailbox::InputReceiver,
    ) -> Option<HotkeyStatus> {
        let keys = self.hotkeys.as_mut()?;
        let window = self.input_window.0;
        let status = keys.apply(config, |id, key| Registration::new(window, id, key));
        rx.publish_hotkey(status);
        Some(status)
    }

    fn begin_navigation(&mut self, now: Duration) -> Result<(), Error> {
        if self.captured.is_some() || !self.stage.can_navigate() {
            return Ok(());
        }
        if !self.testing() {
            self.set_windows_visible(true)?;
            let Some(focus) = KeyboardFocus::enter(self.input_window.0)? else {
                return Ok(());
            };
            self.keyboard_focus = Some(focus);
        }
        self.stage.handle(Input::BeginNavigation, now);
        self.sync_hook(now)
    }

    fn escape_only(&self) -> bool {
        self.stage.needs_escape() || self.stage.transient().is_some()
    }

    fn keyboard_message(&mut self, msg: &MSG, now: Duration) -> Result<bool, Error> {
        if self.hotkeys.as_ref().is_some_and(|keys| keys.matches(msg)) {
            self.begin_navigation(now)?;
            return Ok(true);
        }
        if msg.message == FOCUS_LOST {
            // SAFETY: GetFocus inspects this UI thread's focus; discard a stale loss
            // notification if a subsequent navigation already regained the HWND.
            if self.keyboard_focus.is_some() && unsafe { GetFocus() } != self.input_window.0 {
                self.stage.handle(Input::EndNavigation, now);
                self.sync_hook(now)?;
            }
            return Ok(true);
        }
        let escape_only = self.escape_only();
        if !self.stage.navigating() && !self.stage.menu_open() && !escape_only {
            return Ok(false);
        }
        let (key, up, modifiers) = if msg.message == hook::MENU_KEY {
            let Some((key, up)) = self.hook.as_ref().and_then(|h| h.take_menu_key(msg)) else {
                return Ok(true);
            };
            (key, up, HOT_KEY_MODIFIERS(0))
        } else if matches!(
            msg.message,
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
        ) {
            // SAFETY: Read the modifier state corresponding to this dequeued key message.
            let down = |key: VIRTUAL_KEY| unsafe { GetKeyState(i32::from(key.0)) < 0 };
            let mut modifiers = HOT_KEY_MODIFIERS(0);
            for (modifier, held) in [
                (MOD_SHIFT, down(VK_SHIFT)),
                (MOD_CONTROL, down(VK_CONTROL)),
                (MOD_ALT, down(VK_MENU) || msg.lParam.0 & (1 << 29) != 0),
                (MOD_WIN, down(VK_LWIN) || down(VK_RWIN)),
            ] {
                if held {
                    modifiers |= modifier;
                }
            }
            (
                VIRTUAL_KEY(msg.wParam.0 as u16),
                matches!(msg.message, WM_KEYUP | WM_SYSKEYUP),
                modifiers,
            )
        } else {
            return Ok(false);
        };
        if self.stage.navigating() && key == VK_F4 && modifiers == MOD_ALT && !up {
            // 即使同时捕获滑块也要先拦截 Alt+F4，DefWindowProc 会关闭常驻输入窗。
            self.stage.handle(Input::EndNavigation, now);
            self.sync_hook(now)?;
            return Ok(true);
        }
        if escape_only && key != VK_ESCAPE {
            return Ok(false);
        }
        // 抬起前按下修饰键不能让菜单或长按按钮卡在按下态。
        let modifiers = if up && matches!(key, VK_RETURN | VK_SPACE) {
            HOT_KEY_MODIFIERS(0)
        } else {
            modifiers
        };
        let Some(key) = keyboard::navigation_key(key, modifiers) else {
            return Ok(false);
        };
        let input = if up {
            if !matches!(key, NavigationKey::Enter | NavigationKey::Space) {
                return Ok(true);
            }
            Input::KeyUp(key)
        } else {
            if msg.lParam.0 & (1 << 30) != 0
                && matches!(
                    key,
                    NavigationKey::Enter
                        | NavigationKey::Space
                        | NavigationKey::Escape
                        | NavigationKey::ContextMenu
                        | NavigationKey::Preferences
                )
            {
                return Ok(true);
            }
            Input::Key(key)
        };
        self.stage.handle(input, now);
        self.sync_hook(now)?;
        Ok(true)
    }

    fn hook_failed(&mut self, error: Error, now: Duration) -> Result<(), Error> {
        tracing::warn!(%error, "outside interaction hook unavailable");
        self.hook = None;
        let pointer_popup =
            self.escape_only() || self.stage.menu_open() && !self.stage.navigating();
        if self.captured.is_some() {
            self.release_capture()?;
            self.stage.handle(Input::CaptureLost, now);
        }
        self.stage.handle(Input::CancelInteraction, now);
        self.sync_transient(now);
        self.keyboard_focus = None;
        // 菜单或更多关闭后可退回普通钩子，普通钩子失败后不再为同一展开体逐帧重试。
        if !pointer_popup {
            self.unobserved_expansion = self.stage.arbiter().decision().expanded.clone();
        }
        Ok(())
    }

    fn sync_hook(&mut self, now: Duration) -> Result<(), Error> {
        // 抢占也能在起拖前取消按下，不能等松手才恢复当前帧的命中区。
        if self.captured.is_some() && !self.stage.pointer_captured() {
            self.release_capture()?;
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        // 同一 UI 线程上的两个输入窗共用一代 Esc 与岛外按下监听。
        if self.stage.is_transient() {
            return Ok(());
        }
        self.sync_transient(now);
        let menu = self.stage.menu_open();
        let navigating = self.stage.navigating();
        if let Some(focus) = &mut self.keyboard_focus {
            focus.describe_button(self.stage.focused_button());
        }
        if !navigating && let Some(focus) = self.keyboard_focus.take() {
            if self.captured.is_some() {
                self.release_capture()?;
                self.stage.handle(Input::CaptureLost, now);
            }
            if self.stage.preferences_pending() {
                focus.allow_preferences();
            }
        }
        let escape_only = self.escape_only();
        let scope = if navigating || self.testing() {
            None
        } else if escape_only {
            Some(hook::KeyScope::Escape)
        } else if menu {
            Some(hook::KeyScope::Menu)
        } else {
            None
        };
        let interacting = menu || navigating || escape_only;
        let expanded = &self.stage.arbiter().decision().expanded;
        if !interacting && expanded.is_none() {
            self.hook = None;
            self.unobserved_expansion = None;
        } else if (interacting || *expanded != self.unobserved_expansion)
            && self.hook.as_ref().is_none_or(|h| h.key_scope() != scope)
        {
            self.unobserved_expansion = None;
            match hook::OutsideHook::start(scope, &mut self.menu_keys) {
                Ok(hook) => self.hook = Some(hook),
                Err(error) => self.hook_failed(error, now)?,
            }
        }
        if self.windows_visible
            && self.captured.is_none()
            && self.stage.menu_open() != self.region.has_menu()
        {
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        self.sync_reading_cursor(now)
    }

    fn user_expanded(&self) -> bool {
        // 更多、待阅与 Activity 展开体共用阅读保护区和移出到期复核。
        self.stage.more_open()
            || self.stage.inbox_open()
            || matches!(
                self.stage.arbiter().decision().expanded,
                Some(Owner::Activity(_))
            )
    }

    fn needs_reading_cursor(&self) -> bool {
        !self.testing()
            && !self.stage.menu_open()
            && !self.stage.navigating()
            && !self.tracking_leave
            && self.captured.is_none()
            && !self.stage.capturing()
            && self.user_expanded()
    }

    fn sync_reading_cursor(&mut self, now: Duration) -> Result<(), Error> {
        let needed = self.needs_reading_cursor();
        let Some(hook) = &self.hook else {
            return Ok(());
        };
        if needed == hook.reading_cursor() {
            return Ok(());
        }
        hook.set_reading_cursor(needed);
        if needed {
            // Publish interest before sampling. Installation supplies one more sample
            // if the cursor moved before the worker's subscription was live.
            self.sync_cursor(now)?;
            if !self.needs_reading_cursor()
                && let Some(hook) = &self.hook
            {
                hook.set_reading_cursor(false);
            }
        }
        Ok(())
    }

    fn input_deadline(&self) -> Option<Duration> {
        self.surfaces()
            .filter_map(|w| w.stage.next_deadline())
            .min()
    }

    fn check_cursor_deadline(&mut self, now: Duration) -> Result<(), Error> {
        if !self.testing()
            && self.captured.is_none()
            && self.user_expanded()
            && self.stage.collapse_deadline().is_some_and(|at| at <= now)
        {
            self.sync_cursor(now)?;
            self.stage.expire(now);
            self.sync_hook(now)?;
        }
        Ok(())
    }

    fn track_leave(&mut self, inside: bool) -> Result<(), Error> {
        if inside != self.tracking_leave {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: if inside {
                    TME_LEAVE
                } else {
                    TME_CANCEL | TME_LEAVE
                },
                hwndTrack: self.input_window.0,
                ..Default::default()
            };
            // SAFETY: Register or cancel one leave notification on this thread's live HWND.
            unsafe { TrackMouseEvent(&mut track)? };
        }
        self.tracking_leave = inside;
        Ok(())
    }

    fn sync_cursor(&mut self, now: Duration) -> Result<(), Error> {
        if self.testing() || self.captured.is_some() {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.cursor_checked = now;
        }
        let screen = cursor_position();
        let inside = screen.is_some_and(|p| self.input_at(p));
        // 区域扫过静止指针或外窗捕获时，WindowFromPoint 命中不等于鼠标已进入。
        // 只在移动、按下或滚轮消息里订阅离开；在 WM_MOUSELEAVE 里重挂会立即再投，饿死帧循环。
        if !inside {
            self.track_leave(false)?;
        }
        let point = screen.map(|p| self.display.point(p)).filter(|&p| {
            // 无离开跟踪时只有阅读保护区还会收到后续移动。普通胶囊若凭位置恢复
            // 悬停，外窗接走下一次移动后按需单元会一直不归还；遮挡处也不能穿窗悬停。
            if inside {
                self.tracking_leave || self.user_expanded()
            } else {
                self.user_expanded() && !self.hits_island(p)
            }
        });
        self.stage.sample_pointer(point, now);
        Ok(())
    }

    fn input_at(&self, screen: POINT) -> bool {
        // SAFETY: WindowFromPoint only queries the topmost input window at this screen pixel.
        unsafe { WindowFromPoint(screen) == self.input_window.0 }
    }

    fn hits_island(&self, p: Point) -> bool {
        self.stage.menu_contains(p) || self.stage.frame().hit(p).is_some()
    }

    fn pointer_motion(&mut self, screen: POINT, now: Duration) -> Result<(), Error> {
        let p = self.display.point(screen);
        if !self.testing() && self.captured.is_none() {
            let inside = self.input_at(screen);
            if !inside && self.hits_island(p) {
                // A covering HWND can receive the mouse while the global hook still reports moves.
                return self.sync_cursor(now);
            }
            self.track_leave(inside)?;
        }
        self.stage.handle(Input::Move(p), now);
        self.sync_hook(now)
    }

    fn outside_input(&self, msg: &MSG) -> Option<Input> {
        let hook = self.hook.as_ref()?;
        let screen = if msg.message == hook::DOWN {
            hook.take_down(msg)
        } else {
            hook.take_window_interaction(msg)
        };
        let screen = screen?;
        let p = self.display.point(screen);
        let inside = self
            .surfaces()
            .any(|w| w.input_at(screen) && w.hits_island(w.display.point(screen)));
        if msg.message != hook::DOWN
            && let Some(owner) = hook.foreground()
        {
            // 前台切换或 UIPI 未投递的岛外按下只取消本代交互。
            return (keyboard::foreground_window() != owner
                || !inside && msg.message == hook::POINTER_INTERACTION)
                .then_some(Input::Key(NavigationKey::Escape));
        }
        if inside {
            return None;
        }
        if msg.message == hook::DOWN {
            return Some(Input::OutsideDown);
        }
        if self.stage.menu_open() || self.stage.navigating() {
            return None;
        }
        let dismiss = match &self.stage.arbiter().decision().expanded {
            Some(Owner::Activity(_)) => !self.stage.keeps_user_expansion(p),
            Some(Owner::Alert(_)) => msg.message == hook::POINTER_INTERACTION,
            _ => false,
        };
        dismiss.then_some(Input::OutsideDown)
    }

    fn pointer_message(&mut self, msg: &MSG, now: Duration) -> Result<(), Error> {
        let was_captured = self.captured.is_some();
        let hwnd = self.input_window.0;
        let lp = msg.lParam.0;
        let mut point = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        let input = match msg.message {
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP => {
                // SAFETY: These messages carry signed client coordinates.
                unsafe {
                    ClientToScreen(hwnd, &mut point).ok()?;
                }
                let p = self.display.point(point);
                match msg.message {
                    WM_MOUSEMOVE => return self.pointer_motion(point, now),
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                        if self.captured.is_some() {
                            return Ok(());
                        }
                        // SAFETY: GetKeyState reads the Alt state for this queued mouse message.
                        let alt = unsafe { GetKeyState(i32::from(VK_MENU.0)) } < 0;
                        let gesture = if msg.message == WM_RBUTTONDOWN {
                            Gesture::Right
                        } else if alt {
                            Gesture::AltLeft
                        } else {
                            Gesture::Left
                        };
                        if self.hits_island(p) {
                            if !self.testing() {
                                // 点击可能是输入窗收到的第一条鼠标消息。
                                self.track_leave(true)?;
                                // SAFETY: Capture only an accepted press, on its own UI thread.
                                unsafe {
                                    SetCapture(hwnd);
                                }
                            }
                            self.captured = Some(gesture);
                        }
                        Input::Down(p, gesture)
                    }
                    _ => {
                        if !matches!(
                            (self.captured, msg.message),
                            (Some(Gesture::Left | Gesture::AltLeft), WM_LBUTTONUP)
                                | (Some(Gesture::Right), WM_RBUTTONUP)
                        ) {
                            return Ok(());
                        }
                        self.release_capture()?;
                        Input::Up(p)
                    }
                }
            }
            WM_MOUSELEAVE => {
                self.tracking_leave = false;
                if !self.testing() {
                    return self.sync_cursor(now);
                }
                Input::Leave
            }
            WM_MOUSEWHEEL => {
                // 滚轮可直接送达焦点窗口，哪怕不足一格也会刷新悬停；先核实指针归属。
                if !self.testing() && !was_captured {
                    if !self.input_at(point) {
                        return self.sync_cursor(now);
                    }
                    self.track_leave(true)?;
                }
                Input::Wheel {
                    point: self.display.point(point),
                    delta: (msg.wParam.0 >> 16) as i16 as i32,
                }
            }
            CANCEL_PRESS => {
                // Ignore the acknowledgment of our own ReleaseCapture, or an old
                // loss already followed by a new capture on this HWND.
                if self.captured.is_none() {
                    if msg.wParam.0 == WM_CANCELMODE as usize && self.stage.navigating() {
                        self.stage.handle(Input::CaptureLost, now);
                        self.sync_hook(now)?;
                    }
                    return Ok(());
                }
                // SAFETY: GetCapture queries this UI thread's capture owner.
                if msg.wParam.0 == WM_CAPTURECHANGED as usize && unsafe { GetCapture() } == hwnd {
                    return Ok(());
                }
                self.release_capture()?;
                Input::CaptureLost
            }
            hook::MOVE if !self.testing() => {
                let Some(p) = self.hook.as_ref().and_then(|h| h.take_move(msg)) else {
                    return Ok(());
                };
                return self.pointer_motion(p, now);
            }
            hook::HOST_FOREGROUND | hook::INSTALLED
                if self
                    .hook
                    .as_ref()
                    .is_some_and(|hook| hook.foreground_changed(msg, self.input_window.0)) =>
            {
                Input::Key(NavigationKey::Escape)
            }
            hook::DOWN | hook::POINTER_INTERACTION | hook::WINDOW_INTERACTION
                if !self.testing() =>
            {
                let Some(input) = self.outside_input(msg) else {
                    return Ok(());
                };
                input
            }
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            probe::OUTSIDE_DOWN if self.test => Input::OutsideDown,
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            probe::WORK_WIDTH if self.test => {
                let mut v = self.display.viewport();
                if msg.wParam.0 > 0 {
                    let width = (msg.wParam.0 as f32).min(v.work.width);
                    v.work.x += (v.work.width - width) * 0.5;
                    v.work.width = width;
                }
                Input::Viewport(v)
            }
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            probe::REDUCED_MOTION if self.test => Input::ReducedMotion(msg.wParam.0 != 0),
            _ => return Ok(()),
        };
        let outside_down = matches!(input, Input::OutsideDown);
        self.stage.handle(input, now);
        if outside_down {
            // A single interaction can queue both a button down and a WinEvent.
            // Retire this activation even if closing immediately reveals a queued Alert.
            self.hook = None;
            self.keyboard_focus = None;
            if self.captured.is_some() && !self.stage.capturing() {
                self.release_capture()?;
            }
        }
        if was_captured && self.captured.is_none() {
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        self.follow_monitor(now)?;
        self.sync_hook(now)
    }

    fn advance(&mut self, dt: f32, now: Duration) -> Result<bool, Error> {
        self.check_cursor_deadline(now)?;
        let mut changed = self.stage.advance(dt, now);
        let previous = self.target;
        self.follow_monitor(now)?;
        self.sync_hook(now)?;
        if previous != self.target {
            // The last collapse frame can release a deferred move. Consume its new
            // geometry in this draw without advancing the springs a second time.
            changed |= self.stage.advance(0., now);
        }
        Ok(changed)
    }

    fn release_capture(&mut self) -> Result<(), Error> {
        self.captured = None;
        // SAFETY: Do not release another window's capture.
        unsafe {
            if GetCapture() == self.input_window.0 {
                ReleaseCapture()?;
            }
        }
        Ok(())
    }

    fn update_region(&mut self) -> Result<bool, Error> {
        Ok(self.region.update_with_menu(
            &self.input_window,
            self.display,
            self.stage.frame(),
            self.stage.menu().map(|m| m.hit_contour()),
        )?)
    }

    fn needs_windows(&self) -> bool {
        if self.stage.concealed() {
            self.windows_visible && !self.stage.is_settled()
        } else {
            !self.stage.frame().blobs.is_empty() || !self.stage.is_settled()
        }
    }

    fn needs_draw(&self, changed: bool) -> bool {
        // A reveal can be dismissed after SW_SHOWNA but before the first visible Blob.
        changed
            || self.redraw
            || self.needs_windows() != self.windows_visible
            || self.renderer.is_none() && !self.stage.frame().blobs.is_empty()
    }

    fn needs_clock(&self) -> bool {
        !self.stage.is_settled()
            || (self.renderer.is_none() || self.redraw) && !self.stage.frame().blobs.is_empty()
    }

    fn set_windows_visible(&mut self, visible: bool) -> Result<(), Error> {
        if self.windows_visible == visible {
            return Ok(());
        }
        if visible {
            // Before the first compositor tick the input HWND must not consume
            // the work area or reuse a contour from before an occluded sleep.
            self.region
                .update(&self.input_window, self.display, &Frame::default())?;
            self.render_window.visible(true);
            if !self.testing() {
                self.input_window.visible(true);
            }
            self.redraw = true;
        } else {
            self.release_capture()?;
            self.input_window.visible(false);
            self.render_window.visible(false);
            self.track_leave(false)?;
        }
        self.windows_visible = visible;
        Ok(())
    }

    fn settle_occluded_hidden(&mut self) -> bool {
        if !self.stage.concealed() {
            return false;
        }
        self.stage.settle_occluded_hidden();
        self.redraw = true;
        true
    }

    fn draw(&mut self, overlay: bool, now: Duration) -> Result<(), Error> {
        let _span = tracing::trace_span!("frame").entered();

        let has_blobs = !self.stage.frame().blobs.is_empty();
        let show = self.needs_windows();
        let visibility_changed = show != self.windows_visible;
        self.set_windows_visible(show)?;
        if self.renderer.is_none() && has_blobs {
            self.renderer = Some(Renderer::new(
                self.render_window.0,
                self.display.scale,
                self.layouts.clone(),
                #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                self.test,
            )?);
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.draw(&self.stage, overlay.then_some(&self.stats))?;
        }
        let region_changed = self.captured.is_none() && self.update_region()?;
        if region_changed || visibility_changed {
            self.sync_cursor(now)?;
            self.sync_reading_cursor(now)?;
        }
        self.redraw = false;
        if has_blobs {
            self.stats.frame += 1;
        }
        Ok(())
    }

    fn present(
        &mut self,
        changed: bool,
        overlay: bool,
        now: Duration,
        retry: &mut DeviceRetry,
    ) -> Result<(), Error> {
        if !self.needs_draw(changed) {
            return Ok(());
        }
        match self.draw(overlay, now) {
            Err(Error::Windows(e)) if device_loss(&e) => {
                retry.fail(
                    Instant::now(),
                    Duration::from_secs_f64(1. / f64::from(self.display.hz)),
                );
                Ok(())
            }
            result => result,
        }
    }

    fn sample_display(&mut self) {
        let Some(r) = &self.renderer else { return };
        let Some((chain, submitted)) = r.submitted().ok().flatten() else {
            self.burst = None;
            self.displayed = None;
            return;
        };
        if self.burst.is_none_or(|(i, _)| i != chain) {
            self.burst = Some((chain, submitted));
            self.displayed = None;
        }
        let (_, start) = self.burst.expect("current burst has a swap chain");
        match r.statistics() {
            Ok(Some((_, s))) if (1..1 << 31).contains(&s.PresentCount.wrapping_sub(start)) => {
                let current = (s.PresentCount, s.PresentRefreshCount);
                if let Some(previous) = self.displayed.replace(current) {
                    record_display(&mut self.stats.displayed, previous, current);
                }
            }
            Err(e) => {
                self.displayed = None;
                if e.code() != DXGI_ERROR_FRAME_STATISTICS_DISJOINT {
                    self.stats.displayed = None;
                }
            }
            _ => {}
        }
    }
}

fn record_display(
    total: &mut Option<DisplayCounts>,
    (last_id, last_refresh): (u32, u32),
    (id, refresh): (u32, u32),
) {
    let p = id.wrapping_sub(last_id);
    let r = refresh.wrapping_sub(last_refresh);
    if (p == 0 && r == 0) || p >= 1 << 31 || r >= 1 << 31 {
        return;
    }
    let total = total.get_or_insert_default();
    total.presents += u64::from(p);
    total.refreshes += u64::from(r);
    total.misses += u64::from(r.saturating_sub(p));
    total.skipped += u64::from(p.saturating_sub(r));
}

#[derive(Default)]
struct DeviceRetry {
    deadline: Option<Instant>,
    delay: Duration,
}

impl DeviceRetry {
    fn fail(&mut self, now: Instant, frame_interval: Duration) {
        self.delay = (self.delay * 2)
            .max(frame_interval)
            .min(Duration::from_secs(1));
        self.deadline = Some(now + self.delay);
    }
    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn wait(wake: &OwnedHandle, timeout: Option<Duration>) -> Result<(), Error> {
    let ms = timeout.map_or(INFINITE, |d| {
        d.as_nanos()
            .div_ceil(1_000_000)
            .min(u128::from(INFINITE - 1)) as u32
    });
    // SAFETY: The shared event stays live across this wait. A producer sets it
    // after enqueueing input, so entering the idle wait cannot lose a snapshot.
    let status = unsafe {
        MsgWaitForMultipleObjectsEx(
            Some(&[HANDLE(wake.as_raw_handle())]),
            ms,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        )
    };
    #[cfg(test)]
    tests::record_wait(timeout, status);
    if status == WAIT_FAILED {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;

impl Options<'_> {
    fn probing(&self) -> bool {
        std::cfg_select! {
            any(test, debug_assertions, feature = "dev-tools") => self.probe.is_some(),
            _ => false,
        }
    }
}

pub fn run<F: FnMut(StageEvent)>(
    options: Options<'_>,
    connect: impl FnOnce(InputSender) -> Result<F, Error>,
) -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(options.probing())?;
    if !cfg!(test) && !options.probing() {
        let mut watcher = fullscreen::FullscreenMonitor::start()?;
        if let Some(full) = watcher.sample(app.display.rect) {
            app.stage.handle(Input::Fullscreen(full), Duration::ZERO);
        }
        app.fullscreen = Some(watcher);
    }
    run_app(app, options, connect)
}

fn run_app<F: FnMut(StageEvent)>(
    mut app: App,
    mut options: Options<'_>,
    connect: impl FnOnce(InputSender) -> Result<F, Error>,
) -> Result<(), Error> {
    let probing = options.probing();
    let (out, receiver) = mailbox::channel(&app.monitor_point)?;
    let register_hotkey = std::cfg_select! {
        test => false,
        any(debug_assertions, feature = "dev-tools") => !options.skip_global_hotkey && !probing,
        _ => true,
    };
    if register_hotkey {
        app.hotkeys = Some(Hotkeys::default());
    }
    let mut events = connect(out)?;
    // On every exit unblock producers before the event sink joins its workers.
    let rx = receiver;
    let mut dispatch = |stage: &mut Stage<TextLayouts>| {
        stage.drain_events().for_each(&mut events);
        let changes = stage.drain_presentations();
        if let Some(notify) = &mut options.presentations {
            for (id, presentation) in changes {
                notify(id, presentation);
            }
        }
    };
    let start = Instant::now();
    let mut previous = None;
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    let mut offscreen = false;
    let mut retry = DeviceRetry::default();
    loop {
        if !app.messages(&rx, start, &mut dispatch)? {
            break;
        }
        if app
            .surfaces()
            .all(|w| w.stage.frame().blobs.is_empty() && w.stage.is_settled())
        {
            retry.reset();
        } else if let Some(deadline) = retry.deadline
            && let Some(delay) = deadline.checked_duration_since(Instant::now())
        {
            let input = app
                .input_deadline()
                .map(|t| t.saturating_sub(start.elapsed()));
            wait(rx.event(), Some(input.map_or(delay, |d| d.min(delay))))?;
            continue;
        }
        if app.needs_windows() {
            app.set_windows_visible(true)?;
        }
        if let Some(t) = &mut app.transient
            && t.window.needs_windows()
            && let Err(error) = t.window.set_windows_visible(true)
        {
            app.transient_failed(error, start.elapsed());
            dispatch(&mut app.stage);
        }
        if app.surfaces().any(App::needs_clock) {
            // SAFETY: Wait only while an animation or device rebuild is active.
            let status = unsafe { DCompositionWaitForCompositorClock(None, INFINITE) };
            if !app.messages(&rx, start, &mut dispatch)? {
                break;
            }
            if status == STATUS_GRAPHICS_PRESENT_OCCLUDED.0 as u32 {
                #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                if probing {
                    if !offscreen {
                        println!("capture clock: compositor occluded; paced GPU readback");
                        offscreen = true;
                    }
                    std::thread::sleep(Duration::from_secs_f64(1. / f64::from(app.display.hz)));
                }
                if !probing && !app.settle_occluded_hidden() {
                    previous = None;
                    wait(
                        rx.event(),
                        app.input_deadline()
                            .map(|t| t.saturating_sub(start.elapsed())),
                    )?;
                    continue;
                }
            } else if status == WAIT_FAILED.0 {
                return Err(windows::core::Error::from_thread().into());
            } else if status != 0
                && !matches!(
                    NTSTATUS(status as i32),
                    STATUS_GRAPHICS_PRESENT_UNOCCLUDED | STATUS_GRAPHICS_PRESENT_MODE_CHANGED
                )
            {
                return Err(windows::core::Error::from_hresult(
                    NTSTATUS(status as i32).to_hresult(),
                )
                .into());
            }
        }
        let now = Instant::now();
        let elapsed = previous.map_or(Duration::ZERO, |last| now.duration_since(last));
        let moving = !app.stage.is_settled();
        if moving && (options.stats || probing) {
            app.sample_display();
        }
        if moving && !elapsed.is_zero() {
            let dt = elapsed.as_secs_f32();
            app.stats.interval_ms = dt * 1000.;
            app.stats.fps = 1. / dt;
            app.stats.dropped += (dt * app.display.hz as f32).round().max(1.) as u64 - 1;
        }
        let at = start.elapsed();
        let dt = elapsed.as_secs_f32();
        let changed = app.advance(dt, at)?;
        retry.deadline = None;
        app.present(changed, options.stats, at, &mut retry)?;
        if retry.deadline.is_none()
            && let Some(t) = &mut app.transient
        {
            let w = &mut t.window;
            if let Err(error) = w
                .advance(dt, at)
                .and_then(|changed| w.present(changed, false, at, &mut retry))
            {
                app.transient_failed(error, at);
            }
            app.sync_hook(at)?;
            if app.transient.is_none() {
                app.follow_monitor(at)?;
            }
        }
        dispatch(&mut app.stage);
        if retry.deadline.is_some() {
            app.discard_renderer();
            continue;
        }
        retry.reset();
        #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
        if let Some(p) = &mut options.probe
            && p.observe(Sample {
                stage: &app.stage,
                renderer: app.renderer.as_ref(),
                display: app.display,
                input: app.input_window.0,
                stats: &app.stats,
                now: start.elapsed(),
            })?
        {
            break;
        }
        previous = Some(now);
        if !app.surfaces().any(App::needs_clock) {
            previous = None;
            app.burst = None;
            app.displayed = None;
            let deadline = app.input_deadline();
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            let deadline = deadline
                .into_iter()
                .chain(options.probe.as_ref().and_then(|p| p.deadline()))
                .min();
            wait(
                rx.event(),
                deadline.map(|t| t.saturating_sub(start.elapsed())),
            )?;
        }
    }
    drop(rx);
    drop(app);
    drop(events);
    Ok(())
}
