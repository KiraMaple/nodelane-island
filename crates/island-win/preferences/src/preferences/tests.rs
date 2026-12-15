//! 在独占桌面驱动真实 GPUI 窗口，不读取本机配置、凭据或插件。
mod data;

use super::{Backend, Error, Panel, Preferences, Target, ui::*};
use gpui::{
    Context, Div, Entity, EntityInputHandler, KeyUpEvent, Keystroke, MouseButton, MouseDownEvent,
    MouseUpEvent, PlatformInput, Window, div, point, prelude::*, px,
};
use gpui_component::{Disableable, WindowExt, button::ButtonVariants, input::InputState};
use island_core::prefs::window::{Command, Snapshot};
use island_core::prefs::{
    ActionId, PrefsActionEvent, SettingValue, store::Action, window::ChannelEdit,
};
use std::{
    os::windows::io::BorrowedHandle,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::GENERIC_ALL,
        System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
        UI::Input::Ime::ImmDisableIME,
    },
    core::{HSTRING, Owned},
};

pub(super) struct Desktop {
    initial: HDESK,
    _desktop: Owned<HDESK>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: 窗口与 COM 已释放，恢复原桌面后才能关闭测试桌面。
        unsafe {
            let _ = SetThreadDesktop(self.initial);
        }
    }
}

pub(super) fn private_desktop() -> Result<Desktop, Error> {
    // SAFETY: 只切换测试线程，独占桌面没有系统输入法服务。
    unsafe {
        let tid = GetCurrentThreadId();
        let name = HSTRING::from(format!("Island-UI-{}-{tid}", std::process::id()));
        let initial = GetThreadDesktop(tid)?;
        let desktop = Owned::new(CreateDesktopW(
            &name,
            None,
            None,
            Default::default(),
            GENERIC_ALL.0,
            None,
        )?);
        SetThreadDesktop(*desktop)?;
        let _ = ImmDisableIME(tid);
        Ok(Desktop {
            initial,
            _desktop: desktop,
        })
    }
}

pub(super) type Observer = Box<dyn FnOnce(&mut Panel, &mut Window, &mut Context<Panel>) + Send>;

pub(super) fn drive<T: Send + 'static>(
    prefs: &Preferences,
    action: impl FnOnce(&mut Panel, &mut Window, &mut Context<Panel>) -> T + Send + 'static,
) -> T {
    let (send, recv) = mpsc::channel();
    let mut lifecycle = prefs.state.lock().unwrap();
    lifecycle.observer = Some(Box::new(move |p, w, cx| {
        let _ = send.send(action(p, w, cx));
    }));
    lifecycle.signals.as_ref().unwrap().notify();
    drop(lifecycle);
    recv.recv_timeout(Duration::from_secs(10))
        .expect("GPUI 无响应")
}

fn keypress(prefs: &Preferences, key: &'static str) {
    drive(prefs, move |_, w, cx| {
        w.defer(cx, move |w, cx| {
            let keystroke = Keystroke::parse(key).unwrap();
            w.dispatch_keystroke(keystroke.clone(), cx);
            w.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        });
    });
    settle(prefs);
}

fn type_input(prefs: &Preferences, text: &'static str) {
    let typed = drive(prefs, move |_, w, cx| {
        let input = w.focused_input(cx)?.as_input()?.clone();
        input.update(cx, |s, cx| s.replace_text_in_range(None, text, w, cx));
        Some(())
    });
    assert!(typed.is_some(), "当前焦点不是输入框");
    settle(prefs);
}

pub(super) fn action(prefs: &Preferences, name: &'static str) {
    receipt(prefs, move |p, cx| {
        p.post(
            Command::Action {
                session: p.snapshot.session.as_ref().unwrap().id,
                event: PrefsActionEvent {
                    id: ActionId::Named(name.into()),
                    payload: None,
                },
            },
            cx,
        )
    });
}

fn receipt(
    prefs: &Preferences,
    serial: impl FnOnce(&mut Panel, &mut Context<Panel>) -> Option<u64> + Send + 'static,
) {
    let receipt = drive(prefs, move |p, _, cx| {
        let serial = serial(p, cx)?;
        // 连续两帧可能都早于后台回执。先等对应快照，再按新布局点击或截图。
        let (tx, rx) = mpsc::channel();
        let mut done = Some(tx);
        cx.observe_self(move |p, _| {
            if p.received >= serial
                && let Some(tx) = done.take()
            {
                let _ = tx.send(());
            }
        })
        .detach();
        Some(rx)
    });
    if let Some(rx) = receipt {
        rx.recv_timeout(Duration::from_secs(5)).expect("动作未回执");
    }
    settle(prefs);
}

fn store_receipt(prefs: &Preferences) {
    receipt(prefs, |p, _| {
        p.store_request.as_ref().map(|(serial, _)| *serial)
    });
}

fn down(x: f32, y: f32) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent {
        position: point(px(x), px(y)),
        button: MouseButton::Left,
        click_count: 1,
        ..Default::default()
    })
}

fn up(x: f32, y: f32) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        position: point(px(x), px(y)),
        button: MouseButton::Left,
        click_count: 1,
        ..Default::default()
    })
}

fn mouse<const N: usize>(prefs: &Preferences, events: [PlatformInput; N]) {
    drive(prefs, move |_, w, cx| {
        w.defer(cx, move |w, cx| {
            for event in events {
                w.dispatch_event(event, cx);
            }
        })
    });
    settle(prefs);
}

pub(super) fn click(prefs: &Preferences, x: f32, y: f32) {
    mouse(prefs, [down(x, y), up(x, y)]);
}

