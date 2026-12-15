use crate::monitor::visible_window;
use island_core::{Hotkey, HotkeyConfig, stage::NavigationKey, view::Button};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Threading::GetCurrentProcessId,
        },
        UI::{
            Accessibility::{
                CLSID_AccPropServices, IAccPropServices, NotifyWinEvent, PROPID_ACC_DESCRIPTION,
                PROPID_ACC_NAME,
            },
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Result},
};

/// The actual binding can differ from the requested one after a registration conflict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HotkeyStatus {
    #[default]
    Disabled,
    Registered(Hotkey),
    Conflict {
        requested: Hotkey,
        active: Option<Hotkey>,
    },
}

pub(super) struct Registration {
    window: HWND,
    id: i32,
}

impl Registration {
    pub fn new(window: HWND, id: i32, key: Hotkey) -> Result<Self> {
        let modifiers = HOT_KEY_MODIFIERS(key.modifiers()) | MOD_NOREPEAT;
        // SAFETY: Both application IDs belong exclusively to this UI thread's input HWND.
        unsafe { RegisterHotKey(Some(window), id, modifiers, key.vk())? };
        Ok(Self { window, id })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: The guard owns this registration and is dropped before the input HWND.
        unsafe {
            let _ = UnregisterHotKey(Some(self.window), self.id);
        }
    }
}

pub(super) struct Hotkeys<R> {
    active: Option<(i32, Hotkey, R)>,
}

impl<R> Default for Hotkeys<R> {
    fn default() -> Self {
        Self { active: None }
    }
}

impl<R> Hotkeys<R> {
    pub fn apply(
        &mut self,
        config: HotkeyConfig,
        register: impl FnOnce(i32, Hotkey) -> Result<R>,
    ) -> HotkeyStatus {
        if !config.enabled {
            self.active = None;
            return HotkeyStatus::Disabled;
        }
        let requested = config.binding;
        let active = self.active.as_ref().map(|(_, key, _)| *key);
        if active != Some(requested) {
            // Register on the other ID before releasing the working combination.
            let id = if self.active.as_ref().is_some_and(|entry| entry.0 == 1) {
                2
            } else {
                1
            };
            match register(id, requested) {
                Ok(guard) => self.active = Some((id, requested, guard)),
                Err(error) => {
                    tracing::warn!(%requested, %error, "global hotkey registration failed");
                    return HotkeyStatus::Conflict { requested, active };
                }
            }
        }
        HotkeyStatus::Registered(requested)
    }

    pub fn matches(&self, msg: &MSG) -> bool {
        self.active.as_ref().is_some_and(|(id, key, _)| {
            msg.message == WM_HOTKEY
                && msg.wParam.0 == *id as usize
                && (msg.lParam.0 as u32 >> 16) == key.vk()
                && (msg.lParam.0 as u32 & 0xffff & !MOD_NOREPEAT.0) == key.modifiers()
        })
    }
}

fn focusable(hwnd: HWND, enabled: bool) -> Result<()> {
    // SAFETY: This thread owns the popup. Change only WS_EX_NOACTIVATE and retain its Z order.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_NOACTIVATE.0 as isize;
        SetLastError(ERROR_SUCCESS);
        let previous = SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            if enabled { style & !bit } else { style | bit },
        );
        if previous == 0 && GetLastError() != ERROR_SUCCESS {
            return Err(windows::core::Error::from_thread());
        }
    }
    Ok(())
}

/// Exists only between an accepted navigation request and its synchronous focus return.
pub(super) struct KeyboardFocus {
    input: HWND,
    previous: Option<(HWND, u32)>,
    properties: Option<IAccPropServices>,
    button: Option<Button>,
}

pub(super) fn foreground_window() -> HWND {
    #[cfg(test)]
    if let Some(hwnd) = tests::FOREGROUND.get() {
        return hwnd;
    }
    // SAFETY: USER32 returns an opaque HWND, possibly NULL between activations.
    unsafe { GetForegroundWindow() }
}

fn request_foreground(hwnd: HWND) -> bool {
    #[cfg(test)]
    if tests::DENY_FOREGROUND.get() {
        return false;
    }
    #[cfg(test)]
    if tests::FOREGROUND.get().is_some() {
        // The private test desktop cannot be the system input desktop. Its HWNDs,
        // styles, process ownership, keyboard focus and message queue are all real.
        tests::FOREGROUND.set(Some(hwnd));
        return true;
    }
    // SAFETY: USER32 arbitrates the foreground request for this validated target.
    unsafe { SetForegroundWindow(hwnd).as_bool() }
}

