//! UI-thread entry point. Commands, pointer input and deadlines use one monotonic
//! clock. After handling input, call advance; present only when it returns true.
mod button;
mod composition;
mod inbox;
mod menu;
mod navigation;
mod pager;
mod parking;
mod pointer;
mod presentations;
pub mod preview;
mod scroll;
mod segments;
mod selector;
mod slider;
mod transient;

use button::ButtonPress;
pub use button::ButtonRepeat;
use menu::Menu;
pub use menu::MenuAction;
use navigation::Navigation;
pub use navigation::NavigationKey;
use presentations::Presentations;
use selector::Selector;

use crate::{
    COLLAPSE_DELAY, HOVER_DELAY, LEAVE_MARGIN, SpringPreset as Preset,
    activity::*,
    arbiter::{Arbiter, Notice, Owner, PluginPolicy, Visibility, WheelSeat},
    content::{Content, ContentPlan, DrawCommand},
    geometry::{Point, Viewport, contour_gap},
    layout::{self, CompactKind, Layout, NodeId, Paint, TextMeasurer, ViewPath},
    motion::BoxMotion,
    placement::clamp_outside,
    scene::{
        self, Anchor, BlobId, Body, BridgeMotion, Cluster, Frame, GroupId, Presence, Segment,
        SegmentKind, SegmentMotion,
    },
    view::{ButtonHold, Color, Rect, Size},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

const WHEEL_INTERVAL: Duration = Duration::from_millis(140);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Left,
    AltLeft,
    Right,
}

/// Selects the single display hosting the Island.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MonitorPolicy {
    #[default]
    Primary,
    Cursor,
    Foreground,
}

/// 缺省跟随所在显示器；手动百分比以 96 DPI 为基准，不与系统缩放相乘。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IslandScale(Option<u8>);

impl IslandScale {
    // 首项表示跟随系统，配置和进程间协议均不接受显式的 0%。
    pub fn options() -> [Self; 9] {
        [0, 75, 100, 125, 150, 175, 200, 225, 250].map(|p| Self((p != 0).then_some(p)))
    }

    pub fn fixed(percent: u8) -> Option<Self> {
        let scale = Self(Some(percent));
        Self::options().contains(&scale).then_some(scale)
    }