pub(super) fn settle(prefs: &Preferences) {
    let (tx, rx) = mpsc::channel();
    drive(prefs, move |_, w, _| {
        w.on_next_frame(move |w, _| w.on_next_frame(move |_, _| tx.send(()).unwrap()));
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
}

fn shot(prefs: &Preferences, name: &str) {
    settle(prefs);
    let image = drive(prefs, |_, w, _| w.render_to_image().unwrap());
    assert!(image.pixels().any(|p| p != image.get_pixel(0, 0)));
    if let Some(dir) = std::env::var_os("ISLAND_PREFS_SHOTS").map(PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        image.save(dir.join(format!("{name}.png"))).unwrap();
    }
}

fn idle(prefs: &Preferences) {
    use gpui::profiler::journal::ForegroundJournalEntry;
    // 等输入和弹簧收敛，采样期间不驱动窗口；VSync 请求与实际绘制单独计数。
    thread::sleep(Duration::from_millis(800));
    let draws = |_: &mut Panel, w: &mut Window, _: &mut Context<Panel>| {
        w.frame_duration_snapshot().draw_duration_histogram.len()
    };
    let mut journal = drive(prefs, |_, _, cx| cx.foreground_journal().collector());
    let start = drive(prefs, draws);
    let cpu = island_win::process_cpu().unwrap();
    thread::sleep(Duration::from_secs(1));
    let used = island_win::process_cpu().unwrap() - cpu;
    let delta = drive(prefs, draws) - start;
    let events = journal.collect_unseen();
    let signals = events
        .entries
        .iter()
        .filter(|e| matches!(e, ForegroundJournalEntry::PlatformSignal(_)))
        .count();
    println!("静止 1 s：平台请求 {signals}，新增绘制 {delta}，进程 CPU {used:?}");
    assert_eq!(events.lost, 0);
    assert_eq!(delta, 0);
}

struct Fixture(Snapshot, mpsc::Sender<Command>, Arc<Mutex<()>>);

impl Backend for Fixture {
    fn snapshot(&mut self) -> Snapshot {
        self.0.clone()
    }
    fn command(&mut self, command: Command) -> Result<(), String> {
        data::apply(&mut self.0, &command);
        self.1.send(command).unwrap();
        // 测试可暂缓服务回执，稳定复现队列满和打开浮层途中收到失败。
        drop(self.2.lock().unwrap());
        Ok(())
    }
    fn handles(&self) -> Vec<BorrowedHandle<'_>> {
        vec![]
    }
}

pub(super) fn window(target: Target) -> (Preferences, mpsc::Receiver<Command>) {
    gated_window(target, Arc::default())
}

fn gated_window(target: Target, gate: Arc<Mutex<()>>) -> (Preferences, mpsc::Receiver<Command>) {
    let (tx, rx) = mpsc::channel();
    let welcome = target == Target::Welcome;
    let prefs = Preferences::new(move || {
        let snapshot = if welcome {
            Snapshot::default()
        } else {
            data::catalog()
        };
        Box::new(Fixture(snapshot, tx.clone(), gate.clone()))
    });
    prefs.open(target).unwrap();
    drive(&prefs, |p, w, cx| {
        w.resize(gpui::size(px(1100.), px(740.)));
        p.colors = Colors::new(false, None);
        p.colors.apply(cx);
        cx.notify();
    });
    settle(&prefs);
    (prefs, rx)
}

#[test]
#[ignore = "真实 GPUI 窗口关闭、资源释放与重开"]
fn reopen() {
    let (prefs, rx) = window(Target::Home);
    for i in 0..6 {
        if i != 0 {
            prefs.open(Target::Home).unwrap();
            settle(&prefs);
        }
        let worker = prefs.state.lock().unwrap().worker.take().unwrap();
        drive(&prefs, |p, w, cx| {
            assert!(p.should_close(w, cx));
            w.remove_window();
        });
        worker.join().unwrap();
        assert!(prefs.state.lock().unwrap().signals.is_none());
    }
    assert!(rx.try_recv().is_err());
}

#[test]
#[ignore = "私有桌面实测页面、键盘与后台操作"]
fn pages() {
    let (prefs, rx) = window(Target::Home);
    shot(&prefs, "overview");
    drive(&prefs, |_, w, _| w.resize(gpui::size(px(680.), px(480.))));
    shot(&prefs, "overview-compact");
    drive(&prefs, |p, w, cx| {
        p.scroll.set_offset(Default::default());
        w.resize(gpui::size(px(1100.), px(740.)));
        cx.notify();
    });
    settle(&prefs);
    click(&prefs, 973., 182.);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Priorities(_))
    ));
    click(&prefs, 86., 80.);
    thread::sleep(Duration::from_millis(450));
    shot(&prefs, "channels");
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Command::VisibleChannels(ids)) if !ids.is_empty() && ids.len() < 10)
    );
    drive(&prefs, |p, _, cx| {
        p.scroll.set_offset(point(px(0.), px(-10000.)));
        cx.notify();
    });
    settle(&prefs);
    assert!(rx.try_iter().any(|c| matches!(c, Command::VisibleChannels(ids) if ids.iter().any(|id| &*id.plugin=="calendar"))));
    let channel = island_core::activity::ChannelId::new("timer", "end");
    prefs.open(Target::Channel(channel.clone())).unwrap();
    settle(&prefs);
    assert_eq!(
        drive(&prefs, |p, _, _| p.channel_target.clone()),
        Some(channel.clone())
    );
    idle(&prefs);
    shot(&prefs, "channel-target");
    click(&prefs, 604., 433.);
    keypress(&prefs, "up");
    keypress(&prefs, "enter");
    let mut changed = false;
    for command in rx.try_iter() {
        assert!(!matches!(command, Command::TestAlert(_)));
        changed |= matches!(command, Command::Channel(id, ChannelEdit::Level(_)) if id == channel);
    }
    assert!(changed);
    click(&prefs, 589., 473.);
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Command::TestAlert(id)) if id == channel)
    );
    keypress(&prefs, "escape");
    assert!(drive(&prefs, |p, _, _| p.channel_target.is_none()));
    prefs.shutdown().unwrap();
    assert!(!rx.try_iter().any(|c| matches!(c, Command::TestAlert(_))));
}

