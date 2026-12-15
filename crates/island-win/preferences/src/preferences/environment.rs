use super::{Command, panel::Panel, ui::*};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, Icon, IconName, Sizable, button::ButtonVariants, tooltip::Tooltip,
};
use island_core::{
    Hotkey, HotkeyConfig, IslandScale, MonitorPolicy, ReducedMotionPolicy,
    prefs::{
        PluginHealth,
        window::{AppUpdate, Open},
    },
};
use std::sync::{Arc, LazyLock};

// 选中项和写回共用同一张表，不依赖策略枚举的声明顺序。
fn policy<T: Copy + Eq + 'static, const N: usize>(
    label: &'static str,
    value: T,
    options: [(T, impl Into<SharedString>); N],
    command: fn(T) -> Command,
    locked: bool,
    cx: &Context<Panel>,
) -> Div {
    let values = options.each_ref().map(|(item, _)| *item);
    let selected = values
        .iter()
        .position(|&item| item == value)
        .expect("选项须包含当前策略");
    combo(
        key(label),
        label,
        options.map(|(_, name)| name.into()).into(),
        selected,
        locked,
        cx.processor(move |p, i: usize, _, cx| p.send(command(values[i]), cx)),
    )
}

fn project_links(c: Colors, notify: impl Fn(&str, &mut Window, &mut App) + 'static) -> Div {
    const QQ_GROUP: &str = "1137977195";
    static QQ: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../qq.png").to_vec(),
        ))
    });
    let card = |mark: AnyElement,
                background: Hsla,
                label: &'static str,
                address: &'static str,
                hint: String,
                action| {
        let badge = row()
            .size(tile::ICON_COMPACT)
            .rounded(radius::CARD)
            .bg(background)
            .justify_center()
            .child(mark);
        let top = row().w_full().justify_between().child(badge).child(
            Icon::new(action)
                .with_size(space::LG)
                .text_color(c.secondary),
        );
        let text = column()
            .gap(space::XS)
            .child(heading(label))
            .child(caption(c, address));
        tile_link(c, label, hint).child(top).child(text)
    };
    let link = |mark, ink, label, address, url: &'static str| {
        let mark = Icon::new(mark).with_size(space::XL).text_color(ink);
        group(c)
            .id(url)
            .tooltip(move |w, cx| Tooltip::new(url).build(w, cx))
            .child(
                card(
                    mark.into_any_element(),
                    tint(ink),
                    label,
                    address,
                    format!("{label}：{url}"),
                    IconName::ExternalLink,
                )
                .on_click(move |_, _, cx| cx.open_url(url)),
            )
    };
    let copy = card(
        img(QQ.clone()).size(space::XL).into_any_element(),
        white(),
        "QQ 交流群",
        QQ_GROUP,
        format!("复制 QQ 群号 {QQ_GROUP}"),
        IconName::Copy,
    )
    .on_click(move |_, w, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(QQ_GROUP.into()));
        notify("已复制 QQ 群号", w, cx);
    });
    div()
        .grid()
        .grid_cols(3)
        .gap(space::MD)
        .w_full()
        .child(link(
            IconName::Github,
            c.text,
            "GitHub 开源仓库",
            "Wy2926/nodelane-island",
            "https://github.com/Wy2926/nodelane-island",
        ))
        .child(link(
            IconName::Globe,
            c.accent,
            "官方网站",
            "island.nodelane.net",
            "https://island.nodelane.net/",
        ))
        .child(
            group(c)
                .id("qq")
                .tooltip(|w, cx| Tooltip::new("复制群号").build(w, cx))
                .child(copy),
        )
}