impl KeyboardFocus {
    pub fn enter(input: HWND) -> Result<Option<Self>> {
        // 偏好窗口与输入窗同进程，也可归还焦点；只排除输入窗自身。
        let hwnd = foreground_window();
        let previous = visible_window(hwnd)
            .filter(|_| hwnd != input)
            .map(|(pid, _)| (hwnd, pid));
        focusable(input, true)?;
        let mut focus = Self {
            input,
            previous: None,
            properties: None,
            button: None,
        };
        // SAFETY: Called on the input HWND's owning thread in response to the hotkey.
        // SetFocus can return NULL on success when there was no previous focus.
        unsafe {
            if request_foreground(input) {
                focus.previous = previous;
                let _ = SetFocus(Some(input));
                if GetFocus() == input {
                    // SAFETY: 输入线程已初始化 STA，系统 MSAA 服务只在本次导航期间使用。
                    focus.properties =
                        CoCreateInstance(&CLSID_AccPropServices, None, CLSCTX_INPROC_SERVER).ok();
                    return Ok(Some(focus));
                }
            }
        }
        Ok(None)
    }

    pub fn describe_button(&mut self, button: Option<&Button>) {
        let Some(props) = &self.properties else {
            return;
        };
        if self.button.as_ref() == button {
            return;
        }
        // 只在焦点语义变化时更新 MSAA，不改输入窗标题，也不为每个 View 创建 HWND。
        self.button = button.cloned();
        let client = OBJID_CLIENT.0 as u32;
        // SAFETY: 本线程持有输入窗和 COM 接口；服务在调用内复制字符串，导航退出前清除标注。
        unsafe {
            let _ = props.ClearHwndProps(
                self.input,
                client,
                CHILDID_SELF,
                &[PROPID_ACC_NAME, PROPID_ACC_DESCRIPTION],
            );
            if let Some(button) = button {
                let name = HSTRING::from(button.accessible_name.as_deref().unwrap_or("按钮"));
                let mut description = String::from("按钮");
                if button.selected {
                    description.push_str("，已选中");
                }
                if let Some(hold) = button.hold {
                    description.push_str(if hold.repeat_ms.is_some() {
                        "，按住重复触发"
                    } else {
                        "，可长按"
                    });
                }
                let _ =
                    props.SetHwndPropStr(self.input, client, CHILDID_SELF, PROPID_ACC_NAME, &name);
                let _ = props.SetHwndPropStr(
                    self.input,
                    client,
                    CHILDID_SELF,
                    PROPID_ACC_DESCRIPTION,
                    &HSTRING::from(description),
                );
                NotifyWinEvent(
                    EVENT_OBJECT_FOCUS,
                    self.input,
                    OBJID_CLIENT.0,
                    CHILDID_SELF as i32,
                );
            }
        }
    }

    pub fn allow_preferences(&self) {
        if foreground_window() != self.input {
            return;
        }
        #[cfg(test)]
        if tests::FOREGROUND.get().is_some() {
            tests::PREFERENCES_GRANTED.set(true);
            return;
        }
        // 偏好窗口在另一线程异步打开。归还焦点前仅授权本进程，避免开窗失败时 Island 滞留前台。
        // SAFETY: 仅在输入窗仍占前台时，使用系统返回的本进程 PID；最终激活由 USER32 裁决。
        unsafe {
            let _ = AllowSetForegroundWindow(GetCurrentProcessId());
        }
    }
}

impl Drop for KeyboardFocus {
    fn drop(&mut self) {
        self.describe_button(None);
        let _ = focusable(self.input, false);
        // SAFETY: 输入窗归本线程所有；先前 HWND 随时可能失效或被复用，归还前复核可见性及 PID。
        unsafe {
            let returned = self.previous.is_some_and(|(hwnd, owner)| {
                visible_window(hwnd).is_some_and(|(pid, _)| pid == owner)
                    // 用户已通过点击或 Alt+Tab 切走时，不从新前台抢回焦点。
                    && foreground_window() == self.input
                    && request_foreground(hwnd)
            });
            // SetFocus(None) 只清除键盘焦点。仅当仍占前台时由系统另选窗口，再无激活地恢复输入窗。
            if !returned
                && foreground_window() == self.input
                && ShowWindow(self.input, SW_HIDE).as_bool()
            {
                let _ = ShowWindow(self.input, SW_SHOWNA);
            }
            if GetFocus() == self.input {
                let _ = SetFocus(None);
            }
        }
    }
}

