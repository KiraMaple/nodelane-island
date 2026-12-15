use super::*;
use std::{cell::Ref, sync::Weak};
use windows::Win32::Foundation::{E_INVALIDARG, E_UNEXPECTED};

type Row = (usize, IDWriteTextLayout1);

pub(super) struct Document {
    content: Weak<str>,
    style: TextStyle,
    width: f32,
    lines: Weak<[usize]>,
    measured: Vec<bool>,
    rows: Vec<Row>,
}

impl Document {
    pub(super) fn active(&self) -> bool {
        self.lines.strong_count() > 0
    }

    fn owns(&self, run: &ScrollRun) -> bool {
        std::ptr::eq(self.lines.as_ptr(), Arc::as_ptr(&run.lines))
    }
}

fn row_text(run: &ScrollRun, i: usize) -> Result<&str> {
    let start = *run.lines.get(i).ok_or(E_INVALIDARG)?;
    let end = run.lines.get(i + 1).copied().unwrap_or(run.content.len());
    run.content
        .get(start..end)
        .ok_or_else(|| E_INVALIDARG.into())
}

impl TextLayouts {
    pub(super) fn index_scroll(
        &self,
        content: &Arc<str>,
        style: TextStyle,
        width: f32,
    ) -> Arc<[usize]> {
        let mut docs = self.0.scroll.borrow_mut();
        docs.retain(Document::active);
        let mut starts = vec![0];
        let mut measured = Vec::new();
        let mut scan = 0;
        let mut rows = Vec::new();
        for doc in docs.iter().rev() {
            if doc.style == style
                && doc.width == width
                && let Some(old) = doc.content.upgrade()
                && (Arc::ptr_eq(&old, content) || content.starts_with(&*old))
                && let Some(lines) = doc.lines.upgrade()
            {
                scan = old.len();
                let mut keep = lines.len();
                // 追加时保留硬换行，仅重排尾行和可能续上的单词、组合字素或 CRLF。
                if scan < content.len()
                    && keep > 1
                    && (!old[..lines[keep - 1]].ends_with(NEWLINES)
                        || old.ends_with('\r') && content[scan..].starts_with('\n'))
                {
                    keep -= 1;
                }
                let stable = keep - usize::from(scan < content.len());
                starts.extend_from_slice(&lines[1..keep]);
                measured.extend_from_slice(&doc.measured[..stable]);
                rows.extend(doc.rows.iter().take_while(|(i, _)| *i < stable).cloned());
                break;
            }
        }
        // 先索引强制换行。只有进入阅读范围的段落才交给 DirectWrite。
        for (i, ch) in content[scan..].char_indices() {
            if NEWLINES.contains(&ch) {
                let next = scan + i + ch.len_utf8();
                if ch != '\r' || !content[next..].starts_with('\n') {
                    starts.push(next);
                }
            }
        }
        measured.resize(starts.len(), false);
        let lines = Arc::from(starts);
        docs.push(Document {
            content: Arc::downgrade(content),
            style,
            width,
            lines: Arc::downgrade(&lines),
            measured,
            rows,
        });
        lines
    }

    pub(super) fn wrap_scroll(
        &self,
        run: &ScrollRun,
        range: Range<usize>,
    ) -> Result<(Option<Arc<[usize]>>, bool)> {
        let mut docs = self.0.scroll.borrow_mut();
        let doc = docs.iter_mut().find(|d| d.owns(run)).ok_or(E_UNEXPECTED)?;
        let end = range.end.min(run.lines.len());
        let Some(first) = (range.start..end).find(|&i| !doc.measured[i]) else {
            return Ok((None, false));
        };
        let mut next = first;
        let mut starts = Vec::new();
        let mut incomplete = false;
        while next < end && first + starts.len() < range.end {
            let start = run.lines[next];
            starts.push(start);
            if !doc.measured[next] {
                let last = start + row_text(run, next)?.trim_end_matches(NEWLINES).len();
                incomplete =
                    !self.wrap_tail(&run.content[..last], doc, &mut starts, range.end - first)?;
            }
            next += 1;
        }
        let pending = incomplete || doc.measured[next..end].contains(&false);
        doc.measured[first..next].fill(true);
        let extra = starts.len() - (next - first);
        if extra == 0 {
            return Ok((None, pending));
        }
        // 只在实际发生软换行时替换行表，已测量的行按原文字节位置续用。
        let mut lines = Vec::with_capacity(run.lines.len() + extra);
        lines.extend_from_slice(&run.lines[..first]);
        lines.extend_from_slice(&starts);
        lines.extend_from_slice(&run.lines[next..]);
        for (i, _) in &mut doc.rows {
            *i = lines.partition_point(|&start| start < run.lines[*i]);
        }
        doc.measured
            .splice(next..next, std::iter::repeat_n(true, extra));
        if incomplete {
            doc.measured[next + extra - 1] = false;
        }
        let lines = Arc::from(lines);
        doc.lines = Arc::downgrade(&lines);
        Ok((Some(lines), pending))
    }

