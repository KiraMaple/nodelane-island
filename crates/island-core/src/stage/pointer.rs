use super::*;

impl Press {
    fn reached_drag_threshold(&self, p: Point) -> bool {
        // 两端像素中心各自舍入到 f32 DIP，差值可能少一个坐标末位；只在起拖判定时补偿。
        let delta = |a: f32, b: f32| {
            let magnitude = a.abs().max(b.abs());
            (a - b).abs() + (magnitude.next_up() - magnitude)
        };
        delta(self.origin.x, p.x).hypot(delta(self.origin.y, p.y)) >= 4.
    }
}

impl<M: TextMeasurer> Stage<M> {
    pub(super) fn allows_input(&self, blob: BlobId) -> bool {
        matches!(blob, BlobId::Expanded(_)) || self.arbiter.allows_anchor_click()
    }

    /// 用同一帧的轮廓与可见控件命中，后绘制的控件优先。
    pub fn hit_test(&self, p: Point) -> Option<Hit> {
        let b = self.frame.hit(p)?;
        // prominent 的锚点仍属于 Island，不能把它当成外部点击，也不能命中普通单元或按钮。
        if !self.allows_input(b.id)
            || b.id.more() && (!self.more_ready(b.id) || b.contour.sdf(p) > 0.)
        {
            return Some(Hit {
                blob: b.id,
                owner: None,
                button: None,
                toggle: None,
                slider: None,
                blocked: false,
            });
        }
        let mut button = None;
        let mut toggle = None;
        let mut slider = None;
        let mut blocked = false;
        let mut owner = b.owner.clone();
        if matches!(b.id, BlobId::Anchor(_))
            && let Some(body) = self.body(&b.id)
            && body.segments.len() > 1
        {
            let slot = self
                .segments(&b.id)
                .filter(|s| {
                    // The closed Segment retains its seam as the collapse hit target.
                    let r = if s.rect.width < 4. {
                        Rect::around(s.rect.midpoint(), Size::new(4., 26.))
                    } else {
                        s.rect
                    };
                    r.contains(p.x, p.y)
                })
                .min_by_key(|s| {
                    (
                        !matches!(s.owner, Owner::Overflow(Anchor::Dock) | Owner::Inbox),
                        s.rect.width >= 4.,
                    )
                });
            owner = slot.map(|s| s.owner.clone());
        }
        // 重排时正文的按钮可能经过三点入口，入口内始终由宿主接管。
        if !matches!(owner, Some(Owner::Overflow(_)))
            && !(b.id.dock() && (self.is_transient() || owner == Some(Owner::Inbox)))
            && let Some(body) = self.body(&b.id)
        {
            self.content.visit(body, self.reduced, true, |cmd| {
                if (cmd.blocks_input || cmd.interactive && cmd.paint.interactive())
                    && cmd.paint.control_contains(cmd.rect, cmd.radius, p)
                {
                    owner = Some(cmd.owner.clone());
                    blocked = cmd.blocks_input;
                    toggle = cmd.paint.toggle_request().filter(|_| !blocked);
                    let action = (!blocked).then(|| (cmd.node.clone(), cmd.path.clone()));
                    (button, slider) = if matches!(cmd.paint, Paint::Slider(_)) {
                        (None, action)
                    } else {
                        (action, None)
                    };
                }
            });
        }
        Some(Hit {
            blob: b.id,
            owner,
            button,
            toggle,
            slider,
            blocked,
        })
    }

