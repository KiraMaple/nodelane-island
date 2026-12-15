use super::*;
use std::sync::{Mutex, MutexGuard, PoisonError};
use windows::Win32::{
    Devices::HumanInterfaceDevice::{HID_USAGE_GENERIC_MOUSE, HID_USAGE_PAGE_GENERIC},
    UI::Input::{GetRegisteredRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK},
};

pub(super) fn raw_mouse() -> MutexGuard<'static, ()> {
    // There is no shared data to poison. Each fixture drops its USER32 registration
    // before releasing this process-wide exclusion, including during unwinding.
    static RAW_MOUSE: Mutex<()> = Mutex::new(());
    RAW_MOUSE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn registered_mouse() -> Option<RAWINPUTDEVICE> {
    let size = size_of::<RAWINPUTDEVICE>() as u32;
    let mut count = 0;
    // SAFETY: The size query precedes the write into exactly that many descriptors.
    unsafe {
        assert_eq!(GetRegisteredRawInputDevices(None, &mut count, size), 0);
        if count == 0 {
            return None;
        }
        let mut devices = vec![RAWINPUTDEVICE::default(); count as usize];
        let n = GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, size);
        assert_ne!(n, u32::MAX);
        devices.into_iter().take(n as usize).find(|d| {
            d.usUsagePage == HID_USAGE_PAGE_GENERIC && d.usUsage == HID_USAGE_GENERIC_MOUSE
        })
    }
}

#[test]
fn mailbox_switches_the_background_mouse_registration_and_drops_it_on_exit() -> Result<(), Error> {
    let _device = raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let (tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    assert_eq!(app.tracker.policy(), MonitorPolicy::Primary);
    assert!(registered_mouse().is_none());
    for policy in [
        MonitorPolicy::Cursor,
        MonitorPolicy::Cursor,
        MonitorPolicy::Foreground,
        MonitorPolicy::Primary,
        MonitorPolicy::Cursor,
    ] {
        tx.send(Input::MonitorPolicy(policy))?;
        assert!(app.messages(&rx, start, &mut |_| {})?);
        assert_eq!(app.tracker.policy(), policy);
        let registration = registered_mouse().map(|d| (d.hwndTarget, d.dwFlags));
        assert_eq!(
            registration,
            (policy == MonitorPolicy::Cursor).then_some((app.render_window.0, RIDEV_INPUTSINK))
        );
    }
    drop(app);
    assert!(registered_mouse().is_none());
    Ok(())
}

#[test]
fn island_scale_keeps_dock_pixels_and_input_aligned_from_the_first_frame() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let system = app.display;
    let (tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    for (percent, width) in [(75, 72), (250, 240), (125, 120)] {
        tx.send(Input::Scale(IslandScale::fixed(percent).unwrap()))?;
        assert!(app.messages(&rx, start, &mut |_| {})?);
        app.advance(0., now)?;
        app.draw(false, now)?;
        let d = app.display;
        assert_eq!((d.work, d.rect), (system.work, system.rect));
        let center = d.screen(app.stage.frame().blobs[0].contour.center);
        assert!((center.x - (d.work.left + d.work.right) / 2).abs() <= 1);
        let image = app.renderer.as_ref().unwrap().capture(d.extent())?;
        let row = (center.y - d.rect.top - image.top) as usize;
        let stride = image.width as usize * 4;
        let pixels = image.bgra.chunks_exact(stride).nth(row).unwrap();
        // Idle 宽 96 DIP。分别从 GPU 的不透明像素与输入窗的实际区域测量物理宽度。
        let (pixels, _) = pixels.as_chunks::<4>();
        let opaque = pixels.iter().filter(|p| p[3] == 255).count();
        assert_eq!(opaque, width);
        let region = OwnedRegion::from_window(app.input_window.0);
        let hits = (d.work.left..d.work.right)
            .filter(|&x| region.contains(POINT { x, ..center }, d))
            .count();
        // 工作区为奇数宽时，两个端点都可能正好落在像素中心。
        assert!(hits.abs_diff(width) <= 1);
        assert!(!app.needs_clock());
    }
    // 手动期间收到新的系统 DPI，不重复绘制；恢复跟随时立即采用最新值。
    let mut updated = system;
    updated.scale = 1.75;
    app.apply_display(app.target, updated, now)?;
    assert_eq!(app.display.scale, 1.25);
    assert!(!app.needs_clock());
    app.set_scale(IslandScale::default(), now)?;
    assert!(app.display == updated);
    Ok(())
}

fn expand(app: &mut App, now: &mut Duration) {
    app.stage.handle(activity("monitor", 1), *now);
    settle(&mut app.stage, now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), *now);
    app.stage.handle(Input::Up(anchor), *now);
    settle(&mut app.stage, now);
    assert!(app.user_expanded());
}