pub(super) fn navigation_key(
    key: VIRTUAL_KEY,
    modifiers: HOT_KEY_MODIFIERS,
) -> Option<NavigationKey> {
    use NavigationKey::*;
    match modifiers {
        MOD_CONTROL if key == VK_OEM_COMMA => return Some(Preferences),
        MOD_SHIFT if key == VK_F10 => return Some(ContextMenu),
        MOD_SHIFT if key == VK_TAB => return Some(BackTab),
        HOT_KEY_MODIFIERS(0) => {}
        _ => return None,
    }
    Some(match key {
        VK_TAB => Tab,
        VK_LEFT => Left,
        VK_RIGHT => Right,
        VK_UP => Up,
        VK_DOWN => Down,
        VK_PRIOR => PageUp,
        VK_NEXT => PageDown,
        VK_ESCAPE => Escape,
        VK_SPACE => Space,
        VK_RETURN => Enter,
        VK_APPS => Preferences,
        _ => return None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(crate) static FOREGROUND: Cell<Option<HWND>> = const { Cell::new(None) };
        pub(crate) static DENY_FOREGROUND: Cell<bool> = const { Cell::new(false) };
        pub(crate) static PREFERENCES_GRANTED: Cell<bool> = const { Cell::new(false) };
    }

    fn message(id: usize, key: Hotkey) -> MSG {
        MSG {
            message: WM_HOTKEY,
            wParam: WPARAM(id),
            lParam: LPARAM(((key.vk() << 16) | key.modifiers()) as isize),
            ..Default::default()
        }
    }

    #[test]
    fn menu_and_preferences_use_distinct_keyboard_commands() {
        use NavigationKey::*;
        let plain = HOT_KEY_MODIFIERS(0);
        for (key, modifiers, expected) in [
            (VK_TAB, plain, Some(Tab)),
            (VK_TAB, MOD_SHIFT, Some(BackTab)),
            (VK_PRIOR, plain, Some(PageUp)),
            (VK_NEXT, plain, Some(PageDown)),
            (VK_APPS, plain, Some(Preferences)),
            (VK_F10, MOD_SHIFT, Some(ContextMenu)),
            (VK_F10, plain, None),
            (VK_OEM_COMMA, MOD_CONTROL, Some(Preferences)),
            (VK_OEM_COMMA, plain, None),
            (VK_OEM_COMMA, MOD_CONTROL | MOD_SHIFT, None),
            (VK_SPACE, MOD_CONTROL, None),
            (VK_SPACE, MOD_SHIFT, None),
            (VK_RETURN, MOD_ALT, None),
            (VK_LEFT, MOD_WIN, None),
        ] {
            assert_eq!(navigation_key(key, modifiers), expected);
        }
    }

    #[test]
    fn registration_keeps_the_old_binding_until_the_replacement_succeeds() {
        struct Guard<'a>(&'a Cell<u8>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() - 1);
            }
        }
        let live = Cell::new(0);
        let register = |_: i32, _: Hotkey| {
            live.set(live.get() + 1);
            Ok(Guard(&live))
        };
        let mut keys = Hotkeys::default();
        let original = HotkeyConfig::default();
        let replacement = HotkeyConfig {
            binding: "Ctrl+Alt+Space".parse().unwrap(),
            ..original
        };
        assert_eq!(
            keys.apply(original, register),
            HotkeyStatus::Registered(original.binding)
        );
        assert!(keys.matches(&message(1, original.binding)));
        let conflict = keys.apply(replacement, |_, _| {
            assert_eq!(live.get(), 1);
            Err(windows::core::Error::from_hresult(
                ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult(),
            ))
        });
        assert_eq!(
            conflict,
            HotkeyStatus::Conflict {
                requested: replacement.binding,
                active: Some(original.binding)
            }
        );
        assert!(keys.matches(&message(1, original.binding)));
        assert_eq!(
            keys.apply(original, |_, _| unreachable!()),
            HotkeyStatus::Registered(original.binding)
        );
        assert_eq!(
            keys.apply(replacement, |id, key| {
                assert_eq!(live.get(), 1);
                register(id, key)
            }),
            HotkeyStatus::Registered(replacement.binding)
        );
        assert_eq!(live.get(), 1);
        assert!(!keys.matches(&message(1, original.binding)));
        assert!(!keys.matches(&message(2, original.binding)));
        assert!(keys.matches(&message(2, replacement.binding)));
        assert_eq!(
            keys.apply(
                HotkeyConfig {
                    enabled: false,
                    ..replacement
                },
                |_, _| unreachable!()
            ),
            HotkeyStatus::Disabled
        );
        assert_eq!(live.get(), 0);
        assert!(!keys.matches(&message(2, replacement.binding)));
    }
}