    pub(super) fn feedback(&mut self) {
        // 离开、越过起拖阈值或被抢占即撤销计时，回到原位也不能续按。
        if self.holding_pointer() && self.pressed.as_ref().is_none_or(|p| !p.clickable) {
            self.button_press = None;
            self.pressed = None;
        }
        let hovered = self.hover.as_ref().filter(|h| {
            self.hover_at.is_none()
                && self.drag.is_none()
                && self.stationary_click.is_none_or(|(id, _)| id != h.blob)
        });
        let pressed = self
            .pressed
            .as_ref()
            .filter(|p| p.clickable && p.gesture != Gesture::Right)
            .map(|p| &p.hit)
            .filter(|h| h.slider.is_none() && self.hover.as_ref() == Some(*h))
            .or_else(|| {
                self.button_press
                    .as_ref()
                    .filter(|p| p.key.is_some())
                    .map(|p| &p.hit)
            })
            .or_else(|| self.slider.as_ref().filter(|s| s.dragging).map(|s| &s.hit));
        fn button(hit: &Hit) -> Option<(&BlobId, &Owner, &NodeId)> {
            Some((&hit.blob, hit.owner.as_ref()?, &hit.control()?.0))
        }
        self.content.feedback(
            hovered.and_then(button),
            pressed.and_then(button),
            self.reduced,
        );
        let anchor_click = self.arbiter.allows_anchor_click();
        for b in self
            .bodies
            .iter_mut()
            .filter(|b| b.presence != Presence::Retiring)
        {
            let hover = anchor_click && hovered.is_some_and(|h| h.blob == b.id);
            let down =
                anchor_click && pressed.is_some_and(|h| h.blob == b.id && h.control().is_none());
            let dragging = self
                .drag
                .as_ref()
                .is_some_and(|d| b.id == BlobId::Anchor(Anchor::Detached(d.id)));
            b.micro = if down { Preset::PRESS } else { Preset::MICRO };
            let multi = b.segments.len() > 1;
            b.scale.target = if self.reduced {
                1.
            } else if dragging {
                1.04
            } else if b.in_expansion || multi {
                1.
            } else if down {
                0.96
            } else if hover {
                if b.owner.is_none() { 1.04 } else { 1.025 }
            } else {
                1.
            };
            let capsule =
                !multi && matches!(b.id, BlobId::Anchor(_)) && (!b.in_expansion || self.reduced);
            b.outline.target = f32::from(capsule && (hover || down && self.reduced));
            if self.reduced {
                b.surface_alpha.target = match (capsule && down, capsule && hover) {
                    (true, _) => f32::from(Color::SURFACE_PRESSED.a) / 255.,
                    (_, true) => f32::from(Color::SURFACE_HOVER.a) / 255.,
                    _ => 0.,
                };
            } else {
                b.surface_alpha.snap(0.);
            }
            for segment in &mut b.segments {
                let hit = |h: &Hit| {
                    // Detached Blob 的三点仅提示滚轮轮换，不响应单击。
                    anchor_click
                        && !matches!(segment.owner, Owner::Overflow(Anchor::Detached(_)))
                        && h.blob == b.id
                        && h.owner.as_ref() == Some(&segment.owner)
                };
                let down = multi && pressed.is_some_and(hit);
                segment.feedback.target = if down {
                    2.
                } else if multi && hovered.is_some_and(hit) {
                    1.
                } else {
                    0.
                };
                segment.scale.target = if down && !self.reduced { 0.96 } else { 1. };
            }
        }
    }

    /// A user-opened Activity stays open in the leave margin or at its original click.
    pub fn keeps_user_expansion(&self, p: Point) -> bool {
        self.menu_open()
            || self.navigating()
            || self.slider.is_some()
            || self.turning_page()
            || self.within_expanded(p)
            || self.at_stationary_click(p)
    }

    fn within_expanded(&self, p: Point) -> bool {
        let inside = |body: &Body| {
            body.contour(self.reduced)
                .rect()
                .outset(LEAVE_MARGIN)
                .contains(p.x, p.y)
        };
        if self.more_open() {
            return self.bodies.iter().any(|b| {
                b.presence == Presence::Live && (b.id.more() || b.id.dock()) && inside(b)
            });
        }
        self.bodies
            .iter()
            .find(|b| matches!(b.id, BlobId::Expanded(_)) && b.presence == Presence::Live)
            .is_some_and(|b| {
                inside(b)
                    || matches!(&b.id, BlobId::Expanded(a)
                    if self.body(&BlobId::Anchor(*a)).is_some_and(inside))
            })
    }

