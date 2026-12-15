//! 待阅只使用已显示过的静态排版。入口、分组和清除均由宿主响应。
use super::*;
use crate::{
    arbiter::PendingAlert,
    layout::{Identity, Slot},
    view::{Button, CanvasOp, Insets, TextStyle, View, ViewKind},
};
use std::collections::HashSet;

const VISIBLE_ROWS: usize = 5;
const CARD: BlobId = BlobId::Expanded(Anchor::Dock);

#[derive(Default)]
pub(super) struct Inbox {
    badge: Option<(usize, Arc<Layout>)>,
    collapsed: HashSet<Arc<str>>,
    first: usize,
    last: usize,
    detail: Option<u64>,
}

impl Inbox {
    pub(super) fn selected<'a>(&self, arbiter: &'a Arbiter) -> Option<&'a PendingAlert> {
        let serial = self.detail?;
        arbiter.inbox.iter().find(|a| a.serial == serial)
    }

    pub(super) fn close(&mut self) {
        self.collapsed.clear();
        self.first = 0;
        self.detail = None;
    }
}

impl<M: TextMeasurer> Stage<M> {
    pub fn inbox_open(&self) -> bool {
        self.arbiter.decision().expanded == Some(Owner::Inbox)
    }

    pub(super) fn record_alert_frame(&mut self) {
        if self.preview.is_some()
            || !matches!(self.arbiter.decision().expanded, Some(Owner::Alert(_)))
        {
            return;
        }
        let Some(slot) = self
            .last_targets
            .iter()
            .find(|t| t.id == CARD)
            .and_then(|t| t.segments.first())
        else {
            return;
        };
        let Some(body) = self.bodies.iter().find(|b| b.id == CARD) else {
            return;
        };
        if let Some(id) = self.arbiter.record_alert_frame(&slot.layout, || {
            let mut visible = false;
            self.content.draw(body, self.reduced, |c| {
                visible |= *c.owner == slot.owner
                    && (c.interactive || c.blocks_input)
                    && body.contour(self.reduced).sdf(c.rect.midpoint()) <= 0.;
            });
            visible
        }) {
            self.events.push(StageEvent::HostAlertShown(id));
        }
    }

    pub(super) fn inbox_entry(&mut self, anchor: Anchor) -> Option<Arc<Layout>> {
        let n = self.arbiter.inbox.len();
        if anchor != Anchor::Dock || n == 0 || self.arbiter.hidden() {
            return None;
        }
        if let Some((count, entry)) = &self.inbox.badge
            && n == *count
        {
            return Some(entry.clone());
        }
        let layers = View::canvas(
            18.,
            18.,
            [2., 1., 0.].map(|i| CanvasOp::Rect {
                rect: Rect::new(1. + 2. * i, 1. + 3. * i, 16. - 4. * i, 10.),
                corner: 3.,
                color: if i == 0. {
                    Color::TEXT_PRIMARY
                } else {
                    Color::TEXT_TERTIARY
                }
                .into(),
            }),
        );
        let entry = Arc::new(layout::compact(
            &ActivityViews {
                compact_leading: Some(layers),
                compact_trailing: Some(View::text(&n.to_string(), TextStyle::Metric)),
                ..Default::default()
            },
            64.,
            CompactKind::Segment {
                first: false,
                last: true,
            },
            None,
            &self.measurer,
        ));
        self.inbox.badge = Some((n, entry.clone()));
        Some(entry)
    }

    pub(super) fn scroll_inbox(&mut self, down: bool) {
        if self.inbox.detail.is_some() {
            return;
        }
        let first = if down {
            (self.inbox.first + 1).min(self.inbox.last)
        } else {
            self.inbox.first.saturating_sub(1)
        };
        if self.inbox.first != first {
            self.inbox.first = first;
            self.sync(None);
        }
    }

    pub(super) fn activate_inbox(&mut self, hit: Hit, point: Option<Point>) {
        if hit.blob.dock() {
            if self.inbox_open() {
                self.close();
                return;
            }
            self.stationary_click = point.map(|p| (hit.blob, p));
            self.arbiter.open_inbox(self.now);
        } else if self.inbox_open()
            && let Some((NodeId::Stable(Identity::Key(key)), _)) = hit.button
        {
            let key = key.0.as_ref();
            if key == "back" {
                self.inbox.detail = None;
            } else if let Some(plugin) = key.strip_prefix("source:") {
                if !self.inbox.collapsed.remove(plugin) {
                    self.inbox.collapsed.insert(plugin.into());
                }
            } else if let Some((action, serial)) = key.split_once(':')
                && let Ok(serial) = serial.parse::<u64>()
                && let Some(index) = self.arbiter.inbox.iter().position(|a| a.serial == serial)
            {
                match action {
                    "show" => self.inbox.detail = Some(serial),
                    "clear" => {
                        self.arbiter.inbox.remove(index);
                        self.inbox.detail = None;
                        self.update_parking();
                    }
                    _ => return,
                }
            }
        }
        self.sync(None);
    }

