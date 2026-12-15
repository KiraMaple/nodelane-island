use island_core::{
    prefs::PrefsImage,
    view::{DecodedImage, Size},
};
use mlua::{Error, LuaString, Result, Table, Value};
use qrcodegen::{QrCode, QrCodeEcc, QrSegment};
use std::{
    collections::{HashMap, hash_map::Entry},
    hash::{DefaultHasher, Hash, Hasher},
    io::Cursor,
    sync::Arc,
};

// 标签和子视图共用一份预算。按去重后的原图计费，避免大量不同的大图靠缩成头像绕过解码上限。
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Cache {
    images: HashMap<LuaString, Variants>,
    codes: HashMap<LuaString, Arc<DecodedImage>>,
    pixels: u64,
}

#[derive(Default)]
struct Variants {
    full: Option<Arc<DecodedImage>>,
    thumb: Option<Arc<DecodedImage>>,
}

fn budget(used: u64, (w, h): (u32, u32)) -> Result<u64> {
    let pixels = u64::from(w) * u64::from(h);
    if pixels > MAX_PIXELS - used {
        return Err(Error::runtime(format!(
            "preference media exceeds {MAX_PIXELS} pixels"
        )));
    }
    Ok(used + pixels)
}

// 预读尺寸以便在分配像素前检查预算；系统独有格式仍可交给 WIC。
fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut reader =
        image::ImageReader::with_format(Cursor::new(bytes), image::guess_format(bytes).ok()?);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_BYTES as u64);
    reader.limits(limits);
    reader.into_dimensions().ok()
}

fn avatar_size((w, h): (u32, u32)) -> Option<Size> {
    // 头像为 48 DIP，decode_image 预留 250% DPI 且按两轴缩放。短边铺满，长边由窗口居中裁剪。
    const SIDE: f32 = 48.;
    let short = w.min(h) as f32;
    (short > SIDE * 2.5).then(|| Size::new(SIDE * w as f32 / short, SIDE * h as f32 / short))
}

// 先检查 Lua 原始类型和字节数，避免数字隐式转字符串或复制超大输入。
fn field(t: &Table, key: &str, limit: usize) -> Result<LuaString> {
    match t.raw_get::<Value>(key)? {
        Value::String(s) if (1..=limit).contains(&s.as_bytes().len()) => Ok(s),
        _ => Err(Error::runtime(format!(
            "{key} must be a nonempty string of at most {limit} bytes"
        ))),
    }
}

fn alt(t: &Table) -> Result<String> {
    let text = field(t, "alt", 1024)?.to_str()?;
    if text.trim().is_empty() || text.chars().any(char::is_control) {
        return Err(Error::runtime("alt must be readable text"));
    }
    Ok(text.trim().to_owned())
}

impl Cache {
    pub(super) fn image(&mut self, t: &Table, avatar: bool) -> Result<PrefsImage> {
        let alt = alt(t)?;
        let input = field(t, "bytes", MAX_BYTES)?;
        let Variants { full, thumb } = self.images.entry(input.clone()).or_default();
        let cached = if avatar {
            thumb.as_ref()
        } else {
            full.as_ref()
        };
        if let Some(source) = cached {
            return Ok(PrefsImage {
                source: source.clone(),
                alt,
            });
        }

        let bytes = input.as_bytes();
        let known = full.as_ref().or(thumb.as_ref()).map(|s| s.natural);
        let size = known.or_else(|| dimensions(&bytes));
        if known.is_none()
            && let Some(size) = size
        {
            budget(self.pixels, size)?;
        }
        let target = size.filter(|_| avatar).and_then(avatar_size);
        let decode = |size| {
            crate::ui::decode_image(&bytes, size)
                .map_err(|_| Error::runtime("invalid or oversized image bytes"))
        };
        let mut source = decode(target)?;
        if known.is_none() {
            self.pixels = budget(self.pixels, source.natural)?;
        }
        // 文件头可能缺失或与 WIC 首帧不同，不能把错误比例的缩略图交给窗口。
        let actual = avatar_size(source.natural);
        if avatar && actual != target {
            source = decode(actual)?;
        }
        if !avatar || actual.is_none() {
            *full = Some(source.clone());
        }
        if avatar || actual.is_none() {
            *thumb = Some(source.clone());
        }
        Ok(PrefsImage { source, alt })
    }

    pub(super) fn qrcode(&mut self, t: &Table) -> Result<PrefsImage> {
        let alt = alt(t)?;
        let source = match self.codes.entry(field(t, "value", 512)?) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => {
                let source = qrcode(entry.key(), &mut self.pixels)?;
                entry.insert(source).clone()
            }
        };
        Ok(PrefsImage { source, alt })
    }
}