    pub(super) fn track_pointer(&mut self) {
        if self.menu_open() || self.slider.is_some() || self.turning_page() {
            return;
        }
        let Some(p) = self.cursor else {
            return;
        };
        let hit = self.hit_test(p);
        if let Some(press) = &mut self.pressed
            && Some(&press.hit) != hit.as_ref()
            && press.gesture != Gesture::Right
        {
            press.clickable = false;
        }
        let user_expanded = matches!(
            self.arbiter.decision().expanded,
            Some(Owner::Activity(_) | Owner::Overflow(_) | Owner::Inbox)
        );
        let reading = if user_expanded {
            self.keeps_user_expansion(p)
        } else {
            self.within_expanded(p)
        };
        let dock_expansion = self.bodies.iter().any(|b| {
            matches!(b.id, BlobId::Expanded(Anchor::Dock)) && b.presence == Presence::Live
        });
        self.arbiter.dock_hover(
            self.navigating()
                || self.more_open()
                || self.inbox_open()
                || hit.as_ref().is_some_and(|h| h.blob.dock())
                || dock_expansion && reading,
            self.now,
        );
        self.arbiter.banner_hover(
            self.navigating()
                || hit.as_ref().is_some_and(|h| {
                    matches!(h.blob, BlobId::Expanded(_))
                        && h.owner == self.arbiter.decision().expanded
                }),
            self.now,
        );
        if user_expanded && !self.is_transient() {
            if reading {
                self.collapse_at = None;
            } else {
                self.collapse_at
                    .get_or_insert(self.now.saturating_add(COLLAPSE_DELAY));
            }
        }
        if hit != self.hover {
            // Entry debounce belongs to the Blob, including when crossing Segments or Buttons.
            self.hover_at = hit.as_ref().and_then(|h| {
                if self.hover.as_ref().is_some_and(|old| old.blob == h.blob) {
                    self.hover_at
                } else {
                    // 滚轮不足一格的余量只属于本次进入的 Blob。
                    self.wheel_delta = 0;
                    self.stationary_wheel = false;
                    Some(self.now.saturating_add(HOVER_DELAY))
                }
            });
            self.hover = hit;
            self.feedback();
        }
    }

    pub(super) fn leave(&mut self) {
        self.cursor = None;
        self.hover = None;
        self.hover_at = None;
        if let Some(press) = &mut self.pressed
            && press.gesture != Gesture::Right
        {
            press.clickable = false;
        }
        if self.is_transient() || self.menu_open() || self.navigating() {
            self.hold_reading();
            self.feedback();
            return;
        }
        self.arbiter
            .dock_hover(self.more_open() || self.inbox_open(), self.now);
        self.arbiter.banner_hover(false, self.now);
        if matches!(
            self.arbiter.decision().expanded,
            Some(Owner::Activity(_) | Owner::Overflow(_) | Owner::Inbox)
        ) {
            self.collapse_at
                .get_or_insert(self.now.saturating_add(COLLAPSE_DELAY));
        } else {
            self.stationary_click = None;
        }
        self.feedback();
    }

    fn at_stationary_click(&self, p: Point) -> bool {
        self.stationary_click
            .is_some_and(|(_, origin)| origin.distance(p) < 2.)
    }

    pub(super) fn pointer_move(&mut self, p: Point) {
        if self.cursor != Some(p) {
            self.stationary_wheel = false;
        }
        if !self.at_stationary_click(p) {
            self.stationary_click = None;
        }
        self.cursor = Some(p);
        if let Some(d) = &self.drag {
            let id = d.id;
            let center = Point::new(p.x - d.grab.x, p.y - d.grab.y);
            if let Some(park) = self.parks.get_mut(&id) {
                park.center = center;
            }
            if let Some(b) = self.body_mut(&BlobId::Anchor(Anchor::Detached(id))) {
                b.geom.x.target = center.x;
                b.geom.y.target = center.y;
            }
        } else if self
            .pressed
            .as_ref()
            .is_some_and(|press| press.reached_drag_threshold(p))
        {
            self.lift(p);
        }
        self.track_pointer();
        self.feedback();
    }

