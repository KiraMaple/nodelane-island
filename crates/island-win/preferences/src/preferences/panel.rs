use super::market::Market;
use super::{
    Command, Service, Snapshot, Target,
    form::Fields,
    navigation::{Detail, Leave},
    preview::Previews,
    service::Images,
    ui::*,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable,
    button::{Button, ButtonVariants},
};
use island_core::{
    activity::ChannelId,
    prefs::{
        store::{Action, Status},
        window::{AppUpdate, Open},
    },
};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Page {
    Overview,
    Channels,
    Plugins,
    Environment,
    About,
}

impl Page {
    const ALL: [(Self, &'static str, &'static str); 5] = [
        (Self::Overview, "总览与停靠", "\u{e80f}"),
        (Self::Channels, "打扰与渠道", "\u{ea8f}"),
        (Self::Plugins, "插件", "\u{eca5}"),
        (Self::Environment, "岛与环境", "\u{e713}"),
        (Self::About, "关于", "\u{e946}"),
    ];
}

pub(super) struct Panel {
    pub service: Service,
    pub target: Option<Target>,
    ready: bool,
    pub detail: Option<Detail>,
    pub plugin_focus: Option<(Arc<str>, FocusHandle)>,
    pub leaving: Option<Leave>,
    pub cancel_sent: Option<(u64, u64)>,
    pub received: u64,
    pub channel_target: Option<ChannelId>,
    pub channel_kind: usize,
    pub channel_plugin: Option<Arc<str>>,
    pub snapshot: Arc<Snapshot>,
    pub images: Images,
    pub fields: Fields,
    pub previews: Previews,
    pub page: Page,
    pub colors: Colors,
    pub system_reduced: bool,
    pub reduced: bool,
    pub focus: FocusHandle,
    pub scroll: ScrollHandle,
    visible_channels: Vec<ChannelId>,
    visible_icons: Vec<(String, String)>,
    pub submitted: HashSet<u64>,
    tracking_channels: bool,
    tracking_icons: bool,
    pub error: Option<String>,
    pub install_error: Option<(String, String)>,
    pub store_request: Option<(u64, Action)>,
    update_serial: u64,
    install_serial: u64,
    pub market: Market,
    message: Option<(String, Task<()>)>,
    #[cfg(test)]
    pub sample: Option<super::tests::Sample>,
}

impl Panel {
    pub fn new(
        service: Service,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        // 慢源可能在返回前后移除原按钮。焦点路径消失后，仅接管仍指向它的焦点。
        cx.on_focus_lost(window, |p, w, cx| {
            if p.plugin_focus
                .as_ref()
                .is_some_and(|(_, f)| f.is_focused(w))
            {
                p.focus.focus(w, cx);
            }
        })
        .detach();
        cx.observe_keystrokes(|_, event, w, cx| {
            if event.keystroke.key == "tab" {
                w.dispatch_action(Box::<Reveal>::default(), cx);
            }
        })
        .detach();
        cx.observe_window_bounds(window, |_, w, _| {
            w.on_next_frame(|w, cx| w.dispatch_action(Box::<Reveal>::default(), cx));
        })
        .detach();
        cx.observe_window_visibility(window, |p, visibility, w, cx| {
            // 最小化后平台可能不再排版，不能靠下一帧把请求和预览纹理清空。
            if !visibility.is_visible() {
                p.watch_channels(Vec::new(), cx);
                p.watch_icons(Vec::new(), cx);
                p.previews.begin(w);
                if let Err(e) = p.previews.finish(&p.service, w) {
                    p.error = Some(e.to_string());
                }
            }
            cx.notify();
        })
        .detach();
        Self {
            service,
            snapshot: Arc::default(),
            target: Some(target),
            ready: false,
            detail: None,
            plugin_focus: None,
            leaving: None,
            cancel_sent: None,
            received: 0,
            channel_target: None,
            channel_kind: 0,
            channel_plugin: None,
            colors: observe_system(window, cx),
            system_reduced: crate::native::reduced_motion().unwrap_or(false),
            reduced: false,
            images: Images::default(),
            previews: Previews::default(),
            fields: Fields::default(),
            page: Page::Overview,
            focus,
            scroll: ScrollHandle::new(),
            visible_channels: Vec::new(),
            visible_icons: Vec::new(),
            submitted: HashSet::new(),
            tracking_channels: false,
            tracking_icons: false,
            error: None,
            install_error: None,
            store_request: None,
            update_serial: 0,
            install_serial: 0,
            market: Market::new(window, cx),
            message: None,
            #[cfg(test)]
            sample: None,
        }
    }

