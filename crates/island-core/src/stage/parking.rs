use super::*;

impl<M: TextMeasurer> Stage<M> {
    pub(super) fn return_to_dock(&mut self, group: GroupId) {
        self.return_groups(|id, _| id == group);
    }

    pub(super) fn return_members(&mut self, members: Vec<ActivityId>) {
        let selected: std::collections::HashSet<_> = members.into_iter().collect();
        // 偏好快照可能落后于拖动合体；新增了未选成员的组留待刷新后再操作。
        self.return_groups(|_, group| group.members.iter().all(|id| selected.contains(id)));
    }

    fn return_groups(&mut self, selected: impl Fn(GroupId, &DetachedGroup) -> bool) {
        let mut members = Vec::new();
        let mut groups = Vec::new();
        for (id, saved) in self.placements.extract_if(.., |id, g| selected(*id, g)) {
            groups.push(id);
            members.extend(saved.members);
        }
        if groups.is_empty() {
            return;
        }
        // 仅已记忆的组不参与本次 Dock 排序，也无需重算桌面布局。
        members.retain(|id| self.arbiter.enabled(id));
        if members.is_empty() {
            self.publish_placements();
            return;
        }
        if matches!(&self.arbiter.decision().expanded, Some(Owner::Activity(id)) if members.contains(id))
        {
            self.arbiter.close(self.now);
            self.stationary_click = None;
        }
        // 尚未松手的撕出单元仍在原 Placement 中，归位时连同其临时 Blob 一起接回。
        if let Some(drag) = self
            .drag
            .take_if(|d| d.members.iter().any(|id| members.contains(id)))
            && !groups.contains(&drag.id)
        {
            groups.push(drag.id);
        }
        // 统一更新 Dock 和 Placement；每个活跃 Blob 沿自身的合体弹簧续飞。
        self.arbiter.insert_in_dock(&members, None);
        for id in groups {
            if let Some(body) = self.body_mut(&BlobId::Anchor(Anchor::Detached(id)))
                && body.presence != Presence::Retiring
            {
                body.merge_into = Some(Anchor::Dock);
            }
        }
        self.update_parking();
        self.publish_placements();
        self.sync(None);
    }

    pub(super) fn prune_members(&mut self, mut members: Vec<ActivityId>) {
        // 卸载由宿主核实；处理旧请求时再排除已重新发布的成员（包括关闭的 Channel）。
        members.retain(|id| self.arbiter.activity(id).is_none());
        if self.remove_saved_members(&members) {
            // 整条平移也携带未活跃成员，避免松手时重新写回已清理的记录。
            if let Some(drag) = &mut self.drag {
                drag.members.retain(|id| !members.contains(id));
            }
            self.publish_placements();
        }
    }

    pub(super) fn publish_placements(&mut self) {
        self.events.push(StageEvent::Placements(
            self.placements.values().cloned().collect(),
        ));
    }

    pub(super) fn new_group(&mut self) -> GroupId {
        self.order += 1;
        GroupId(self.order)
    }

    pub(super) fn restore_group(&mut self, mut group: DetachedGroup) {
        let mut seen = std::collections::HashSet::new();
        group.members.retain(|id| seen.insert(id.clone()));
        if group.members.is_empty() {
            return;
        }
        let key = self
            .placements
            .iter()
            .find(|(_, p)| p.members == group.members)
            .map(|(&k, _)| k)
            .unwrap_or_else(|| self.new_group());
        self.remove_saved_members(&group.members);
        self.placements.insert(key, group);
    }

    pub(super) fn remove_saved_members(&mut self, members: &[ActivityId]) -> bool {
        let mut changed = false;
        self.placements.retain(|_, group| {
            let before = group.members.len();
            group.members.retain(|id| !members.contains(id));
            changed |= before != group.members.len();
            !group.members.is_empty()
        });
        changed
    }

    pub(super) fn dock_zone(&self) -> Rect {
        self.body(&BlobId::Anchor(Anchor::Dock))
            .filter(|b| b.owner.is_some() && b.hidden.target > 0.)
            .map_or_else(
                || self.viewport.dock_zone(),
                |b| b.contour(self.reduced).rect().outset(16.),
            )
    }