fn qrcode(input: &LuaString, used: &mut u64) -> Result<Arc<DecodedImage>> {
    let value = input.to_str()?;
    if value.trim().is_empty() {
        return Err(Error::runtime("qrcode value must be nonempty text"));
    }
    // 非 ASCII 内容显式声明 UTF-8，避免扫码器按本地编码解释；保留原文两端的空格。
    let mut segments = QrSegment::make_segments(&value);
    if !value.is_ascii() {
        segments.insert(0, QrSegment::make_eci(26));
    }
    let code = QrCode::encode_segments(&segments, QrCodeEcc::Medium)
        .map_err(|_| Error::runtime("cannot encode qrcode value"))?;

    // 四边各留四个白色模块；将模块整倍铺成不透明像素，避免窗口缩放时黑白相邻点混色。
    const BORDER: i32 = 4;
    const SCALE: usize = 8;
    let side = (code.size() + 2 * BORDER) as usize * SCALE;
    *used = budget(*used, (side as u32, side as u32))?;
    let mut pixels = vec![[255; 4]; side * side];
    for (y, row) in pixels.chunks_exact_mut(side).enumerate() {
        for (x, module) in row.as_chunks_mut::<SCALE>().0.iter_mut().enumerate() {
            if code.get_module(x as i32 - BORDER, (y / SCALE) as i32 - BORDER) {
                module.fill([0, 0, 0, 255]);
            }
        }
    }
    let mut hash = DefaultHasher::new();
    ("p.qrcode", value).hash(&mut hash);
    let side = side as u32;
    let source = DecodedImage {
        natural: (side, side),
        width: side,
        height: side,
        source_hash: hash.finish(),
        bgra: pixels.into_flattened().into_boxed_slice(),
    };
    Ok(source.into())
}

#[cfg(test)]
mod tests {
    use crate::prefs::page::{constructors, snapshot};
    use island_core::prefs::PrefsNode as Node;
    use mlua::{Lua, Result, Table};
    use qrcodegen::{QrCode, QrCodeEcc};
    use std::{io::Cursor, sync::Arc};

    fn png(lua: &Lua, name: &str, image: impl Into<image::DynamicImage>) -> Result<()> {
        let mut out = Cursor::new(Vec::new());
        image
            .into()
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        lua.globals()
            .set(name, lua.create_string(out.into_inner())?)
    }

    fn nodes(lua: &Lua, children: &str) -> Result<Vec<Node>> {
        let p = constructors(lua)?;
        let items: Table = lua
            .load(format!("local p = ...; return {{{children}}}"))
            .call(&p)?;
        let root = lua
            .load("local p, items = ...; return p.page{tabs={{id='a',title='A',children=items}}}")
            .call((p, items))?;
        Ok(snapshot(root, None, &Default::default())?
            .0
            .tabs
            .remove(0)
            .children)
    }