    fn watch_channels(&mut self, ids: Vec<ChannelId>, cx: &mut Context<Self>) {
        if ids != self.visible_channels
            && self
                .post(Command::VisibleChannels(ids.clone()), cx)
                .is_some()
        {
            self.visible_channels = ids;
        }
    }

    fn watch_icons(&mut self, items: Vec<(String, String)>, cx: &mut Context<Self>) {
        // 切源或换版后 ID 可能不变，后台按票据缓存图标。
        if items != self.visible_icons
            && self
                .post(
                    Command::Store(Action::Visible(
                        items.iter().map(|(id, _)| id.clone()).collect(),
                    )),
                    cx,
                )
                .is_some()
        {
            self.visible_icons = items;
        }
    }

    pub fn channel_grid(
        &mut self,
        grid: Div,
        ids: Vec<Option<ChannelId>>,
        cx: &Context<Self>,
    ) -> Div {
        self.tracking_channels = true;
        let weak = cx.weak_entity();
        visible_items(grid, ids, move |visible, cx| {
            let _ = weak.update(cx, |p, cx| p.watch_channels(visible, cx));
        })
    }

    pub fn icon_grid(
        &mut self,
        grid: Div,
        ids: Vec<Option<(String, String)>>,
        cx: &Context<Self>,
    ) -> Div {
        self.tracking_icons = true;
        let weak = cx.weak_entity();
        visible_items(grid, ids, move |visible, cx| {
            let _ = weak.update(cx, |p, cx| p.watch_icons(visible, cx));
        })
    }

    pub fn send(&mut self, command: Command, cx: &mut Context<Self>) {
        self.post(command, cx);
    }

    pub fn post(&mut self, command: Command, cx: &mut Context<Self>) -> Option<u64> {
        let install = matches!(command, Command::InstallUpdate(_));
        let update = install || matches!(command, Command::CheckUpdate);
        if update && self.update_busy() {
            return None;
        }
        // 按钮按会话和动作去重；连续编辑经表单单独投递，不丢后一次输入。
        let discrete = if let Command::Action { session, event } = &command {
            let id = key((session, &event.id));
            if self.submitted.contains(&id) {
                return None;
            }
            Some(id)
        } else {
            None
        };
        let request = match &command {
            Command::Store(action) if !action.quiet() => {
                // 已运行的宿主可能还在检查更新；接受外部导入，先显示读取状态。
                if self.store_request.is_some()
                    || self.snapshot.store.busy && !matches!(action, Action::Import(_))
                {
                    return None;
                }
                Some(action.clone())
            }
            _ => None,
        };
        let serial = self
            .service
            .send(command)
            .map_err(|error| {
                self.error = Some(error.to_string());
                cx.notify();
            })
            .ok()?;
        if update {
            self.update_serial = serial;
            if install {
                self.install_serial = serial;
            }
            cx.notify();
        }
        if let Some(id) = discrete {
            self.submitted.insert(id);
            cx.notify();
        }
        if let Some(action) = request {
            if matches!(
                action,
                Action::Install(_) | Action::InstallSelected(_) | Action::UpdateAll(_)
            ) {
                // 全局提示只跟随本次安装；其他票据的错误仍由各自的卡片展示。
                self.install_error = None;
            }
            self.message = None;
            self.store_request = Some((serial, action));
            cx.notify();
        }
        Some(serial)
    }

    pub fn store_busy(&self) -> bool {
        self.store_request.is_some() || self.snapshot.store.busy
    }

    pub fn update_busy(&self) -> bool {
        // 宿主接收命令前也要拦住连击，回执后以后台任务状态为准。
        self.update_serial > self.received || self.snapshot.environment.update.busy()
    }

    pub fn installing(&self) -> bool {
        self.install_serial > self.received
            || matches!(self.snapshot.environment.update, AppUpdate::Installing)
    }

    pub fn completed(&mut self, message: String, cx: &mut Context<Self>) {
        // 仅完成回执短暂显示。替换时取消旧任务，不能提前关掉后一条通知。
        let expire = cx.background_executor().timer(control::NOTICE_LIFETIME);
        self.message = Some((
            message,
            cx.spawn(async move |weak, cx| {
                expire.await;
                let _ = weak.update(cx, |p, cx| {
                    p.message = None;
                    cx.notify();
                });
            }),
        ));
        cx.notify();
    }