    fn lift(&mut self, p: Point) {
        let press = self.pressed.as_mut().expect("threshold requires a press");
        press.clickable = false;
        let (hit, origin, gesture) = (press.hit.clone(), press.origin, press.gesture);
        let BlobId::Anchor(source) = hit.blob else {
            if gesture == Gesture::Left && (p.y - origin.y).abs() > (p.x - origin.x).abs() {
                self.begin_page_drag(origin, p);
            }
            return;
        };
        if self.is_transient() {
            return;
        }
        let Some(body) = self.body(&hit.blob) else {
            return;
        };
        if body.in_expansion || body.presence != Presence::Live {
            return;
        }
        let whole = match source {
            Anchor::Dock | Anchor::More(_) => {
                if gesture == Gesture::Right {
                    return;
                }
                false
            }
            Anchor::Detached(group) => {
                gesture != Gesture::Left || self.parks[&group].members.len() == 1
            }
        };
        let segment = self
            .segments(&hit.blob)
            .find(|s| Some(s.owner) == hit.owner.as_ref());
        let (members, rect, minimal) = if whole && let Anchor::Detached(group) = source {
            (
                self.placements
                    .get(&group)
                    .map_or_else(|| self.parks[&group].members.clone(), |p| p.members.clone()),
                body.geom.rect(),
                false,
            )
        } else if let Some(s) = segment
            && let Owner::Activity(id) = s.owner
        {
            (
                vec![id.clone()],
                if body.segments.len() == 1 {
                    body.geom.rect()
                } else {
                    s.rect
                },
                s.kind == SegmentKind::Minimal,
            )
        } else {
            return;
        };
        let center = rect.midpoint();
        let grab = Point::new(origin.x - center.x, origin.y - center.y);
        let group = if let Anchor::Detached(id) = source
            && whole
        {
            id
        } else {
            let id = self.new_group();
            let mut body = Body::new(
                BlobId::Anchor(Anchor::Detached(id)),
                BoxMotion::new(rect, rect.height.min(rect.width) * 0.5),
                1.,
            );
            body.bridge.target = Some(source);
            body.bridge.connected = true;
            self.bodies.push(body);
            id
        };
        self.order += 1;
        self.parks.insert(
            group,
            Park {
                members: members
                    .iter()
                    .filter(|id| self.arbiter.enabled(id))
                    .cloned()
                    .collect(),
                center: Point::new(p.x - grab.x, p.y - grab.y),
                size: Size::new(rect.width, rect.height),
                reservation: self.order,
                requested: None,
                flight: Flight::Drag,
                order: self.order,
            },
        );
        self.drag = Some(Drag {
            id: group,
            members,
            grab,
            minimal,
        });
        self.pressed = None;
        if hit.blob.more() {
            self.arbiter.close(self.now);
        }
        self.update_parking();
        self.sync(None);
    }

