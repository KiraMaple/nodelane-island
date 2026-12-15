mod scroll;

use island_core::{
    TextMeasurer,
    layout::ScrollRun,
    view::{Size, Text, TextSpan, TextStyle, Truncate},
};
use std::{
    cell::{Cell, RefCell, RefMut},
    collections::HashMap,
    ops::Range,
    rc::Rc,
    sync::Arc,
};
use unicode_segmentation::UnicodeSegmentation;
use windows::{
    Win32::Graphics::DirectWrite::*,
    core::{Interface, PCWSTR, Result, w},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Face {
    Text(TextStyle, f32),
    Icon(f32),
}

impl Face {
    pub(super) fn text(style: TextStyle) -> Self {
        Self::Text(style, style.metrics().size)
    }
    fn size(self) -> f32 {
        match self {
            Self::Text(_, size) | Self::Icon(size) => size,
        }
    }
}

const WIDTH_TOLERANCE: f32 = 1e-3;
const NEWLINES: [char; 7] = [
    '\r', '\n', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
];

fn grapheme_ends(text: &str) -> impl Iterator<Item = u32> {
    text.graphemes(true).scan(0, |end, g| {
        *end += g.encode_utf16().count() as u32;
        Some(*end)
    })
}

// DirectWrite 可能拆开旗帜和带肤色的组合 emoji，也可能把多个字素连成一个字形。
// 只在两者共同的边界截断，记录 UTF-16 位置和到前一边界的实际字宽。
fn cuts(layout: &IDWriteTextLayout1, text: &str, length: u32) -> Result<Vec<(u32, f32)>> {
    let mut clusters = vec![DWRITE_CLUSTER_METRICS::default(); length as usize];
    let mut count = 0;
    // SAFETY: 每个字形簇至少占一个 UTF-16 单元，缓冲覆盖整段。
    unsafe { layout.GetClusterMetrics(Some(&mut clusters), &mut count)? };
    let mut cuts = Vec::with_capacity(count as usize + 1);
    cuts.push((0, 0.));
    let mut ends = grapheme_ends(text);
    let (mut end, mut offset, mut advance) = (0, 0, 0.);
    for c in &clusters[..count as usize] {
        offset += u32::from(c.length);
        advance += c.width;
        while end < offset {
            end = ends.next().expect("字形簇和字素来自同一段原文");
        }
        if end == offset {
            cuts.push((offset, advance));
            advance = 0.;
        }
    }
    Ok(cuts)
}

// 用同一字体的原生省略号替换原文区间，不拼接字符串，片段仍可按原始位置命中。
fn elide(
    layout: &IDWriteTextLayout1,
    text: &str,
    length: u32,
    width: f32,
    mode: Truncate,
) -> Result<()> {
    let limit = width + WIDTH_TOLERANCE;
    // SAFETY: 排版尚未进入缓存，省略号来自自身格式，替换区间仅在原文字形边界间移动。
    unsafe {
        // 原生尾省略可能强留首字母，ASCII 也必须检查省略号右边界。
        if mode == Truncate::Tail {
            let mut hit = DWRITE_HIT_TEST_METRICS::default();
            layout.HitTestTextPosition(length - 1, false, &mut 0., &mut 0., &mut hit)?;
            if !hit.isTrimmed.as_bool()
                || (hit.left + hit.width <= limit
                    && (text.is_ascii()
                        || hit.textPosition == 0
                        || grapheme_ends(text).any(|p| p == hit.textPosition)))
            {
                return Ok(());
            }
        }
        let mut sign = None;
        layout.GetTrimming(&mut DWRITE_TRIMMING::default(), &mut sign)?;
        let sign = sign.expect("文字格式已配置省略号");
        layout.SetTrimming(&DWRITE_TRIMMING::default(), None)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut metrics)?;
        if metrics.widthIncludingTrailingWhitespace <= limit {
            return Ok(());
        }
        let room = limit - sign.GetMetrics()?.width;
        if room < 0. {
            // 连省略号都容不下，不能只露出半个字形。
            return layout.SetMaxWidth(0.);
        }
        let cuts = cuts(layout, text, length)?;
        let (mut start, mut end) = (0, cuts.len() - 1);
        let (mut left, mut right) = (0., 0.);
        // 按实际字宽平衡两端；同宽时先保留后缀，空间不足时仍可辨认文件扩展名。
        while start + 1 < end {
            let free = room - left - right;
            let (first, last) = (cuts[start + 1].1, cuts[end].1);
            if first <= free
                && (mode == Truncate::Tail
                    || mode == Truncate::Middle && (left < right || last > free))
            {
                start += 1;
                left += first;
            } else if mode != Truncate::Tail && last <= free {
                end -= 1;
                right += last;
            } else {
                break;
            }
        }
        // 断开连写或移动制表符会改变字宽；若重排仍超宽，从较长一侧再收一个完整字形。
        loop {
            layout.SetInlineObject(
                &sign,
                DWRITE_TEXT_RANGE {
                    startPosition: cuts[start].0,
                    length: cuts[end].0 - cuts[start].0,
                },
            )?;
            layout.GetMetrics(&mut metrics)?;
            if metrics.width <= limit {
                return Ok(());
            }
            if start == 0 && end + 1 == cuts.len() {
                // 正字距也会加在内联省略号上，临界宽度下仍可能放不下。
                return layout.SetMaxWidth(0.);
            }
            if start > 0 && (left >= right || end + 1 == cuts.len()) {
                left -= cuts[start].1;
                start -= 1;
            } else {
                end += 1;
                right -= cuts[end].1;
            }
        }
    }
}