#[test]
#[ignore = "私有桌面检查插件列表、详情和侧栏"]
fn plugins() {
    let gate = Arc::<Mutex<()>>::default();
    let (prefs, rx) = gated_window(Target::Home, gate.clone());
    click(&prefs, 86., 124.);
    shot(&prefs, "installed");
    click(&prefs, 650., 193.);
    thread::sleep(Duration::from_millis(350));
    shot(&prefs, "plugin-settings");
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Command::Select(Some(id))) if &*id == "clock")
    );
    click(&prefs, 952., 610.);
    keypress(&prefs, "up");
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Setting {
            value: Some(SettingValue::Integer(30)),
            ..
        })
    ));
    click(&prefs, 243., 55.);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Select(None))
    ));
    assert!(
        drive(&prefs, |p, w, cx| w
            .focused(cx)
            .is_some_and(|f| f.is_rendered(w) && f != p.focus)),
        "返回后应聚焦原插件卡片"
    );
    prefs.open(Target::Diagnostic("timer".into())).unwrap();
    settle(&prefs);
    thread::sleep(Duration::from_millis(350));
    shot(&prefs, "diagnostics");
    assert!(drive(&prefs, |p, _, _| p
        .detail
        .as_ref()
        .is_some_and(|d| d.diagnostics)));
    rx.try_iter().for_each(drop);
    for _ in 0..2 {
        prefs.open(Target::Settings("timer".into())).unwrap();
        settle(&prefs);
        assert!(drive(&prefs, |p, _, _| p
            .detail
            .as_ref()
            .is_some_and(|d| !d.diagnostics && &*d.id == "timer")));
    }
    prefs.open(Target::Diagnostic("timer".into())).unwrap();
    settle(&prefs);
    let commands: Vec<_> = rx
        .try_iter()
        .filter(|c| matches!(c, Command::Select(_) | Command::Inspect(_)))
        .collect();
    assert!(
        matches!(&commands[..], [Command::Select(Some(a)), Command::Inspect(b)] if &**a == "timer" && a == b)
    );
    keypress(&prefs, "escape");
    click(&prefs, 400., 102.);
    shot(&prefs, "discover");
    assert!(
        rx.try_iter()
            .any(|c| matches!(c, Command::Store(Action::Discover(q)) if q.is_empty()))
    );
    click(&prefs, 320., 188.);
    shot(&prefs, "store-detail");
    assert!(drive(&prefs, |p, _, _| p.market.open()));
    click(&prefs, 1062., 537.);
    assert_eq!(drive(&prefs, |p, _, _| p.market.shot), 1);
    keypress(&prefs, "left");
    assert_eq!(drive(&prefs, |p, _, _| p.market.shot), 0);
    drive(&prefs, |p, w, cx| {
        w.resize(gpui::size(px(680.), px(480.)));
        p.colors = Colors::new(true, None);
        p.colors.apply(cx);
        cx.notify();
    });
    shot(&prefs, "store-compact");
    keypress(&prefs, "escape");
    assert!(!drive(&prefs, |p, _, _| p.market.open()));
    assert!(drive(&prefs, |p, w, cx| w
        .focused(cx)
        .is_some_and(|f| f.is_rendered(w) && f != p.focus)));
    shot(&prefs, "discover-compact");
    drive(&prefs, |p, w, cx| {
        w.resize(gpui::size(px(1100.), px(740.)));
        p.colors = Colors::new(false, None);
        p.colors.apply(cx);
        cx.notify();
    });
    settle(&prefs);
    click(&prefs, 909., 47.);
    shot(&prefs, "sources");
    assert!(drive(&prefs, |p, _, _| p.market.open()));
    click(&prefs, 1035., 188.);
    assert!(drive(&prefs, |_, w, cx| w.has_active_dialog(cx)));
    keypress(&prefs, "escape");
    assert!(drive(&prefs, |p, w, cx| !w.has_active_dialog(cx)
        && p.market.open()));
    click(&prefs, 961., 706.);
    shot(&prefs, "source-form");
    type_input(&prefs, "主站");
    prefs.open(Target::About).unwrap();
    settle(&prefs);
    assert!(drive(&prefs, |p, _, _| p.market.sources.editing()));
    keypress(&prefs, "enter");
    type_input(&prefs, "https://offline.example.org");
    keypress(&prefs, "enter");
    shot(&prefs, "source-offline");
    assert!(drive(&prefs, |p, _, _| p.snapshot.store.error.is_some()));
    click(&prefs, 711., 306.);
    keypress(&prefs, "ctrl-a");
    type_input(&prefs, "https://mirror.example.org");
    keypress(&prefs, "enter");
    assert!(drive(&prefs, |p, _, _| p
        .snapshot
        .store
        .sources
        .iter()
        .any(
            |s| s.name == "主站" && s.url == "https://mirror.example.org"
        )));
    shot(&prefs, "source-saved");
    keypress(&prefs, "escape");
    assert!(!drive(&prefs, |p, _, _| p.market.open()));
    assert!(!rx.try_iter().any(|c| matches!(
        c,
        Command::TestAlert(_) | Command::Store(Action::Install(_) | Action::RemoveSource(_))
    )));
    click(&prefs, 946., 99.);
    // 私有桌面不启动系统输入法，直接走 GPUI 的预编辑与确定接口。
    drive(&prefs, |_, w, cx| {
        let input = w.focused_input(cx).unwrap().as_input().unwrap().clone();
        input.update(cx, |s, cx| {
            s.replace_and_mark_text_in_range(None, "zhuan", None, w, cx);
            cx.emit(gpui_component::input::InputEvent::PressEnter {
                shift: false,
                secondary: false,
            });
        });
    });
    settle(&prefs);
    assert!(
        !rx.try_iter()
            .any(|c| matches!(c, Command::Store(Action::Discover(_))))
    );
    type_input(&prefs, "专注");
    keypress(&prefs, "enter");
    assert!(
        rx.try_iter()
            .any(|c| matches!(c, Command::Store(Action::Discover(q)) if q == "专注"))
    );
    click(&prefs, 510., 100.);
    shot(&prefs, "updates");
    let hold = gate.lock().unwrap();
    click(&prefs, 739., 300.);
    click(&prefs, 850., 47.);
    let opened = drive(&prefs, |p, _, _| p.store_busy() && p.market.open());
    drop(hold);
    assert!(opened);
    shot(&prefs, "source-install-failed");
    assert!(drive(&prefs, |p, _, cx| p.install_error_bar(cx).is_some()));
    keypress(&prefs, "escape");
    shot(&prefs, "update-failed");
    assert!(drive(&prefs, |p, _, _| p
        .install_error
        .as_ref()
        .is_some_and(|(t, _)| t == "clock:1.2.0")
        && p.snapshot.store.updates[1].installed.as_deref()
            == Some("0.1.0")));
    // 另一票据成功后再重试原票据，不能遗漏原错误或误删其他服务的错误。
    click(&prefs, 452., 372.);
    assert!(
        rx.try_iter().any(
            |c| matches!(c, Command::Store(Action::Install(ticket)) if ticket == "timer:1.2.0")
        )
    );
    shot(&prefs, "updated");
    assert!(drive(&prefs, |p, _, _| p.snapshot.store.updates.len() == 1
        && p.snapshot.store.items.iter().all(|i| i.id != "timer")
        && p.install_error.is_none()
        && p.snapshot.store.updates[0].error.is_some()));
    click(&prefs, 452., 300.);
    assert!(drive(&prefs, |p, _, _| p.install_error.is_none()
        && p.snapshot.store.updates.is_empty()));
    prefs.shutdown().unwrap();
}