    pub fn percent(self) -> Option<u8> {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReducedMotionPolicy {
    #[default]
    System,
    Reduced,
    Full,
}

impl ReducedMotionPolicy {
    pub fn effective(self, system_reduced: bool) -> bool {
        match self {
            Self::System => system_reduced,
            Self::Reduced => true,
            Self::Full => false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Input {
    Command(HostCommand),
    Configure(Arc<str>, PluginPolicy),
    Reload(Arc<str>),
    Unload(Arc<str>),
    /// A previously persisted Placement, including before the first Upsert.
    Restore(DetachedGroup),
    /// Return an entire Detached Blob, including saved members that are currently absent.
    ReturnToDock(GroupId),
    /// 偏好窗口按成员指定一个或多个完整 Placement，避免依赖本次运行的 GroupId。
    ReturnMembers(Vec<ActivityId>),
    /// 只清理宿主已核实插件卸载的成员，混合组保留其余成员与原停放位置。
    PruneMembers(Vec<ActivityId>),
    /// Consumed by the window host, which sends the resulting Viewport to the Stage.
    MonitorPolicy(MonitorPolicy),
    Scale(IslandScale),
    /// Registration is owned by the window host.
    Hotkey(crate::hotkey::HotkeyConfig),
    Viewport(Viewport),
    /// The current Windows animation setting, retained under either override.
    ReducedMotion(bool),
    ReducedMotionPolicy(ReducedMotionPolicy),
    /// Manual pause, independent of the desktop fullscreen context.
    Hidden(bool),
    /// Unconfirmed fullscreen edge. Opposite edges inside 150 ms cancel.
    Fullscreen(bool),
    FullscreenHide(bool),
    IdleVisible(bool),
    BeginNavigation,
    EndNavigation,
    /// 宿主无法继续接收输入时只撤销菜单与导航，不代替用户关闭展开体。
    CancelInteraction,
    Key(NavigationKey),
    /// Release of a menu or button activation key (Enter or Space).
    KeyUp(NavigationKey),
    Move(Point),
    /// The pointer left the input window (WM_MOUSELEAVE).
    Leave,
    Down(Point, Gesture),
    Up(Point),
    CaptureLost,
    OutsideDown,
    Wheel {
        point: Point,
        delta: i32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum StageEvent {
    HostAlertShown(Arc<str>),
    AlertEnded(AlertId, u64, AlertEndReason),
    TransientExpanded(ActivityId),
    TransientEnded(ActivityId),
    UndeclaredChannel(ChannelId),
    Click {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        /// 普通按钮无参数，开关请求切换到指定状态。
        toggle: Option<bool>,
    },
    ButtonHold {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        hold: ButtonHold,
        repeat: Option<ButtonRepeat>,
    },
    SliderCommit {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        value: f32,
    },
    Placements(Vec<DetachedGroup>),
    Menu(MenuAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Form {
    Compact(CompactKind, u32),
    Minimal,
    Overflow(usize),
    Selector,
    Expanded(ExpandedSize),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LayoutKey {
    owner: Owner,
    form: Form,
    omit: Option<ExpandedSize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flight {
    Queued,
    Restoring,
    Parked,
    Release,
    Drag,
}
struct Park {
    members: Vec<ActivityId>,
    reservation: u64,
    requested: Option<(Viewport, Placement)>,
    flight: Flight,
    order: u64,
    center: Point,
    size: Size,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub blob: BlobId,
    pub owner: Option<Owner>,
    /// 开关复用按钮的命中与按压，额外记录请求值。
    pub button: Option<(NodeId, ViewPath)>,
    pub toggle: Option<bool>,
    pub slider: Option<(NodeId, ViewPath)>,
    /// 不可用控件和换入中的提醒控件挡住下层单击，仍允许宿主的拖动和右键手势。
    pub blocked: bool,
}
impl Hit {
    fn control(&self) -> Option<&(NodeId, ViewPath)> {
        self.button.as_ref().or(self.slider.as_ref())
    }

    fn alert_action(&self, arbiter: &Arbiter) -> Option<&AlertId> {
        let Owner::Alert(id) = self.owner.as_ref()? else {
            return None;
        };
        (self.control().is_none() && arbiter.alert(id)?.0.clickable).then_some(id)
    }

    fn same_target(&self, other: &Self) -> bool {
        self.blob == other.blob
            && self.owner == other.owner
            && self.blocked == other.blocked
            && self.slider.is_some() == other.slider.is_some()
            && self.toggle.is_some() == other.toggle.is_some()
            && match (self.control(), other.control()) {
                (Some((a, pa)), Some((b, pb))) => a == b && pa.same_scope(pb),
                (None, None) => true,
                _ => false,
            }
    }
}
impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        // 外部状态改变时保留键盘焦点，但旧按压不能反向切换新状态。
        self.toggle == other.toggle && self.same_target(other)
    }
}
#[derive(Clone, Copy)]
struct PeekOrigin {
    width: f32,
    slot: Rect,
}

struct Press {
    hit: Hit,
    clickable: bool,
    origin: Point,
    gesture: Gesture,
}
struct SliderCapture {
    hit: Hit,
    dragging: bool,
}
struct Drag {
    id: GroupId,
    members: Vec<ActivityId>,
    grab: Point,
    minimal: bool,
}

#[derive(PartialEq)]
struct SegmentPlan {
    owner: Owner,
    layout: Arc<Layout>,
    form: Form,
    rect: Rect,
    accent: Color,
}

#[derive(PartialEq)]
struct Target {
    id: BlobId,
    stack_depth: u8,
    segments: Vec<SegmentPlan>,
    rect: Rect,
    radius: f32,
    /// Screen-space destination inside the anchor, also used for generation.
    origin: Option<Rect>,
    absorbed: bool,
    anchor: bool,
    z: (u8, u64),
    stroke: Option<Color>,
}

pub struct Stage<M> {
    measurer: M,
    viewport: Viewport,
    arbiter: Arbiter,
    motion_policy: ReducedMotionPolicy,
    system_reduced: bool,
    reduced: bool,
    idle_visible: bool,
    /// 偏好窗口指定静态预览；桌面单元仍按可用宽度决定呈现。
    preview: Option<Presentation>,
    /// 临时窗口以首发指针为锚点，保持独立的工作区和 DPI。
    pin: Option<(ActivityId, Point)>,
    cache: HashMap<LayoutKey, Arc<Layout>>,
    more: Arc<Layout>,
    placements: BTreeMap<GroupId, DetachedGroup>,
    parks: BTreeMap<GroupId, Park>,
    order: u64,
    bodies: Vec<Body>,
    content: Content,
    frame: Frame,
    events: Vec<StageEvent>,
    presentations: Presentations,
    cursor: Option<Point>,
    hover: Option<Hit>,
    hover_at: Option<Duration>,
    pressed: Option<Press>,
    button_press: Option<ButtonPress>,
    slider: Option<SliderCapture>,
    scroll_drag: Option<(f32, f32)>,
    bookmark: Option<scroll::Bookmark>,
    pending_scroll: Option<scroll::Pending>,
    drag: Option<Drag>,
    menu: Option<Menu>,
    inbox: inbox::Inbox,
    selector: Option<Selector>,
    navigation: Option<Navigation>,
    collapse_at: Option<Duration>,
    manual_hidden: bool,
    fullscreen_hide_enabled: bool,
    fullscreen_hidden: bool,
    /// Opposite desktop edge and its confirmation time. While disabled it is
    /// remembered for re-enabling the policy, without scheduling a wake.
    fullscreen_edge: Option<(bool, Duration)>,
    wheel_delta: i64,
    wheel_at: Duration,
    stationary_wheel: bool,
    dirty: bool,
    last_targets: Vec<Target>,
    focus: HashMap<Anchor, ActivityId>,
    /// 单元收缩或按钮触发展开体换档时，保留锚点和静止指针的原点击位置。
    stationary_click: Option<(BlobId, Point)>,
    departing: Option<Anchor>,
    density_hover: Option<(BlobId, Owner)>,
    peek_origin: Option<PeekOrigin>,
    now: Duration,
}

impl<M: TextMeasurer> Stage<M> {
    pub fn new(viewport: Viewport, reduced_motion: bool, measurer: M) -> Self {
        let mut s = Self {
            more: Arc::new(layout::more(&measurer)),
            measurer,
            viewport,
            arbiter: Arbiter::default(),
            motion_policy: ReducedMotionPolicy::System,
            system_reduced: reduced_motion,
            reduced: reduced_motion,
            idle_visible: true,
            preview: None,
            pin: None,
            cache: HashMap::new(),
            placements: BTreeMap::new(),
            parks: BTreeMap::new(),
            order: 0,
            bodies: Vec::new(),
            content: Content::default(),
            frame: Frame::default(),
            // 首次呈现使用已有槽位，动画帧不为回执分配内存。
            events: Vec::with_capacity(1),
            presentations: Presentations::default(),
            cursor: None,
            hover: None,
            hover_at: None,
            pressed: None,
            button_press: None,
            slider: None,
            scroll_drag: None,
            bookmark: None,
            pending_scroll: None,
            drag: None,
            menu: None,
            inbox: inbox::Inbox::default(),
            selector: None,
            navigation: None,
            collapse_at: None,
            manual_hidden: false,
            fullscreen_hide_enabled: true,
            fullscreen_hidden: false,
            fullscreen_edge: None,
            wheel_delta: 0,
            wheel_at: Duration::ZERO,
            stationary_wheel: false,
            dirty: true,
            last_targets: Vec::new(),
            focus: HashMap::new(),
            stationary_click: None,
            departing: None,
            density_hover: None,
            peek_origin: None,
            now: Duration::ZERO,
        };
        s.sync(None);
        s
    }
    pub fn arbiter(&self) -> &Arbiter {
        &self.arbiter
    }
    pub fn frame(&self) -> &Frame {
        &self.frame
    }
    /// 宿主在归还键盘焦点前确认交接意图；实际开窗请求仍由 drain_events 分发。
    pub fn preferences_pending(&self) -> bool {
        self.events
            .iter()
            .any(|e| matches!(e, StageEvent::Menu(MenuAction::Preferences(_))))
    }
    pub fn drain_events(&mut self) -> impl Iterator<Item = StageEvent> + '_ {
        self.events.drain(..)
    }
    /// The Activity's Presentation in the current layout target, before motion settles.
    pub fn presentation(&self, id: &ActivityId) -> Option<Presentation> {
        self.presentations.get(id)
    }
    /// Net changes since the previous drain. Losing visibility yields `None`.
    /// Unloading a plugin discards its pending changes. Dropping the iterator drains the batch.
    pub fn drain_presentations(
        &mut self,
    ) -> impl Iterator<Item = (ActivityId, Option<Presentation>)> + '_ {
        self.presentations.drain()
    }
    pub fn capturing(&self) -> bool {
        self.drag.is_some() || self.slider.is_some() || self.turning_page()
    }
    /// 鼠标操作不激活输入窗，只向前台借用 Esc 取消当前交互。
    pub fn needs_escape(&self) -> bool {
        self.is_transient() && !self.arbiter.decision().dock.is_empty()
            || (self.more_open() || self.inbox_open()) && !self.navigating() && !self.menu_open()
            || self.slider.is_some()
            || self.turning_page()
            || self.holding_pointer()
    }
    /// Win32 按下即捕获；抢占可能在达到起拖阈值前就取消手势。
    pub fn pointer_captured(&self) -> bool {
        self.pressed.is_some()
            || self.capturing()
            || self.menu.as_ref().is_some_and(Menu::pointer_pressed)
    }
    /// 退场中的背景仍需独立裁剪，直至最后一层淡出。
    pub fn has_background(&self, id: &BlobId) -> bool {
        self.content.has_background(id)
    }
    pub fn draw_commands<'a>(&'a self, mut draw: impl FnMut(DrawCommand<'a>)) {
        for b in &self.frame.blobs {
            if let Some(body) = self.body(&b.id) {
                self.content.draw(body, self.reduced, &mut draw);
            }
        }
    }
    /// Draw just this frame's cluster, from its lowest to highest Z slot.
    pub fn draw_cluster<'a>(&'a self, cluster: &Cluster, mut draw: impl FnMut(DrawCommand<'a>)) {
        for &i in cluster.blobs() {
            if let Some(body) = self.frame.blobs.get(i).and_then(|b| self.body(&b.id)) {
                self.content.draw(body, self.reduced, &mut draw);
            }
        }
    }
    fn body(&self, id: &BlobId) -> Option<&Body> {
        self.bodies.iter().find(|b| &b.id == id)
    }
    fn body_mut(&mut self, id: &BlobId) -> Option<&mut Body> {
        self.bodies.iter_mut().find(|b| &b.id == id)
    }

    pub fn handle(&mut self, input: Input, at: Duration) {
        // 同一批次中先应用松手、抢占和换代，再由宿主的 expire 处理仍有效的长按。
        self.expire_scene(at);
        let now = self.now;
        if self.transient_input(&input) {
            return;
        }
        if self.button_input(&input, at) || self.slider_input(&input) || self.page_input(&input) {
            self.collect_notices();
            return;
        }
        if self.menu_open() && self.menu_input(&input)
            || self.more_open() && self.more_input(&input)
        {
            self.collect_notices();
            return;
        }
        let pointer_changed = matches!(
            input,
            Input::Move(_)
                | Input::Down(..)
                | Input::Leave
                | Input::OutsideDown
                | Input::CaptureLost
                | Input::Up(_)
                | Input::Hidden(_)
        );
        match input {
            Input::Command(command @ HostCommand::UpdateTransient(_)) => {
                self.arbiter.command(command, now);
            }
            Input::Command(command) => {
                let owner = match &command {
                    HostCommand::Upsert(a)
                    | HostCommand::Transient(a)
                    | HostCommand::UpdateTransient(a) => Owner::Activity(a.id.clone()),
                    HostCommand::End(id) => Owner::Activity(id.clone()),
                    HostCommand::Alert(a) => Owner::Alert(a.id.clone()),
                    HostCommand::Dismiss(id) => Owner::Alert(id.clone()),
                };
                self.cache.retain(|k, _| k.owner != owner);
                // 按下和松手之间替换的整条提醒可能已指向另一个会话。
                if matches!(owner, Owner::Alert(_)) {
                    self.pressed.take_if(|p| {
                        p.hit.owner.as_ref() == Some(&owner) && p.hit.control().is_none()
                    });
                }
                // 拒绝提交时插件可以原值回传；即使布局完全相同也要恢复权威值。
                self.content.restore_sliders(&owner);
                if self.concealed() {
                    self.content.forget_owner(&owner);
                }
                if let HostCommand::Upsert(snapshot) = command {
                    self.arbiter.upsert(snapshot);
                } else {
                    self.arbiter.command(command, now);
                }
                self.update_parking();
                self.sync(None);
            }
            Input::Configure(plugin, p) => {
                self.wheel_delta = 0;
                self.arbiter.apply_policy(plugin, p);
                self.update_parking();
                self.sync(None);
            }
            Input::Unload(plugin) => {
                self.presentations.forget(&plugin);
                self.arbiter.unload(&plugin, now);
                self.update_parking();
                self.sync(None);
            }
            Input::Reload(plugin) => {
                self.arbiter.reload(&plugin, now);
                self.sync(None);
            }
            Input::Restore(group) => {
                self.restore_group(group);
                self.update_parking();
                self.sync(None);
            }
            Input::ReturnToDock(id) => self.return_to_dock(id),
            Input::ReturnMembers(members) => self.return_members(members),
            Input::PruneMembers(members) => self.prune_members(members),
            Input::MonitorPolicy(_) | Input::Scale(_) | Input::Hotkey(_) => {}
            Input::Viewport(viewport) => {
                if self.viewport.monitor.y != viewport.monitor.y {
                    // The top bleed can change even when every target stays in place.
                    for body in &mut self.bodies {
                        body.dirty = true;
                    }
                    self.dirty = true;
                }
                self.viewport = viewport;
                if let Some(menu) = &mut self.menu {
                    menu.place(viewport.work, self.cursor);
                    self.dirty = true;
                }
                self.cache.clear();
                self.update_parking();
                self.sync(None);
            }
            Input::ReducedMotion(reduced) => {
                self.system_reduced = reduced;
                self.set_reduced_motion(self.motion_policy.effective(reduced), now);
            }
            Input::ReducedMotionPolicy(policy) => {
                self.motion_policy = policy;
                self.set_reduced_motion(policy.effective(self.system_reduced), now);
            }
            Input::Hidden(hidden) => {
                self.manual_hidden = hidden;
                self.update_visibility();
            }
            Input::Fullscreen(full) => {
                if full == self.fullscreen_hidden {
                    self.fullscreen_edge = None;
                } else {
                    self.fullscreen_edge.get_or_insert_with(|| {
                        (full, now.saturating_add(Duration::from_millis(150)))
                    });
                }
            }
            Input::FullscreenHide(enabled) => {
                self.fullscreen_hide_enabled = enabled;
                self.update_visibility();
            }
            Input::IdleVisible(visible) => {
                if self.idle_visible != visible {
                    self.last_targets.clear();
                }
                self.idle_visible = visible;
                self.sync(None);
            }
            Input::BeginNavigation => self.begin_navigation(),
            Input::EndNavigation => {
                if self.navigating() || self.menu_open() || self.inbox_open() {
                    self.exit_interaction();
                    self.close();
                }
            }
            Input::CancelInteraction | Input::Key(NavigationKey::Escape) if self.inbox_open() => {
                self.exit_interaction();
                self.close();
            }
            Input::CancelInteraction => self.exit_interaction(),
            Input::Key(key) => self.navigation_key(key, at),
            Input::KeyUp(_) => {}
            Input::Move(p) => self.pointer_move(p),
            Input::Leave => self.leave(),
            Input::Down(p, gesture) => {
                self.wheel_delta = 0;
                self.pointer_move(p);
                if self.hover.is_none() {
                    self.close();
                } else if let Some(hit) = self.hover.as_ref().filter(|h| self.allows_input(h.blob))
                {
                    if gesture == Gesture::Left && hit.slider.is_some() {
                        self.slider = Some(SliderCapture {
                            hit: hit.clone(),
                            dragging: false,
                        });
                        self.hold_reading();
                        self.scrub_slider(p);
                        self.feedback();
                        return;
                    }
                    let hit = hit.clone();
                    if gesture == Gesture::Left {
                        self.begin_button_press(&hit, None, at);
                    }
                    self.pressed = Some(Press {
                        clickable: gesture == Gesture::Right
                            || !hit.blocked && self.alert_ready(&hit),
                        hit,
                        origin: p,
                        gesture,
                    });
                    self.feedback();
                }
            }
            Input::Up(p) => {
                self.pointer_move(p);
                if self.holding_pointer() {
                    self.release_button(at);
                } else {
                    self.release(true);
                }
            }
            Input::CaptureLost => self.release(false),
            Input::OutsideDown => {
                self.exit_interaction();
                self.leave();
                self.close();
            }
            Input::Wheel { point, delta } => {
                self.pointer_move(point);
                let free = !self.capturing() && self.pressed.is_none();
                // 精密滚轮按真实增量阅读，不能用切岛的节流和半格余量。
                if free && self.scroll_at(point).is_some() {
                    self.scroll_by(-(delta as f32) / 120. * 3., false);
                } else if free
                    && now >= self.wheel_at
                    && self.arbiter.allows_anchor_click()
                    && let Some(blob) = self.hover.as_ref().map(|h| h.blob)
                    && (matches!(blob, BlobId::Anchor(_)) || self.inbox_open() || self.has_pages())
                {
                    // 展开体只吞掉落在自身的滚轮。先节流再累积，避免被忽略的半格抵消下一格。
                    self.wheel_delta += i64::from(delta);
                    if self.wheel_delta.abs() >= 120 {
                        let reverse = self.wheel_delta < 0;
                        self.wheel_delta %= 120;
                        match blob {
                            BlobId::Anchor(Anchor::More(_)) => self.scroll_more(reverse),
                            BlobId::Anchor(anchor) => self.rotate(anchor, reverse),
                            BlobId::Expanded(_) => {
                                self.wheel_at = now.saturating_add(WHEEL_INTERVAL);
                                if self.inbox_open() {
                                    self.scroll_inbox(reverse);
                                } else {
                                    self.turn_page(reverse);
                                }
                            }
                        }
                    }
                }
            }
        }
        if pointer_changed {
            self.update_density();
        }
        self.collect_notices();
    }

    fn collect_notices(&mut self) {
        self.events
            .extend(self.arbiter.drain_notices().map(|n| match n {
                Notice::AlertEnded(id, revision, reason) => {
                    StageEvent::AlertEnded(id, revision, reason)
                }
                Notice::TransientEnded(id) => StageEvent::TransientEnded(id),
                Notice::UndeclaredChannel(c) => StageEvent::UndeclaredChannel(c),
            }));
    }
    fn set_reduced_motion(&mut self, reduced: bool, now: Duration) {
        if self.reduced == reduced {
            return;
        }
        // Capture the last drawn migration before removing its parent transforms.
        self.content.reduce(reduced, &self.bodies);
        self.reduced = reduced;
        if reduced && let Some(menu) = &mut self.menu {
            menu.reduce(self.cursor);
        }
        for body in &mut self.bodies {
            if reduced {
                body.remove_motion_effects();
            }
            body.dirty = true;
            body.content_revision = body.content_revision.wrapping_add(1);
        }
        self.dirty |= !self.frame.blobs.is_empty();
        self.sync_content(None, Some(now), None);
    }

    fn update_visibility(&mut self) {
        let visibility = if self.manual_hidden {
            Visibility::Paused
        } else if self.fullscreen_hide_enabled && self.fullscreen_hidden {
            Visibility::Fullscreen
        } else {
            Visibility::Visible
        };
        if visibility == self.arbiter.visibility() {
            return;
        }
        self.last_targets.clear();
        if visibility != Visibility::Visible {
            self.button_press = None;
            self.exit_interaction();
            self.release(false);
            self.stationary_click = None;
            self.hover = None;
            self.hover_at = None;
            self.collapse_at = None;
            self.pressed = None;
        }
        self.arbiter.set_visibility(visibility, self.now);
        self.sync(None);
    }
    fn close(&mut self) {
        self.button_press = None;
        self.pressed = None;
        self.stationary_click = None;
        self.collapse_at = None;
        self.arbiter.close(self.now);
        self.sync(None);
    }
    fn animation_start(&self) -> Option<Duration> {
        if self.concealed() {
            return None;
        }
        self.content
            .deadline(self.arbiter.hidden())
            .into_iter()
            .chain(
                self.bodies
                    .iter()
                    .filter(|b| !self.arbiter.hidden() || b.id.fullscreen_visible())
                    .filter_map(|b| b.wait_shape),
            )
            .min()
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        [
            self.pending_scroll.as_ref().map(|_| self.now),
            self.arbiter.next_deadline(),
            self.button_press.as_ref().and_then(|p| p.next),
            self.animation_start().filter(|at| *at > self.now),
            // An empty Expanded surface has no hover paint. Remember its entry time for
            // the next Button without waking the UI solely to clear the debounce.
            self.hover_at.filter(|_| {
                self.hover.as_ref().is_some_and(|h| {
                    h.control().is_some() || !matches!(h.blob, BlobId::Expanded(_))
                })
            }),
            self.collapse_at,
            self.fullscreen_edge
                .filter(|_| self.fullscreen_hide_enabled)
                .map(|(_, at)| at),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// One-shot leave deadline for the user's expanded Activity.
    pub fn collapse_deadline(&self) -> Option<Duration> {
        self.collapse_at
    }

    /// Reconcile window ownership and the current pointer before expiring a leave
    /// deadline. The pointer may have returned while the host was asleep.
    pub fn sample_pointer(&mut self, point: Option<Point>, now: Duration) {
        if self
            .menu
            .as_ref()
            .is_some_and(|menu| menu.keyboard_selection)
        {
            // The input region can move under a stationary pointer during entry.
            // Only a subsequent physical move transfers row selection to the pointer.
            self.cursor = point;
            return;
        }
        if self.cursor != point {
            if self.collapse_at.is_some() && point.is_some_and(|p| self.keeps_user_expansion(p)) {
                self.collapse_at = None;
            }
            self.handle(point.map_or(Input::Leave, Input::Move), now);
        }
    }

    pub fn expire(&mut self, now: Duration) {
        self.expire_scene(now);
        self.expire_button(None);
        // 远跳只在消息泵有工作时补一段，不能让帧采样触发排版。
        if let Some(pending) = self.pending_scroll.take() {
            self.position_scroll(pending.target, false);
        }
    }

    fn expire_scene(&mut self, now: Duration) {
        self.now = self.now.max(now);
        let now = self.now;
        if self.arbiter.next_deadline().is_some_and(|at| at <= now) {
            self.arbiter.expire(now);
            self.update_parking();
            self.sync(None);
        }
        if let Some((full, at)) = self.fullscreen_edge
            && at <= now
        {
            self.fullscreen_edge = None;
            self.fullscreen_hidden = full;
            self.update_visibility();
        }
        if self.collapse_at.is_some_and(|at| at <= now) {
            self.collapse_at = None;
            if !self.cursor.is_some_and(|p| self.keeps_user_expansion(p)) {
                self.close();
            }
        }
        if self.hover_at.is_some_and(|at| at <= now) {
            self.hover_at = None;
            self.track_pointer();
            self.feedback();
            self.update_density();
        }
    }

    /// The Island is Hidden with no fullscreen exception to display.
    pub fn concealed(&self) -> bool {
        self.arbiter.hidden() && self.arbiter.decision().expanded.is_none()
    }

    /// Finish a Hidden transition when the compositor cannot present its remaining
    /// frames. The next reveal starts from Hidden, including a permitted Alert.
    pub fn settle_occluded_hidden(&mut self) {
        if self.concealed() {
            for body in &mut self.bodies {
                body.hidden.snap(0.);
            }
            self.discard_expansion();
            self.rebuild_frame(0.);
            self.dirty = false;
        }
    }

    fn rebuild_frame(&mut self, dt: f32) {
        // A split or a disappearing Blob changes the old surface too. Carry its
        // pending paint to the surviving members before rebuilding the cluster list.
        for cluster in &self.frame.clusters {
            if cluster.blobs().len() > 1
                && cluster
                    .blobs()
                    .iter()
                    .any(|&i| self.body(&self.frame.blobs[i].id).is_none_or(|b| b.dirty))
            {
                for &i in cluster.blobs() {
                    if let Some(b) = self
                        .bodies
                        .iter_mut()
                        .find(|b| b.id == self.frame.blobs[i].id)
                    {
                        b.dirty = true;
                    }
                }
            }
        }
        let fullscreen_alert = self.arbiter.hidden() && self.arbiter.decision().expanded.is_some();
        self.frame
            .rebuild(&self.bodies, self.reduced, fullscreen_alert);
        let concealed = self.concealed();
        let can_cycle = !concealed && !self.reduced && self.preview.is_none();
        self.content.cycling = false;
        for c in &mut self.frame.clusters {
            let mut settled = true;
            let mut raster_stable = true;
            let mut dirty = false;
            // 同簇共用液桥遮罩，只检查合成在整簇上方的不透明 Blob。
            let top = *c.blobs().last().expect("簇内至少有一个 Blob");
            for &i in c.blobs() {
                let id = &self.frame.blobs[i].id;
                let b = self
                    .bodies
                    .iter_mut()
                    .find(|b| &b.id == id)
                    .expect("frame Blob has a Body");
                // 只看决定光栅原点的轴，正文滚动或按钮悬停不能让整个簇切回亚像素。
                raster_stable &= b.geom.x.is_settled()
                    && b.geom.y.is_settled()
                    && b.geom.height.is_settled()
                    && b.scale.is_settled()
                    && b.hidden.is_settled()
                    && b.nudge.is_settled();
                settled &= if concealed {
                    b.hidden.is_settled()
                } else {
                    b.settled() && self.content.blob_settled(id, self.now)
                };
                // 仅刷新有可见循环的簇。外形弹簧仍能落位，保持静止吸附与交换链复用。
                if can_cycle
                    && self.content.cycle_visible(
                        b,
                        &self.frame.blobs[top + 1..],
                        self.viewport.monitor,
                        dt,
                    )
                {
                    self.content.cycling = true;
                    b.invalidate_content();
                }
                self.frame.blobs[i].content_revision = b.content_revision;
                dirty |= b.dirty;
            }
            c.settled = settled;
            c.raster_stable = raster_stable;
            c.dirty = dirty || !settled;
        }
    }

    /// Settled motion can coexist with a one-shot deadline (e.g. a paused layout before entry).
    pub fn is_settled(&self) -> bool {
        if self.concealed() {
            return self.bodies.iter().all(|b| b.hidden.is_settled());
        }
        self.menu.as_ref().is_none_or(Menu::settled)
            && self.navigation.as_ref().is_none_or(Navigation::settled)
            && self.animation_start().is_none_or(|at| at > self.now)
            && self.content.settled(self.arbiter.hidden())
            && self
                .bodies
                .iter()
                .filter(|b| !self.arbiter.hidden() || b.id.fullscreen_visible())
                .all(Body::settled)
    }

    /// Returns true exactly when the host has a frame to present. No allocation or
    /// text measurement is needed to sample a frame of an established animation.
    pub fn advance(&mut self, dt: f32, now: Duration) -> bool {
        self.expire_scene(now);
        self.expire_button(None);
        if !self.dirty && self.is_settled() {
            return false;
        }
        if let Some(menu) = &mut self.menu {
            menu.advance(dt, self.reduced, self.cursor);
        }
        if let Some(nav) = &mut self.navigation {
            nav.advance(dt, self.reduced);
        }
        if let Some(anchor) = self.departing {
            let waiting = self
                .body(&BlobId::Anchor(anchor))
                .zip(self.body(&BlobId::Expanded(anchor)))
                .is_some_and(|(source, dest)| {
                    self.content.crosses_anchor(source, dest, self.reduced)
                });
            if !waiting {
                self.departing = None;
            }
        }
        let departure = self.departing.and_then(|a| {
            self.body(&BlobId::Expanded(a))
                .map(|b| (a, b.axes(self.reduced)[0]))
        });
        for b in &mut self.bodies {
            let content_moving = !self.content.blob_settled(&b.id, self.now);
            if content_moving {
                b.content_revision = b.content_revision.wrapping_add(1);
            }
            b.dirty |= !b.settled() || content_moving;
            let fading_ink = if self.reduced && content_moving {
                self.content.fading_ink(b)
            } else {
                None
            };
            let waiting = self.departing.is_some_and(|a| b.id == BlobId::Anchor(a));
            b.geom.hold_horizontal(waiting);
            for slot in &mut b.segments {
                slot.geom.hold_horizontal(waiting);
            }
            b.advance(dt, self.reduced, self.now, fading_ink);
            // 降动效的宽高弹簧可能先触及限速，按实时尺寸贴边，避免旧胶囊从展开体后露出。
            if self.reduced
                && let Some((_, origin)) = self.pin
                && matches!(b.id, BlobId::Expanded(_))
                && !b.geom.settled()
            {
                let size = Size::new(b.geom.width.value, b.geom.height.value);
                let center = transient::place(self.viewport, origin, size).midpoint();
                b.geom.x.value = center.x;
                b.geom.y.value = center.y;
            }
        }
        self.content
            .advance(dt, self.now, self.reduced, &self.bodies, departure);
        scene::bridges(&mut self.bodies, self.reduced, dt);
        self.finish_flights();
        self.bodies.retain(|b| {
            b.presence != Presence::Retiring
                || !b.settled()
                || b.opacity.value != 0.
                || self.reduced && !self.content.blob_settled(&b.id, self.now)
        });
        if self.concealed() && self.bodies.iter().all(|b| b.hidden.is_settled()) {
            self.discard_expansion();
        }
        self.rebuild_frame(dt);
        self.record_alert_frame();
        for b in &mut self.bodies {
            b.dirty = false;
        }
        self.dirty = false;
        // 重排中的轨道仍会经过静止指针；用本帧几何续接预览，松手时不会跳位。
        if self.slider.is_some()
            && let Some(p) = self.cursor
        {
            self.scrub_slider(p);
        } else {
            self.track_pointer();
        }
        true
    }
}