    fn wrap_tail(
        &self,
        text: &str,
        doc: &Document,
        starts: &mut Vec<usize>,
        wanted: usize,
    ) -> Result<bool> {
        // 临时排版按字素分块，块尾未完的一行与下一块一起重排。
        const BLOCK: usize = 1024;
        let face = Face::text(doc.style);
        let mut budget = BLOCK;
        while let Some(&start) = starts.last().filter(|&&s| s < text.len()) {
            if starts.len() > wanted {
                return Ok(false);
            }
            let tail = &text[start..];
            let end = if tail.len() <= budget {
                tail.len()
            } else {
                tail.grapheme_indices(true)
                    .find(|(offset, _)| *offset >= budget)
                    .map_or(tail.len(), |(offset, _)| offset)
            };
            let block = &tail[..end];
            let layout = self.shape(block, face, doc.width, block.len() + 1, None)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: 由同一只读排版报告实际行数，再写入等长缓冲。
            let rows = unsafe {
                layout.GetMetrics(&mut metrics)?;
                let mut rows = vec![DWRITE_LINE_METRICS::default(); metrics.lineCount as usize];
                layout.GetLineMetrics(Some(&mut rows), &mut metrics.lineCount)?;
                rows
            };
            if rows.len() == 1 && end < tail.len() {
                budget *= 2;
                continue;
            }
            budget = BLOCK;
            let mut graphemes = block.graphemes(true);
            let (mut byte, mut units, mut target) = (start, 0, 0);
            for row in rows.iter().take(rows.len().saturating_sub(1)) {
                target += row.length;
                while units < target {
                    let glyph = graphemes.next().ok_or(E_UNEXPECTED)?;
                    units += glyph.encode_utf16().count() as u32;
                    byte += glyph.len();
                    // 系统可能在组合 emoji 里换行，整体移到下一行并重新度量。
                    if units > target && byte - glyph.len() > starts[starts.len() - 1] {
                        byte -= glyph.len();
                    }
                }
                starts.push(byte);
                if units > target {
                    break;
                }
            }
            if units == target && end == tail.len() {
                break;
            }
        }
        Ok(true)
    }

    pub(super) fn cache_scroll(&self, run: &ScrollRun, range: Range<usize>) -> Result<()> {
        let mut docs = self.0.scroll.borrow_mut();
        let doc = docs.iter_mut().find(|d| d.owns(run)).ok_or(E_UNEXPECTED)?;
        doc.content = Arc::downgrade(&run.content);
        doc.rows.retain(|(i, _)| range.contains(i));
        for i in range {
            if doc.measured.get(i) == Some(&true)
                && let Err(at) = doc.rows.binary_search_by_key(&i, |row| row.0)
            {
                let text = row_text(run, i)?;
                let layout = self.shape(text, Face::text(doc.style), doc.width, 1, None)?;
                doc.rows.insert(at, (i, layout));
            }
        }
        Ok(())
    }

