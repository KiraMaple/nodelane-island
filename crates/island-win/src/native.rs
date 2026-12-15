use island_core::{
    IslandScale,
    geometry::{Point, Viewport},
    view::Rect,
};
use std::{marker::PhantomData, mem::size_of};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            Com::*, LibraryLoader::GetModuleHandleW, Power::*, RemoteDesktop::*,
            SystemServices::GUID_SESSION_DISPLAY_STATUS,
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{Error, PCWSTR, Result, w},
};

pub(crate) const ENVIRONMENT: u32 = WM_APP + 1;
pub(crate) const CHECK_DEVICE: u32 = WM_APP + 5;
pub(crate) const FOCUS_LOST: u32 = WM_APP + 19;
const CLASS: PCWSTR = w!("Island.Blob");
const BASE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0);

pub struct Apartment(PhantomData<*const ()>);

impl Apartment {
    pub fn init() -> Result<Self> {
        // SAFETY: Each owning thread initializes and tears down its own apartment.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self(PhantomData))
    }
}

pub fn init_desktop() -> Result<Apartment> {
    // SAFETY: Windows allows setting the process default once, including via a manifest.
    unsafe {
        let pmv2 = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        if let Err(e) = SetProcessDpiAwarenessContext(pmv2)
            && (e.code() != ERROR_ACCESS_DENIED.to_hresult()
                || !AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), pmv2).as_bool())
        {
            return Err(e);
        }
    }
    let apartment = Apartment::init()?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        // SAFETY: NULL names the running executable and IDC_ARROW is a shared cursor.
        hInstance: unsafe { GetModuleHandleW(None)? }.into(),
        // SAFETY: The stock cursor belongs to the system.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: The procedure and class name are static for the life of the process.
    unsafe {
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
    }
    Ok(apartment)
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Paired with successful CoInitializeEx on the same thread.
        unsafe { CoUninitialize() };
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: USER32 supplies this live HWND and the message parameters. No borrowed
    // pointers escape a synchronous message, including WM_DPICHANGED's suggested RECT.
    unsafe {
        match msg {
            WM_MOVE if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 => {
                let _ = PostMessageW(Some(hwnd), ENVIRONMENT, WPARAM(msg as usize), LPARAM(0));
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_KILLFOCUS => {
                // Return the foreground after this synchronous USER32 focus change finishes.
                let _ = PostMessageW(Some(hwnd), FOCUS_LOST, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
                if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 {
                    let _ = PostMessageW(Some(hwnd), CHECK_DEVICE, WPARAM(0), LPARAM(0));
                }
                LRESULT(0)
            }
            WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_POWERBROADCAST
            | WM_WTSSESSION_CHANGE => {
                // DPI suggestions and broadcast payloads expire here. The UI queries its target.
                let _ = PostMessageW(Some(hwnd), ENVIRONMENT, WPARAM(msg as usize), LPARAM(0));
                LRESULT(0)
            }
            WM_CLOSE => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                let _ = PostMessageW(
                    Some(hwnd),
                    super::app::CANCEL_PRESS,
                    WPARAM(msg as usize),
                    LPARAM(0),
                );
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

pub(crate) struct Window(pub HWND);

pub(crate) struct DisplayPower {
    power: HPOWERNOTIFY,
    session: Option<HWND>,
}

impl DisplayPower {
    pub fn subscribe(hwnd: HWND) -> Result<Self> {
        // SAFETY: The UI owns this HWND for the entire registration. Display-on wakes
        // the message wait even when the compositor clock stopped for a dark screen.
        unsafe {
            let power = RegisterPowerSettingNotification(
                HANDLE(hwnd.0),
                &GUID_SESSION_DISPLAY_STATUS,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )?;
            let session = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)
                .ok()
                .map(|()| hwnd);
            Ok(Self { power, session })
        }
    }
}

impl Drop for DisplayPower {
    fn drop(&mut self) {
        // SAFETY: This unique registration is released before its recipient HWND.
        unsafe {
            if let Some(hwnd) = self.session {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
            let _ = UnregisterPowerSettingNotification(self.power);
        }
    }
}

impl Window {
    pub fn new(title: PCWSTR, style: WINDOW_EX_STYLE, rect: RECT) -> Result<Self> {
        // SAFETY: The class was registered on this thread. No user pointer or menu is passed.
        let hwnd = unsafe {
            CreateWindowExW(
                BASE | WS_EX_NOREDIRECTIONBITMAP | style,
                CLASS,
                title,
                WS_POPUP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        let window = Self(hwnd);
        if style.contains(WS_EX_LAYERED) {
            // SAFETY: The window has WS_EX_LAYERED and is owned by this thread.
            unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)? };
        }
        Ok(window)
    }

    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub fn show(&self) -> Result<()> {
        // SAFETY: The owned popup is shown without activation; its geometry is unchanged.
        unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        }
    }

    pub fn visible(&self, visible: bool) {
        // SAFETY: The calling thread owns this unactivatable top-level window.
        unsafe {
            let _ = ShowWindow(self.0, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    pub fn position(&self, r: RECT) -> Result<()> {
        // SAFETY: All coordinates are physical screen pixels for this PMv2 thread.
        unsafe {
            SetWindowPos(
                self.0,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_NOREDRAW | SWP_NOCOPYBITS,
            )
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: The creating thread owns this unique top-level HWND.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Display {
    pub rect: RECT,
    pub work: RECT,
    pub scale: f32,
    pub hz: u32,
}

impl Display {
    pub fn primary() -> Result<Self> {
        Self::on(primary_monitor())
    }

    pub fn on(monitor: HMONITOR) -> Result<Self> {
        // SAFETY: Both structures have their documented sizes and live writable storage.
        unsafe {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            GetMonitorInfoW(monitor, &mut info.monitorInfo).ok()?;
            let (mut dpi, mut y_dpi) = (0, 0);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut y_dpi)?;
            let mut mode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            EnumDisplaySettingsW(
                PCWSTR(info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
            .ok()?;
            Ok(Self::from_monitor(
                info.monitorInfo.rcMonitor,
                info.monitorInfo.rcWork,
                dpi,
                mode.dmDisplayFrequency,
            ))
        }
    }

    fn from_monitor(rect: RECT, work: RECT, dpi: u32, hz: u32) -> Self {
        Self {
            rect,
            work,
            scale: dpi as f32 / 96.,
            hz: hz.max(1),
        }
    }

    // 只替换岛的 DIP 换算比例，窗口、工作区和全屏检测仍使用原始物理像素。
    pub(crate) fn for_island(mut self, scale: IslandScale) -> Self {
        if let Some(percent) = scale.percent() {
            self.scale = f32::from(percent) / 100.;
        }
        self
    }

    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub fn extent(self) -> (u32, u32) {
        (
            (self.rect.right - self.rect.left) as u32,
            (self.rect.bottom - self.rect.top) as u32,
        )
    }
    pub fn viewport(self) -> Viewport {
        let dip = |r: RECT| {
            Rect::new(
                (r.left - self.rect.left) as f32 / self.scale,
                (r.top - self.rect.top) as f32 / self.scale,
                (r.right - r.left) as f32 / self.scale,
                (r.bottom - r.top) as f32 / self.scale,
            )
        };
        Viewport {
            monitor: dip(self.rect),
            work: dip(self.work),
        }
    }
    pub fn point(self, p: POINT) -> Point {
        Point::new(
            ((p.x - self.rect.left) as f32 + 0.5) / self.scale,
            ((p.y - self.rect.top) as f32 + 0.5) / self.scale,
        )
    }
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub fn screen(self, p: Point) -> POINT {
        POINT {
            x: self.rect.left + (p.x * self.scale).floor() as i32,
            y: self.rect.top + (p.y * self.scale).floor() as i32,
        }
    }
}

pub(crate) fn primary_monitor() -> HMONITOR {
    // SAFETY: The screen origin is on the primary monitor on this PMv2 thread.
    unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) }
}

pub(crate) fn monitor_attached(monitor: HMONITOR) -> bool {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: USER32 checks the handle and writes only to the sized stack buffer.
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool()
}

pub fn reduced_motion() -> Result<bool> {
    let mut animations = windows::core::BOOL::default();
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL to the provided pointer.
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut animations).cast()),
            Default::default(),
        )?
    };
    Ok(!animations.as_bool())
}
