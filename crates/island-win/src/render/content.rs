mod ring;

mod canvas;

use super::{
    Stats, created,
    text::{Face, TextLayouts},
};
use island_core::{
    DrawCommand,
    activity::HOST_ALERT_CHANNEL,
    arbiter::Owner,
    geometry::Point,
    layout::{Paint, SCROLL_GUTTER, segmented_cell},
    scene::{MAX_CLUSTER_BLOBS, MenuSnapshot},
    view::{
        Color, DecodedImage, ImageFit, Rect, Ring, Series, SeriesKind, Size, TextSpan, TextStyle,
    },
};
use std::{
    cell::OnceCell,
    collections::HashMap,
    f32::consts::TAU,
    io::{Cursor, Write},
    mem::ManuallyDrop,
    sync::{Arc, Weak},
};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, ERROR_INSUFFICIENT_BUFFER},
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D11::*,
            DirectWrite::{DWRITE_HIT_TEST_METRICS, DWRITE_TEXT_RANGE, IDWriteTextLayout1},
            Dxgi::{Common::*, IDXGIResource1},
        },
    },
    core::{Interface, Result},
};
use windows_numerics::{Matrix3x2, Vector2};

fn color(c: Color, opacity: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(c.r) / 255.,
        g: f32::from(c.g) / 255.,
        b: f32::from(c.b) / 255.,
        a: f32::from(c.a) / 255. * opacity,
    }
}

fn text_color(style: TextStyle, color: Option<Color>) -> Color {
    color.unwrap_or(match style {
        TextStyle::Subtitle => Color::TEXT_SECONDARY,
        TextStyle::Caption => Color::TEXT_TERTIARY,
        _ => Color::TEXT_PRIMARY,
    })
}

fn rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.right(),
        bottom: r.bottom(),
    }
}
fn rounded(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: rect(r),
        radiusX: radius,
        radiusY: radius,
    }
}

/// 菜单静止时，四边的单像素描边都对齐输入窗首末命中的像素。
fn snapped_menu_panel(menu: &MenuSnapshot<'_>, dpi: f32) -> Rect {
    let c = MenuSnapshot { scale: 1., ..*menu }.hit_contour();
    let bounds = c.rect();
    let mut left = (bounds.x * dpi).floor();
    let mut right = (bounds.right() * dpi).ceil();
    let mut top = (bounds.y * dpi).floor();
    let mut bottom = (bounds.bottom() * dpi).ceil();
    // 半像素临界处，反推端点再取整会与命中判定相差一列；两轴都采样像素中心的 SDF。
    let center = |pixel: f32| (pixel + 0.5) / dpi;
    if c.sdf(Point::new(center(left), c.center.y)) > 0. {
        left += 1.;
    }
    if c.sdf(Point::new(center(right - 1.), c.center.y)) > 0. {
        right -= 1.;
    }
    if c.sdf(Point::new(c.center.x, center(top))) > 0. {
        top += 1.;
    }
    if c.sdf(Point::new(c.center.x, center(bottom - 1.))) > 0. {
        bottom -= 1.;
    }
    Rect::new(
        (left - menu.bounds.x * dpi) / dpi,
        (top - menu.bounds.y * dpi) / dpi,
        (right - left).max(0.) / dpi,
        (bottom - top).max(0.) / dpi,
    )
}
fn props(scale: f32, options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: scale * 96.,
        dpiY: scale * 96.,
        bitmapOptions: options,
        ..Default::default()
    }
}

pub(super) struct Layers {
    pub view: ID3D11ShaderResourceView,
    pub count: u32,
    // 每个分量共用一张前景，每个 Blob 至多一张背景。换桶只重建 GPU 资源。
    pub(super) targets: [Option<ID2D1Bitmap1>; 2 * MAX_CLUSTER_BLOBS],
    pub(super) scratch: OnceCell<ID2D1Bitmap1>,
}

impl Layers {
    pub(super) fn scratch(&self, dc: &ID2D1DeviceContext) -> Result<&ID2D1Bitmap1> {
        // 普通文字与图形直接画到内容层。只有模糊过渡和离屏预览合成需要第二张整桶位图。
        if let Some(bitmap) = self.scratch.get() {
            return Ok(bitmap);
        }
        // SAFETY: 当前内容层与临时位图共用同一设备、像素尺寸和 DPI，均仅在绘制线程访问。
        let bitmap = unsafe {
            let target = self.target(0);
            let (mut x, mut y) = (0., 0.);
            target.GetDpi(&mut x, &mut y);
            dc.CreateBitmap(
                target.GetPixelSize(),
                None,
                0,
                &props(x / 96., D2D1_BITMAP_OPTIONS_TARGET),
            )?
        };
        Ok(self.scratch.get_or_init(|| bitmap))
    }

    pub fn target(&self, layer: usize) -> &ID2D1Bitmap1 {
        self.targets[layer]
            .as_ref()
            .expect("纹理数组已包含所需的前景和背景")
    }