    pub(in super::super) fn scroll_rows(&self, run: &ScrollRun) -> Result<Ref<'_, [Row]>> {
        Ref::filter_map(self.0.scroll.borrow(), |docs| {
            docs.iter().find(|d| d.owns(run)).map(|d| d.rows.as_slice())
        })
        .map_err(|_| E_UNEXPECTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::Apartment;

    const STYLE: TextStyle = TextStyle::Subtitle;

    fn document(layouts: &TextLayouts, content: Arc<str>, width: f32) -> ScrollRun {
        ScrollRun {
            lines: layouts.scroll_lines(&content, STYLE, width),
            content,
            style: STYLE,
            color: None,
        }
    }

    #[test]
    fn scroll_text_wraps_by_glyph_and_preserves_unread_rows() -> Result<()> {
        let _apartment = Apartment::init()?;
        let layouts = TextLayouts::new()?;
        let paragraph = "A_long_word_随风出发🌊 ".repeat(150);
        let text: Arc<str> = format!("{paragraph}\r\n\r\n文末").into();
        for width in [71.5, 334.25] {
            let mut run = document(&layouts, text.clone(), width);
            assert_eq!(&*run.lines, [0, paragraph.len() + 2, paragraph.len() + 4]);
            layouts.wrap_scroll(&run, 2..3)?;
            layouts.cache_scroll(&run, 0..3)?;
            let last = layouts.scroll_rows(&run)?[0].1.clone();
            let mut first = 0;
            while first < run.lines.len() {
                let (lines, pending) = layouts.wrap_scroll(&run, first..first + 22)?;
                if let Some(lines) = lines {
                    run.lines = lines;
                }
                if first == 0 {
                    assert!(pending && run.lines.len() > 22);
                    assert_eq!(
                        layouts.scroll_rows(&run)?[0],
                        (run.lines.len() - 1, last.clone())
                    );
                }
                first += 22;
            }
            let reference = layouts.shape(&text, Face::text(STYLE), width, text.len() + 1, None)?;
            let mut rows = vec![DWRITE_LINE_METRICS::default(); run.lines.len()];
            let mut count = 0;
            // SAFETY: 同文整段排版与分块结果逐行对照，缓冲长度与预期行数相等。
            unsafe { reference.GetLineMetrics(Some(&mut rows), &mut count)? };
            assert_eq!(count as usize, run.lines.len());
            for (span, row) in run.lines.windows(2).zip(rows) {
                assert_eq!(
                    text[span[0]..span[1]].encode_utf16().count(),
                    row.length as usize
                );
                assert!(!row.isTrimmed.as_bool());
            }
        }
        let emoji = document(&layouts, "🇨🇳e\u{301}🫱🏽‍🫲🏿🧑‍💻".repeat(8).into(), 71.5);
        let (lines, _) = layouts.wrap_scroll(&emoji, 0..22)?;
        let mut boundaries = emoji.content.grapheme_indices(true).map(|(i, _)| i);
        assert!(
            lines
                .unwrap()
                .iter()
                .all(|i| boundaries.any(|start| *i == start))
        );
        layouts.check()
    }

    #[test]
    fn scroll_text_reuses_only_visible_rows_across_a_split_crlf() -> Result<()> {
        let _apartment = Apartment::init()?;
        let layouts = TextLayouts::new()?;
        let text: Arc<str> = format!("{}\r", "ABC 真实换行\r\n".repeat(256)).into();
        let mut run = document(&layouts, text, 180.);
        assert_eq!(run.lines.len(), 258);
        assert_eq!(layouts.wrap_scroll(&run, 0..22)?, (None, false));
        assert_eq!(
            layouts.0.scroll.borrow()[0]
                .measured
                .iter()
                .filter(|&&m| m)
                .count(),
            22
        );
        layouts.cache_scroll(&run, 0..12)?;
        let kept = layouts.scroll_rows(&run)?[6].1.clone();
        run.content = Arc::from(&*run.content);
        layouts.cache_scroll(&run, 5..17)?;
        let next = document(&layouts, format!("{}\n增量", run.content).into(), 180.);
        assert_eq!(next.lines.len(), run.lines.len());
        assert_eq!(next.lines.last(), Some(&(run.content.len() + 1)));
        layouts.cache_scroll(&next, 5..17)?;
        assert_eq!(layouts.scroll_rows(&next)?.len(), 12);
        assert_eq!(layouts.scroll_rows(&next)?[1].1, kept);
        assert!(layouts.0.runs.borrow().is_empty());
        drop((run, next));
        layouts.next_frame();
        assert!(layouts.0.scroll.borrow().is_empty());
        layouts.check()
    }
}