    pub(super) fn update_parking(&mut self) {
        if self
            .drag
            .as_ref()
            .is_some_and(|d| !d.members.iter().any(|id| self.arbiter.enabled(id)))
        {
            self.drag = None;
        }
        if let Some(d) = &self.drag
            && let Some(p) = self.parks.get_mut(&d.id)
        {
            p.members = d
                .members
                .iter()
                .filter(|id| self.arbiter.enabled(id))
                .cloned()
                .collect();
        }
        let mut groups: Vec<_> = self
            .placements
            .iter()
            .map(|(&k, g)| {
                let active: Vec<_> = g
                    .members
                    .iter()
                    .filter(|id| {
                        self.arbiter.enabled(id)
                            && self.drag.as_ref().is_none_or(|d| !d.members.contains(id))
                    })
                    .cloned()
                    .collect();
                (k, g.placement, active)
            })
            .filter(|(_, _, m)| !m.is_empty())
            .collect();
        groups.sort_by_key(|(id, ..)| self.parks.get(id).map_or(u64::MAX, |p| p.reservation));
        self.parks.retain(|id, _| {
            self.drag.as_ref().is_some_and(|d| d.id == *id) || groups.iter().any(|(k, ..)| k == id)
        });
        let old: Vec<_> = self.arbiter.detached().map(|a| a.id.clone()).collect();
        for id in old {
            self.arbiter.park(&id, false);
        }
        for id in groups
            .iter()
            .flat_map(|(_, _, m)| m)
            .chain(self.drag.iter().flat_map(|d| &d.members))
        {
            self.arbiter.park(id, true);
        }
        self.arbiter.reconcile(self.now);
        let dock = self.owners(Anchor::Dock);
        let zone = if dock.is_empty() {
            self.viewport.dock_zone()
        } else {
            let (_, size) = self.capsule(Anchor::Dock, dock, None);
            Rect::around(self.viewport.dock(), size).outset(16.)
        };
        let mut resting = Vec::new();
        let mut changed = Vec::new();
        for (key, placement, members) in groups {
            let owners = members.iter().cloned().map(Owner::Activity).collect();
            let (_, size) = self.capsule(Anchor::Detached(key), owners, None);
            let request = (self.viewport, placement);
            if let Some(park) = self.parks.get_mut(&key)
                && park.requested == Some(request)
                && park.size == size
                && clamp_outside(self.viewport, zone, park.center, size, &resting)
                    == Some(park.center)
            {
                park.members = members;
                resting.push(Rect::around(park.center, size));
            } else {
                changed.push((key, request, members, size));
            }
        }
        for (key, request, members, size) in changed {
            let wanted = self.viewport.restore(request.1);
            if let Some(center) = clamp_outside(self.viewport, zone, wanted, size, &resting) {
                resting.push(Rect::around(center, size));
                self.order += 1;
                let park = self.parks.entry(key).or_insert_with(|| Park {
                    members: Vec::new(),
                    size,
                    center,
                    requested: None,
                    flight: Flight::Queued,
                    reservation: self.order,
                    order: self.order,
                });
                park.center = center;
                park.size = size;
                park.requested = Some(request);
                park.members = members;
            } else {
                self.parks.remove(&key);
                for id in members {
                    self.arbiter.park(&id, false);
                }
            }
        }
        // 单元离席即失去轮换焦点，切回常驻或重新加入原组时按当前顺序显示。
        self.focus.retain(|anchor, member| match anchor {
            Anchor::More(_) => false,
            Anchor::Dock => self
                .arbiter
                .decision()
                .dock
                .contains(&Owner::Activity(member.clone())),
            Anchor::Detached(id) => self
                .parks
                .get(id)
                .is_some_and(|p| p.members.contains(member)),
        });
        self.start_restores();
        self.arbiter.reconcile(self.now);
    }

    fn start_restores(&mut self) -> bool {
        let restoring = self
            .parks
            .values()
            .filter(|p| p.flight == Flight::Restoring)
            .count();
        let mut started = false;
        for _ in restoring..4 {
            let Some(p) = self
                .parks
                .values_mut()
                .filter(|p| p.flight == Flight::Queued)
                .min_by_key(|p| p.reservation)
            else {
                break;
            };
            p.flight = Flight::Restoring;
            started = true;
        }
        started
    }

    pub(super) fn finish_flights(&mut self) {
        let mut changed = false;
        if let Some(d) = &mut self.drag
            && d.minimal
            && self
                .bodies
                .iter()
                .any(|b| b.id == BlobId::Anchor(Anchor::Detached(d.id)) && !b.bridge.connected)
        {
            d.minimal = false;
            changed = true;
        }
        for (&id, p) in &mut self.parks {
            if matches!(p.flight, Flight::Restoring | Flight::Release)
                && self
                    .bodies
                    .iter()
                    .any(|b| b.id == BlobId::Anchor(Anchor::Detached(id)) && b.geom.settled())
            {
                p.flight = Flight::Parked;
                self.order += 1;
                p.order = self.order;
                changed = true;
            }
        }
        let mut handoff = false;
        for i in 0..self.bodies.len() {
            let b = &self.bodies[i];
            if let Some(a) = b.merge_into
                && b.geom.settled()
                && self
                    .body(&BlobId::Anchor(a))
                    .is_none_or(|b| b.geom.settled())
            {
                let b = &mut self.bodies[i];
                b.merge_into = None;
                b.opacity.snap(0.);
                b.bridge_motion = BridgeMotion::Resting;
                handoff = true;
            }
        }
        if self.start_restores() || changed || handoff {
            self.sync_content(None, handoff.then_some(self.now), None);
        }
    }
}