pub(super) struct Entry {
    face: Face,
    width: f32,
    lines: u8,
    truncate: Truncate,
    spans: Box<[TextSpan]>,
    pub(super) layout: IDWriteTextLayout1,
    pub(super) size: Size,
    pub(super) ink: Option<Box<super::content::TextInk>>,
    used: u64,
}

struct Format {
    face: Face,
    wrap: bool,
    format: IDWriteTextFormat3,
    used: u64,
}

struct Cache {
    factory: IDWriteFactory6,
    fallback: IDWriteFontFallback,
    tabular: IDWriteTypography,
    formats: RefCell<Vec<Format>>,
    runs: RefCell<HashMap<Box<str>, Vec<Entry>>>,
    scroll: RefCell<Vec<scroll::Document>>,
    generation: Cell<u64>,
    error: RefCell<Option<windows::core::Error>>,
}

#[derive(Clone)]
pub(crate) struct TextLayouts(Rc<Cache>);

impl TextLayouts {
    pub fn new() -> Result<Self> {
        // SAFETY: The UI apartment owns the factory. All mappings and family names
        // remain live until DirectWrite has copied them into the fallback builder.
        unsafe {
            let factory: IDWriteFactory6 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let builder = factory.CreateFontFallbackBuilder()?;
            let ranges = [
                (0x2e80, 0x9fff),
                (0xf900, 0xfaff),
                (0xff00, 0xffef),
                (0x20000, 0x323af),
            ]
            .map(|(first, last)| DWRITE_UNICODE_RANGE { first, last });
            builder.AddMapping(
                &ranges,
                &[w!("Microsoft YaHei UI").0],
                None,
                PCWSTR::null(),
                w!("Segoe UI Variable"),
                1.,
            )?;
            builder.AddMappings(&factory.GetSystemFontFallback()?)?;
            let tabular = factory.CreateTypography()?;
            tabular.AddFontFeature(DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                parameter: 1,
            })?;
            Ok(Self(Rc::new(Cache {
                factory,
                fallback: builder.CreateFontFallback()?,
                tabular,
                formats: RefCell::default(),
                runs: RefCell::default(),
                scroll: RefCell::default(),
                generation: Cell::default(),
                error: RefCell::default(),
            })))
        }
    }

    pub fn check(&self) -> Result<()> {
        self.0.error.take().map_or(Ok(()), Err)
    }

    pub(super) fn discard_inks(&self) {
        // SetDrawingEffect 让排版持有设备画刷，重建设备时连同绑定中途失败的排版一并丢弃。
        self.0.runs.borrow_mut().retain(|_, entries| {
            entries.retain(|e| e.spans.is_empty());
            !entries.is_empty()
        });
    }

    // Retain layouts used by active animations. A clock tick alone never wakes the UI.
    pub fn next_frame(&self) -> bool {
        self.0.scroll.borrow_mut().retain(scroll::Document::active);
        let frame = self.0.generation.get() + 1;
        self.0.generation.set(frame);
        if frame.is_multiple_of(256) {
            self.0
                .formats
                .borrow_mut()
                .retain(|e| frame - e.used <= 256);
            self.0.runs.borrow_mut().retain(|_, entries| {
                entries.retain(|e| frame - e.used <= 256);
                !entries.is_empty()
            });
            true
        } else {
            false
        }
    }

    fn format(&self, face: Face, wrap: bool) -> Result<IDWriteTextFormat3> {
        let size = face.size();
        let mut formats = self.0.formats.borrow_mut();
        let used = self.0.generation.get();
        if let Some(hit) = formats
            .iter_mut()
            .find(|e| e.face == face && e.wrap == wrap)
        {
            hit.used = used;
            return Ok(hit.format.clone());
        }
        let (family, weight, optical, height, baseline_glyph) = match face {
            Face::Text(style, size) => {
                let m = style.metrics();
                (
                    w!("Segoe UI Variable"),
                    m.weight,
                    m.optical_size,
                    m.line_height * (size / m.size),
                    0x48,
                )
            }
            Face::Icon(size) => (w!("Segoe Fluent Icons"), 400, size, size, 0xe768),
        };
        // SAFETY: The factory owns the format and trimming sign. The one-code-unit
        // baseline sample is a glyph from the chosen family.
        unsafe {
            let factory = &self.0.factory;
            let format = factory.CreateTextFormat(
                family,
                None,
                &[
                    DWRITE_FONT_AXIS_VALUE {
                        axisTag: DWRITE_FONT_AXIS_TAG_OPTICAL_SIZE,
                        value: optical,
                    },
                    DWRITE_FONT_AXIS_VALUE {
                        axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT,
                        value: f32::from(weight),
                    },
                ],
                size,
                w!("en-US"),
            )?;
            format.SetFontFallback(&self.0.fallback)?;
            format.SetWordWrapping(if wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            })?;
            let base: IDWriteTextFormat = format.cast()?;
            // Derive the baseline from the selected font, centering its natural line
            // in the specified line height (also applies to Fluent icon glyphs).
            let sample =
                factory.CreateTextLayout(&[baseline_glyph], &base, size * 4., size * 4.)?;
            let mut natural = [DWRITE_LINE_METRICS::default()];
            let mut count = 0;
            sample.GetLineMetrics(Some(&mut natural), &mut count)?;
            base.SetLineSpacing(
                DWRITE_LINE_SPACING_METHOD_UNIFORM,
                height,
                natural[0].baseline + (height - natural[0].height) * 0.5,
            )?;
            format.SetTrimming(
                &DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                },
                &factory.CreateEllipsisTrimmingSign(&format)?,
            )?;
            formats.push(Format {
                face,
                wrap,
                format: format.clone(),
                used,
            });
            Ok(format)
        }
    }

    pub(super) fn layout(
        &self,
        text: &str,
        face: Face,
        width: f32,
        lines: u8,
    ) -> Result<(IDWriteTextLayout1, Size)> {
        let entry = self.cached(text, face, width, lines, Truncate::Tail, &[])?;
        Ok((entry.layout.clone(), entry.size))
    }

    pub(super) fn cached(
        &self,
        text: &str,
        face: Face,
        width: f32,
        lines: u8,
        truncate: Truncate,
        spans: &[TextSpan],
    ) -> Result<RefMut<'_, Entry>> {
        // DirectWrite imposes a finite layout extent. An unconstrained natural-width
        // query need only cover the UTF-16 run at its largest nominal advance.
        let size = face.size();
        let width = width.clamp(0., (text.len().max(1) as f32 + 1.) * size * 4.);
        let lines = lines.max(1);
        let used = self.0.generation.get();
        // 命中时只散列一次，只有新内容才复制缓存键。
        let mut entries = match RefMut::filter_map(self.0.runs.borrow_mut(), |c| c.get_mut(text)) {
            Ok(entries) => entries,
            Err(cache) => RefMut::map(cache, |c| c.entry(text.into()).or_default()),
        };
        if let Some(i) = entries.iter().position(|e| {
            e.face == face
                && e.lines == lines
                && e.truncate == truncate
                && (e.width == width
                    || (e.width >= width && e.size.width <= width + WIDTH_TOLERANCE))
                && &*e.spans == spans
        }) {
            entries[i].used = used;
            return Ok(RefMut::map(entries, |es| &mut es[i]));
        }
        let layout = self.shape(text, face, width, usize::from(lines), Some(truncate))?;
        // SAFETY: 在排版进入缓存前读取尺寸。
        unsafe {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let measured = Size::new(
                metrics
                    .widthIncludingTrailingWhitespace
                    .min(width)
                    .min(metrics.layoutWidth),
                metrics.height.min(metrics.layoutHeight),
            );
            entries.push(Entry {
                face,
                width,
                lines,
                truncate,
                spans: spans.into(),
                layout,
                size: measured,
                ink: None,
                used,
            });
            Ok(RefMut::map(entries, |es| {
                es.last_mut().expect("刚插入的排版")
            }))
        }
    }

    fn shape(
        &self,
        text: &str,
        face: Face,
        width: f32,
        lines: usize,
        truncate: Option<Truncate>,
    ) -> Result<IDWriteTextLayout1> {
        let utf16: Vec<_> = text.encode_utf16().collect();
        let range = DWRITE_TEXT_RANGE {
            startPosition: 0,
            length: utf16.len() as u32,
        };
        let (height, tracking, tabular) = match face {
            Face::Text(s, size) => {
                let m = s.metrics();
                (m.line_height * (size / m.size), m.tracking, m.tabular)
            }
            Face::Icon(size) => (size, 0., false),
        };
        let format = self.format(face, lines > 1)?;
        // SAFETY: The layout copies the UTF-16 slice and uses this factory's format.
        unsafe {
            let factory = &self.0.factory;
            let layout: IDWriteTextLayout1 = factory
                .CreateTextLayout(
                    &utf16,
                    &format,
                    width + WIDTH_TOLERANCE,
                    height * lines as f32,
                )?
                .cast()?;
            if !utf16.is_empty() {
                if tabular {
                    layout.SetTypography(&self.0.tabular, range)?;
                }
                let spacing = face.size() * tracking * 0.5;
                layout.SetCharacterSpacing(spacing, spacing, 0., range)?;
            }
            // 普通多行文字沿用系统省略，滚动正文按实际行首分段，不省略。
            if let Some(truncate) = truncate {
                if !text.is_empty()
                    && lines == 1
                    && matches!(face, Face::Text(..))
                    && !text.contains(NEWLINES)
                {
                    elide(&layout, text, range.length, width, truncate)?;
                }
            } else {
                layout.SetTrimming(&DWRITE_TRIMMING::default(), None)?;
            }
            Ok(layout)
        }
    }

    fn cells(&self, text: &str, style: TextStyle, width: f32) -> Result<Option<Vec<(f32, f32)>>> {
        if text.contains(['\r', '\n']) {
            return Ok(None);
        }
        let (layout, _) = self.layout(text, Face::text(style), width, 1)?;
        let mut result = Vec::with_capacity(text.chars().count());
        let mut pos = 0;
        for ch in text.chars() {
            let (mut x, mut y, mut hit) = Default::default();
            // SAFETY: pos is the leading UTF-16 offset of a scalar in this layout.
            unsafe {
                layout.HitTestTextPosition(pos, false, &mut x, &mut y, &mut hit)?;
            }
            // Complex clusters must be painted as a shaped run, never split a ligature.
            if !hit.isText.as_bool()
                || hit.isTrimmed.as_bool()
                || hit.length != ch.len_utf16() as u32
                || hit.bidiLevel != 0
                || x + hit.width > width + WIDTH_TOLERANCE
            {
                return Ok(None);
            }
            result.push((x, hit.width));
            pos += hit.length;
        }
        Ok(Some(result))
    }
}