#[test]
#[ignore = "私有桌面检查发现卡片与商店详情直达插件设置"]
fn discover_open() {
    use island_core::prefs::{SettingSpec, SettingType, SettingsSchema};

    let (tx, rx) = mpsc::channel();
    let prefs = Preferences::new(move || {
        let mut snapshot = data::catalog();
        let music = Arc::make_mut(&mut snapshot.plugins)
            .iter_mut()
            .find(|p| &*p.id == "music")
            .unwrap();
        music.schema = SettingsSchema::new(vec![(
            "show_album_art".into(),
            SettingSpec {
                label: "显示专辑封面".into(),
                default: SettingValue::Bool(true),
                kind: SettingType::Toggle,
                description: None,
                group: None,
            },
        )])
        .unwrap();
        music.settings = music.schema.defaults();
        Box::new(Fixture(snapshot, tx.clone(), Arc::default()))
    });
    prefs.open(Target::Home).unwrap();
    drive(&prefs, |p, w, cx| {
        w.resize(layout::DEFAULT);
        p.colors = Colors::new(false, None);
        p.colors.apply(cx);
        cx.notify();
    });
    settle(&prefs);
    click(&prefs, 86., 124.);
    click(&prefs, 400., 102.);
    shot(&prefs, "discover-after");
    let on_card = |p: &mut Panel, w: &mut Window, _: &mut Context<Panel>| {
        p.detail.is_none()
            && !p.market.open()
            && p.plugin_focus
                .as_ref()
                .is_some_and(|(_, f)| f.is_focused(w) && f.is_rendered(w))
    };
    for drawer in [false, true] {
        if drawer {
            click(&prefs, 885., 188.);
            shot(&prefs, "discover-detail");
            assert!(drive(&prefs, |p, _, _| p.market.open()));
        }
        rx.try_iter().for_each(drop);
        if drawer {
            click(&prefs, 1045., 704.);
        } else {
            click(&prefs, 1025., 301.);
        }
        assert!(drive(&prefs, |p, _, _| !p.market.open()
            && p.detail
                .as_ref()
                .is_some_and(|d| !d.diagnostics && &*d.id == "music")));
        let commands: Vec<_> = rx
            .try_iter()
            .filter(|c| !matches!(c, Command::Store(Action::Visible(_))))
            .collect();
        assert!(
            matches!(commands.as_slice(), [Command::Select(Some(id))] if !drawer && &**id == "music")
                || matches!(commands.as_slice(), [Command::Store(Action::CloseDetail), Command::Select(Some(id))] if drawer && &**id == "music")
        );
        if drawer {
            shot(&prefs, "discover-settings");
            click(&prefs, 1032., 180.);
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Ok(Command::Setting { plugin, key, value: Some(SettingValue::Bool(false)) })
                    if &*plugin == "music" && key == "show_album_art"
            ));
        }
        keypress(&prefs, "escape");
        assert!(drive(&prefs, on_card));
    }
    drive(&prefs, |p, w, cx| {
        w.resize(layout::MIN);
        p.scroll.set_offset(point(px(0.), px(-10000.)));
        cx.notify();
    });
    shot(&prefs, "discover-open-compact");
    let offset = drive(&prefs, |p, _, _| p.scroll.offset());
    click(&prefs, 314., 430.);
    assert!(drive(&prefs, |p, _, _| p
        .detail
        .as_ref()
        .is_some_and(|d| &*d.id == "calendar")));
    keypress(&prefs, "escape");
    assert_eq!(drive(&prefs, |p, _, _| p.scroll.offset()), offset);
    drive(&prefs, |_, w, _| w.resize(layout::DEFAULT));
    settle(&prefs);
    click(&prefs, 783., 102.);
    keypress(&prefs, "down");
    keypress(&prefs, "enter");
    store_receipt(&prefs);
    click(&prefs, 942., 102.);
    type_input(&prefs, "正在播放");
    keypress(&prefs, "enter");
    store_receipt(&prefs);
    click(&prefs, 450., 300.);
    assert!(drive(&prefs, |p, _, _| p
        .detail
        .as_ref()
        .is_some_and(|d| &*d.id == "music")));
    click(&prefs, 243., 55.);
    shot(&prefs, "discover-return");
    assert!(drive(&prefs, |p, _, _| p.detail.is_none()
        && p.market.query.as_deref() == Some("正在播放")
        && p.snapshot.store.filter.is_some()));
    prefs.shutdown().unwrap();

    // 本地能按 ID 命中，慢源只返回名称匹配项。两种回执顺序都不能让焦点留在消失的按钮上。
    for back_first in [false, true] {
        let gate = Arc::<Mutex<()>>::default();
        let (prefs, _rx) = gated_window(Target::Home, gate.clone());
        click(&prefs, 86., 124.);
        click(&prefs, 400., 102.);
        store_receipt(&prefs);
        receipt(&prefs, |p, cx| {
            p.post(Command::Enable("music".into(), false), cx)
        });
        click(&prefs, 942., 102.);
        type_input(&prefs, "music");
        let hold = gate.lock().unwrap();
        keypress(&prefs, "enter");
        click(&prefs, 450., 300.);
        let opened = drive(&prefs, |p, _, _| {
            p.store_busy() && p.detail.as_ref().is_some_and(|d| &*d.id == "music")
        });
        if back_first {
            keypress(&prefs, "escape");
        }
        let restored = !back_first || drive(&prefs, on_card);
        drop(hold);
        assert!(opened && restored);
        store_receipt(&prefs);
        if !back_first {
            keypress(&prefs, "escape");
        }
        assert!(drive(&prefs, |p, w, _| p.detail.is_none()
            && p.snapshot.store.items.is_empty()
            && p.focus.is_focused(w)));
        keypress(&prefs, "tab");
        assert!(drive(&prefs, |p, w, cx| w
            .focused(cx)
            .is_some_and(|f| f.is_rendered(w) && f != p.focus)));
        prefs.shutdown().unwrap();
    }
}

fn checked_tickets(prefs: &Preferences) -> Vec<String> {
    drive(prefs, |p, _, _| p.market.welcome.clone()).expect("仍应处于首次选择")
}