    pub fn action(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        command: Command,
        cx: &Context<Self>,
    ) -> Button {
        button(id, label)
            .on_click(cx.listener(move |panel, _, _, cx| panel.send(command.clone(), cx)))
    }

    pub fn confirm(
        &mut self,
        title: String,
        message: String,
        accept: &'static str,
        command: Command,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.weak_entity();
        confirm(
            title,
            message,
            accept,
            move |_, cx| {
                let _ = panel.update(cx, |p, cx| p.send(command.clone(), cx));
            },
            w,
            cx,
        );
    }

    pub fn refresh(&mut self, request: Option<Target>, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = request {
            w.activate_window();
            // 窗口仍在等插件回执时，新唤起取代待执行的关窗；直达仍经 route_target 等待提交。
            if matches!(self.leaving, Some(Leave::Close))
                || target != Target::Home && matches!(self.leaving, Some(Leave::Page(_)))
            {
                self.leaving = None;
                cx.notify();
            }
            if target != Target::Home {
                self.target = Some(target);
            }
        }
        if let Some((serial, next, images)) = self.service.take() {
            self.received = serial;
            self.fields.acknowledge(serial);
            // 离线插件没有会话 ID。换源、换代、锁写也必须在下一次排版前处理密钥。
            fn origin(s: &Snapshot) -> Option<(&str, &std::path::Path)> {
                let id = s.detail.as_ref()?;
                let p = s.plugins.iter().find(|p| p.id == *id)?;
                Some((&p.origin, &p.source))
            }
            if self.snapshot.detail != next.detail
                || self.snapshot.session.as_ref().map(|s| s.id)
                    != next.session.as_ref().map(|s| s.id)
                || origin(&self.snapshot) != origin(&next)
            {
                self.discard_fields(w, cx);
            } else {
                self.fields.revoke_secrets(&next, w, cx);
            }
            let failure = next.error.as_ref().filter(|error| {
                self.snapshot
                    .error
                    .as_ref()
                    .is_none_or(|e| !Arc::ptr_eq(e, error))
            });
            if let Some(error) = failure {
                self.error = Some(error.to_string());
            }
            // 序号只确认转交。商店另有消息泵，必须同时等到它发布空闲快照。
            let delivered = self
                .store_request
                .take_if(|(id, _)| serial >= *id && !next.store.busy);
            let accepted = next.store.error.is_none();
            if delivered.is_some()
                && self.page != Page::Plugins
                && let Some(e) = &next.store.error
            {
                self.error = Some(e.clone());
            }
            let replaced = self
                .snapshot
                .session
                .as_ref()
                .is_some_and(|old| next.session.as_ref().is_none_or(|new| old.id != new.id));
            // 同一轮唤醒也可能同时带来输入拒绝和新的外部直达，先处理失败。
            if (self.leaving.is_some() || (self.detail.is_some() && self.target.is_some()))
                && (failure.is_some()
                    || replaced
                    || next
                        .session
                        .as_ref()
                        .and_then(|s| s.error.as_ref())
                        .is_some_and(|e| {
                            self.snapshot
                                .session
                                .as_ref()
                                .and_then(|s| s.error.as_ref())
                                .is_none_or(|old| !Arc::ptr_eq(old, e))
                        }))
            {
                if replaced
                    && failure.is_none()
                    && next.session.as_ref().is_none_or(|s| s.error.is_none())
                {
                    self.error = Some("插件会话已更改，请确认设置后重试。".into());
                }
                self.leaving = None;
                self.target = None;
            }
            self.images.replace(images, w);
            self.ready = true;
            let previous = self.snapshot.store.clone();
            self.snapshot = Arc::new(next);
            // 安装期间重开窗口也停在「关于」，避免宿主退出时丢失新草稿。
            if self.installing() {
                self.page = Page::About;
            }
            if self.draft().is_none() {
                self.cancel_sent = None;
            }
            if !self.pending_actions() {
                self.submitted.clear();
            }
            if let Some(leave) = self.leaving
                && !self.pending_actions()
            {
                self.leaving = None;
                // 直达借用返回态等回执。留到末尾按最新目标和草稿重新路由，不能先撤销会话。
                if self.target.is_none() || !matches!(leave, Leave::Back) {
                    self.finish_leave(leave, w, cx);
                }
            }
            if let Some((_, action)) = delivered
                && accepted
            {
                let catalog = &self.snapshot.store;
                let success = match action {
                    Action::Install(ticket) => {
                        let item = catalog
                            .detail
                            .iter()
                            .chain(&catalog.items)
                            .chain(&catalog.updates)
                            // 更新完成后，列表可能只剩先前失败的另一个插件。用原票据标明完成对象。
                            .chain(&previous.updates)
                            .chain(&previous.detail)
                            .find(|i| i.ticket == ticket);
                        match &catalog.last_install {
                            Some((key, Ok(()))) if key == &ticket => Some(item.map_or_else(
                                || "插件已更新".into(),
                                |i| format!("已安装 {} {}", i.name, i.version),
                            )),
                            Some((key, Err(e))) if key == &ticket => {
                                let message =
                                    item.map_or_else(|| e.clone(), |i| format!("{}：{e}", i.name));
                                self.install_error = Some((ticket, message));
                                None
                            }
                            _ => None,
                        }
                    }
                    Action::Uninstall(id) if !catalog.managed.contains(&id) => {
                        Some("已卸载插件".into())
                    }
                    Action::SaveSource { .. } => {
                        self.source_saved();
                        Some("已保存插件源".into())
                    }
                    Action::Discover(query) => {
                        self.market.query = Some(query.trim().to_lowercase());
                        None
                    }
                    Action::Choose { .. } => {
                        self.market.reset_gallery();
                        None
                    }
                    Action::RemoveSource(_) => Some("已移除插件源".into()),
                    // 部分失败时保留底栏和卡片错误，不能用完成通知盖过重试提示。
                    Action::InstallSelected(tickets)
                        if tickets.iter().all(|t| {
                            catalog.items.iter().any(|i| {
                                i.ticket == *t && i.status == Status::Installed && i.error.is_none()
                            })
                        }) =>
                    {
                        self.skip_welcome(w, cx);
                        Some(format!("已安装 {} 个插件", tickets.len()))
                    }
                    Action::UpdateAll(tickets)
                        if tickets
                            .iter()
                            .all(|t| !catalog.updates.iter().any(|i| i.ticket == *t)) =>
                    {
                        Some(format!("已更新 {} 个插件", tickets.len()))
                    }
                    Action::Refresh | Action::Filter(None)
                        if catalog.offline.is_empty() && catalog.check_errors.is_empty() =>
                    {
                        Some("已检查更新".into())
                    }
                    _ => None,
                };
                if let Some(message) = success {
                    self.completed(message, cx);
                }
            }
            self.run_search(cx);
            if let Some(detail) = &self.detail
                && !self.snapshot.scanning
                && !self.snapshot.plugins.iter().any(|p| p.id == detail.id)
            {
                self.leave_detail(w, cx);
            }
            cx.notify();
        }
        if self.ready && self.leaving.is_none() && self.target.is_some() {
            self.route_target(w, cx);
        }
    }