impl TextMeasurer for TextLayouts {
    fn scroll_lines(&self, content: &Arc<str>, style: TextStyle, width: f32) -> Arc<[usize]> {
        self.index_scroll(content, style, width)
    }

    fn refine_scroll(&self, run: &ScrollRun, range: Range<usize>) -> (Option<Arc<[usize]>>, bool) {
        self.wrap_scroll(run, range).unwrap_or_else(|e| {
            self.0.error.replace(Some(e));
            (None, false)
        })
    }

    fn prepare_scroll(&self, run: &ScrollRun, range: Range<usize>) {
        if let Err(e) = self.cache_scroll(run, range) {
            self.0.error.replace(Some(e));
        }
    }

    fn measure_text(&self, text: &Text, max_width: f32, lines: u8) -> Size {
        self.cached(
            &text.content,
            Face::text(text.style),
            max_width,
            lines,
            text.truncate,
            &text.spans,
        )
        .map(|e| e.size)
        .unwrap_or_else(|e| {
            self.0.error.replace(Some(e));
            Size::default()
        })
    }

    fn measure(&self, text: &str, style: TextStyle, max_width: f32, lines: u8) -> Size {
        self.layout(text, Face::text(style), max_width, lines)
            .map(|(_, s)| s)
            .unwrap_or_else(|e| {
                self.0.error.replace(Some(e));
                Size::default()
            })
    }
    fn measure_cells(
        &self,
        text: &str,
        style: TextStyle,
        max_width: f32,
    ) -> Option<Vec<(f32, f32)>> {
        self.cells(text, style, max_width).unwrap_or_else(|e| {
            self.0.error.replace(Some(e));
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::Apartment;

    #[test]
    fn single_line_elision_keeps_whole_clusters_and_the_original_utf16_positions() -> Result<()> {
        let _apartment = Apartment::init()?;
        let layouts = TextLayouts::new()?;
        let face = Face::text(TextStyle::Label);
        let sample = "甲👩‍💻e\u{301}🇨🇳🫱🏽‍🫲🏿文件文件文件文件文件文件文件文件🫱🏽‍🫲🏿🇨🇳e\u{301}🧑‍💻乙";
        let len = sample.encode_utf16().count() as u32;
        for mode in [Truncate::Head, Truncate::Middle, Truncate::Tail] {
            for width in (18..130).step_by(3) {
                let entry = layouts.cached(sample, face, width as f32, 1, mode, &[])?;
                let mut hit = DWRITE_HIT_TEST_METRICS::default();
                let mut metrics = DWRITE_TEXT_METRICS::default();
                // SAFETY: 中央汉字始终位于省略区间，读取同一排版的原文位置与实际占宽。
                unsafe {
                    entry
                        .layout
                        .HitTestTextPosition(len / 2, false, &mut 0., &mut 0., &mut hit)?;
                    entry.layout.GetMetrics(&mut metrics)?;
                }
                assert!(
                    hit.isTrimmed.as_bool() || !hit.isText.as_bool(),
                    "{mode:?} {width}: {hit:?}"
                );
                assert!(
                    metrics.width <= width as f32 + WIDTH_TOLERANCE,
                    "{mode:?} {width}: {metrics:?}"
                );
                let left = hit.textPosition;
                let right = len - left - hit.length;
                for kept in [left, right] {
                    assert!(
                        matches!(kept, 0 | 1 | 6 | 8 | 12 | 21..),
                        "{mode:?} {width}: {left}/{right}"
                    );
                }
                if width >= 52 {
                    assert_eq!(right > 0, mode != Truncate::Tail);
                    assert_eq!(left > 0, mode != Truncate::Head);
                }
            }
            let narrow = layouts.cached(sample, face, 1., 1, mode, &[])?;
            assert_eq!(narrow.size.width, 0.);
        }
        let plain = layouts.layout(sample, face, 84., 1)?.0;
        let middle = layouts
            .cached(sample, face, 84., 1, Truncate::Middle, &[])?
            .layout
            .clone();
        assert_ne!(plain, middle);
        assert_eq!(
            layouts
                .cached(sample, face, 84., 1, Truncate::Middle, &[])?
                .layout,
            middle
        );
        for (s, lines) in [(sample, 2), ("一\n二", 1)] {
            let entry = layouts.cached(s, face, 72., lines, Truncate::Head, &[])?;
            let mut sign = None;
            // SAFETY: 两个样本都包含首字符。
            unsafe { entry.layout.GetInlineObject(0, &mut sign, None)? };
            assert!(sign.is_none());
        }
        Ok(())
    }

    #[test]
    fn narrow_ascii_tail_reserves_the_whole_ellipsis() -> Result<()> {
        let _apartment = Apartment::init()?;
        let layouts = TextLayouts::new()?;
        for width in [12.5, 15.] {
            let (layout, size) = layouts.layout(
                "WiiiiiWWWWWWWWxxxxx",
                Face::text(TextStyle::Label),
                width,
                1,
            )?;
            let mut hit = DWRITE_HIT_TEST_METRICS::default();
            // SAFETY: 首个 W 与省略号不能同时放下，首字符应被完整的省略号替换。
            unsafe { layout.HitTestTextPosition(0, false, &mut 0., &mut 0., &mut hit)? };
            assert!(
                hit.isTrimmed.as_bool() || !hit.isText.as_bool(),
                "{width}: {hit:?}"
            );
            assert!(hit.width > 0. && hit.left + hit.width <= size.width + WIDTH_TOLERANCE);
        }
        Ok(())
    }

    #[test]
    fn elision_rechecks_advances_after_reshaping() -> Result<()> {
        let _apartment = Apartment::init()?;
        let layouts = TextLayouts::new()?;
        for text in [
            "TiAVffiFontDisplay.doc",
            "تجربة لقياس الخط 2025",
            "中文\t文件目录覆盖\t扩展名",
        ] {
            for mode in [Truncate::Head, Truncate::Middle] {
                for w in (24..144).step_by(3) {
                    let entry = layouts.cached(
                        text,
                        Face::text(TextStyle::Title),
                        w as f32,
                        1,
                        mode,
                        &[],
                    )?;
                    let mut metrics = DWRITE_TEXT_METRICS::default();
                    // SAFETY: 直接复核排版宽度，不用宿主已钳制的测量值。
                    unsafe { entry.layout.GetMetrics(&mut metrics)? };
                    assert!(
                        metrics.width <= w as f32 + WIDTH_TOLERANCE,
                        "{text}: {mode:?}, {w}: {metrics:?}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn formats_are_shared_across_content_and_width_but_preserve_wrapping() -> Result<()> {
        let _apartment = Apartment::init()?;
        let layouts = TextLayouts::new()?;
        let face = Face::text(TextStyle::Title);
        for i in 0..32 {
            layouts.layout(&format!("标题 {i}"), face, 48. + i as f32, 1)?;
        }
        let first = layouts.format(face, false)?;
        assert_eq!(layouts.0.formats.borrow().len(), 1);
        layouts.layout("换行换行换行", face, 42., 3)?;
        let wrapped = layouts.format(face, true)?;
        assert_ne!(first, wrapped);
        assert_eq!(layouts.0.formats.borrow().len(), 2);
        // SAFETY: Both cached formats belong to this apartment's DirectWrite factory.
        unsafe {
            assert_eq!(first.GetWordWrapping(), DWRITE_WORD_WRAPPING_NO_WRAP);
            assert_eq!(wrapped.GetWordWrapping(), DWRITE_WORD_WRAPPING_WRAP);
        }
        Ok(())
    }
}
