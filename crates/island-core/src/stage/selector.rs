use super::*;

// Dock 和正在交接的展开体各占一位。
const MAX_ROWS: usize = scene::MAX_CLUSTER_BLOBS - 2;
const ROW_STEP: f32 = 34. + 6.;
const MORE: Owner = Owner::Overflow(Anchor::Dock);

#[derive(Default)]
pub(super) struct Selector {
    choices: Vec<ActivityId>,
    pub(super) top: usize,
    visible: usize,
}

impl Selector {
    pub(super) fn rows(&self) -> &[ActivityId] {
        &self.choices[self.top..self.top + self.visible]
    }
}

impl<M: TextMeasurer> Stage<M> {
    pub fn more_open(&self) -> bool {
        self.selector.is_some()
    }

    pub(super) fn more_ready(&self, id: BlobId) -> bool {
        self.body(&id)
            .is_some_and(|body| body.geom.height.value >= 32. && !self.content.more_moving(body))
    }

    pub(super) fn toggle_more(&mut self, point: Option<Point>) {
        if self.more_open() {
            self.close();
        } else if self.arbiter.allows_anchor_click() {
            self.stationary_click = point.map(|p| (BlobId::Anchor(Anchor::Dock), p));
            self.arbiter.open_more(self.now);
            self.selector = Some(Selector::default());
            self.sync(None);
        }
    }

    pub(super) fn clear_more(&mut self) {
        if self.selector.take().is_some() {
            self.pressed = None;
            self.wheel_delta = 0;
            self.collapse_at = None;
            if self.cursor.is_none() {
                self.arbiter.dock_hover(false, self.now);
            }
        }
    }

    pub(super) fn more_rows(&mut self, dock: &Target) -> Option<Vec<Target>> {
        let entry = dock.segments.iter().find(|s| s.owner == MORE)?;
        // 已经归位的按需项也在 Dock 顺序里，只补上尚未唤出的候选。
        let choices: Vec<_> = self
            .arbiter
            .decision()
            .dock
            .iter()
            .filter_map(|owner| {
                let Owner::Activity(id) = owner else {
                    return None;
                };
                (!dock.segments.iter().any(|s| &s.owner == owner)).then_some(id)
            })
            .chain(
                self.arbiter
                    .demand_candidates()
                    .iter()
                    .filter(|id| !self.arbiter.on_demand().contains(id)),
            )
            .cloned()
            .collect();
        let room = self.viewport.work.bottom() - 8. - dock.rect.bottom();
        let visible = choices.len().min(MAX_ROWS).min((room / ROW_STEP) as usize);
        if visible == 0 {
            return None;
        }
        let s = self.selector.as_mut()?;
        if choices != s.choices || visible != s.visible {
            if let Some(first) = s.rows().first()
                && let Some(index) = choices.iter().position(|id| id == first)
            {
                s.top = index;
            }
            s.top = s.top.min(choices.len() - visible);
            s.visible = visible;
            s.choices = choices;
            // 替换或调序后，松手不能落到同一行的新主人。
            self.pressed.take_if(|p| p.hit.blob.more());
            self.wheel_delta = 0;
        }
        let above = s.top > 0;
        let below = s.top + visible < s.choices.len();
        let origin = Rect::new(
            dock.rect.midpoint().x + entry.rect.x,
            dock.rect.bottom() - 1.,
            entry.rect.width,
            1.,
        );
        let mut rows = Vec::with_capacity(visible);
        let mut width = 0.0f32;
        for i in 0..visible {
            let anchor = Anchor::More(i as u8);
            let (mut segments, size) = self.capsule(anchor, self.owners(anchor), None);
            let up = i == 0 && above;
            let down = i + 1 == visible && below;
            if up || down {
                layout::more_hint(
                    Arc::make_mut(&mut segments[0].layout),
                    up,
                    down,
                    &self.measurer,
                );
            }
            width = width.max(size.width);
            rows.push(Target {
                id: BlobId::Anchor(anchor),
                stack_depth: 0,
                segments,
                rect: Rect::new(
                    0.,
                    dock.rect.bottom() + 6. + ROW_STEP * i as f32,
                    size.width,
                    size.height,
                ),
                radius: size.height * 0.5,
                origin: Some(origin),
                absorbed: false,
                anchor: false,
                z: (3, i as u64 + 1),
                stroke: None,
            });
        }
        // 整列一起避开工作区边缘，宽窄不同的行保持同一条中线。
        let cx = self
            .viewport
            .attached_rect(dock.rect, origin.midpoint().x, Size::new(width, 34.), false)
            .midpoint()
            .x;
        for row in &mut rows {
            row.rect.x = cx - row.rect.width * 0.5;
        }
        Some(rows)
    }

    pub(super) fn avoid_more(&self, rows: &[Target], targets: &mut [Target]) {
        if self.parks.is_empty() {
            return;
        }
        // 只调整本次绘制目标，收起即回到原 Placement。
        let zone = targets[0].rect.outset(16.);
        let mut resting: Vec<_> = rows.iter().map(|row| row.rect).collect();
        for t in targets.iter_mut().filter(|t| t.id.detached()) {
            let size = Size::new(t.rect.width, t.rect.height);
            if let Some(center) =
                clamp_outside(self.viewport, zone, t.rect.midpoint(), size, &resting)
            {
                t.rect = Rect::around(center, size);
            }
            resting.push(t.rect);
        }
    }

    pub(super) fn scroll_more(&mut self, down: bool) {
        let Some(s) = &mut self.selector else { return };
        let top = if down {
            (s.top + 1).min(s.choices.len() - s.visible)
        } else {
            s.top.saturating_sub(1)
        };
        if s.top != top {
            s.top = top;
            self.wheel_at = self.now.saturating_add(WHEEL_INTERVAL);
            self.sync(None);
        }
    }

    pub(super) fn navigate_more(&mut self, key: NavigationKey) -> Option<usize> {
        use NavigationKey::*;
        let s = self.selector.as_mut()?;
        let BlobId::Anchor(Anchor::More(row)) = self.navigation.as_ref()?.focus.blob else {
            return None;
        };
        let current = s.top + usize::from(row);
        let last = s.choices.len() - 1;
        let index = match key {
            Down | Right => (current + 1).min(last),
            Up | Left => current.saturating_sub(1),
            PageDown => (current + s.visible).min(last),
            PageUp => current.saturating_sub(s.visible),
            Tab | BackTab => navigation::cycle(Some(current), s.choices.len(), key == BackTab),
            _ => return None,
        };
        let top = s.top.clamp((index + 1).saturating_sub(s.visible), index);
        if s.top != top {
            s.top = top;
            self.sync(None);
        }
        Some(index - top)
    }

    pub(super) fn more_input(&mut self, input: &Input) -> bool {
        match *input {
            Input::CaptureLost
            | Input::CancelInteraction
            | Input::EndNavigation
            | Input::Key(NavigationKey::Escape) => {
                self.exit_interaction();
                self.close();
                true
            }
            Input::Down(p, gesture) => {
                let hit = self.hit_test(p);
                if let Some(h) = &hit
                    && h.blob.more()
                {
                    return h.owner.is_none();
                }
                if !hit.is_some_and(|h| gesture == Gesture::Left && h.owner == Some(MORE)) {
                    self.close();
                }
                false
            }
            Input::Wheel { .. } => {
                if self.pressed.take().is_some() {
                    self.feedback();
                }
                false
            }
            _ => false,
        }
    }
}