    fn navigation(&self, compact: bool, width: Pixels, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let mut nav = column()
            .gap(space::XS)
            .w(width)
            .h_full()
            .flex_shrink_0()
            .pt(space::LG)
            .px(space::SM)
            .bg(c.nav)
            .border_r(stroke::LINE)
            .border_color(c.line);
        for (page, label, glyph) in Page::ALL {
            let selected = page == self.page;
            let content = row()
                .w_full()
                .gap(space::MD)
                .when(compact, |d| d.justify_center())
                .child(icon(glyph).text_size(typography::NAV_ICON))
                .when(!compact, |d| {
                    d.child(div().text_size(typography::BODY).flex_1().child(label))
                })
                .when(!compact && page == Page::Plugins, |d| {
                    d.child(caption(c, self.snapshot.plugins.len().to_string()))
                });
            let item = Button::new(label)
                .ghost()
                .disabled(self.leaving.is_some() || self.installing())
                .toggled(selected)
                .accessibility_label(label)
                .w_full()
                .h(layout::NAV_ITEM)
                .px(if compact { Pixels::ZERO } else { space::MD })
                .when(compact, |b| b.tooltip(label))
                .child(content)
                .on_click(cx.listener(move |p, _, w, cx| p.navigate(page, w, cx)));
            nav = nav.child(
                div()
                    .relative()
                    .rounded(radius::ITEM)
                    .when(selected, |d| d.bg(c.pressed))
                    .child(item)
                    .when(selected, |d| {
                        d.child(
                            div()
                                .absolute()
                                .left_0()
                                .top((layout::NAV_ITEM - layout::NAV_MARK.height) * 0.5)
                                .h(layout::NAV_MARK.height)
                                .w(layout::NAV_MARK.width)
                                .rounded_full()
                                .bg(c.accent),
                        )
                    }),
            );
        }
        nav
    }