    pub(super) fn inbox_layout(&mut self) -> Arc<Layout> {
        let limits = self.expanded_limits();
        let w = ExpandedSize::Xl.dimensions(limits.width).0;
        let room = (w - 48.).max(0.);
        let items = &self.arbiter.inbox;
        let depth = items.len().saturating_sub(1).min(2);
        let available = (limits.height - depth as f32 * 6.).max(100.);
        if let Some(item) = self.inbox.selected(&self.arbiter) {
            return Arc::new(self.inbox_detail(item, w, available));
        }
        self.inbox.detail = None;
        let mut groups = Vec::<(&Arc<str>, Vec<&PendingAlert>)>::new();
        for item in items {
            let plugin = &item.id.plugin;
            if let Some((_, entries)) = groups.iter_mut().find(|(p, _)| *p == plugin) {
                entries.push(item);
            } else {
                groups.push((plugin, vec![item]));
            }
        }
        let mut rows = Vec::new();
        for (plugin, entries) in groups {
            let folded = self.inbox.collapsed.contains(plugin);
            rows.push(Row::Group(plugin, entries.len(), folded));
            if !folded {
                rows.extend(entries.into_iter().map(Row::Item));
            }
        }
        let len = rows
            .len()
            .min(VISIBLE_ROWS)
            .min(((available - 60.) / 40.) as usize);
        self.inbox.last = rows.len() - len;
        self.inbox.first = self.inbox.first.min(self.inbox.last);
        let first = self.inbox.first;
        let mut title = vec![
            View::text("待阅提醒", TextStyle::Title),
            View::text_with(
                &items.len().to_string(),
                TextStyle::Metric,
                Some(Color::TEXT_SECONDARY),
                None,
            ),
            View::spacer(0.),
        ];
        if let Row::Item(item) = &rows[first] {
            title.push(View::text_with(
                &self.source_name(&item.id.plugin),
                TextStyle::Label,
                Some(Color::TEXT_SECONDARY),
                None,
            ));
        }
        let mut views = vec![
            View::hstack(8., title)
                .frame(Some(room), Some(32.))
                .padding(Insets::xy(10., 0.)),
        ];
        for row in &rows[first..first + len] {
            views.push(match row {
                Row::Group(plugin, count, folded) => {
                    let name = self.source_name(plugin);
                    let direction = if *folded {
                        "ChevronRight"
                    } else {
                        "ChevronDown"
                    };
                    let action = if *folded { "展开" } else { "收起" };
                    let line = View::hstack(
                        8.,
                        vec![
                            View::symbol_with(direction, Some(12.), Some(Color::TEXT_SECONDARY)),
                            View::text(&name, TextStyle::Label),
                            View::spacer(0.),
                            View::text(&count.to_string(), TextStyle::Metric),
                        ],
                    )
                    .padding(Insets::xy(10., 0.));
                    button(
                        &format!("source:{plugin}"),
                        format!("{action}{name}，{count} 条"),
                        line,
                        room,
                    )
                }
                Row::Item(item) => {
                    let summary = self.summary(item);
                    let line = View::hstack(
                        8.,
                        vec![
                            View::text(&summary, TextStyle::Subtitle),
                            View::spacer(0.),
                            View::symbol_with(
                                "ChevronRight",
                                Some(12.),
                                Some(Color::TEXT_SECONDARY),
                            ),
                        ],
                    )
                    .padding(Insets {
                        left: 28.,
                        right: 14.,
                        ..Default::default()
                    });
                    View::hstack(
                        6.,
                        vec![
                            button(
                                &format!("show:{}", item.serial),
                                format!("查看{summary}"),
                                line,
                                (room - 42.).max(0.),
                            ),
                            clear(item, &summary),
                        ],
                    )
                }
            });
        }
        let size = Size::new(w, 60. + len as f32 * 40.);
        let area = Rect::new(24., 14., room, size.height - 28.);
        let mut panel = layout::inbox(size, area, &View::vstack(4., views), &self.measurer);
        if self.inbox.last > 0 {
            add_scrollbar(&mut panel, first, len, rows.len());
        }
        Arc::new(panel)
    }

    fn source_name(&self, plugin: &Arc<str>) -> String {
        let name = self.arbiter.plugin_name(plugin);
        if self
            .arbiter
            .inbox
            .iter()
            .any(|e| &e.id.plugin != plugin && self.arbiter.plugin_name(&e.id.plugin) == name)
        {
            format!("{name} · {plugin}")
        } else {
            name.to_string()
        }
    }