    pub fn new(
        device: &ID3D11Device,
        dc: &ID2D1DeviceContext,
        (width, height): (u32, u32),
        count: u32,
        scale: f32,
    ) -> Result<Self> {
        // SAFETY: Each array slice is a distinct target of the same DXGI device.
        // The D3D view is unbound while D2D writes, including when a pooled chain resizes.
        unsafe {
            let texture = created(|out| {
                device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: count,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(out),
                )
            })?;
            let view = created(|out| {
                device.CreateShaderResourceView(
                    &texture,
                    Some(&D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        ViewDimension:
                            windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                                MipLevels: 1,
                                ArraySize: count,
                                ..Default::default()
                            },
                        },
                    }),
                    Some(out),
                )
            })?;
            let resource: IDXGIResource1 = texture.cast()?;
            let mut targets = [const { None }; 2 * MAX_CLUSTER_BLOBS];
            for (i, target) in targets[..count as usize].iter_mut().enumerate() {
                *target = Some(dc.CreateBitmapFromDxgiSurface(
                    &resource.CreateSubresourceSurface(i as u32)?,
                    Some(&props(
                        scale,
                        D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    )),
                )?);
            }
            Ok(Self {
                view,
                count,
                targets,
                scratch: OnceCell::new(),
            })
        }
    }
}

struct CachedImage {
    source: Weak<DecodedImage>,
    bitmap: ID2D1Bitmap1,
}

pub(super) struct TextInk {
    brushes: Vec<ID2D1SolidColorBrush>,
    highlights: Vec<(Rect, Option<Color>)>,
}

impl TextInk {
    fn new(
        dc: &ID2D1DeviceContext,
        layout: &IDWriteTextLayout1,
        size: Size,
        spans: &[TextSpan],
    ) -> Result<Self> {
        let mut brushes = Vec::new();
        let mut highlights = Vec::new();
        let mut hits = vec![DWRITE_HIT_TEST_METRICS::default(); 4];
        // SAFETY: 坐标来自此排版的原始 UTF-16 区间；命中缓冲不足时按系统回传的数量扩容。
        // 画刷和绘制上下文同属当前设备，只为此组片段的独占排版绑定一次。
        unsafe {
            // 若片段分界落在组合字形内部，整个字形簇沿用首字符的样式。
            let boundary = |offset: u32| -> Result<u32> {
                if offset == 0 {
                    return Ok(0);
                }
                let mut hit = DWRITE_HIT_TEST_METRICS::default();
                layout.HitTestTextPosition(offset - 1, false, &mut 0., &mut 0., &mut hit)?;
                Ok(hit.textPosition + hit.length)
            };
            for span in spans {
                let start = boundary(span.range.start)?;
                let end = boundary(span.range.end)?;
                if end <= start {
                    continue;
                }
                let mut count = 0;
                let test = |hits: &mut [_], count: &mut u32| {
                    layout.HitTestTextRange(start, end - start, 0., 0., Some(hits), count)
                };
                if let Err(e) = test(&mut hits, &mut count) {
                    if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                        return Err(e);
                    }
                    hits.resize(count as usize, DWRITE_HIT_TEST_METRICS::default());
                    test(&mut hits, &mut count)?;
                }
                let mut brush = None;
                for h in &hits[..count as usize] {
                    // 换行和双向文本可能产生多个可见区间；省略号由整段文字着色。
                    if !h.isText.as_bool() || h.isTrimmed.as_bool() || h.width <= 0. {
                        continue;
                    }
                    if let Some(c) = span.color {
                        let ink = match &brush {
                            Some(ink) => ink,
                            None => brush.insert(dc.CreateSolidColorBrush(&color(c, 1.), None)?),
                        };
                        layout.SetDrawingEffect(
                            ink,
                            DWRITE_TEXT_RANGE {
                                startPosition: h.textPosition,
                                length: h.length,
                            },
                        )?;
                    }
                    if span.highlight {
                        // 浅底是独立几何，不享受 DrawTextLayout 的裁剪，须限制在可见行框内。
                        let (x, y) = (h.left.max(0.), h.top.max(0.));
                        let w = (h.left + h.width).min(size.width) - x;
                        let h = (h.top + h.height).min(size.height) - y;
                        if w > 0. && h > 0. {
                            highlights.push((Rect::new(x, y, w, h), span.color));
                        }
                    }
                }
                brushes.extend(brush);
            }
        }
        Ok(Self {
            brushes,
            highlights,
        })
    }
}

pub(super) struct Painter {
    pub dc: ID2D1DeviceContext,
    solid: ID2D1SolidColorBrush,
    image: ID2D1BitmapBrush1,
    images: HashMap<(u64, u32, u32), CachedImage>,
    canvas_cache: canvas::Cache,
    semicircle: ID2D1Geometry,
    ring_layers: [ID2D1Layer; 2],
    ring_paths: [[Option<ID2D1PathGeometry>; Ring::MAX_SEGMENTS as usize]; 2],
    blur: ID2D1Effect,
    fade: [ID2D1LinearGradientBrush; 2],
    layouts: TextLayouts,
}