    fn drop_group(&mut self, drag: Drag) {
        let moving = BlobId::Anchor(Anchor::Detached(drag.id));
        let Some(body) = self.body(&moving) else {
            return;
        };
        let contour = body.contour(self.reduced);
        let center = body.geom.center();
        let target = body
            .bridge
            .target
            .filter(|_| body.bridge.connected)
            .filter(|a| {
                self.body(&BlobId::Anchor(*a))
                    .is_some_and(Body::accepts_drop)
            })
            .or_else(|| {
                self.bodies
                    .iter()
                    .filter(|b| b.id != moving && b.accepts_drop())
                    .filter(|b| {
                        if b.id.dock() {
                            self.dock_zone()
                        } else {
                            b.contour(self.reduced).rect().outset(16.)
                        }
                        .contains(center.x, center.y)
                    })
                    .min_by(|a, b| {
                        contour_gap(contour, a.contour(self.reduced))
                            .total_cmp(&contour_gap(contour, b.contour(self.reduced)))
                    })
                    .map(|b| *b.id.anchor())
            });
        let owners = self.owners(Anchor::Detached(drag.id));
        let (_, size) = self.capsule(Anchor::Detached(drag.id), owners, None);
        let others: Vec<_> = self
            .parks
            .iter()
            .filter(|(k, _)| **k != drag.id)
            .map(|(_, p)| Rect::around(p.center, p.size))
            .collect();
        let landing = if target.is_none() {
            clamp_outside(self.viewport, self.dock_zone(), center, size, &others)
        } else {
            None
        };
        self.remove_saved_members(&drag.members);
        if let Some(center) = landing {
            let placement = self.viewport.placement(center);
            let park = self.parks.get_mut(&drag.id).expect("drag has a Park");
            park.center = center;
            park.size = size;
            park.requested = Some((self.viewport, placement));
            park.flight = Flight::Release;
            self.placements.insert(
                drag.id,
                DetachedGroup {
                    members: drag.members,
                    placement,
                },
            );
        } else {
            let target = target.unwrap_or(Anchor::Dock);
            let drop_x = self.cursor.map_or(center.x, |p| p.x);
            let before = self
                .segments(&BlobId::Anchor(target))
                .find_map(|s| match s.owner {
                    Owner::Activity(id) if s.rect.midpoint().x > drop_x => Some(id.clone()),
                    _ => None,
                });
            self.parks.remove(&drag.id);
            match target {
                Anchor::Dock => self.arbiter.insert_in_dock(&drag.members, before.as_ref()),
                Anchor::More(_) => unreachable!("更多行不能接收合体"),
                Anchor::Detached(key) => {
                    let group = self
                        .placements
                        .get_mut(&key)
                        .expect("stationary target has a Placement");
                    let at = before
                        .and_then(|id| group.members.iter().position(|i| *i == id))
                        .unwrap_or(group.members.len());
                    group.members.splice(at..at, drag.members);
                }
            }
            self.body_mut(&moving).expect("drag has a Body").merge_into = Some(target);
        }
        self.update_parking();
        if let Some(Anchor::Detached(key)) = target
            && let Some(park) = self.parks.get_mut(&key)
            && let Some(saved) = self.placements.get_mut(&key)
        {
            saved.placement = self.viewport.placement(park.center);
            park.requested = Some((self.viewport, saved.placement));
        }
        self.publish_placements();
        self.sync(None);
    }

    pub(super) fn release(&mut self, click: bool) {
        // 合并的鼠标消息可能直到 Up 才第一次越过起拖阈值。
        if self.turning_page() {
            self.finish_page_drag(self.cursor.filter(|_| click));
            return;
        }
        if let Some(drag) = self.drag.take() {
            self.drop_group(drag);
            return;
        }
        if let Some(press) = self.pressed.take()
            && click
            && press.clickable
            && let Some(p) = self.cursor
            && let Some(hit) = self.hit_test(p)
        {
            if press.gesture == Gesture::Right {
                self.open_menu(hit, p, false);
                return;
            }
            if hit == press.hit {
                if hit.owner == Some(Owner::Overflow(Anchor::Dock))
                    && press.gesture != Gesture::Left
                {
                    self.feedback();
                    return;
                }
                self.activate_hit(hit, Some(p));
                return;
            }
        }
        self.feedback();
    }

    // 本体没有按钮墨迹，按下时须有本条提醒的内容达到与控件相同的可交互阈值。
    pub(super) fn alert_ready(&self, hit: &Hit) -> bool {
        if hit.alert_action(&self.arbiter).is_none() {
            return true;
        }
        let mut ready = false;
        if let Some(body) = self.body(&hit.blob) {
            self.content.visit(body, self.reduced, true, |cmd| {
                ready |= cmd.interactive && Some(cmd.owner) == hit.owner.as_ref();
            });
        }
        ready
    }