#[test]
#[ignore = "私有桌面检查离线跳过、搜索移除和票据失效"]
fn welcome_skip() {
    let (prefs, rx) = window(Target::Welcome);
    store_receipt(&prefs);
    click(&prefs, 910., 708.);
    prefs.open(Target::Home).unwrap();
    settle(&prefs);
    assert!(drive(&prefs, |p, _, _| p.market.welcome.is_none()));
    prefs.open(Target::Welcome).unwrap();
    settle(&prefs);
    store_receipt(&prefs);
    click(&prefs, 450., 300.);
    click(&prefs, 740., 300.);
    click(&prefs, 946., 99.);
    drive(&prefs, |_, w, cx| {
        let input = w.focused_input(cx).unwrap().as_input().unwrap().clone();
        input.update(cx, |s, cx| {
            s.replace_and_mark_text_in_range(None, "zhuan", None, w, cx);
        });
    });
    settle(&prefs);
    assert_eq!(checked_tickets(&prefs), ["timer:1.2.0", "clock:1.2.0"]);
    click(&prefs, 1010., 708.);
    type_input(&prefs, "专注");
    assert_eq!(checked_tickets(&prefs), ["clock:1.2.0"]);
    // 同一个插件的发行票据已换，新版本不能自动续选。
    drive(&prefs, |p, _, cx| {
        let store = Arc::make_mut(&mut Arc::make_mut(&mut p.snapshot).store);
        store.items[1].ticket = "clock:1.2.1".into();
        cx.notify();
    });
    settle(&prefs);
    click(&prefs, 1010., 708.);
    assert!(checked_tickets(&prefs).is_empty());
    click(&prefs, 946., 99.);
    type_input(&prefs, "不存在");
    shot(&prefs, "welcome-empty");
    keypress(&prefs, "escape");
    assert!(drive(&prefs, |p, _, _| p.market.welcome.is_none()));
    prefs.shutdown().unwrap();
    assert!(!rx.try_iter().any(|c| matches!(
        c,
        Command::Store(Action::Install(_) | Action::InstallSelected(_))
    )));
}

#[test]
#[ignore = "私有桌面检查首装多选、连击和部分失败重试"]
fn welcome_install() {
    let gate = Arc::<Mutex<()>>::default();
    let hold = gate.lock().unwrap();
    let (prefs, rx) = gated_window(Target::Welcome, gate.clone());
    shot(&prefs, "welcome-loading");
    drop(hold);
    store_receipt(&prefs);
    shot(&prefs, "welcome-offline");
    assert!(matches!(rx.try_recv(), Ok(Command::Store(Action::Discover(q))) if q.is_empty()));
    click(&prefs, 1040., 47.);
    store_receipt(&prefs);
    shot(&prefs, "welcome-unselected");
    click(&prefs, 1010., 708.);
    assert!(checked_tickets(&prefs).is_empty());
    click(&prefs, 450., 300.);
    click(&prefs, 640., 188.);
    shot(&prefs, "welcome-detail");
    assert!(drive(&prefs, |p, _, _| p.market.open()));
    keypress(&prefs, "tab");
    keypress(&prefs, "tab");
    keypress(&prefs, "space");
    keypress(&prefs, "escape");
    shot(&prefs, "welcome-selected");
    assert!(!drive(&prefs, |p, _, _| p.market.open()));
    assert_eq!(checked_tickets(&prefs), ["timer:1.2.0", "clock:1.2.0"]);
    assert!(!rx.try_iter().any(|c| matches!(
        c,
        Command::Store(Action::Install(_) | Action::InstallSelected(_))
            | Command::Inspect(_)
            | Command::Select(_)
    )));
    drive(&prefs, |_, w, _| w.resize(layout::MIN));
    shot(&prefs, "welcome-compact");
    let hold = gate.lock().unwrap();
    click(&prefs, 595., 447.);
    click(&prefs, 595., 447.);
    drive(&prefs, |p, _, cx| {
        let store = Arc::make_mut(&mut Arc::make_mut(&mut p.snapshot).store);
        store.busy = true;
        store.items[0].status = island_core::prefs::store::Status::Busy;
        cx.notify();
    });
    shot(&prefs, "welcome-installing");
    drop(hold);
    store_receipt(&prefs);
    drive(&prefs, |_, w, _| w.resize(layout::DEFAULT));
    shot(&prefs, "welcome-partial");
    // 商店安装回执先于运行时插件清单到达。
    drive(&prefs, |p, _, cx| {
        let snapshot = Arc::make_mut(&mut p.snapshot);
        assert!(!snapshot.scanning);
        snapshot.plugins = Arc::default();
        cx.notify();
    });
    settle(&prefs);
    click(&prefs, 450., 300.);
    assert!(drive(&prefs, |p, _, _| p.error.is_none() && p.detail.is_none()));
    assert_eq!(checked_tickets(&prefs), ["clock:1.2.0"]);
    click(&prefs, 1010., 708.);
    store_receipt(&prefs);
    shot(&prefs, "welcome-complete");
    assert!(drive(&prefs, |p, _, _| p.market.welcome.is_none()
        && p.snapshot.store.managed.len() == 2));
    let mut batches = rx.try_iter().filter_map(|c| match c {
        Command::Store(Action::InstallSelected(t)) => Some(t),
        _ => None,
    });
    assert_eq!(batches.next().unwrap(), ["timer:1.2.0", "clock:1.2.0"]);
    assert_eq!(batches.next().unwrap(), ["clock:1.2.0"]);
    assert!(batches.next().is_none());
    click(&prefs, 717., 700.);
    click(&prefs, 740., 300.);
    idle(&prefs);
    shot(&prefs, "welcome-settings");
    assert!(drive(&prefs, |p, _, _| p
        .snapshot
        .session
        .as_ref()
        .is_some_and(|s| &*s.plugin == "clock")));
    prefs.shutdown().unwrap();
}

#[test]
#[ignore = "私有桌面检查双击插件包、筛选后更新与自动更新设置"]
fn package_updates() {
    let path = PathBuf::from(r"C:\测试 目录\随手记.island");
    let (prefs, rx) = window(Target::Import(path.clone()));
    shot(&prefs, "import");
    assert!(drive(&prefs, |p, _, _| p.market.open()
        && p.snapshot.store.detail.is_some()));
    assert!(
        rx.try_iter()
            .any(|c| matches!(c, Command::Store(Action::Import(p)) if p == path))
    );
    keypress(&prefs, "escape");
    click(&prefs, 510., 100.);
    click(&prefs, 781., 47.);
    assert!(drive(&prefs, |p, _, _| p.snapshot.store.auto_update));
    click(&prefs, 1026., 47.);
    assert!(rx.try_iter().any(
        |c| matches!(c, Command::Store(Action::UpdateAll(t)) if t == ["timer:1.2.0", "clock:1.2.0"])
    ));
    click(&prefs, 946., 99.);
    type_input(&prefs, "专注");
    drive(&prefs, |_, w, _| w.resize(layout::MIN));
    shot(&prefs, "updates-compact");
    click(&prefs, 602., 32.);
    assert!(
        rx.try_iter()
            .any(|c| matches!(c, Command::Store(Action::UpdateAll(t)) if t == ["clock:1.2.0"]))
    );
    prefs.shutdown().unwrap();
}