    fn page_content(&mut self, width: Pixels, w: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.leaving.is_some() {
            return self.waiting(cx);
        }
        #[cfg(test)]
        if let Some(sample) = &self.sample {
            if sample.form {
                let snapshot = self.snapshot.clone();
                return column()
                    .gap(space::SECTION)
                    .child(title("表单"))
                    .child(self.settings(&snapshot.plugins[0], w, cx));
            }
            return sample.render(self, cx);
        }
        match self.page {
            Page::Overview => self.overview(width, cx),
            Page::Channels => self.channels(width, cx),
            Page::Plugins if self.detail.is_some() => self.installed_detail(width, w, cx),
            Page::Plugins => self.plugins(width, cx),
            Page::Environment => self.environment(cx),
            Page::About => self.about(width, cx),
        }
    }

    fn alerts(&self, cx: &Context<Self>) -> Vec<Div> {
        let c = self.colors;
        let mut bars = Vec::new();
        if self.snapshot.hidden {
            bars.push(
                info_bar(c, Severity::Info, "NodeLane Island 已暂停显示").child(self.action(
                    "resume",
                    "恢复显示",
                    Command::Resume,
                    cx,
                )),
            );
        }
        if let Some(reason) = &self.snapshot.config_error {
            bars.push(
                info_bar(c, Severity::Warning, reason.clone()).child(self.action(
                    "edit-config",
                    "修复配置",
                    Command::Open(Open::Config),
                    cx,
                )),
            );
        }
        if let Some(reason) = &self.error {
            bars.push(info_bar(c, Severity::Error, reason.clone()).child(
                icon_button("dismiss", "\u{e711}", "关闭提示").on_click(cx.listener(
                    |p, _, _, cx| {
                        p.error = None;
                        cx.notify();
                    },
                )),
            ));
        }
        if !self.market.open() {
            bars.extend(self.install_error_bar(cx));
        }
        bars
    }
}

impl Render for Panel {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reduced = self
            .snapshot
            .environment
            .reduced_motion
            .effective(self.system_reduced);
        if cx.reduce_motion() != self.reduced {
            cx.set_reduce_motion(self.reduced);
        }
        let c = self.colors;
        let compact = w.viewport_size().width < layout::COMPACT_AT;
        let (nav_width, pad) = if compact {
            (layout::NAV_RAIL, layout::COMPACT_INSET)
        } else {
            (layout::NAV, layout::PAGE_INSET)
        };
        let width = w.viewport_size().width - nav_width - pad * 2.;
        self.fields.visible.clear();
        self.previews.begin(w);
        self.tracking_channels = false;
        self.tracking_icons = false;
        let body = column()
            .w_full()
            .p(pad)
            .gap(space::SECTION)
            .children(self.alerts(cx));
        let body = body.child(self.page_content(width, w, cx));
        if !self.tracking_channels {
            self.watch_channels(Vec::new(), cx);
        }
        if !self.tracking_icons {
            self.watch_icons(Vec::new(), cx);
        }
        self.fields.finish(w, cx);
        if let Err(e) = self.previews.finish(&self.service, w) {
            self.error = Some(e.to_string());
        }
        let mut notification = if let Some((id, label)) = &self.snapshot.undo {
            Some(
                notice(c, format!("已删除「{label}」")).child(
                    self.action(key(("undo", id)), "撤销", Command::Undo(*id), cx)
                        .disabled(self.snapshot.config_error.is_some()),
                ),
            )
        } else {
            self.message.as_ref().map(|(text, _)| {
                notice(c, text.clone()).child(
                    icon_button("close-notice", "\u{e711}", "关闭通知").on_click(cx.listener(
                        |p, _, _, cx| {
                            p.message = None;
                            cx.notify();
                        },
                    )),
                )
            })
        };
        let drawer = self.drawer(w, &mut notification, cx);
        let content = column()
            .flex_1()
            .h_full()
            .gap_0()
            .child(viewport("page", &self.scroll, body))
            .when_some(notification, |d, bar| {
                d.child(row().justify_center().pb(space::LG).child(bar))
            })
            .children(self.welcome_bar(pad, cx));
        row()
            .size_full()
            .gap_0()
            .bg(c.bg)
            .text_color(c.text)
            .font_family(typography::UI)
            .map(typography::body)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|p, e: &KeyDownEvent, w, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    p.back(w, cx);
                } else if p.market.open() {
                    p.gallery_key(&e.keystroke, cx);
                }
            }))
            .child(self.navigation(compact, nav_width, cx))
            .child(content)
            .children(drawer)
    }
}
