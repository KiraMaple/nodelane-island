use super::{Layers, created};
use island_core::{
    Stage, TextMeasurer,
    geometry::Contour,
    scene::{BlobId, Cluster, FocusRing, Frame, MAX_CLUSTER_BLOBS},
    view::{Color, Rect},
};
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::E_INVALIDARG,
        Graphics::{
            Direct2D::ID2D1DeviceContext,
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
    },
    core::Result,
};

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Blob {
    center: [f32; 2],
    half: [f32; 2],
    radius: f32,
    exponent: f32,
    opacity: f32,
    pub group: u32,
    stroke: [f32; 4],
    bottom: f32,
    key: [f32; 3],
    contact: [f32; 3],
    pub background: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct Edge {
    a: u32,
    b: u32,
    k: f32,
    group: u32,
}
// Matches the raster passes in blob.hlsl.
#[repr(u32)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Pass {
    #[default]
    Cluster = 0,
    FocusRing = 1,
    Menu = 2,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Constants {
    count: u32,
    pub groups: u32,
    links: u32,
    pub pass: Pass,
    stack_slot: u32,
    stack_depth: u32,
    stack_step: [f32; 2],
    pub layers: u32,
    focus_width: f32,
    _padding: [u32; 2],
    pub blobs: [Blob; MAX_CLUSTER_BLOBS],
    edges: [Edge; MAX_CLUSTER_BLOBS - 1],
}
const _: () = assert!(size_of::<Constants>() == 48 + 8 * 80 + 7 * 16);

impl Constants {
    pub fn from_cluster(
        frame: &Frame,
        c: &Cluster,
        scale: f32,
        offset: (f32, f32),
        stage: &Stage<impl TextMeasurer>,
    ) -> Self {
        let mut result = Self {
            count: c.blobs().len() as u32,
            ..Default::default()
        };
        // An explicit edge joins the silhouettes even when its smoothing width is zero.
        // Name each connected component by its highest Z slot, in paint order.
        let mut roots = std::array::from_fn::<_, MAX_CLUSTER_BLOBS, _>(|i| i);
        for e in c.folds() {
            let (a, b) = (roots[e.a as usize], roots[e.b as usize]);
            for r in &mut roots {
                if *r == a || *r == b {
                    *r = a.max(b);
                }
            }
        }
        for i in 0..c.blobs().len() {
            if roots[i] != i {
                continue;
            }
            for (j, &root) in roots.iter().enumerate() {
                if root == i {
                    result.blobs[j].group = result.groups;
                }
            }
            result.groups += 1;
        }
        result.layers = result.groups;
        for (slot, &i) in c.blobs().iter().enumerate() {
            let b = &frame.blobs[i];
            // 前景共用液桥分量。背景逐 Blob 追加切片，0 表示没有背景。
            let has_background = stage.has_background(&b.id);
            let background = if has_background { result.layers } else { 0 };
            result.layers += u32::from(has_background);
            let contour = b.contour;
            let shape = contour.blob;
            if b.stack_depth != 0 && b.stack_reveal > 0. {
                // 仅一个宿主展开体。背弧沿用它的形变和透明度，不占用簇内的 Blob 或液桥。
                let unit = scale * b.stack_reveal;
                result.stack_slot = slot as u32;
                result.stack_depth = b.stack_depth.into();
                result.stack_step = [12. * unit, 6. * unit];
            }
            let half = [shape.width * scale * 0.5, shape.height * scale * 0.5];
            let (x, top) = raster_anchor(contour, scale, c.raster_stable);
            let center = [x - offset.0, top - offset.1 + half[1]];
            let shadow =
                |s: island_core::scene::Shadow| [s.offset_y * scale, s.sigma * scale, s.opacity];
            result.blobs[slot] = Blob {
                center,
                half,
                radius: shape.radius * scale,
                exponent: shape.exponent,
                opacity: b.opacity,
                group: result.blobs[slot].group,
                stroke: [
                    f32::from(b.stroke.r) / 255.,
                    f32::from(b.stroke.g) / 255.,
                    f32::from(b.stroke.b) / 255.,
                    b.stroke_alpha.0,
                ],
                bottom: b.stroke_alpha.1,
                key: shadow(b.shadows.key),
                contact: shadow(b.shadows.contact),
                background,
            };
        }
        for (slot, e) in result.edges.iter_mut().zip(c.folds()) {
            result.links += 1;
            *slot = Edge {
                a: e.a.into(),
                b: e.b.into(),
                k: e.k * scale,
                group: result.blobs[e.a as usize].group,
            };
        }
        result
    }

    pub fn focus(ring: &FocusRing, scale: f32, origin: (f32, f32)) -> Self {
        let c = ring.contour;
        let ink = Color::TEXT_PRIMARY;
        let mut result = Self {
            pass: Pass::FocusRing,
            focus_width: ring.width * scale,
            ..Default::default()
        };
        result.blobs[0] = Blob {
            center: [c.center.x * scale - origin.0, c.center.y * scale - origin.1],
            half: [c.blob.width * scale * 0.5, c.blob.height * scale * 0.5],
            radius: c.blob.radius * scale,
            exponent: c.blob.exponent,
            stroke: [ink.r, ink.g, ink.b, ink.a].map(|v| f32::from(v) / 255.),
            opacity: ring.opacity,
            ..Default::default()
        };
        result
    }

    pub fn menu(opacity: f32) -> Self {
        let mut result = Self {
            pass: Pass::Menu,
            groups: 1,
            layers: 1,
            ..Default::default()
        };
        result.blobs[0].opacity = opacity;
        result
    }

    // Float cancellation from (world - visual origin) can change the final
    // mantissa bits on a rigid translation. Compare only local centers with tolerance.
    pub fn same_raster(mut self, other: &Self) -> bool {
        for (a, b) in self.blobs.iter_mut().zip(&other.blobs) {
            if (a.center[0] - b.center[0]).abs() > 0.001
                || (a.center[1] - b.center[1]).abs() > 0.001
            {
                return false;
            }
            a.center = b.center;
        }
        self == *other
    }
}

pub(super) struct Buffers {
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub back: ID3D11Texture2D,
    pub output: ID3D11RenderTargetView,
    pub layers: Option<Layers>,
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub readback: Option<ID3D11Texture2D>,
}

impl Buffers {
    pub fn content_layers(&self) -> &Layers {
        self.layers
            .as_ref()
            .expect("content pass has at least one D2D layer")
    }
}

pub(super) fn staging(
    device: &ID3D11Device,
    mut desc: D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D> {
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    // SAFETY: 保留源纹理的尺寸、格式与子资源数，副本只供 CPU 读取。
    unsafe { created(|out| device.CreateTexture2D(&desc, None, Some(out))) }
}

pub(super) struct Surface {
    pub visual: IDCompositionVisual,
    pub chain: IDXGISwapChain1,
    pub size: (u32, u32),
    pub offset: Option<(f32, f32)>,
    pub members: Vec<BlobId>,
    pub revisions: [u64; MAX_CLUSTER_BLOBS],
    pub last: Option<Constants>,
    pub has_overlay: bool,
    pub buffers: Option<Buffers>,
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub presents: u64,
}

pub(super) fn offset(bounds: Rect, reference: Contour, scale: f32) -> ((f32, f32), (f32, f32)) {
    // 簇首在画布内落整像素，纯平移可复用光栅。先对齐世界锚点再减去画布内偏移，
    // 避免负出血区的半像素与静止描边向相反方向取整。
    let (x, y) = raster_anchor(reference, scale, false);
    let dx = ((reference.center.x - bounds.x) * scale).round();
    let dy = ((reference.rect().y - bounds.y) * scale).round();
    ((x - dx, y - dy), (x.round() - dx, y.round() - dy))
}

/// World-space center X and top Y used by the Blob shader, in physical pixels.
pub(super) fn raster_anchor(contour: Contour, scale: f32, settled: bool) -> (f32, f32) {
    let x = contour.center.x * scale;
    let top = (contour.center.y - contour.blob.height * 0.5) * scale;
    if settled {
        (x.round(), top.round())
    } else {
        (x, top)
    }
}

impl Surface {
    pub fn new(
        factory: &IDXGIFactory2,
        device: &ID3D11Device,
        composition: &IDCompositionDevice,
        size: (u32, u32),
    ) -> Result<Self> {
        // SAFETY: The chain, visual and device share the UI thread and adapter.
        unsafe {
            let mut desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                ..Default::default()
            };
            let chain = match factory.CreateSwapChainForComposition(device, &desc, None) {
                Err(e)
                    if matches!(
                        e.code(),
                        DXGI_ERROR_INVALID_CALL | DXGI_ERROR_UNSUPPORTED | E_INVALIDARG
                    ) =>
                {
                    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
                    factory.CreateSwapChainForComposition(device, &desc, None)?
                }
                result => result?,
            };
            let visual = composition.CreateVisual()?;
            visual.SetContent(&chain)?;
            Ok(Self {
                visual,
                chain,
                size,
                offset: None,
                members: Vec::with_capacity(MAX_CLUSTER_BLOBS),
                revisions: [0; MAX_CLUSTER_BLOBS],
                last: None,
                has_overlay: false,
                buffers: None,
                #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                presents: 0,
            })
        }
    }

    pub fn resize(
        &mut self,
        context: &ID3D11DeviceContext,
        want: (u32, u32),
        settled: bool,
    ) -> Result<Option<Duration>> {
        let size = if settled {
            want
        } else {
            (self.size.0.max(want.0), self.size.1.max(want.1))
        };
        if self.size == size {
            return Ok(None);
        }
        // SAFETY: Release all direct and context-held references to the old back
        // buffer before resizing. The DComp visual keeps its chain throughout.
        unsafe {
            context.OMSetRenderTargets(None, None);
            self.buffers = None;
            let start = cfg!(any(test, debug_assertions, feature = "dev-tools")).then(Instant::now);
            self.chain.ResizeBuffers(
                0,
                size.0,
                size.1,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            let elapsed = start.map(|t| t.elapsed());
            self.size = size;
            self.last = None;
            Ok(elapsed)
        }
    }

    pub fn prepare(
        &mut self,
        device: &ID3D11Device,
        dc: &ID2D1DeviceContext,
        layer_count: u32,
        scale: f32,
        #[cfg(any(test, debug_assertions, feature = "dev-tools"))] capture: bool,
    ) -> Result<&Buffers> {
        if self
            .buffers
            .as_ref()
            .is_none_or(|b| b.layers.as_ref().map_or(0, |l| l.count) < layer_count)
        {
            // SAFETY: Buffer zero and the RTV belong to the current bucket. Only
            // diagnostic renderers allocate a CPU-readable copy before each flip.
            unsafe {
                let back: ID3D11Texture2D = self.chain.GetBuffer(0)?;
                let output = created(|out| device.CreateRenderTargetView(&back, None, Some(out)))?;
                let layers = (layer_count > 0)
                    .then(|| Layers::new(device, dc, self.size, layer_count, scale))
                    .transpose()?;
                #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                let readback = if capture {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    back.GetDesc(&mut desc);
                    Some(staging(device, desc)?)
                } else {
                    None
                };
                self.buffers = Some(Buffers {
                    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                    back,
                    output,
                    layers,
                    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                    readback,
                });
            }
        }
        Ok(self.buffers.as_ref().expect("initialized cluster buffers"))
    }
}