    fn summary(&self, item: &PendingAlert) -> String {
        let mut lines = item.ink.iter().filter_map(|p| match &p.paint {
            Paint::Text(t) if p.opacity > 0. && !t.text.content.trim().is_empty() => {
                Some(t.text.content.trim())
            }
            _ => None,
        });
        let Some(title) = lines.next() else {
            return self
                .arbiter
                .channel_label(&ChannelId {
                    plugin: item.id.plugin.clone(),
                    channel: item.channel.clone(),
                })
                .to_string();
        };
        let mut summary = title.chars().take(120).collect::<String>();
        if let Some(sub) = lines.next().filter(|s| *s != title) {
            summary.push_str(" · ");
            summary.extend(sub.chars().take(120));
        }
        summary.replace(['\r', '\n'], " ")
    }

    fn inbox_detail(&self, item: &PendingAlert, w: f32, available: f32) -> Layout {
        let mut ink = item.ink.clone();
        let mut bounds = ink
            .iter()
            .map(|p| p.rect)
            .reduce(Rect::union)
            .unwrap_or_default();
        let w = w.min((bounds.width + 48.).max(380.));
        let room = (w - 48.).max(0.);
        // 纯文字在去掉原操作行、切换窄屏后重新换行，不保留空槽位。
        if ink.iter().all(|p| matches!(p.paint, Paint::Text(_))) {
            bounds = Rect::new(0., 0., room, 0.);
            for p in &mut ink {
                if let Paint::Text(run) = &mut p.paint {
                    let line = run.text.style.metrics().line_height;
                    run.text.lines = ((available - 80.) / line).max(1.) as u8;
                    let size = self.measurer.measure_text(&run.text, room, run.text.lines);
                    run.text.lines = (size.height / line).ceil().max(1.) as u8;
                    p.rect = Rect::new(0., bounds.height, room, size.height);
                    bounds.height += size.height + 8.;
                }
            }
            bounds.height = (bounds.height - 8.).max(0.);
        }
        let mut readonly = View::text_with(
            "只读",
            TextStyle::Caption,
            Some(Color::TEXT_SECONDARY),
            None,
        );
        readonly.common.shrink = false;
        let heading = View::hstack(
            if room < 200. { 4. } else { 8. },
            vec![
                button(
                    "back",
                    "返回待阅提醒".into(),
                    View::symbol_with("ChevronLeft", Some(14.), None),
                    36.,
                ),
                View::text(&self.source_name(&item.id.plugin), TextStyle::Title),
                View::spacer(0.),
                readonly,
                clear(item, &self.summary(item)),
            ],
        )
        .frame(Some(room), Some(36.));
        let height = (bounds.height + 80.).max(124.).min(available);
        let mut panel = layout::inbox(
            Size::new(w, height),
            Rect::new(24., 12., room, 36.),
            &heading,
            &self.measurer,
        );
        let scale = (room / bounds.width.max(1.))
            .min((height - 80.) / bounds.height.max(1.))
            .min(1.);
        let left = (w - bounds.width * scale) * 0.5;
        let top = (height + 40. - bounds.height * scale) * 0.5;
        for mut p in ink {
            p.rect.x = left + (p.rect.x - bounds.x) * scale;
            p.rect.y = top + (p.rect.y - bounds.y) * scale;
            p.rect.width *= scale;
            p.rect.height *= scale;
            p.radius *= scale;
            panel.primitives.push(p);
        }
        panel
    }
}

enum Row<'a> {
    Group(&'a Arc<str>, usize, bool),
    Item(&'a PendingAlert),
}

fn button(key: &str, name: String, child: View, width: f32) -> View {
    let mut b = View::new(ViewKind::Button {
        child: Box::new(child),
        options: Button {
            accessible_name: Some(name.into()),
            ..Default::default()
        },
        generation: 0,
    })
    .key(key)
    .frame(Some(width), Some(36.));
    b.common.shrink = false;
    b
}

fn clear(item: &PendingAlert, summary: &str) -> View {
    button(
        &format!("clear:{}", item.serial),
        format!("清除提醒，{summary}"),
        View::symbol_with("Delete", Some(14.), Some(Color::TEXT_SECONDARY)),
        36.,
    )
}

fn add_scrollbar(panel: &mut Layout, first: usize, visible: usize, count: usize) {
    let height = panel.size.height - 92.;
    let unit = height / count as f32;
    let path = ViewPath {
        slot: Slot::Trailing,
        children: Arc::default(),
        generation: 0,
    };
    panel.primitives.push(layout::Primitive {
        id: NodeId::Path(path.clone()),
        path,
        rect: Rect::new(
            panel.size.width - 13.,
            60. + first as f32 * unit,
            3.,
            visible as f32 * unit,
        ),
        radius: 1.5,
        opacity: 1.,
        paint: Paint::Progress(crate::view::Progress {
            value: 1.,
            color: Some(Color::TEXT_TERTIARY),
        }),
        parent_button: None,
        page: None,
    });
}
