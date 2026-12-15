use super::{
    options::{Finite, Options},
    tree::leaf,
};
use crate::native::handle_value;
use island_core::view::{Color, DecodedImage, Image, ImageFit, Key, Size, View, ViewKind};
use mlua::{Error, ExternalResult, FromLua, Lua, LuaString, Result, Table, Value};
use std::{
    collections::HashMap,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    ptr,
    sync::{Arc, Weak},
};
use windows::Win32::{Graphics::Imaging::*, System::Com::*, UI::WindowsAndMessaging::HICON};

type Pixels = (u32, u32);
type Target = (Option<Size>, ImageFit);

impl crate::PluginSpec {
    /// 仅在后台线程调用。离线插件的 Header 图标复用 ui.image 解码，不创建 VM。
    pub fn decode_icon(
        &self,
        size_dip: f32,
    ) -> std::result::Result<Option<Arc<DecodedImage>>, String> {
        let Some(island_core::prefs::PluginIcon::Asset(path)) = &self.icon else {
            return Ok(None);
        };
        if !size_dip.is_finite() || size_dip <= 0. {
            return Err("expected a positive icon size".into());
        }
        let path = self.source.with_file_name(path.as_ref());
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        decode_image(&bytes, Some(Size::new(size_dip, size_dip))).map(Some)
    }
}

/// 商店和离线 Header 均在后台复用 ui.image 的 WIC 路径。
pub fn decode_image(
    bytes: &[u8],
    size: Option<Size>,
) -> std::result::Result<Arc<DecodedImage>, String> {
    let _com = match crate::pump::Apartment::new() {
        Ok(apartment) => Some(apartment),
        // 文件选择等后台服务可能已初始化 STA；复用其 COM，不配对释放调用者的引用。
        Err(e) if e.code() == windows::Win32::Foundation::RPC_E_CHANGED_MODE => None,
        Err(e) => return Err(e.to_string()),
    };
    Decoder::new()
        .and_then(|mut decoder| decoder.encoded(bytes, (size, ImageFit::Stretch), 16 * 1024 * 1024))
        .map_err(|e| e.to_string())
}

fn image_size(opts: &Options) -> Result<Option<Size>> {
    let size = match opts.get::<Value>("size")? {
        None => return Ok(None),
        Some(Value::Table(t)) => Size::new(t.get::<Finite>("w")?.0, t.get::<Finite>("h")?.0),
        Some(value) => {
            let side = Finite::parse(value)?.0;
            Size::new(side, side)
        }
    };
    if size.width <= 0. || size.height <= 0. {
        return Err(Error::runtime("image size must be positive"));
    }
    Ok(Some(size))
}

fn pixel_size((size, fit): Target, natural: Pixels) -> Pixels {
    let Some(size) = size else { return natural };
    // 覆盖最高 250% DPI，不放大原图。只有旧的拉伸模式允许两轴独立预缩放。
    let w = (size.width * 2.5).ceil();
    let h = (size.height * 2.5).ceil();
    let (x, y) = (natural.0 as f32, natural.1 as f32);
    let k = match fit {
        ImageFit::Stretch => return ((w as u32).min(natural.0), (h as u32).min(natural.1)),
        ImageFit::Contain => (w / x).min(h / y),
        ImageFit::Cover | ImageFit::Avatar => (w / x).max(h / y),
    }
    .min(1.);
    (
        (x * k).round().max(1.) as u32,
        (y * k).round().max(1.) as u32,
    )
}

enum Source {
    Path(String),
    Bytes(LuaString),
    Icon(HICON),
}