impl Panel {
    fn app_update(&self, compact: bool, cx: &Context<Self>) -> Div {
        static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Ico,
                include_bytes!(concat!(env!("OUT_DIR"), "/island.ico")).to_vec(),
            ))
        });
        let c = self.colors;
        let env = &self.snapshot.environment;
        let busy = self.update_busy();
        let mut action = self.action("check-update", "检查更新", Command::CheckUpdate, cx);
        let status = match &env.update {
            AppUpdate::Disabled => String::new(),
            AppUpdate::Idle => "尚未检查更新".into(),
            AppUpdate::Checking => "正在检查更新…".into(),
            AppUpdate::Unpublished => "尚未发布稳定版".into(),
            AppUpdate::Current => "已是最新版本".into(),
            AppUpdate::Available(installer, _) => {
                action = self.action(
                    "install-update",
                    "立即更新",
                    Command::InstallUpdate(installer.clone()),
                    cx,
                );
                let size = installer.size as f64 / 1048576.;
                format!("可更新至 {} · {size:.1} MiB", installer.version)
            }
            AppUpdate::Installing => "正在更新，请按 Windows 提示操作…".into(),
            AppUpdate::Failed(_) => "更新失败，请重新检查".into(),
        };
        let name = row().flex_wrap().child(title("NodeLane Island")).child(
            div()
                .font_weight(typography::EMPHASIS)
                .child(format!("v{}", env.version))
                .bg(c.pressed)
                .rounded_full()
                .px(space::INSET)
                .py(space::XXS),
        );
        let state = row()
            .text_color(c.secondary)
            .when(matches!(env.update, AppUpdate::Current), |r| {
                r.child(
                    Icon::new(IconName::CircleCheck)
                        .with_size(space::LG)
                        .text_color(c.positive),
                )
            })
            .child(status);
        let brand = row()
            .gap(space::LG)
            .child(img(LOGO.clone()).flex_shrink_0().size(if compact {
                tile::ICON_DETAIL
            } else {
                layout::ABOUT_LOGO
            }))
            .child(
                column()
                    .gap(space::XS)
                    .child(name)
                    .when(!matches!(env.update, AppUpdate::Disabled), |d| {
                        d.child(state)
                    }),
            );
        let mut header = group(c)
            .bg(linear_gradient(
                110.,
                linear_color_stop(c.elevated, 0.2),
                linear_color_stop(c.elevated.blend(tint(c.accent)), 1.),
            ))
            .p(if compact { space::LG } else { space::XL })
            .gap(space::LG)
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .gap(space::LG)
                    .py(if compact { space::XS } else { space::MD })
                    .child(brand)
                    .when(
                        !matches!(env.update, AppUpdate::Disabled | AppUpdate::Installing),
                        |r| r.child(action.primary().disabled(busy)),
                    ),
            );
        if let AppUpdate::Available(_, notes) = &env.update {
            header = header
                .child(divider(c))
                .when(!notes.trim().is_empty(), |el| {
                    el.child(notes.trim().to_owned())
                })
                .child(caption(c, "更新后应用会自动重启，设置和插件会保留。"));
        }
        if let AppUpdate::Failed(error) = &env.update {
            header = header.child(info_bar(c, Severity::Warning, error.clone()));
        }
        header
    }

    pub(super) fn environment(&self, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let env = &self.snapshot.environment;
        let locked = self.snapshot.config_error.is_some();
        let switch = |label: &'static str, checked, command: fn(bool) -> Command| {
            setting(
                c,
                label,
                None,
                toggle(
                    label,
                    label,
                    checked,
                    locked,
                    cx.listener(move |p, &value, _, cx| p.send(command(value), cx)),
                ),
            )
        };
        let monitor = policy(
            "目标显示器",
            env.monitor_policy,
            [
                (MonitorPolicy::Primary, "主显示器"),
                (MonitorPolicy::Cursor, "跟随光标"),
                (MonitorPolicy::Foreground, "跟随前台窗口"),
            ],
            Command::Monitor,
            locked,
            cx,
        );
        let scale = policy(
            "岛的缩放",
            env.scale,
            IslandScale::options().map(|s| match s.percent() {
                Some(p) => (s, format!("{p}%")),
                None => (s, "跟随系统".into()),
            }),
            Command::Scale,
            locked,
            cx,
        );
        let motion = policy(
            "降低动态效果",
            env.reduced_motion,
            [
                (ReducedMotionPolicy::System, "跟随系统"),
                (ReducedMotionPolicy::Reduced, "始终降低动态"),
                (ReducedMotionPolicy::Full, "始终完整动效"),
            ],
            Command::Motion,
            locked,
            cx,
        );
        let system = if self.system_reduced { "关" } else { "开" };
        let effective = if self.reduced {
            "降低动态"
        } else {
            "完整动效"
        };
        let display = group(c)
            .child(setting(c, "目标显示器", None, monitor))
            .child(divider(c))
            .child(setting(
                c,
                "岛的缩放",
                Some("选定百分比后，岛的大小不再随系统缩放变化。"),
                scale,
            ))
            .child(divider(c))
            .child(switch(
                "空闲时显示停靠区",
                env.idle_visible,
                Command::IdleVisible,
            ))
            .child(divider(c))
            .child(switch(
                "全屏时隐藏 NodeLane Island",
                env.fullscreen_hide,
                Command::FullscreenHide,
            ))
            .child(divider(c))
            .child(setting(
                c,
                "降低动态效果",
                Some(&format!("系统动画：{system} · 当前：{effective}")),
                row()
                    .flex_wrap()
                    .child(self.action("accessibility", "系统设置", Command::Accessibility, cx))
                    .child(motion),
            ));

        // 改绑冲突时 Windows 可能仍保留旧键，实际生效值只取注册结果。
        let hotkey = env.hotkey;
        let active = match env.active_hotkey {
            Some(key) => format!("当前生效：{key}"),
            None if hotkey.enabled => "当前未注册".into(),
            None => "已停用".into(),
        };
        let focus_label = "使用快捷键聚焦 NodeLane Island";
        let enabled = toggle(
            "hotkey-enabled",
            focus_label,
            hotkey.enabled,
            locked,
            cx.listener(move |p, &enabled, _, cx| {
                p.send(Command::Hotkey(HotkeyConfig { enabled, ..hotkey }), cx)
            }),
        );
        let bind = move |binding| Command::Hotkey(HotkeyConfig { binding, ..hotkey });
        let keys = row()
            .flex_wrap()
            .child(shortcut(
                hotkey.binding,
                locked,
                cx.processor(move |p, binding, _, cx| p.send(bind(binding), cx)),
            ))
            .child(
                self.action("reset-hotkey", "复原", bind(Hotkey::default()), cx)
                    .accessibility_label("复原快捷键")
                    .disabled(locked || hotkey.binding == Hotkey::default()),
            );
        let startup = group(c)
            .child(switch("登录时启动", env.autostart, Command::Autostart))
            .child(divider(c))
            .child(setting(c, focus_label, Some(&active), enabled))
            .child(divider(c))
            .child(setting(c, "组合键", None, keys));
        let shortcuts = section("启动与快捷键", startup)
            .when_some(env.hotkey_error.as_ref(), |s, error| {
                s.child(info_bar(c, Severity::Warning, error.clone()))
            });

        column()
            .gap(space::SECTION)
            .child(title("岛与环境"))
            .child(section("显示", display))
            .child(shortcuts)
    }

    pub(super) fn about(&self, width: Pixels, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let env = &self.snapshot.environment;
        let compact = width < layout::DOCK_COMPACT_AT;
        let files = row()
            .flex_wrap()
            .child(self.action("config", "打开配置文件", Command::Open(Open::Config), cx))
            .child(self.action("logs", "打开日志目录", Command::Open(Open::Logs), cx))
            .child(self.action("state", "打开状态目录", Command::Open(Open::State), cx));
        let tools = setting(
            c,
            "运行环境",
            Some(&format!(
                "LuaJIT {}",
                env.luajit.trim_start_matches("LuaJIT ")
            )),
            files,
        );
        let mut diagnostics = section("诊断与文件", group(c).child(tools));
        if let Some(error) = &env.notification_error {
            diagnostics = diagnostics.child(info_bar(c, Severity::Warning, error.clone()));
        }
        if env.log_failed {
            diagnostics = diagnostics.child(info_bar(
                c,
                Severity::Warning,
                "无法写入日志文件，仍可在插件详情中查看诊断。",
            ));
        }
        for (i, plugin) in self.snapshot.rejected.iter().enumerate() {
            if let PluginHealth::Unloaded { path, reason } = plugin {
                diagnostics = diagnostics.child(div().id(("rejected", i)).child(info_bar(
                    c,
                    Severity::Warning,
                    format!("无法加载插件：{}\n{reason}", path.display()),
                )));
            }
        }

        column()
            .gap(if compact { space::MD } else { space::XL })
            .child(title("关于"))
            .child(self.app_update(compact, cx))
            .child(section(
                "项目与交流",
                project_links(
                    c,
                    cx.listener(|p, message: &str, _, cx| p.completed(message.into(), cx)),
                ),
            ))
            .child(diagnostics)
    }
}

