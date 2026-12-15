use super::*;
use island_core::activity::ActivityId;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};

pub(super) struct Transient {
    id: Option<ActivityId>,
    origin: POINT,
    pub(super) window: App,
}

impl App {
    pub(super) fn surfaces(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.transient.as_ref().map(|t| &t.window))
    }

    fn open_transient(&mut self, id: ActivityId) -> Result<Box<Transient>, Error> {
        let origin = cursor_position().ok_or(Error::Check("cursor unavailable"))?;
        // SAFETY: The anchor is a physical point sampled on this PMv2 thread.
        let target = unsafe { MonitorFromPoint(origin, MONITOR_DEFAULTTONULL) };
        let mut window = Self::on_monitor(self.testing(), target, self.scale)?;
        if let Some(renderer) = &self.renderer {
            match renderer.sibling(
                window.render_window.0,
                window.display.scale,
                window.layouts.clone(),
            ) {
                Ok(renderer) => window.renderer = Some(renderer),
                Err(e) if device_loss(&e) => self.discard_renderer(),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Box::new(Transient {
            id: Some(id),
            origin,
            window,
        }))
    }

    fn discard_transient(&mut self, now: Duration) {
        if self.stage.transient().is_some() {
            self.stage.dismiss_transient(now);
            self.hook = None;
        }
        self.transient = None;
    }

    pub(super) fn transient_failed(&mut self, error: Error, now: Duration) {
        tracing::warn!(%error, "transient window unavailable");
        self.discard_transient(now);
    }

    pub(super) fn check_transient_fullscreen(&mut self, now: Duration) {
        if self.fullscreen.is_some()
            && self.stage.fullscreen_hide_enabled()
            && let Some(t) = &self.transient
            && fullscreen::observe(keyboard::foreground_window(), t.window.display.rect)
        {
            self.discard_transient(now);
        }
    }

    pub(super) fn sync_transient(&mut self, now: Duration) {
        if let Some(id) = self.stage.transient()
            && self.transient.as_ref().and_then(|t| t.id.as_ref()) != Some(id)
        {
            // A late hook message for the previous selection must not dismiss its replacement.
            self.hook = None;
            self.transient = match self.open_transient(id.clone()) {
                Ok(t) => Some(t),
                Err(error) => return self.transient_failed(error, now),
            };
            self.check_transient_fullscreen(now);
        }
        let Some(t) = &mut self.transient else { return };
        let w = &mut t.window;
        // 命中取像素中心，定位取整像素。半像素锚点会让展开弹簧的浮点误差变成整窗 1 px 跳动。
        let d = w.display;
        let origin = Point::new(
            (t.origin.x - d.rect.left) as f32 / d.scale,
            (t.origin.y - d.rect.top) as f32 / d.scale,
        );
        if t.id.is_none() || !self.stage.sync_transient(&mut w.stage, origin, now) {
            // Retain only the rendered exit spring. Clicks must pass through immediately.
            if t.id.take().is_some() {
                self.hook = None;
                w.input_window.visible(false);
            }
            if !w.windows_visible || w.stage.frame().blobs.is_empty() {
                self.transient = None;
                return;
            }
        }
        if w.captured.is_some()
            && let Err(error) = w.sync_hook(now)
        {
            self.transient_failed(error, now);
        }
    }

    pub(super) fn transient_message(&mut self, msg: &MSG, now: Duration) {
        let Some(t) = &mut self.transient else { return };
        let w = &mut t.window;
        let result = if msg.message == ENVIRONMENT
            && (msg.hwnd == w.render_window.0 || msg.hwnd == self.render_window.0)
        {
            let reason = msg.wParam.0 as u32;
            // SAFETY: Recheck the frozen point even when Windows retired its HMONITOR.
            let target = unsafe { MonitorFromPoint(t.origin, MONITOR_DEFAULTTONULL) };
            if reason == WM_WTSSESSION_CHANGE || target != w.target {
                return self.discard_transient(now);
            }
            Display::on(target)
                .map_err(Error::from)
                .and_then(|display| w.apply_display(target, display, now))
                .and_then(|()| w.restore_positions(reason))
        } else if msg.hwnd == w.input_window.0 && t.id.is_some() {
            w.pointer_message(msg, now)
        } else {
            return;
        };
        if let Err(error) = result {
            self.transient_failed(error, now);
        } else {
            self.sync_transient(now);
        }
    }
}