impl FromLua for Source {
    fn from_lua(value: Value, lua: &Lua) -> Result<Self> {
        // 参数类型错误不是图像加载失败，不能被占位或回退吞掉。
        match value {
            Value::String(path) => Ok(Self::Path(path.to_str()?.to_owned())),
            Value::Table(t) => match (t.get("bytes")?, t.get("hicon")?) {
                (Value::String(bytes), Value::Nil) => Ok(Self::Bytes(bytes)),
                (Value::Nil, h) if !h.is_nil() => {
                    Ok(Self::Icon(HICON(handle_value(lua, h)? as *mut _)))
                }
                _ => Err(Error::runtime("expected image bytes or an HICON")),
            },
            _ => Err(Error::runtime("expected an image path, bytes or an HICON")),
        }
    }
}

pub(super) fn install(lua: &Lua, ui: &Table, source_dir: &Path) -> Result<()> {
    let dir = source_dir.to_owned();
    let mut decoder = None;
    // 两个入口共享当前插件线程的 WIC 工厂与弱缓存。
    let build =
        lua.create_function_mut(move |lua, (group, source, opts): (bool, Value, Options)| {
            let decoder = match decoder.as_mut() {
                Some(d) => d,
                None => decoder.insert(Decoder::new()?),
            };
            let kind = if group {
                decoder.avatar_group(&dir, Table::from_lua(source, lua)?, &opts)?
            } else {
                let fit = match opts.get::<String>("fit")?.as_deref() {
                    None | Some("stretch") => ImageFit::Stretch,
                    Some("cover") => ImageFit::Cover,
                    Some("contain") => ImageFit::Contain,
                    _ => return Err(Error::runtime("unknown image fit")),
                };
                let target = (image_size(&opts)?, fit);
                let src = Option::from_lua(source, lua)?;
                ViewKind::Image(decoder.image(&dir, src, &opts, target)?)
            };
            leaf(lua, &opts, kind)
        })?;
    ui.set("image", build.bind(false)?)?;
    ui.set("avatar_group", build.bind(true)?)
}

fn placeholder(color: Color) -> Arc<DecodedImage> {
    // 纯色占位复用同一图像管线；预乘后的单像素可按比例放大到任意尺寸。
    let premultiply = |v: u8| ((u16::from(v) * u16::from(color.a) + 127) / 255) as u8;
    Arc::new(DecodedImage {
        natural: (1, 1),
        width: 1,
        height: 1,
        source_hash: source_hash(("placeholder", color)),
        bgra: Box::new([
            premultiply(color.b),
            premultiply(color.g),
            premultiply(color.r),
            color.a,
        ]),
    })
}

struct Variants {
    natural: Pixels,
    decoded: HashMap<Pixels, Weak<DecodedImage>>,
}

struct Decoder {
    cache: HashMap<u64, Variants>,
    factory: IWICImagingFactory,
}

impl Decoder {
    fn new() -> Result<Self> {
        // SAFETY: The plugin message pump owns an MTA reference until after the VM is dropped.
        let factory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .into_lua_err()?;
        Ok(Self {
            cache: HashMap::new(),
            factory,
        })
    }

    fn avatar_group(&mut self, dir: &Path, items: Table, opts: &Options) -> Result<ViewKind> {
        let limit = opts.number("limit")?.unwrap_or(4.);
        if limit.fract() != 0. || !(1. ..=8.).contains(&limit) {
            return Err(Error::runtime(
                "avatar limit must be an integer from 1 to 8",
            ));
        }
        let side = opts.number("size")?.unwrap_or(22.);
        if !(1. ..=64.).contains(&side) {
            return Err(Error::runtime("avatar size must be from 1 to 64"));
        }
        let target = (Some(Size::new(side, side)), ImageFit::Avatar);
        // 先截断再访问成员，未显示的项不触发 I/O、句柄拷贝或解码。
        let count = items.raw_len().min(limit as usize);
        let mut avatars = Vec::with_capacity(count);
        for i in 1..=count {
            let item = Options(Some(items.raw_get(i)?));
            let image = self.image(dir, item.get("src")?, &item, target)?;
            let mut avatar = View::new(ViewKind::Image(image));
            avatar.common.key = item.get::<String>("key")?.map(|k| Key(k.into()));
            avatars.push(avatar);
        }
        Ok(ViewKind::AvatarGroup(avatars.into()))
    }