impl Painter {
    pub fn new(device: &ID2D1Device, layouts: TextLayouts, scale: f32) -> Result<Self> {
        layouts.discard_inks();
        // SAFETY: Resources share the UI thread's D2D device context.
        unsafe {
            let dc = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetDpi(96. * scale, 96. * scale);
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let solid = dc.CreateSolidColorBrush(&color(Color::TEXT_PRIMARY, 1.), None)?;
            let image = dc.CreateBitmapBrush(
                None,
                Some(&D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    interpolationMode: D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                    ..Default::default()
                }),
                None,
            )?;
            let semicircle = dc
                .GetFactory()?
                .CreateRectangleGeometry(&D2D_RECT_F {
                    left: -1.,
                    top: -1.,
                    right: 1.,
                    bottom: 0.,
                })?
                .cast()?;
            let ring_layers = [dc.CreateLayer(None)?, dc.CreateLayer(None)?];
            let blur = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
            let stops = dc.CreateGradientStopCollection(
                &[0., 1.].map(|t| D2D1_GRADIENT_STOP {
                    position: t,
                    color: color(Color::TEXT_PRIMARY, t),
                }),
                D2D1_COLOR_SPACE_SRGB,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_BUFFER_PRECISION_8BPC_UNORM,
                D2D1_EXTEND_MODE_CLAMP,
                D2D1_COLOR_INTERPOLATION_MODE_PREMULTIPLIED,
            )?;
            let brush = || {
                dc.CreateLinearGradientBrush(
                    &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: Vector2::zero(),
                        endPoint: Vector2::new(0., 4.),
                    },
                    None,
                    &stops,
                )
            };
            Ok(Self {
                solid,
                image,
                images: HashMap::new(),
                canvas_cache: canvas::Cache::default(),
                semicircle,
                ring_layers,
                ring_paths: [const { [const { None }; Ring::MAX_SEGMENTS as usize] }; 2],
                blur,
                fade: [brush()?, brush()?],
                dc,
                layouts,
            })
        }
    }

    fn ink(&self, c: Color, alpha: f32) -> &ID2D1SolidColorBrush {
        // SAFETY: Draw calls snapshot the brush properties on this context.
        unsafe { self.solid.SetColor(&color(c, alpha)) }
        &self.solid
    }

    // 按钮底、开关和滑块背轨共用三态透明度，切换中途从当前采样续接。
    fn surface(&self, accent: Option<Color>, c: &DrawCommand<'_>) -> &ID2D1SolidColorBrush {
        let (idle, hover, pressed) = match (accent, c.owner) {
            // 宿主 Alert 主操作用实色胶囊，复用普通按钮的反馈弹簧和禁用过渡。
            (Some(a), Owner::Alert(id)) if id.plugin.as_ref() == HOST_ALERT_CHANNEL => {
                (a.with_alpha(0.92), a, a.with_alpha(0.80))
            }
            (Some(a), _) => a.accent_button_tints(),
            (None, _) => (
                Color::SURFACE_SUBTLE,
                Color::SURFACE_HOVER,
                Color::SURFACE_PRESSED,
            ),
        };
        let t = c.button_feedback;
        let (from, to, f) = if t <= 1. {
            (idle, hover, t)
        } else {
            (hover, pressed, t - 1.)
        };
        let alpha = (f32::from(from.a) + (f32::from(to.a) - f32::from(from.a)) * f) / 255.;
        self.ink(
            from.with_alpha(1.),
            alpha * c.opacity * (1. + c.button_state.min(0.)),
        )
    }

    fn prepare_image(&mut self, src: &Arc<DecodedImage>) -> Result<()> {
        let key = (src.source_hash, src.width, src.height);
        if let Some(hit) = self.images.get_mut(&key) {
            if hit.source.strong_count() == 0 {
                hit.source = Arc::downgrade(src);
            }
        } else {
            let pitch = src.width.checked_mul(4).ok_or(E_INVALIDARG)?;
            if pitch == 0
                || src.height == 0
                || (pitch as usize).checked_mul(src.height as usize) != Some(src.bgra.len())
            {
                return Err(E_INVALIDARG.into());
            }
            // SAFETY: The validated premultiplied BGRA slice spans pitch × height bytes.
            let bitmap = unsafe {
                self.dc.CreateBitmap(
                    D2D_SIZE_U {
                        width: src.width,
                        height: src.height,
                    },
                    Some(src.bgra.as_ptr().cast()),
                    pitch,
                    &props(1., D2D1_BITMAP_OPTIONS_NONE),
                )?
            };
            self.images.insert(
                key,
                CachedImage {
                    source: Arc::downgrade(src),
                    bitmap,
                },
            );
        }
        // SAFETY: The bitmap brush retains the cached bitmap for this draw.
        unsafe {
            self.image.SetBitmap(&self.images[&key].bitmap);
        }
        Ok(())
    }

    pub fn prune_caches(&mut self) {
        self.images.retain(|_, i| i.source.strong_count() > 0);
        self.canvas_cache.prune();
    }

    pub fn segment(&self, mut r: Rect, alpha: f32, origin: (f32, f32)) {
        r.x -= origin.0;
        r.y -= origin.1;
        // SAFETY: 簇的内容层已绑定，当前位于 BeginDraw 和 EndDraw 之间。
        unsafe {
            self.dc.SetTransform(&Matrix3x2::identity());
            self.dc.FillRoundedRectangle(
                &rounded(r, r.height * 0.5),
                self.ink(Color::TEXT_PRIMARY, alpha),
            );
        }
    }

    pub fn menu(&self, menu: &MenuSnapshot<'_>, origin: (f32, f32), dpi: f32) -> Result<()> {
        let bounds = menu.bounds;
        let scale = menu.scale;
        let panel = snapped_menu_panel(menu, dpi);
        let x = bounds.x - origin.0 / dpi + (1. - scale) * bounds.width * 0.5;
        let y = bounds.y - origin.1 / dpi + (1. - scale) * bounds.height * 0.5;
        let transform = Matrix3x2::scale(scale, scale);
        // SAFETY: Geometry and text share one center-scaled DIP transform. The menu
        // target is transparent and uses the context's grayscale text antialiasing.
        unsafe {
            self.dc
                .SetTransform(&(transform * Matrix3x2::translation(x, y)));
            self.dc.FillRoundedRectangle(
                &rounded(panel, menu.radius),
                self.ink(Color::rgba(0x1414_16F2), 1.),
            );
            if panel.width > 0. && panel.height > 0. {
                // D2D 沿轮廓居中描边，内缩半个描边宽度，缩放中仍为一个物理像素。
                let width = (1. / (dpi * scale)).min(panel.width).min(panel.height);
                let inset = width * 0.5;
                self.dc.DrawRoundedRectangle(
                    &rounded(panel.outset(-inset), (menu.radius - inset).max(0.)),
                    self.ink(Color::rgba(0xFFFF_FF1F), 1.),
                    width,
                    None,
                );
            }
            // 将平移折回行原点，缩放时也让 DirectWrite 按物理像素对齐基线。
            self.dc.SetTransform(&transform);
            for (index, label) in menu.labels.iter().enumerate() {
                let mut row = menu.row_rect(index);
                row.x += x / scale - bounds.x;
                row.y += y / scale - bounds.y;
                let pressed = menu.pressed == Some(index);
                if pressed || menu.selected == Some(index) {
                    let fill = if pressed {
                        Color::SURFACE_PRESSED
                    } else {
                        Color::SURFACE_HOVER
                    };
                    self.dc.FillRoundedRectangle(
                        &rounded(row, (menu.radius - menu.padding).max(0.)),
                        self.ink(fill, 1.),
                    );
                }
                let (layout, size) = self.layouts.layout(
                    label,
                    Face::text(TextStyle::Subtitle),
                    (row.width - 2. * menu.padding).max(0.),
                    1,
                )?;
                self.dc.DrawTextLayout(
                    Vector2::new(row.x + menu.padding, row.center().1 - size.height * 0.5),
                    &layout,
                    self.ink(Color::TEXT_PRIMARY, 1.),
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }
        }
        Ok(())
    }

    fn primitive(&mut self, c: &DrawCommand<'_>, r: Rect) -> Result<()> {
        // SAFETY: All geometry is local to the current cluster target; transforms are
        // reset on every primitive. The context retains resources until EndDraw.
        unsafe {
            let dc = self.dc.clone();
            dc.SetTransform(&Matrix3x2::identity());
            // 在当前变换下直接栅格化缓存的排版，全程由 DirectWrite 对齐基线并保留小数字距。
            // 始终直接传原点，避免 125% 下矩阵平移多出亚像素相位。
            let text_origin = |x: f32, y: f32, scale: f32| {
                // 字号弹簧过冲或选项被压至零时，避免反算原点除零。
                let scale = scale.max(f32::EPSILON);
                if scale != 1. {
                    dc.SetTransform(&Matrix3x2::scale(scale, scale));
                }
                Vector2::new(x / scale, y / scale)
            };
            match c.paint {
                Paint::Text(run) => {
                    let mut utf8 = [0; 4];
                    let (s, width) = match c.glyph {
                        Some(ch) => (&*ch.encode_utf8(&mut utf8), f32::MAX),
                        None => (run.text.content.as_ref(), c.layout_size.width),
                    };
                    let mut entry = self.layouts.cached(
                        s,
                        Face::Text(
                            run.text.style,
                            c.font_size.unwrap_or(run.text.style.metrics().size),
                        ),
                        width,
                        run.text.lines,
                        run.text.truncate,
                        &run.text.spans,
                    )?;
                    if entry.size.width <= 0. {
                        return Ok(());
                    }
                    let x = if c.glyph.is_some() {
                        r.x
                    } else {
                        r.center().0 - c.layout_size.width * c.scale * 0.5
                    };
                    let y = r.center().1 - c.scale * entry.size.height * 0.5;
                    let origin = text_origin(x, y, c.scale);
                    let foreground = text_color(run.text.style, run.text.color);
                    if !run.text.spans.is_empty() && entry.ink.is_none() {
                        entry.ink = Some(Box::new(TextInk::new(
                            &dc,
                            &entry.layout,
                            entry.size,
                            &run.text.spans,
                        )?));
                    }
                    // 不同高度共用同一排版；仅在绘制时按居中的实际行框裁剪文字和浅底。
                    let clip = entry.ink.is_some() && entry.size.height > c.layout_size.height;
                    if clip {
                        let top = (entry.size.height - c.layout_size.height) * 0.5;
                        dc.PushAxisAlignedClip(
                            &rect(Rect::new(
                                origin.X,
                                origin.Y + top,
                                c.layout_size.width,
                                c.layout_size.height,
                            )),
                            D2D1_ANTIALIAS_MODE_ALIASED,
                        );
                    }
                    if let Some(ink) = &entry.ink {
                        for &(mut r, tint) in &ink.highlights {
                            r.x += origin.X;
                            r.y += origin.Y;
                            dc.FillRoundedRectangle(
                                &rounded(r, 3.0f32.min(r.width.min(r.height) * 0.5)),
                                self.ink(tint.unwrap_or(foreground), c.opacity * 0.2),
                            );
                        }
                        for brush in &ink.brushes {
                            brush.SetOpacity(c.opacity);
                        }
                    }
                    dc.DrawTextLayout(
                        origin,
                        &entry.layout,
                        self.ink(foreground, c.opacity),
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                    if clip {
                        dc.PopAxisAlignedClip();
                    }
                }
                Paint::ScrollText(run) => {
                    let rows = self.layouts.scroll_rows(run)?;
                    let Size { width, height } = c.layout_size;
                    let line = run.style.metrics().line_height;
                    let total = line * run.lines.len() as f32;
                    let origin = text_origin(
                        r.center().0 - (width + SCROLL_GUTTER) * c.scale * 0.5,
                        r.center().1 - height * c.scale * 0.5,
                        c.scale,
                    );
                    let bounds = Rect::new(origin.X, origin.Y, width, height);
                    dc.PushAxisAlignedClip(&rect(bounds), D2D1_ANTIALIAS_MODE_ALIASED);
                    let ink = self.ink(text_color(run.style, run.color), c.opacity);
                    for (i, layout) in rows.iter() {
                        let y = *i as f32 * line - c.scroll_y;
                        if y < height && y + line > 0. {
                            dc.DrawTextLayout(
                                Vector2::new(origin.X, origin.Y + y),
                                layout,
                                ink,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP
                                    | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                            );
                        }
                    }
                    dc.PopAxisAlignedClip();
                    if total > height {
                        let h = (height * height / total).max(16.).min(height);
                        let t = (c.scroll_y / (total - height)).clamp(0., 1.);
                        let thumb = Rect::new(
                            bounds.right() + SCROLL_GUTTER - 3.,
                            bounds.y + t * (height - h),
                            3.,
                            h,
                        );
                        dc.FillRoundedRectangle(
                            &rounded(thumb, 1.5),
                            self.ink(Color::TEXT_TERTIARY, c.opacity),
                        );
                    }
                }
                Paint::Symbol(s) => {
                    let mut utf8 = [0; 4];
                    // 同一字形共用固定字号的排版；只缩放绘制，避免逐帧排版或除以极小目标字号。
                    const EM: f32 = 16.;
                    let (layout, size) = self.layouts.layout(
                        s.id.glyph().encode_utf8(&mut utf8),
                        Face::Icon(EM),
                        f32::MAX,
                        1,
                    )?;
                    if let Some(bg) = s.badge {
                        dc.FillRoundedRectangle(&rounded(r, c.radius), self.ink(bg, c.opacity));
                    }
                    let glyph = c.font_size.expect("布局已确定字形尺寸") * c.scale;
                    let scale = glyph.min(r.width).min(r.height) / EM;
                    let origin = text_origin(
                        r.center().0 - size.width * scale * 0.5,
                        r.center().1 - size.height * scale * 0.5,
                        scale,
                    );
                    dc.DrawTextLayout(
                        origin,
                        &layout,
                        self.ink(s.color.unwrap_or(Color::TEXT_PRIMARY), c.opacity),
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                    );
                }
                Paint::Image(source, fit) => {
                    self.prepare_image(source)?;
                    let center = r.midpoint();
                    let centered = |w, h| Rect::around(center, Size::new(w, h));
                    let circle = |radius| D2D1_ELLIPSE {
                        point: Vector2::new(center.x, center.y),
                        radiusX: radius,
                        radiusY: radius,
                    };
                    let mut clip = r;
                    if *fit == ImageFit::Avatar {
                        // 形变中两轴缩放可能不同。按短边画正圆，黑底同时隔开重叠处和透明像素。
                        let radius = r.width.min(r.height) * 0.5;
                        dc.FillEllipse(&circle(radius), self.ink(Color::ISLAND_BG, c.opacity));
                        let side = 2. * (radius - (1.5 * c.scale).min(radius * 0.2));
                        clip = centered(side, side);
                    }
                    // 按原图比例适配实时内容框，只有笔刷变换使用 WIC 取整后的纹理尺寸。
                    let (w, h) = (source.natural.0 as f32, source.natural.1 as f32);
                    let bitmap = match fit {
                        ImageFit::Stretch => clip,
                        ImageFit::Contain => {
                            let k = (clip.width / w).min(clip.height / h);
                            clip = centered(w * k, h * k);
                            clip
                        }
                        ImageFit::Cover | ImageFit::Avatar => {
                            let k = (clip.width / w).max(clip.height / h);
                            centered(w * k, h * k)
                        }
                    };
                    self.image.SetTransform(
                        &(Matrix3x2::scale(
                            bitmap.width / source.width as f32,
                            bitmap.height / source.height as f32,
                        ) * Matrix3x2::translation(bitmap.x, bitmap.y)),
                    );
                    self.image.SetOpacity(c.opacity);
                    if *fit == ImageFit::Avatar {
                        dc.FillEllipse(&circle(clip.width * 0.5), &self.image);
                    } else {
                        let radius = c.radius.min(clip.width.min(clip.height) * 0.5);
                        dc.FillRoundedRectangle(&rounded(clip, radius), &self.image);
                    }
                    self.image.SetBitmap(None);
                }
                Paint::Button(button) => {
                    dc.FillRoundedRectangle(&rounded(r, c.radius), self.surface(button.accent, c));
                    // 选中描边内切，始终与外偏的键盘焦点环分开。
                    if c.button_state > 0. {
                        let width = (1.5 * c.scale).min(c.radius);
                        dc.DrawRoundedRectangle(
                            &rounded(r.outset(-width * 0.5), c.radius - width * 0.5),
                            self.ink(Color::TEXT_PRIMARY, c.opacity * c.button_state * 0.8),
                            width,
                            None,
                        );
                    }
                }
                Paint::PageIndicator { count, .. } => {
                    // 伸长量在相邻两点间交接，整列始终居中，点间净距不跳动。
                    let last = f32::from(count - 1);
                    let position = c.progress.unwrap_or_default() * last;
                    let unit = (r.width / 4.).min(r.height / (12. + 9. * last));
                    let mut y = r.center().1 - (12. + 9. * last) * unit * 0.5;
                    for i in 0..*count {
                        let weight = (1. - (position - f32::from(i)).abs()).max(0.);
                        let height = (4. + 8. * weight) * unit;
                        let dot = Rect::new(r.center().0 - 2. * unit, y, 4. * unit, height);
                        dc.FillRoundedRectangle(
                            &rounded(dot, 2. * unit),
                            self.ink(Color::TEXT_PRIMARY, c.opacity * (0.25 + 0.75 * weight)),
                        );
                        y += height + 5. * unit;
                    }
                }
                Paint::Toggle(toggle) => {
                    let t = c.progress.expect("开关已采样状态弹簧");
                    let track = rounded(r, c.radius);
                    dc.FillRoundedRectangle(&track, self.surface(None, c));
                    let tint = t * (0.8 + 0.1 * c.button_feedback);
                    dc.FillRoundedRectangle(
                        &track,
                        self.ink(toggle.color.unwrap_or(c.accent), c.opacity * tint),
                    );
                    // 白色拨钮在两端与轨道同心，行程中段对称拉长，反向时不跳变。
                    let diameter = r.height.min(r.width) * (20. / 26.);
                    let travel = (r.width - r.height).max(0.);
                    let width = diameter + travel * (4. / 3.) * t * (1. - t);
                    let x = r.center().0 + travel * (t - 0.5);
                    let knob = Rect::new(
                        x - width * 0.5,
                        r.center().1 - diameter * 0.5,
                        width,
                        diameter,
                    );
                    dc.FillRoundedRectangle(
                        &rounded(knob, diameter * 0.5),
                        self.ink(Color::TEXT_PRIMARY, c.opacity),
                    );
                }
                Paint::Segmented(p, count) => {
                    dc.FillRoundedRectangle(
                        &rounded(r, c.radius),
                        self.ink(Color::SURFACE_SUBTLE, c.opacity),
                    );
                    let cell = segmented_cell(r, *count, c.progress.unwrap_or(p.value), c.scale);
                    let tint = p.color.unwrap_or(c.accent).accent_button_tints().0;
                    dc.FillRoundedRectangle(
                        &rounded(cell, cell.height.min(cell.width) * 0.5),
                        self.ink(tint, c.opacity),
                    );
                }
                Paint::Choice(option) => {
                    // 强调底移到新选项的同时淡出悬停层，快照到达时不突变。
                    let selection = c.progress.unwrap_or_default();
                    let hover = 0.06 * c.button_feedback * (1. - selection);
                    if !option.disabled && hover > 0. {
                        dc.FillRoundedRectangle(
                            &rounded(r, c.radius),
                            self.ink(Color::TEXT_PRIMARY, hover * c.opacity),
                        );
                    }
                    // 用终态列宽缓存单行省略排版，按压和重排只改变绘制变换。
                    let (layout, size) = self.layouts.layout(
                        &option.label,
                        Face::text(TextStyle::Label),
                        (c.layout_size.width - 12.).max(0.),
                        1,
                    )?;
                    let scale = c
                        .scale
                        .min(r.width / size.width.max(1.))
                        .min(r.height / size.height.max(1.));
                    let origin = text_origin(
                        r.center().0 - size.width * scale * 0.5,
                        r.center().1 - size.height * scale * 0.5,
                        scale,
                    );
                    let ink = if option.disabled {
                        self.ink(Color::TEXT_DISABLED, c.opacity)
                    } else {
                        self.ink(Color::TEXT_PRIMARY, (0.72 + 0.28 * selection) * c.opacity)
                    };
                    dc.DrawTextLayout(origin, &layout, ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                }
                Paint::Progress(p) | Paint::Slider(p) => {
                    let track = if matches!(c.paint, Paint::Slider(_)) {
                        self.surface(None, c)
                    } else {
                        self.ink(Color::SURFACE_SUBTLE, c.opacity)
                    };
                    dc.FillRoundedRectangle(&rounded(r, c.radius), track);
                    let width = r.width * c.progress.unwrap_or(p.value);
                    let brush = self.ink(p.color.unwrap_or(c.accent), c.opacity);
                    if width > 0. {
                        dc.FillRoundedRectangle(
                            &rounded(Rect { width, ..r }, c.radius.min(width * 0.5)),
                            brush,
                        );
                    }
                    if c.thumb_radius > 0. {
                        // 定位点与前景共用进度采样，在首尾仍完整显示。
                        dc.FillEllipse(
                            &D2D1_ELLIPSE {
                                point: Vector2::new(r.x + width, r.center().1),
                                radiusX: c.thumb_radius,
                                radiusY: c.thumb_radius,
                            },
                            brush,
                        );
                    }
                }
                Paint::ProgressBar(bar) => {
                    let value = c.progress.expect("进度条已有宿主采样");
                    let ink = bar.progress.color.unwrap_or(c.accent);
                    let (start, end) = if bar.indeterminate {
                        let start = value * 0.7;
                        (start, start + 0.3)
                    } else {
                        (0., value)
                    };
                    let segments = bar.segments.max(1);
                    let n = f32::from(segments);
                    // 间距不占读数；窄 Slot 内为每段保留至少一半可绘制宽度。
                    let gap = (2. * c.scale).min(r.width / (2. * n));
                    let span = (r.width - (n - 1.) * gap) / n;
                    for i in 0..segments {
                        let i = f32::from(i);
                        let x = r.x + i * (span + gap);
                        let local = |v: f32| (v * n - i).clamp(0., 1.);
                        let fill = |a: f32, b: f32, color, alpha| {
                            let width = span * (b - a);
                            if width > 0. {
                                let rect = Rect {
                                    x: x + span * a,
                                    width,
                                    ..r
                                };
                                dc.FillRoundedRectangle(
                                    &rounded(rect, c.radius.min(width * 0.5)),
                                    self.ink(color, c.opacity * alpha),
                                );
                            }
                        };
                        fill(0., 1., bar.track, 1.);
                        // 缓冲整层垫在前景下，半透明前景跨越分段时不产生色阶。
                        if let Some(buffer) = c.buffer {
                            fill(0., local(buffer), ink, 0.4);
                        }
                        fill(local(start), local(end), ink, 1.);
                    }
                }
                Paint::Ring(p) => self.ring(*p, c, r)?,
                Paint::Spinner(color) => {
                    // 弧心从正右方的 135° 匀速前进；进度环从正上方计角。
                    let value = 0.46 + 0.28 * (c.phase * TAU).cos();
                    let ring = Ring {
                        value,
                        color: *color,
                        width: None,
                        start_angle: 225. + 360. * c.phase - 180. * value,
                        clockwise: true,
                        round: true,
                        segments: 1,
                        gauge: false,
                    };
                    self.ring(ring, c, r)?;
                }
                Paint::Series(s) => self.series(s, c, r),
                Paint::Canvas(canvas) => {
                    let Some((sx, sy)) = canvas.scale_to(r) else {
                        return Ok(());
                    };
                    let scale = Matrix3x2::scale(sx, sy);
                    let bounds = Rect::new(0., 0., canvas.width, canvas.height);
                    let mut tile = |x, y| {
                        dc.SetTransform(&(scale * Matrix3x2::translation(x, y)));
                        self.canvas(bounds, &canvas.ops, c)
                    };
                    let result = if let Some(scroll) = canvas.scroll
                        && c.phase > 0.
                    {
                        // 外层固定在 View，内层跟随每份图块，越界笔画不能串到另一份。
                        dc.PushAxisAlignedClip(&rect(r), D2D1_ANTIALIAS_MODE_ALIASED);
                        let (dx, dy) = if scroll.vertical {
                            (0., r.height)
                        } else {
                            (r.width, 0.)
                        };
                        let (x, y) = (r.x + dx * c.phase, r.y + dy * c.phase);
                        let result = tile(x, y).and_then(|_| tile(x - dx, y - dy));
                        dc.PopAxisAlignedClip();
                        result
                    } else {
                        tile(r.x, r.y)
                    };
                    dc.SetTransform(&Matrix3x2::identity());
                    result?;
                }
            }
            Ok(())
        }
    }

    fn series(&self, s: &Series, c: &DrawCommand<'_>, r: Rect) {
        let n = s.samples.len();
        let color = s.color.unwrap_or(c.accent);
        let sample = |i: usize| {
            c.samples
                .get(i)
                .map_or(s.samples[i], |p| p.value)
                .clamp(0., 1.)
        };
        let dc = &self.dc;
        // SAFETY: 复用当前绘制上下文和画刷，坐标在本次 DrawCommand 的局部矩形内。
        unsafe {
            if s.kind == SeriesKind::Sparkline {
                // 端点留出半径，短线和圆头直接拼接，避免每帧为整条折线新建路径。
                let pad = (2. * c.scale).min(r.width.min(r.height) * 0.5);
                let point = |i| {
                    Vector2::new(
                        r.x + pad + (r.width - 2. * pad) * i as f32 / (n - 1) as f32,
                        r.bottom() - pad - (r.height - 2. * pad) * sample(i),
                    )
                };
                let brush = self.ink(color, c.opacity);
                let mut from = point(0);
                for i in 0..n {
                    let to = point(i);
                    if i > 0 {
                        dc.DrawLine(from, to, brush, pad, None);
                    }
                    let radius = if i + 1 == n { pad } else { pad * 0.5 };
                    dc.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: to,
                            radiusX: radius,
                            radiusY: radius,
                        },
                        brush,
                    );
                    from = to;
                }
                return;
            }
            let step = r.width / n as f32;
            let width = (step * 0.62).min(r.height).min(10. * c.scale);
            let played = c.progress.unwrap_or(1.) * n as f32;
            for i in 0..n {
                let height = (r.height * sample(i)).max(width.min(3. * c.scale));
                let x = r.x + (i as f32 + 0.5) * step - width * 0.5;
                // 波形围绕中线伸缩，播放位置在一根柱宽内平滑提亮；频谱始终贴底。
                let (y, opacity) = if s.kind == SeriesKind::Waveform {
                    (
                        r.center().1 - height * 0.5,
                        0.28 + 0.72 * (played - i as f32).clamp(0., 1.),
                    )
                } else {
                    (r.bottom() - height, 1.)
                };
                let bar = Rect::new(x, y, width, height);
                dc.FillRoundedRectangle(
                    &rounded(bar, width.min(height) * 0.5),
                    self.ink(color, opacity * c.opacity),
                );
            }
        }
    }

    pub(super) fn command(
        &mut self,
        c: DrawCommand<'_>,
        origin: (f32, f32),
        layers: &Layers,
        index: usize,
    ) -> Result<()> {
        let local = |r: Rect| Rect {
            x: r.x - origin.0,
            y: r.y - origin.1,
            ..r
        };
        let r = local(c.rect);
        let page = c.page_clip.map(local);
        let pad = 3. * c.blur + 1.;
        if page.is_some_and(|v| r.bottom() + pad <= v.y || r.y - pad >= v.bottom()) {
            return Ok(());
        }
        let target = layers.target(index);
        // SAFETY: 切回内容层后才读取临时位图。数字直接在固定的渐隐窗内绘制。
        unsafe {
            let effect = if c.blur > 0. {
                let scratch = layers.scratch(&self.dc)?;
                self.dc.SetTarget(scratch);
                self.dc.Clear(None);
                let draw = self.primitive(&c, r);
                let flush = self.dc.Flush(None, None);
                self.dc.SetTarget(target);
                super::finish_draw(draw, flush)?;
                self.blur.SetValue(
                    D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                    D2D1_PROPERTY_TYPE_FLOAT,
                    &c.blur.to_ne_bytes(),
                )?;
                Some((self.blur.GetOutput()?, scratch))
            } else {
                None
            };
            self.dc.SetTransform(&Matrix3x2::identity());
            if let Some(clip) = page {
                self.dc
                    .PushAxisAlignedClip(&rect(clip), D2D1_ANTIALIAS_MODE_ALIASED);
            }
            let mask = c.digit_window.map(local);
            let mut pushed = 0;
            if let Some(w) = mask.or(page) {
                // 翻页只在墨迹碰到视口边缘时复用数字渐隐画刷，页内不增加合成层。
                let bounds = Rect::new(w.x - pad, w.y, w.width + 2. * pad, w.height);
                let top = page.map_or(w.y, |v| v.y.max(w.y));
                let bottom = page.map_or(w.bottom(), |v| v.bottom().min(w.bottom()));
                let fade = if mask.is_some() { 4. } else { 8. };
                for (brush, start, end, overlaps) in [
                    (&self.fade[0], top, top + fade, r.y - pad < top + fade),
                    (
                        &self.fade[1],
                        bottom,
                        bottom - fade,
                        r.bottom() + pad > bottom - fade,
                    ),
                ] {
                    if mask.is_none() && !overlaps {
                        continue;
                    }
                    brush.SetStartPoint(Vector2::new(0., start));
                    brush.SetEndPoint(Vector2::new(0., end));
                    let mut parameters = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: rect(bounds),
                        maskTransform: Matrix3x2::identity(),
                        opacity: 1.,
                        opacityBrush: ManuallyDrop::new(Some(brush.clone().into())),
                        ..Default::default()
                    };
                    self.dc.PushLayer(&parameters, None);
                    ManuallyDrop::drop(&mut parameters.opacityBrush);
                    pushed += 1;
                }
            }
            let result = if let Some((output, scratch)) = &effect {
                self.blur.SetInput(0, *scratch, true);
                self.dc.PushAxisAlignedClip(
                    &rect(r.outset(3. * c.blur + 1.)),
                    D2D1_ANTIALIAS_MODE_ALIASED,
                );
                self.dc.DrawImage(
                    output,
                    None,
                    None,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    D2D1_COMPOSITE_MODE_SOURCE_OVER,
                );
                self.dc.PopAxisAlignedClip();
                Ok(())
            } else {
                self.primitive(&c, r)
            };
            for _ in 0..pushed {
                self.dc.PopLayer();
            }
            if page.is_some() {
                self.dc.PopAxisAlignedClip();
            }
            if effect.is_some() {
                // Submit the masked effect before another command reuses the scratch bitmap.
                let flush = self.dc.Flush(None, None);
                self.blur.SetInput(0, None, true);
                super::finish_draw(result, flush)
            } else {
                result
            }
        }
    }

    pub fn stats(&self, r: Rect, stats: &Stats) -> Result<()> {
        let mut buf = Cursor::new([0u8; 192]);
        write!(
            buf,
            "#{}  {:.1}ms  {:.0}fps  ",
            stats.frame, stats.interval_ms, stats.fps
        )
        .expect("bounded diagnostic caption");
        if let Some(c) = stats.displayed {
            write!(buf, "m≥{} s≥{}", c.misses, c.skipped)
        } else {
            write!(buf, "est. miss {}", stats.dropped)
        }
        .expect("bounded counters");
        let s = std::str::from_utf8(&buf.get_ref()[..buf.position() as usize])
            .expect("formatted UTF-8");
        let height = TextStyle::Caption.metrics().line_height;
        // SAFETY: The caption is drawn into the same SDF-masked cluster target.
        unsafe {
            self.dc.SetTransform(&Matrix3x2::identity());
            let expanded = r.height >= 80.;
            let inset = if expanded { 24. } else { 12. };
            let y = r.bottom() - height - if expanded { 6. } else { 0. };
            if !expanded {
                self.dc.FillRectangle(
                    &rect(Rect::new(r.x, y, r.width, height)),
                    self.ink(Color::ISLAND_BG, 1.),
                );
            }
            let mut x = r.x + inset;
            for ch in s.chars() {
                let mut glyph = [0; 4];
                let (layout, Size { width, .. }) = self.layouts.layout(
                    ch.encode_utf8(&mut glyph),
                    Face::text(TextStyle::Caption),
                    f32::MAX,
                    1,
                )?;
                self.dc.DrawTextLayout(
                    Vector2::new(x, y),
                    &layout,
                    self.ink(Color::TEXT_SECONDARY, 1.),
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
                x += width;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl Painter {
    pub(super) fn cache_counts(&self) -> (usize, usize) {
        (self.images.len(), self.canvas_cache.len())
    }

    pub(super) fn has_image_binding(&self) -> bool {
        // SAFETY: The test inspects the bitmap brush on its owning D2D thread.
        unsafe { self.image.GetBitmap().is_ok() }
    }

    pub(super) fn has_blur_input(&self) -> bool {
        // SAFETY: The owning test reads the Gaussian Blur effect's sole input slot.
        unsafe { self.blur.GetInput(0).is_ok() }
    }
}