#[test]
fn cursor_resamples_on_the_last_collapse_frame_without_another_motion() -> Result<(), Error> {
    let _device = raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    expand(&mut app, &mut now);
    let target = app.target;
    // Opaque identity for the former screen. Only the real sampled candidate is queried.
    let former = HMONITOR(std::ptr::without_provenance_mut(1));
    assert_ne!(former, target);
    app.target = former;
    app.captured = Some(Gesture::Left);
    CURSOR.set(Some(None));
    app.tracker
        .set_policy(MonitorPolicy::Cursor, app.render_window.0)?;
    app.follow_monitor(now)?;
    app.release_capture()?;
    app.follow_monitor(now)?;
    assert_eq!(app.target, former);
    app.stage.handle(Input::OutsideDown, now);
    assert!(app.stage.arbiter().decision().expanded.is_none());
    let expanded = |app: &App| {
        app.stage
            .frame()
            .blobs
            .iter()
            .any(|b| matches!(b.id, BlobId::Expanded(_)))
    };
    assert!(expanded(&app));
    CURSOR.set(Some(Some(POINT::default())));
    let dt = Duration::from_millis(7);
    for _ in 0..500 {
        now += dt;
        app.advance(dt.as_secs_f32(), now)?;
        if !expanded(&app) {
            break;
        }
        assert_eq!(app.target, former, "moved during the collapse spring");
    }
    assert!(!expanded(&app));
    assert_eq!(app.target, target);
    CURSOR.set(None);
    Ok(())
}

#[test]
fn monitor_move_inside_advance_consumes_new_geometry_before_the_next_idle_wake() -> Result<(), Error>
{
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    let target = app.target;
    app.target = HMONITOR(std::ptr::without_provenance_mut(1));
    assert_ne!(app.target, target);
    app.tracker.request();
    assert!(app.advance(0., now)?);
    assert_eq!(app.target, target);
    app.draw(false, now)?;
    assert!(app.stage.is_settled());
    let changed = app.advance(0., now + Duration::from_secs(1))?;
    assert!(
        !app.needs_draw(changed),
        "an unrelated wake redrew the transferred frame"
    );
    Ok(())
}

#[test]
fn reading_under_every_monitor_policy_uses_only_the_one_shot_collapse_deadline() -> Result<(), Error>
{
    let _device = raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    expand(&mut app, &mut now);
    assert!(!app.tracking_leave);
    let rect = app
        .stage
        .frame()
        .blobs
        .iter()
        .find(|b| matches!(b.id, BlobId::Expanded(_)))
        .unwrap()
        .contour
        .rect();
    let point = |offset| {
        app.display
            .screen(Point::new(rect.midpoint().x, rect.bottom() + offset))
    };
    let (margin, outside) = (point(6.), point(40.));
    assert!(app.input_deadline().is_none());
    CURSOR.set(Some(Some(margin)));
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    app.tracker
        .set_policy(MonitorPolicy::Cursor, app.render_window.0)?;
    CURSOR.set(Some(Some(margin)));
    app.sync_cursor(now)?;
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    assert_eq!(app.input_deadline(), None);
    CURSOR.set(Some(Some(outside)));
    app.sync_cursor(now)?;
    assert_eq!(app.input_deadline(), Some(now + Duration::from_millis(450)));
    now += Duration::from_millis(100);
    CURSOR.set(Some(Some(margin)));
    app.sync_cursor(now)?;
    assert_eq!(app.input_deadline(), None);
    app.tracker
        .set_policy(MonitorPolicy::Foreground, app.render_window.0)?;
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    assert!(app.input_deadline().is_none());
    CURSOR.set(None);
    Ok(())
}