    fn image(
        &mut self,
        dir: &Path,
        src: Option<Source>,
        opts: &Options,
        (size, mut fit): Target,
    ) -> Result<Image> {
        let avatar = fit == ImageFit::Avatar;
        let color = opts
            .color("placeholder")?
            .or(avatar.then_some(Color::SURFACE_SUBTLE));
        let fallback = opts.get("fallback")?;
        let corner = if avatar {
            size.map(|s| s.width * 0.5)
        } else {
            opts.number("corner")?
        };
        let mut load = |src| match src {
            Source::Path(path) => self.encoded(&fs::read(dir.join(path))?, (size, fit), u64::MAX),
            Source::Bytes(bytes) => self.encoded(&bytes.as_bytes(), (size, fit), u64::MAX),
            Source::Icon(icon) => self.icon(icon, (size, fit)),
        };
        // nil 表示尚未就绪；只有实际加载失败才尝试一次备用源。
        let mut result = src.map(&mut load);
        if let (Some(Err(_)), Some(fallback)) = (&result, fallback) {
            result = Some(load(fallback));
        }
        let source = match (result, color) {
            (Some(Ok(source)), _) => source,
            (_, Some(color)) => {
                // 占位应填满整个内容框，不能把单像素按 contain 收成正方形。
                if !avatar {
                    fit = ImageFit::Stretch;
                }
                placeholder(color)
            }
            (Some(Err(e)), None) => return Err(e),
            (None, None) => {
                return Err(Error::runtime(
                    "an image without a source needs a placeholder",
                ));
            }
        };
        Ok(Image {
            source,
            size,
            corner,
            fit,
        })
    }

    fn lookup(&self, hash: u64, target: Target) -> Option<Arc<DecodedImage>> {
        let variants = self.cache.get(&hash)?;
        variants
            .decoded
            .get(&pixel_size(target, variants.natural))?
            .upgrade()
    }