    pub(super) fn activate_hit(&mut self, hit: Hit, click_point: Option<Point>) {
        if hit.blocked || !self.allows_input(hit.blob) {
            return;
        }
        if hit.owner == Some(Owner::Inbox) {
            self.activate_inbox(hit, click_point);
            return;
        }
        let mut open_at = None;
        if let Some(id) = hit.alert_action(&self.arbiter) {
            // 借用带版本的结束回执，避免同 ID 更新后旧点击打开新的目标。
            self.arbiter.finish(id, AlertEndReason::Activated, self.now);
        } else if let (Some(owner), Some((node, path))) = (&hit.owner, hit.button) {
            // 分段选择沿用按钮路由，但调整值不代表处理完 Alert。
            let choice = matches!(node, NodeId::Stable(layout::Identity::Choice(..)));
            if choice && !self.content.can_select(owner, &node) {
                self.feedback();
                return;
            }
            if choice || hit.toggle.is_some() {
                self.arbiter.mark_adjusted(owner);
            }
            // 按钮回调可使展开体换档甚至翻到锚点另一侧。保护原点击点，只抑制移到
            // 指针下的锚点悬停，不打断仍在原位的按钮反馈。
            if let (Owner::Activity(_), BlobId::Expanded(anchor), Some(p)) =
                (owner, hit.blob, click_point)
            {
                self.stationary_click = Some((BlobId::Anchor(anchor), p));
            }
            self.events.push(StageEvent::Click {
                owner: owner.clone(),
                node,
                path,
                toggle: hit.toggle,
            });
            // 分段选择、开关和滑块都在原位调整，只有普通按钮确认并结束 Alert。
            if !choice
                && hit.toggle.is_none()
                && let Owner::Alert(id) = owner
            {
                self.arbiter.finish(id, AlertEndReason::User, self.now);
            }
        } else if matches!(hit.blob, BlobId::Anchor(_)) {
            match hit.owner {
                Some(Owner::Overflow(Anchor::Dock)) => {
                    self.toggle_more(click_point);
                    return;
                }
                Some(Owner::Activity(id)) => {
                    let before = self.arbiter.decision().expanded.clone();
                    if hit.blob.more() {
                        let seat = WheelSeat::Activity(id.clone());
                        self.arbiter.show_dock_seat(&seat, self.now);
                        self.focus_seat(Anchor::Dock, seat);
                    }
                    self.arbiter.click_activity(&id, self.now);
                    if self.arbiter.decision().expanded != before {
                        let opened =
                            matches!(self.arbiter.decision().expanded, Some(Owner::Activity(_)));
                        if opened {
                            open_at = click_point;
                        }
                        let multi = self.body_mut(&hit.blob).filter(|b| b.segments.len() > 1);
                        let keep_click = opened || multi.is_some();
                        if let Some(body) = multi {
                            for s in &mut body.segments {
                                s.feedback.snap(0.);
                            }
                            body.content_revision = body.content_revision.wrapping_add(1);
                            body.dirty = true;
                        }
                        self.stationary_click =
                            click_point.filter(|_| keep_click).map(|p| (hit.blob, p));
                    }
                }
                Some(Owner::Alert(id)) => self.arbiter.finish(&id, AlertEndReason::User, self.now),
                None if hit.blob.dock()
                    && matches!(self.arbiter.decision().expanded, Some(Owner::Alert(_))) =>
                {
                    // A blank anchor dismisses a banner. A prominent Alert
                    // waits for its own button, an outside click or its deadline.
                    self.close();
                }
                None if hit.blob.dock() && self.arbiter.decision().dock.is_empty() => {
                    let idle = self.arbiter.decision().expanded.is_none() && !self.arbiter.hidden();
                    self.arbiter.click_idle(self.now);
                    if idle
                        && self.arbiter.decision().dock.is_empty()
                        && !self.reduced
                        && let Some(b) = self.body_mut(&hit.blob)
                    {
                        b.scale_x.target = 1.05;
                    }
                }
                _ => {}
            }
        }
        self.sync_content(None, None, open_at);
    }
}