#[test]
#[ignore = "私有桌面检查放弃确认是否泄露输入"]
fn draft() {
    let (prefs, rx) = window(Target::Settings("clock".into()));
    action(&prefs, "new");
    click(&prefs, 1035., 108.);
    shot(&prefs, "draft");
    click(&prefs, 400., 155.);
    type_input(&prefs, "draft");
    prefs.open(Target::Settings("timer".into())).unwrap();
    settle(&prefs);
    assert!(drive(&prefs, |p, _, _| p.draft().is_some()));
    click(&prefs, 50., 37.);
    assert!(drive(&prefs, |_, w, cx| w.has_active_dialog(cx)));
    keypress(&prefs, "escape");
    assert!(drive(&prefs, |p, _, _| p
        .snapshot
        .session
        .as_ref()
        .unwrap()
        .page
        .as_ref()
        .unwrap()
        .subview
        .is_some()));
    assert!(
        !rx.try_iter()
            .any(|cmd| matches!(cmd, Command::Action { event, .. } if event.payload.is_some()))
    );
    click(&prefs, 50., 37.);
    keypress(&prefs, "tab");
    keypress(&prefs, "enter");
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Command::Action { event, .. }) if event.id == ActionId::Named("cancel".into()))
    );
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Select(None))
    ));
    prefs.open(Target::Settings("clock".into())).unwrap();
    settle(&prefs);
    action(&prefs, "broken");
    click(&prefs, 50., 37.);
    keypress(&prefs, "tab");
    keypress(&prefs, "enter");
    assert!(drive(&prefs, |p, _, _| p.draft().is_some()
        && p.snapshot.session.as_ref().unwrap().error.is_some()));
    action(&prefs, "redraw");
    rx.try_iter().for_each(drop);
    click(&prefs, 50., 37.);
    keypress(&prefs, "tab");
    keypress(&prefs, "enter");
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Select(None))
    ));
    prefs.open(Target::Settings("clock".into())).unwrap();
    settle(&prefs);
    action(&prefs, "new");
    action(&prefs, "lock");
    assert!(drive(&prefs, |p, _, _| p.snapshot.config_error.is_some()));
    shot(&prefs, "draft-locked");
    rx.try_iter().for_each(drop);
    click(&prefs, 50., 37.);
    keypress(&prefs, "tab");
    keypress(&prefs, "enter");
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Select(None))
    ));
    prefs.shutdown().unwrap();
}

#[test]
#[ignore = "私有桌面核对放弃确认期间的草稿重建"]
fn discard_uses_the_current_close_action_only_for_the_confirmed_draft() {
    let (prefs, rx) = window(Target::Settings("clock".into()));
    for change in ["switch-account", "rename"] {
        action(&prefs, "notes");
        click(&prefs, 50., 37.);
        assert!(drive(&prefs, |_, w, cx| w.has_active_dialog(cx)));
        action(&prefs, change);
        rx.try_iter().for_each(drop);
        keypress(&prefs, "tab");
        keypress(&prefs, "enter");
        if change == "switch-account" {
            assert!(drive(&prefs, |p, _, _| p.cancel_sent.is_none()
                && p.draft().unwrap().1.draft_id == 2));
            assert!(rx.try_recv().is_err());
        } else {
            assert!(matches!(rx.recv_timeout(Duration::from_secs(2)),
                Ok(Command::Action { event, .. }) if event.id == ActionId::Inline(2)));
        }
    }
}

#[test]
#[ignore = "私有桌面检查关窗等待中的二次唤起"]
fn activation_during_close_waits_for_the_edit_and_opens_the_target() {
    let (prefs, rx) = window(Target::Settings("clock".into()));
    action(&prefs, "pending");
    assert!(!drive(&prefs, |p, w, cx| p.should_close(w, cx)));
    prefs.open(Target::Settings("timer".into())).unwrap();
    settle(&prefs);
    assert!(drive(&prefs, |p, _, _| p.pending_actions()
        && p.detail.as_ref().is_some_and(|d| &*d.id == "clock")));
    rx.try_iter().for_each(drop);
    action(&prefs, "done");
    assert!(
        rx.try_iter()
            .any(|c| matches!(c, Command::Select(Some(id)) if &*id == "timer"))
    );
    assert!(drive(&prefs, |p, _, _| p
        .detail
        .as_ref()
        .is_some_and(|d| !d.diagnostics && &*d.id == "timer")));
}

#[test]
#[ignore = "私有桌面检查直达等待期间生成的草稿"]
fn settings_request_preserves_a_draft_created_by_the_pending_action() {
    let (prefs, rx) = window(Target::Settings("clock".into()));
    action(&prefs, "pending");
    prefs.open(Target::Settings("timer".into())).unwrap();
    settle(&prefs);
    rx.try_iter().for_each(drop);
    action(&prefs, "notes");
    action(&prefs, "done");
    assert!(drive(&prefs, |p, _, _| p.draft().is_some()
        && p.target.is_none()
        && p.leaving.is_none()));
    assert!(!rx.try_iter().any(|c| matches!(c, Command::Select(_))));
}