#[test]
fn unplug_falls_back_during_capture_updates_both_windows_pointer_and_fullscreen()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    let primary = app.display;
    app.stage.handle(activity("drag", 1), now);
    settle(&mut app.stage, &mut now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), now);
    app.stage
        .handle(Input::Move(Point::new(anchor.x, anchor.y + 120.)), now);
    assert!(app.stage.capturing());
    // SAFETY: This fixture only captures its own HWND and the transition releases it.
    unsafe {
        SetCapture(app.input_window.0);
    }
    app.captured = Some(Gesture::Left);
    CURSOR.set(Some(None));
    app.fullscreen = Some(fullscreen::FullscreenMonitor::start()?);
    app.target = HMONITOR((-2isize) as *mut _);
    for rect in [&mut app.display.rect, &mut app.display.work] {
        rect.left -= 920;
        rect.right -= 920;
    }
    app.render_window.position(app.display.rect)?;
    app.input_window.position(app.display.work)?;
    app.environment(
        &MSG {
            wParam: WPARAM(WM_DISPLAYCHANGE as usize),
            ..Default::default()
        },
        now,
    )?;
    assert_eq!(app.target, primary_monitor());
    assert!(app.display == primary);
    assert!(!app.stage.capturing() && app.captured.is_none());
    assert_eq!(app.cursor_checked, now);
    assert_eq!(
        app.fullscreen.as_ref().unwrap().sampled_bounds,
        Some(primary.rect)
    );
    // SAFETY: Query capture, region and screen bounds on the fixture's own UI thread.
    unsafe {
        assert_ne!(GetCapture(), app.input_window.0);
        for (window, expected) in [
            (&app.render_window, primary.rect),
            (&app.input_window, primary.work),
        ] {
            let mut actual = RECT::default();
            GetWindowRect(window.0, &mut actual)?;
            assert_eq!(actual, expected);
        }
    }
    let _region = OwnedRegion::from_window(app.input_window.0);
    CURSOR.set(None);
    Ok(())
}

#[test]
fn hidden_monitor_move_and_unplug_keep_both_hwnds_asleep() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert_eq!(visible_windows(&app), (true, true));
    app.stage.handle(Input::Hidden(true), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let presents = app.renderer.as_ref().unwrap().presents;
    let frames = app.stats.frame;
    assert!(presents > 0);
    let assert_hidden = |app: &App| {
        assert!(!app.windows_visible);
        assert_eq!(visible_windows(app), (false, false));
        assert!(app.stage.frame().blobs.is_empty());
        assert_eq!(app.renderer.as_ref().unwrap().presents, presents);
        assert_eq!(app.stats.frame, frames);
    };
    assert_hidden(&app);

    let primary = app.display;
    let (tx, _rx) = mailbox::channel(&app.monitor_point)?;
    let check_monitor = |work: RECT| {
        let (x, y) = tx.monitor_point();
        assert!((work.left..work.right).contains(&x));
        assert!((work.top..work.bottom).contains(&y));
    };
    check_monitor(primary.work);
    let mut secondary = primary;
    let width = primary.rect.right - primary.rect.left;
    for rect in [&mut secondary.rect, &mut secondary.work] {
        rect.left -= width;
        rect.right -= width;
    }
    // Use an unattached monitor identity with real HWNDs, including on single-screen hosts.
    let unplugged = HMONITOR(std::ptr::without_provenance_mut(1));
    assert!(!monitor_attached(unplugged));
    app.apply_display(unplugged, secondary, now)?;
    assert_eq!(app.target, unplugged);
    check_monitor(secondary.work);
    assert_hidden(&app);
    app.advance(0., now)?;
    app.draw(false, now)?;
    assert_hidden(&app);

    app.environment(
        &MSG {
            wParam: WPARAM(WM_DISPLAYCHANGE as usize),
            ..Default::default()
        },
        now,
    )?;
    assert_eq!(app.target, primary_monitor());
    assert!(app.display == primary);
    check_monitor(primary.work);
    assert_hidden(&app);
    app.advance(0., now)?;
    app.draw(false, now)?;
    assert_hidden(&app);
    Ok(())
}

#[test]
fn visible_monitor_move_retires_old_composition_before_presenting_the_new_frame()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert!(app.windows_visible);
    let display = app.display;
    let has_ink = |app: &App| -> Result<bool, Error> {
        let pixels = app.renderer.as_ref().unwrap().capture(display.extent())?;
        Ok(pixels
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0))
    };
    assert!(has_ink(&app)?);
    let presents = app.renderer.as_ref().unwrap().presents;
    app.target = HMONITOR(std::ptr::without_provenance_mut(1));
    assert_ne!(app.target, primary_monitor());
    app.apply_display(primary_monitor(), display, now)?;
    assert!(!has_ink(&app)?);
    assert_eq!(app.renderer.as_ref().unwrap().presents, presents);
    app.advance(0., now)?;
    app.draw(false, now)?;
    assert!(has_ink(&app)?);
    assert_eq!(app.renderer.as_ref().unwrap().presents, presents + 1);
    Ok(())
}