    #[test]
    fn binary_images_keep_color_aspect_and_accessible_names() -> Result<()> {
        let lua = Lua::new();
        png(
            &lua,
            "png",
            image::RgbaImage::from_pixel(2, 1, image::Rgba([255, 0, 0, 128])),
        )?;
        let items = nodes(
            &lua,
            "p.image{id='cover',bytes=png,alt='封面'}, p.avatar{bytes=png,alt='头像'}, \
             p.image{visible=false,bytes='bad'}",
        )?;
        let [cover, Node::Avatar(avatar)] = items.as_slice() else {
            panic!("expected image and avatar");
        };
        assert_eq!(cover.id(), Some("cover"));
        let Node::Image(image) = cover.content() else {
            panic!("expected image");
        };
        assert_eq!(image.alt, "封面");
        assert_eq!(avatar.alt, "头像");
        assert_eq!(image.source.natural, (2, 1));
        assert_eq!(&image.source.bgra[..4], &[0, 0, 128, 128]);
        assert!(Arc::ptr_eq(&avatar.source, &image.source));
        assert!(
            nodes(
                &lua,
                "p.image{bytes=png,alt='图'},p.avatar{bytes=png,alt=' '}"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn repeated_maximum_avatars_share_one_thumbnail_and_one_page_budget() -> Result<()> {
        let lua = Lua::new();
        png(&lua, "large", image::GrayImage::new(4096, 4096))?;
        png(&lua, "small", image::GrayImage::new(1, 1))?;
        let items = nodes(&lua, &"p.avatar{bytes=large,alt='头像'},".repeat(16))?;
        let Node::Avatar(first) = &items[0] else {
            panic!("expected an avatar");
        };
        assert_eq!(first.source.natural, (4096, 4096));
        assert_eq!((first.source.width, first.source.height), (120, 120));
        assert_eq!(first.source.bgra.len(), 120 * 120 * 4);
        assert_eq!(items.len(), 16);
        for node in &items {
            assert!(matches!(node, Node::Avatar(a) if Arc::ptr_eq(&a.source, &first.source)));
        }
        let weak = Arc::downgrade(&first.source);
        drop(items);
        assert!(weak.upgrade().is_none());

        // 跨标签也按原图累计，超限时不泄露输入；失败后下一份快照有独立预算。
        let root = lua
            .load(
                r#"
                local p = ...
                return p.page{tabs={
                    {id='a',title='A',children={p.image{bytes=small,alt='图'}}},
                    {id='b',title='B',children={p.avatar{bytes=large,alt='private'}}}
                }}
                "#,
            )
            .call(constructors(&lua)?)?;
        let error = snapshot(root, None, &Default::default())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("16777216") && !error.contains("private"));
        assert!(
            nodes(
                &lua,
                "p.qrcode{value='a',alt='码'},p.image{bytes=large,alt='图'}"
            )
            .is_err()
        );
        assert!(nodes(&lua, "p.image{bytes=small,alt='图'}").is_ok());
        Ok(())
    }

    #[test]
    fn avatar_preserves_cover_crop_and_distinguishes_texture_sizes() -> Result<()> {
        let lua = Lua::new();
        let stripes = image::RgbImage::from_fn(480, 240, |x, _| {
            if (120..360).contains(&x) {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        png(&lua, "png", stripes)?;
        let items = nodes(
            &lua,
            "p.avatar{bytes=png,alt='本人'}, p.image{bytes=png,alt='合影'}, \
             p.avatar{bytes=png,alt='好友'}, p.image{bytes=png,alt='全图'}",
        )?;
        let [
            Node::Avatar(a),
            Node::Image(i),
            Node::Avatar(b),
            Node::Image(j),
        ] = items.as_slice()
        else {
            panic!("expected two variants");
        };
        assert_eq!((a.alt.as_str(), b.alt.as_str()), ("本人", "好友"));
        assert!(Arc::ptr_eq(&a.source, &b.source));
        assert!(Arc::ptr_eq(&i.source, &j.source));
        assert_eq!(a.source.source_hash, i.source.source_hash);
        assert_eq!(a.source.natural, (480, 240));
        assert_eq!((i.source.width, i.source.height), (480, 240));
        assert_eq!((a.source.width, a.source.height), (240, 120));
        // 缩略图保留两侧蓝色，窗口按短边居中圆裁后只显示中间红色区域。
        let row = &a.source.bgra[..240 * 4];
        for x in [0, 45, 65, 120, 175, 195, 239] {
            let color = if (60..180).contains(&x) {
                [0, 0, 255, 255]
            } else {
                [255, 0, 0, 255]
            };
            assert_eq!(&row[x * 4..x * 4 + 4], &color);
        }
        Ok(())
    }

    #[test]
    fn qr_raster_matches_the_payload_and_has_a_white_quiet_zone() -> Result<()> {
        let lua = Lua::new();
        let value = " https://example.org/login?ticket=private ";
        lua.globals().set("value", value)?;
        let items = nodes(
            &lua,
            "p.qrcode{value=value,alt='扫码登录'}, p.qrcode{value='中文',alt='扫码登录'}, \
             p.qrcode{value=value,alt='同一码'}",
        )?;
        let [Node::QrCode(qr), Node::QrCode(other), Node::QrCode(copy)] = items.as_slice() else {
            panic!("expected three QR codes");
        };
        assert_eq!(qr.alt, "扫码登录");
        assert_eq!(copy.alt, "同一码");
        assert!(Arc::ptr_eq(&qr.source, &copy.source));
        assert!(!format!("{qr:?}").contains("bgra"));
        assert_ne!(qr.source.source_hash, other.source.source_hash);
        let expected = QrCode::encode_text(value, QrCodeEcc::Medium).unwrap();
        let side = qr.source.width as i32;
        let scale = side / (expected.size() + 8);
        assert_eq!(qr.source.width, qr.source.height);
        assert_eq!(side, scale * (expected.size() + 8));
        // 按扫码器采样方向逐格核对，包括四边静区，能检出镜像、转置或错误裁切。
        for y in -4..expected.size() + 4 {
            for x in -4..expected.size() + 4 {
                let center = |i| (i + 4) * scale + scale / 2;
                let at = ((center(y) * side + center(x)) * 4) as usize;
                let v = if expected.get_module(x, y) { 0 } else { 255 };
                assert_eq!(&qr.source.bgra[at..at + 4], &[v, v, v, 255]);
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_or_oversized_media_never_echo_inputs() {
        let lua = Lua::new();
        for spec in [
            "p.image{bytes='private',alt='图'}",
            "p.avatar{bytes=string.rep('x',8388609),alt='private'}",
            "p.avatar{bytes=123,alt='private'}",
            "p.qrcode{value='private'}",
            "p.qrcode{value='private',alt=' '}",
            "p.qrcode{value='private',alt='x\\0y'}",
            "p.qrcode{value='private',alt=1}",
            "p.qrcode{value='private',alt=string.rep('a',1025)}",
            "p.qrcode{value=123,alt='private'}",
            "p.qrcode{value='  ',alt='private'}",
            "p.qrcode{value='private\\255',alt='码'}",
            "p.qrcode{value=string.rep('中',171),alt='private'}",
        ] {
            let err = nodes(&lua, spec).unwrap_err();
            assert!(!err.to_string().contains("private"));
        }
    }
}