#[test]
#[ignore = "私有桌面检查等待时的返回、关窗和外部直达"]
fn slow_plugin() {
    let gate = Arc::<Mutex<()>>::default();
    let (prefs, rx) = gated_window(Target::Settings("clock".into()), gate.clone());
    action(&prefs, "pending");
    action(&prefs, "pending");
    assert_eq!(
        rx.try_iter()
            .filter(|c| matches!(c, Command::Action { .. }))
            .count(),
        1
    );
    prefs
        .open(Target::Channel(island_core::activity::ChannelId::new(
            "timer", "end",
        )))
        .unwrap();
    settle(&prefs);
    shot(&prefs, "waiting");
    assert!(drive(&prefs, |p, _, _| p.leaving.is_some() && p.target.is_some()));
    action(&prefs, "reject");
    assert!(drive(&prefs, |p, _, _| p.detail.is_some()
        && p.leaving.is_none()
        && p.target.is_none()));
    thread::sleep(Duration::from_millis(350));
    shot(&prefs, "action-rejected");
    action(&prefs, "delete");
    shot(&prefs, "undo");
    click(&prefs, 717., 697.);
    assert!(rx.try_iter().any(|c| matches!(c, Command::Undo(7))));
    action(&prefs, "pending");
    assert!(!drive(&prefs, |p, w, cx| p.should_close(w, cx)));
    settle(&prefs);
    keypress(&prefs, "escape");
    assert!(drive(&prefs, |p, _, _| p.leaving.is_none() && p.detail.is_some()));
    click(&prefs, 70., 39.);
    click(&prefs, 1004., 55.);
    assert!(drive(&prefs, |_, w, cx| w.has_active_dialog(cx)));
    keypress(&prefs, "tab");
    keypress(&prefs, "enter");
    assert!(drive(&prefs, |p, _, _| p.detail.is_none()
        && p.page == super::panel::Page::Overview));
    assert!(rx.try_iter().any(|c| matches!(c, Command::Select(None))));
    click(&prefs, 82., 126.);
    click(&prefs, 650., 193.);
    let next = || rx.recv_timeout(Duration::from_secs(2));
    let fill = || {
        rx.try_iter().for_each(drop);
        let hold = gate.lock().unwrap();
        drive(&prefs, |p, _, cx| p.send(Command::Resume, cx));
        assert!(matches!(next(), Ok(Command::Resume)));
        drive(&prefs, |p, _, cx| {
            for _ in 0..64 {
                p.send(Command::Resume, cx);
            }
        });
        hold
    };
    let drain = |hold| {
        drop(hold);
        for _ in 0..64 {
            assert!(matches!(next(), Ok(Command::Resume)));
        }
        settle(&prefs);
    };
    // 队列满时按住滑条关窗，终值须保留到松手并只提交一次。
    let hold = fill();
    mouse(&prefs, [down(844., 608.)]);
    let refused = drive(&prefs, |p, w, cx| !p.should_close(w, cx));
    drain(hold);
    assert!(refused);
    mouse(&prefs, [up(844., 608.)]);
    assert!(
        matches!(next(), Ok(Command::Setting { value: Some(SettingValue::Integer(v)), .. }) if v > 25)
    );
    assert!(rx.try_recv().is_err());
    // 已受理的值即使中间经历队列满和回执，拖回原位松手也不能再写一次。
    let drag = |x| {
        PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position: point(px(x), px(608.)),
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        })
    };
    mouse(&prefs, [down(780., 608.)]);
    assert!(
        matches!(next(), Ok(Command::Setting { value: Some(SettingValue::Integer(v)), .. }) if v < 25)
    );
    let hold = fill();
    mouse(&prefs, [drag(810.), drag(844.)]);
    let refused = drive(&prefs, |p, w, cx| !p.should_close(w, cx));
    mouse(&prefs, [drag(780.)]);
    drain(hold);
    assert!(refused);
    mouse(&prefs, [up(780., 608.)]);
    drive(&prefs, |p, _, cx| p.send(Command::Resume, cx));
    assert!(matches!(next(), Ok(Command::Resume)));
    // 编辑框未失焦时点停用，最后一个输入必须先由插件消费。
    click(&prefs, 1036., 501.);
    shot(&prefs, "plugin-edit");
    click(&prefs, 416., 546.);
    type_input(&prefs, "计划");
    let hold = fill();
    let retained = drive(&prefs, |p, w, cx| {
        p.navigate(super::panel::Page::Overview, w, cx);
        p.detail.is_some() && !p.should_close(w, cx) && p.leaving.is_none()
    });
    drain(hold);
    assert!(retained);
    assert!(drive(&prefs, |_, w, cx| w
        .focused_input(cx)
        .and_then(|s| s.as_input().cloned())
        .is_some_and(|input| input
            .read(cx)
            .text()
            .to_string()
            .contains("计划"))));
    click(&prefs, 975., 54.);
    assert!(drive(&prefs, |p, _, _| p.pending_actions()
        && matches!(p.leaving, Some(super::navigation::Leave::Disable))));
    assert!(matches!(next(), Ok(Command::Action { event, .. })
        if event.id == ActionId::Named("name".into())
        && matches!(event.payload.as_ref(), Some(SettingValue::String(text)) if text.contains("计划"))));
    // 以服务收到的顺序为准，绘制完成不代表服务已经处理了停用请求。
    action(&prefs, "done");
    assert!(
        matches!(next(), Ok(Command::Action { event, .. }) if event.id == ActionId::Named("done".into()))
    );
    assert!(matches!(next(), Ok(Command::Enable(id, false)) if &*id == "clock"));
    prefs.shutdown().unwrap();
}

#[test]
#[ignore = "私有桌面检查环境配置及快捷键录制"]
fn environment() {
    let (prefs, rx) = window(Target::Home);
    click(&prefs, 80., 167.);
    shot(&prefs, "environment");
    click(&prefs, 1030., 203.);
    keypress(&prefs, "down");
    keypress(&prefs, "enter");
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Scale(scale)) if scale.percent() == Some(75)
    ));
    click(&prefs, 1030., 268.);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::IdleVisible(false))
    ));
    click(&prefs, 937., 626.);
    keypress(&prefs, "ctrl-f12");
    assert!(rx.try_recv().is_err());
    thread::sleep(Duration::from_millis(350));
    shot(&prefs, "recording");
    keypress(&prefs, "escape");
    keypress(&prefs, "ctrl-alt-k");
    assert!(rx.try_recv().is_err());
    click(&prefs, 937., 626.);
    keypress(&prefs, "ctrl-alt-k");
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Command::Hotkey(config)) if config.binding == "Ctrl+Alt+K".parse().unwrap())
    );
    prefs.open(Target::About).unwrap();
    shot(&prefs, "about");
    assert_eq!(drive(&prefs, |p, _, _| p.page), super::panel::Page::About);
    drive(&prefs, |_, w, _| w.resize(layout::MIN));
    shot(&prefs, "about-compact");
    click(&prefs, 590., 115.);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::CheckUpdate)
    ));
    drive(&prefs, |p, _, cx| {
        use island_core::prefs::window::{AppUpdate, Installer};
        p.colors = Colors::new(true, None);
        p.colors.apply(cx);
        Arc::make_mut(&mut p.snapshot).environment.update = AppUpdate::Available(
            Installer {
                version: "1.2.3".into(),
                size: 14_000_000,
                sha256: "ab".repeat(32),
            },
            "改善偏好窗口的键盘导航，修复插件更新时的显示问题。".into(),
        );
        cx.notify();
    });
    shot(&prefs, "about-update-dark");
    click(&prefs, 590., 115.);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::InstallUpdate(installer)) if installer.version == "1.2.3"
    ));
    prefs.open(Target::Diagnostic("clock".into())).unwrap();
    click(&prefs, 30., 124.);
    shot(&prefs, "about-installing");
    assert!(drive(&prefs, |p, _, _| p.installing()
        && p.page == super::panel::Page::About
        && p.detail.is_none()));
    let path = PathBuf::from(r"C:\测试 目录\升级期间.island");
    prefs.open(Target::Import(path.clone())).unwrap();
    settle(&prefs);
    assert!(rx.try_recv().is_err());
    drive(&prefs, |p, w, cx| {
        Arc::make_mut(&mut p.snapshot).environment.update =
            island_core::prefs::window::AppUpdate::Failed("已取消".into());
        p.refresh(None, w, cx);
    });
    assert!(matches!(rx.recv_timeout(Duration::from_secs(2)),
        Ok(Command::Store(Action::Import(p))) if p == path));
    prefs.shutdown().unwrap();
}