#[cfg(test)]
mod tests {
    use super::{Colors, project_links};
    use gpui::{KeyUpEvent, Keystroke, TestAppContext, VisualTestContext, Window, prelude::*};

    #[derive(Default)]
    struct Links(String);

    impl Render for Links {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            project_links(
                Colors::new(false, None),
                cx.listener(|view, message: &str, _, _| view.0 = message.into()),
            )
        }
    }

    #[gpui::test]
    fn keyboard_opens_project_links_and_copies_only_the_group_number(cx: &mut TestAppContext) {
        // 仅用 GPUI 测试平台记录外链和剪贴板；私有桌面仍与用户共享系统剪贴板。
        cx.update(gpui_component::init);
        let links = cx.new(|_| Links::default());
        let (_, cx) = cx.add_window_view(|w, cx| gpui_component::Root::new(links.clone(), w, cx));
        cx.update(|w, cx| {
            w.draw(cx).clear(cx);
            w.focus_next(cx);
        });
        let press = |cx: &mut VisualTestContext, key: &'static str| {
            cx.simulate_keystrokes(key);
            cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse(key).unwrap(),
            });
        };
        press(cx, "enter");
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://github.com/Wy2926/nodelane-island")
        );
        press(cx, "tab");
        press(cx, "space");
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://island.nodelane.net/")
        );
        assert!(cx.read_from_clipboard().is_none());
        press(cx, "tab");
        press(cx, "enter");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("1137977195")
        );
        cx.update(|_, cx| assert_eq!(links.read(cx).0, "已复制 QQ 群号"));
    }
}
