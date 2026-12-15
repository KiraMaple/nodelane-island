use super::*;
use crate::{content::Track, layout::ScrollRun, view::TextStyle};
use std::ops::Range;

/// 只保留另一篇正文的阅读起点，切换或关闭不需要留存原文。
pub(super) struct Bookmark {
    owner: Owner,
    generation: u64,
    node: NodeId,
    target: Target,
}

pub(super) struct Pending {
    pub target: Target,
    width: f32,
    style: TextStyle,
    content: Arc<str>,
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    Offset(f32),
    Anchor { byte: usize, fraction: f32 },
}

impl Target {
    fn offset(self, run: &ScrollRun) -> f32 {
        match self {
            Self::Offset(y) => y,
            Self::Anchor { byte, fraction } => {
                let row = run
                    .lines
                    .partition_point(|&start| start <= byte)
                    .saturating_sub(1);
                (row as f32 + fraction) * run.style.metrics().line_height
            }
        }
    }
}

impl Track {
    fn run(&self) -> &ScrollRun {
        let Paint::ScrollText(run) = &self.item.paint else {
            unreachable!("滚动状态只借用正文图元")
        };
        run
    }

    pub(super) fn bookmark(&self) -> Bookmark {
        Bookmark {
            owner: self.owner.clone(),
            generation: self.item.path.generation,
            node: self.item.id.clone(),
            target: self.anchor(),
        }
    }

    fn anchor(&self) -> Target {
        let run = self.run();
        let row = self.scroll_y / run.style.metrics().line_height;
        Target::Anchor {
            byte: run.lines.get(row as usize).copied().unwrap_or_default(),
            fraction: row.fract(),
        }
    }

    fn same_publication(&self, mark: &Bookmark) -> bool {
        self.owner == mark.owner && self.item.path.generation == mark.generation
    }

    // 同时覆盖当前位置、目标与反向打断的弹簧余量。
    fn range(&self, a: f32, b: f32) -> Range<usize> {
        let line = self.run().style.metrics().line_height;
        let first = (a.min(b) / line) as usize;
        let end = ((a.max(b) + self.item.rect.height) / line).ceil() as usize;
        first.saturating_sub(4)..end + 4
    }
}

impl<M: TextMeasurer> Stage<M> {
    pub(super) fn sync_scroll(&mut self, mut old: Option<Bookmark>) {
        let pending = self.pending_scroll.take();
        let Some(s) = self.content.scroll() else {
            self.scroll_drag = None;
            self.bookmark = None;
            return;
        };
        // 连续切换或重排时保留原文位置，不能把临时显示的首屏存成书签。
        if let Some(b) = &mut old
            && let Some(anchor @ Target::Anchor { .. }) = pending.as_ref().map(|p| p.target)
        {
            b.target = anchor;
        }
        let mark = match old {
            Some(mark) if s.same_publication(&mark) && mark.node == s.item.id => {
                // 标题刷新和尾部追加不能打断尚未完成的跳转或书签恢复。
                self.pending_scroll = pending.filter(|p| {
                    matches!(p.target, Target::Offset(_))
                        && p.width == s.item.rect.width
                        && p.style == s.run().style
                        && s.run().content.starts_with(&*p.content)
                });
                Some(mark)
            }
            previous => {
                self.scroll_drag = None;
                let mark = self
                    .bookmark
                    .take()
                    .filter(|b| s.same_publication(b) && s.item.id == b.node);
                self.bookmark = previous.filter(|b| s.same_publication(b));
                // 视口可以复用，但精排新文档时不能拿上一篇的行号校正偏移。
                s.scroll_y = 0.;
                s.progress.snap(0.);
                mark
            }
        };
        self.position_scroll(mark.map_or(Target::Offset(0.), |b| b.target), true);
    }

    pub(super) fn scroll_at(&self, point: Point) -> Option<(f32, f32)> {
        let body = self
            .frame
            .hit(point)
            .filter(|b| matches!(b.id, BlobId::Expanded(_)))
            .and_then(|b| self.body(&b.id))?;
        let mut hit = None;
        self.content.visit(body, self.reduced, true, |cmd| {
            if let Paint::ScrollText(run) = cmd.paint
                && cmd.interactive
                && cmd.rect.contains(point.x, point.y)
            {
                hit = Some((cmd.scroll_y, run.max_scroll(cmd.layout_size.height)));
            }
        });
        hit
    }

    pub(super) fn scroll_by(&mut self, lines: f32, page: bool) {
        let Some(s) = self.content.scroll() else {
            return;
        };
        let line = s.run().style.metrics().line_height;
        let step = if page {
            (s.item.rect.height - line).max(line)
        } else {
            line
        };
        let base = match self.pending_scroll.as_ref().map(|p| p.target) {
            Some(Target::Offset(y)) if (y - s.scroll_y) * lines > 0. => y,
            _ => s.scroll_y,
        };
        let y = base + lines * step;
        self.scroll_to(y);
    }

    pub(super) fn scroll_to(&mut self, y: f32) {
        self.pending_scroll = None;
        self.position_scroll(Target::Offset(y), false);
    }

    pub(super) fn position_scroll(&mut self, mut target: Target, sync: bool) {
        let Some(s) = self.content.scroll() else {
            return;
        };
        let rect = s.item.rect;
        let run = s.run();
        let line = run.style.metrics().line_height;
        let mut y = target.offset(run).clamp(0., run.max_scroll(rect.height));
        let current = s.scroll_y + s.progress.value;
        let near = (current - y).abs() <= rect.height;
        let range = s.range(y, if near { current } else { y });
        let (lines, pending) = self.measurer.refine_scroll(run, range.clone());
        if let Some(lines) = lines {
            let anchor = s.anchor();
            if let Paint::ScrollText(run) = &mut s.item.paint {
                run.lines = lines;
            }
            // 当前图元已精排，避免后续无关重排将它退回旧的硬换行索引。
            self.cache
                .retain(|k, _| k.owner != s.owner || !matches!(k.form, Form::Expanded(_)));
            let change = anchor.offset(s.run()) - s.scroll_y;
            s.scroll_y += change;
            if let Target::Offset(v) = &mut target {
                *v += change;
                if let Some((_, start)) = &mut self.scroll_drag {
                    *start += change;
                }
            }
            y = target
                .offset(s.run())
                .clamp(0., s.run().max_scroll(rect.height));
            // 无换行的巨段只能从上一条真实行首续排。远跳时让出消息泵，保留已读区域。
            if pending && y + rect.height > range.end as f32 * line {
                self.pending_scroll = Some(Pending {
                    target,
                    width: rect.width,
                    style: s.run().style,
                    content: s.run().content.clone(),
                });
                if !sync {
                    return;
                }
                y = range.start as f32 * line;
            }
        }
        if !sync && s.scroll_y == y && (self.scroll_drag.is_none() || s.progress.is_settled()) {
            return;
        }
        let offset = s.scroll_y + s.progress.value - y;
        let moved = s.scroll_y != y;
        s.scroll_y = y;
        if self.reduced || self.scroll_drag.is_some() || offset.abs() > rect.height || sync && moved
        {
            s.progress.snap(0.);
        } else {
            s.progress.value = offset;
        }
        self.measurer
            .prepare_scroll(s.run(), s.range(y, y + s.progress.value));
        if sync {
            return;
        }
        let blob = s.blob;
        if let Some(body) = self.body_mut(&blob) {
            body.invalidate_content();
        }
        self.dirty = true;
    }
}