pub(super) struct Sample {
    input: Entity<InputState>,
    selected: usize,
    enabled: bool,
    policy: usize,
    pub form: bool,
}

impl Sample {
    pub fn render(&self, panel: &Panel, cx: &Context<Panel>) -> Div {
        let c = panel.colors;
        let weak = cx.weak_entity();
        let select = selector(
            key("tabs"),
            vec!["已安装 5".into(), "发现".into(), "可更新 2".into()],
            self.selected,
            move |index, _, cx| {
                weak.update(cx, |p, cx| {
                    p.sample.as_mut().unwrap().selected = index;
                    cx.notify();
                })
                .unwrap();
            },
        );
        let policy = combo(
            key("policy"),
            "目标显示器",
            vec!["主显示器".into(), "跟随指针".into(), "跟随前台窗口".into()],
            self.policy,
            false,
            {
                let weak = cx.weak_entity();
                move |i, _, cx| {
                    weak.update(cx, |p, cx| {
                        p.sample.as_mut().unwrap().policy = i;
                        cx.notify();
                    })
                    .unwrap();
                }
            },
        );
        let switch = toggle(
            "enabled",
            "空闲时显示停靠区",
            self.enabled,
            false,
            cx.listener(|panel, &enabled, _, cx| {
                panel.sample.as_mut().unwrap().enabled = enabled;
                cx.notify();
            }),
        );
        let symbol = island_core::prefs::PluginIcon::parse("Timer");
        column()
            .gap(px(22.))
            .child(title("组件"))
            .child(
                row()
                    .justify_between()
                    .child(div().w(px(350.)).child(select))
                    .child(search_box(&self.input, "搜索插件")),
            )
            .child(section(
                "显示",
                group(c)
                    .child(setting(c, "目标显示器", None, policy))
                    .child(divider(c))
                    .child(setting(
                        c,
                        "空闲时显示停靠区",
                        Some("没有活动时仍然显示停靠区。"),
                        switch,
                    ))
                    .child(divider(c))
                    .child(setting(
                        c,
                        "登录时启动",
                        None,
                        toggle("startup", "登录时启动", false, true, |_, _, _| {}),
                    )),
            ))
            .child(
                row()
                    .child(button("accept", "安装").primary())
                    .child(button("remove", "卸载").danger().outline())
                    .child(button("disabled", "检查更新").disabled(true))
                    .child(icon_button("refresh", "\u{e72c}", "刷新列表")),
            )
            .child(
                info_bar(c, Severity::Warning, "测试源暂时无法连接，其他源仍可使用。")
                    .child(button("retry", "重试")),
            )
            .child(
                info_bar(c, Severity::Error, "配置文件有语法错误。")
                    .child(button("repair", "修复配置")),
            )
            .child(
                row()
                    .child(tile_icon(c, "timer", symbol.as_ref(), None, tile::ICON))
                    .child(
                        column()
                            .gap_0()
                            .flex_1()
                            .child(heading("计时器"))
                            .child(version(c, Some("0.1.0"), "1.2.0")),
                    )
                    .child(notice(c, "已移除测试源")),
            )
    }
}

#[test]
#[ignore = "私有桌面检查真实控件、焦点与对话框"]
fn controls() {
    let (tx, rx) = mpsc::channel();
    let prefs = Preferences::new(move || {
        let mut snapshot = data::catalog();
        snapshot.detail = Some("timer".into());
        Box::new(Fixture(snapshot, tx.clone(), Arc::default()))
    });
    prefs.open(Target::Home).unwrap();
    drive(&prefs, |p, w, cx| {
        w.resize(gpui::size(px(1100.), px(740.)));
        p.sample = Some(Sample {
            input: cx.new(|cx| InputState::new(w, cx).placeholder("搜索插件")),
            selected: 1,
            enabled: true,
            policy: 0,
            form: false,
        });
    });
    for (name, dark) in [("controls-dark", true), ("controls-light", false)] {
        drive(&prefs, move |p, _, cx| {
            p.colors = Colors::new(dark, None);
            p.colors.apply(cx);
            cx.notify();
        });
        shot(&prefs, name);
    }
    click(&prefs, 284., 104.);
    assert_eq!(
        drive(&prefs, |p, _, _| p.sample.as_ref().unwrap().selected),
        0
    );
    keypress(&prefs, "right");
    assert_eq!(
        drive(&prefs, |p, _, _| p.sample.as_ref().unwrap().selected),
        1
    );
    click(&prefs, 1032., 266.);
    assert!(!drive(&prefs, |p, _, _| p.sample.as_ref().unwrap().enabled));
    click(&prefs, 950., 204.);
    keypress(&prefs, "down");
    keypress(&prefs, "enter");
    assert_eq!(
        drive(&prefs, |p, _, _| p.sample.as_ref().unwrap().policy),
        1
    );
    drive(&prefs, |p, w, cx| {
        p.confirm(
            "移除测试源？".into(),
            "已安装的插件会保留。".into(),
            "移除",
            Command::Resume,
            w,
            cx,
        )
    });
    settle(&prefs);
    assert!(drive(&prefs, |_, w, cx| w.has_active_dialog(cx)));
    thread::sleep(Duration::from_millis(300));
    shot(&prefs, "confirm");
    keypress(&prefs, "escape");
    assert!(!drive(&prefs, |_, w, cx| w.has_active_dialog(cx)));
    drive(&prefs, |p, _, cx| {
        p.sample.as_mut().unwrap().form = true;
        cx.notify();
    });
    thread::sleep(Duration::from_millis(350));
    shot(&prefs, "controls-form");
    idle(&prefs);
    prefs.shutdown().unwrap();
    assert!(rx.try_recv().is_err(), "取消不能发出命令");
}