    fn encoded(&mut self, bytes: &[u8], target: Target, limit: u64) -> Result<Arc<DecodedImage>> {
        let hash = source_hash(bytes);
        if let Some(image) = self.lookup(hash, target) {
            return Ok(image);
        }
        if bytes.is_empty() || bytes.len() > u32::MAX as usize {
            return Err(Error::runtime("invalid WIC stream length"));
        }
        // WIC 可能把截断的 PNG 补黑并报成功。沿块边界找完整 IEND，不误认负载中的同名字节。
        if let Some(mut chunks) = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n") {
            let truncated = || Error::runtime("truncated PNG");
            while !chunks.starts_with(b"\0\0\0\0IEND\xae\x42\x60\x82") {
                let (len, chunk) = chunks.split_first_chunk::<4>().ok_or_else(truncated)?;
                // 块长度仅计数据，另跳过类型和 CRC 各 4 字节。
                chunks = chunk
                    .get(u32::from_be_bytes(*len) as usize + 8..)
                    .ok_or_else(truncated)?;
            }
        }
        // SAFETY: The WIC decoder only reads the buffer. The slice outlives the stream and
        // its dependent frame, scaler and converter; no COM interface is retained in the result.
        let frame = unsafe {
            let stream = self.factory.CreateStream().into_lua_err()?;
            stream.InitializeFromMemory(bytes).into_lua_err()?;
            let decoder = self
                .factory
                .CreateDecoderFromStream(&stream, ptr::null(), WICDecodeMetadataCacheOnDemand)
                .into_lua_err()?;
            decoder.GetFrame(0).into_lua_err()?
        };
        let (w, h) = dimensions(&frame)?;
        if u64::from(w) * u64::from(h) > limit {
            return Err(Error::runtime("图像像素数超出限制"));
        }
        self.decode(&frame, hash, (w, h), target)
    }

    fn icon(&mut self, hicon: HICON, target: Target) -> Result<Arc<DecodedImage>> {
        if hicon.is_invalid() {
            return Err(Error::runtime("expected a live HICON"));
        }
        // SAFETY: The plugin lends the HICON for this call. Its WIC bitmap owns a copy of
        // the icon's pixels. The handle is never retained as either a cache key or a resource.
        let bitmap = unsafe { self.factory.CreateBitmapFromHICON(hicon) }.into_lua_err()?;
        let natural = dimensions(&bitmap)?;
        let hash = source_hash((natural, copy_pixels(&bitmap, natural)?));
        if let Some(image) = self.lookup(hash, target) {
            return Ok(image);
        }
        self.decode(&bitmap, hash, natural, target)
    }

    fn decode(
        &mut self,
        bitmap: &IWICBitmapSource,
        hash: u64,
        natural: Pixels,
        request: Target,
    ) -> Result<Arc<DecodedImage>> {
        let target @ (width, height) = pixel_size(request, natural);
        // 超宽长图按短边铺满时，长边可能超过宿主 D3D11 纹理上限；在插件线程走失败回退。
        if width.max(height) > 16_384 {
            return Err(Error::runtime("image exceeds the D3D11 texture limit"));
        }
        // SAFETY: All input interfaces are local to the plugin thread and remain live through
        // conversion. Interpolating premultiplied colors avoids fringes at transparent edges.
        let source = unsafe {
            let source =
                WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, bitmap).into_lua_err()?;
            if target == natural {
                source
            } else {
                let scaler = self.factory.CreateBitmapScaler().into_lua_err()?;
                scaler
                    .Initialize(
                        &source,
                        width,
                        height,
                        WICBitmapInterpolationModeHighQualityCubic,
                    )
                    .into_lua_err()?;
                scaler.into()
            }
        };
        let mut bgra = copy_pixels(&source, target)?;
        if target != natural {
            // Cubic interpolation can overshoot at an alpha edge (e.g. R=134, A=122).
            // Keep the texture in the valid range for premultiplied composition.
            for pixel in bgra.as_chunks_mut::<4>().0 {
                let alpha = pixel[3];
                for channel in &mut pixel[..3] {
                    *channel = (*channel).min(alpha);
                }
            }
        }
        let image = Arc::new(DecodedImage {
            natural,
            width,
            height,
            source_hash: hash,
            bgra,
        });
        self.cache.retain(|_, variants| {
            variants.decoded.retain(|_, old| old.strong_count() != 0);
            !variants.decoded.is_empty()
        });
        let variants = self.cache.entry(hash).or_insert_with(|| Variants {
            natural,
            decoded: HashMap::new(),
        });
        variants.decoded.insert(target, Arc::downgrade(&image));
        Ok(image)
    }
}

fn source_hash(data: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

fn dimensions(bitmap: &IWICBitmapSource) -> Result<Pixels> {
    let (mut w, mut h) = (0, 0);
    // SAFETY: Both outputs are writable and the bitmap remains live for the call.
    unsafe { bitmap.GetSize(&mut w, &mut h) }.into_lua_err()?;
    Ok((w, h))
}

fn copy_pixels(bitmap: &IWICBitmapSource, (width, height): Pixels) -> Result<Box<[u8]>> {
    let invalid = || Error::runtime("image dimensions exceed WIC's pixel buffer range");
    let stride = width.checked_mul(4).ok_or_else(invalid)?;
    let len = stride
        .checked_mul(height)
        .filter(|n| *n != 0)
        .ok_or_else(invalid)? as usize;
    let mut data = Vec::new();
    data.try_reserve_exact(len).into_lua_err()?;
    data.resize(len, 0);
    // SAFETY: Copy the whole 32bpp bitmap into its checked, tightly packed buffer.
    unsafe { bitmap.CopyPixels(ptr::null(), stride, &mut data) }.into_lua_err()?;
    Ok(data.into_boxed_slice())
}
