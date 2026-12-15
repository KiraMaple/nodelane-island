use super::support::*;
use island_core::{
    activity::{ActivityId, ActivityViews, HostCommand},
    arbiter::Owner,
    layout::{self, CompactKind, Identity, Monospace, NodeId},
    stage::StageEvent,
    view::{Image, ImageFit, Size, View, ViewKind},
};
use island_script::{PluginEvent, PluginHost};
use std::{fs, sync::Arc};

// An 8 x 4 straight RGBA PNG: the left half is half-transparent red, the right opaque blue.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 8, 0, 0, 0, 4, 8, 6, 0,
    0, 0, 179, 205, 126, 240, 0, 0, 0, 23, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 208, 128,
    140, 25, 24, 254, 255, 71, 193, 180, 87, 0, 0, 17, 126, 55, 209, 246, 83, 0, 86, 0, 0, 0, 0,
    73, 69, 78, 68, 174, 66, 96, 130,
];

#[test]
fn offline_header_icon_uses_the_source_directory_and_never_starts_lua() {
    let f = Fixture::new();
    f.plugin("offline", "error('unexpected VM')");
    let mut spec = island_script::discover(&f.dir).unwrap().plugins.remove(0);
    assert!(spec.decode_icon(16.).unwrap().is_none());
    spec.icon = island_core::prefs::PluginIcon::parse("assets/封面.png");
    assert!(spec.decode_icon(16.).is_err());
    fs::create_dir(f.dir.join("plugins/assets")).unwrap();
    fs::write(f.dir.join("plugins/assets/封面.png"), PNG).unwrap();
    let icon = spec.decode_icon(16.).unwrap().unwrap();
    assert_eq!((icon.width, icon.height), (8, 4));
    assert_eq!(&icon.bgra[..4], &[0, 0, 128, 128]);
}

fn published(host: &PluginHost) -> ActivityViews {
    match next(host) {
        HostCommand::Upsert(snapshot) => snapshot.views,
        other => panic!("expected an image Activity, received {other:?}"),
    }
}

fn image(slot: &Option<View>) -> &Image {
    match &slot.as_ref().expect("image Slot").kind {
        ViewKind::Image(i) => i,
        other => panic!("expected an Image, received {other:?}"),
    }
}

#[test]
fn wic_file_and_bytes_share_pixels_and_hash_the_encoded_source_before_scaling() {
    let f = Fixture::new();
    f.plugin(
        "covers",
        r#"
        local ui = island.ui
        island.on("read", function(bytes)
            island.activity { id = "after", view = function()
                return {
                    compact = {leading = ui.image({bytes=bytes}, {size={w=32,h=16}})},
                    minimal = ui.image({bytes=bytes}, {size={w=1.15,h=1.19}}),
                    expanded = {center = ui.image("封面.png")},
                }
            end }
        end)
        island.on("collect", function()
            collectgarbage()
            island.activity {id="collected"}
        end)
        island.activity { id = "before", view = function()
            return {
                compact = {leading = ui.image("封面.png")},
                minimal = ui.image("封面.png", {size=1.1,corner=1.5}),
            }
        end }
    "#,
    );
    let plugins = f.dir.join("plugins");
    let source_dir = plugins.join("covers");
    fs::create_dir(&source_dir).unwrap();
    fs::rename(plugins.join("covers.lua"), source_dir.join("init.lua")).unwrap();
    let path = source_dir.join("封面.png");
    fs::write(&path, PNG).unwrap();
    let host = f.start();
    let before = published(&host);
    let natural = image(&before.compact_leading);
    let small = image(&before.minimal);
    assert_eq!(natural.size, None);
    assert_eq!((natural.source.width, natural.source.height), (8, 4));
    let expected_row = [[0, 0, 128, 128].repeat(4), [255, 0, 0, 255].repeat(4)].concat();
    assert_eq!(*natural.source.bgra, expected_row.repeat(4));
    assert_eq!(small.size, Some(Size::new(1.1, 1.1)));
    assert_eq!(small.corner, Some(1.5));
    assert_eq!((small.source.width, small.source.height), (3, 3));
    assert_eq!(small.source.bgra.len(), 3 * 3 * 4);
    assert_eq!(natural.source.source_hash, small.source.source_hash);
    assert!(
        small
            .source
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[0] <= p[3] && p[2] <= p[3]),
        "{:?}",
        small.source.bgra
    );

    // Replace the file with an equally valid PNG differing only by a tEXt chunk before IEND.
    let (body, iend) = PNG.split_at(PNG.len() - 12);
    let comment = b"\x00\x00\x00\x0etEXtComment\x00Island\x96\xab\x47\x10";
    fs::write(path, [body, comment.as_slice(), iend].concat()).unwrap();
    assert!(host.send(
        "covers",
        PluginEvent::Custom {
            name: "read".into(),
            payload: Some(PNG.to_vec()),
        }
    ));
    let after = published(&host);
    assert!(Arc::ptr_eq(
        &natural.source,
        &image(&after.compact_leading).source
    ));
    assert!(Arc::ptr_eq(&small.source, &image(&after.minimal).source));
    let replacement = image(&after.expanded.center);
    assert_ne!(replacement.source.source_hash, natural.source.source_hash);
    assert_eq!(replacement.source.bgra, natural.source.bgra);
    let weak = Arc::downgrade(&natural.source);
    drop(before);
    drop(after);
    assert!(host.send(
        "covers",
        PluginEvent::Custom {
            name: "collect".into(),
            payload: None
        }
    ));
    assert_eq!(published(&host), ActivityViews::default());
    assert!(
        weak.upgrade().is_none(),
        "the live VM cache retained the pixels"
    );
}

#[test]
fn image_fit_scales_uniformly_and_load_failure_is_opt_in() {
    let f = Fixture::new();
    fs::write(f.dir.join("plugins/good.png"), PNG).unwrap();
    image::RgbaImage::new(16_385, 1)
        .save(f.dir.join("plugins/wide.png"))
        .unwrap();
    f.plugin("fit", r##"
        local image = island.ui.image
        assert(not pcall(image, "good.png", {fit="bad"}))
        assert(not pcall(image, {bytes=123}, {placeholder="#FFFFFF"}))
        assert(not pcall(image, "good.png", {fallback={bytes=false}}))
        assert(not pcall(image, "missing", {fallback={bytes=""}}))
        assert(not pcall(image, nil))
        island.activity {view=function()
            return {
                compact={
                    leading=image("good.png", {fit="cover", size=1.1}),
                    trailing=image("missing", {fit="contain", size=1.6, fallback="good.png"}),
                },
                minimal=image(nil, {size={w=22,h=14}, corner=4, placeholder="#FF800080", fallback="good.png"}),
                expanded={
                    leading=image({bytes="bad"}, {fit="cover", size=1.1, fallback="good.png"}),
                    center=image("missing", {fallback="also-missing", placeholder="#FF800080"}),
                    trailing=image("wide.png", {fit="cover", size=1.1, fallback="good.png"}),
                },
            }
        end}
    "##);
    let host = f.start();
    let v = published(&host);
    let cover = image(&v.compact_leading);
    let contain = image(&v.compact_trailing);
    assert_eq!(
        (cover.fit, cover.source.width, cover.source.height),
        (ImageFit::Cover, 6, 3)
    );
    assert_eq!(
        (contain.fit, contain.source.width, contain.source.height),
        (ImageFit::Contain, 4, 2)
    );
    assert!(Arc::ptr_eq(
        &cover.source,
        &image(&v.expanded.leading).source
    ));
    assert!(Arc::ptr_eq(
        &cover.source,
        &image(&v.expanded.trailing).source
    ));
    let pending = image(&v.minimal);
    assert_eq!(
        (pending.size, pending.corner),
        (Some(Size::new(22., 14.)), Some(4.))
    );
    assert_eq!(&*pending.source.bgra, &[0, 64, 128, 128]);
    assert_eq!(pending.source, image(&v.expanded.center).source);
}

#[test]
fn wic_preserves_original_dimensions_and_rejects_truncated_png_before_caching() {
    let f = Fixture::new();
    let dir = f.dir.join("plugins");
    image::RgbaImage::from_pixel(512, 384, image::Rgba([255, 0, 0, 255]))
        .save(dir.join("full.png"))
        .unwrap();
    let png = fs::read(dir.join("full.png")).unwrap();
    let half = &png[..png.len() / 2];
    fs::write(dir.join("half.png"), half).unwrap();
    fs::write(dir.join("unfinished.png"), &png[..png.len() - 12]).unwrap();
    // 在截断的 IDAT 内补上原来的结束字节，不能被当成完整的 IEND 块。
    fs::write(
        dir.join("fake.png"),
        [half, &png[png.len() - 12..]].concat(),
    )
    .unwrap();
    f.plugin(
        "scaled",
        r##"
        local image = island.ui.image
        assert(not pcall(image, "fake.png"))
        island.activity {view=function()
            return {
                compact={
                    leading=image("full.png", {size=1, fit="contain", frame={w=80,h=24}}),
                    trailing=image("full.png", {size=0.8, fit="cover"}),
                },
                minimal=image("full.png", {size=0.4, fit="contain"}),
                expanded={
                    leading=image("half.png", {size=1, fit="contain", fallback="full.png"}),
                    center=image("unfinished.png", {placeholder="#123456"}),
                },
            }
        end}
    "##,
    );
    let host = f.start();
    let v = published(&host);
    let full = &image(&v.compact_leading).source;
    assert_eq!((full.width, full.height, full.natural), (3, 2, (512, 384)));
    assert!(Arc::ptr_eq(full, &image(&v.compact_trailing).source));
    let tiny = &image(&v.minimal).source;
    assert_eq!((tiny.width, tiny.height, tiny.natural), (1, 1, (512, 384)));
    assert!(Arc::ptr_eq(full, &image(&v.expanded.leading).source));
    assert_eq!(
        &*image(&v.expanded.center).source.bgra,
        &[0x56, 0x34, 0x12, 255]
    );
}

#[test]
fn avatar_group_caps_work_before_loading_and_keeps_member_keys_and_round_bounds() {
    let f = Fixture::new();
    fs::write(f.dir.join("plugins/good.png"), PNG).unwrap();
    f.plugin("avatars", r##"
        local ui = island.ui
        for _, n in ipairs({0, -1, 1.5, 9, 0/0}) do
            assert(not pcall(ui.avatar_group, {}, {limit=n}))
        end
        assert(not pcall(ui.avatar_group, {}, {size=65}))
        assert(not pcall(island.alert, {view={
            compact={leading=ui.avatar_group({})}, expanded={center=ui.text("empty")}
        }}))
        local people = {
            {key="lin", src="good.png"}, {key="wei", src="missing", fallback="good.png"},
            {placeholder="#123456"}, {src={bytes="bad"}}, {src=false},
        }
        assert(not pcall(ui.avatar_group, people, {limit=5}))
        local group = ui.avatar_group(people, {key="team"})
        local action = ui.button(ui.text("ok"), function() island.activity {id="clicked"} end, {key="lin"})
        island.activity {view=function()
            return {compact={leading=group}, minimal=group, expanded={
                leading=ui.image("good.png"), center=ui.avatar_group(people, {key="team", limit=2}),
                trailing=action,
            }}
        end}
    "##);
    let host = f.start();
    let v = published(&host);
    let ViewKind::AvatarGroup(members) = &v.compact_leading.as_ref().unwrap().kind else {
        panic!()
    };
    assert_eq!(members.len(), 4);
    for member in &members[..2] {
        let ViewKind::Image(i) = &member.kind else {
            panic!()
        };
        assert_eq!(i.fit, ImageFit::Avatar);
        assert!(Arc::ptr_eq(&i.source, &image(&v.expanded.leading).source));
    }
    let group = layout::compact(&v, 320., CompactKind::Single, None, &Monospace);
    let p = &group.primitives;
    assert_eq!(p[0].id, NodeId::Stable(Identity::Key("lin".into())));
    assert_eq!(
        p[2].id,
        NodeId::Stable(Identity::Child("team".into(), [2].into()))
    );
    assert_eq!((p[0].rect.x, p[1].rect.x, p[0].radius), (6., 22., 11.));
    let small = layout::minimal(&v, None, &Monospace);
    assert_eq!(small.primitives.len(), 4);
    for p in small.primitives {
        assert_eq!(p.rect.width, p.rect.height);
        assert_eq!(p.radius, p.rect.width * 0.5);
        assert!(p.rect.x >= 1.999 && p.rect.right() <= 24.001);
    }
    let expanded = layout::expanded(&v, v.expanded.size, 1280., &Monospace);
    assert!(
        !layout::compact(&v, 320., CompactKind::Single, Some(&expanded), &Monospace).has_elements()
    );
    // 成员先占用 lin，后面的同名按钮仍能通过原始路径接收点击。
    let b = expanded.buttons().next().unwrap();
    assert!(matches!(b.id, NodeId::Path(_)));
    assert!(host.route(StageEvent::Click {
        owner: Owner::Activity(ActivityId::new("avatars", "main")),
        node: b.id.clone(),
        path: b.path.clone(),
        toggle: None,
    }));
    assert!(
        matches!(next(&host), HostCommand::Upsert(a) if a.id == ActivityId::new("avatars", "clicked"))
    );
}

#[test]
fn wic_copies_borrowed_hicons_before_return_and_caches_by_original_pixels() {
    let f = Fixture::new();
    f.plugin(
        "icons",
        r#"
        local ffi = require "ffi"
        ffi.cdef[[
            typedef struct {
                int fIcon;
                uint32_t xHotspot, yHotspot;
                void *hbmMask, *hbmColor;
            } ICONINFO;
            void *CreateBitmap(int, int, unsigned int, unsigned int, const void *);
            int DeleteObject(void *);
            void *CreateIconIndirect(ICONINFO *);
            int DestroyIcon(void *);
        ]]
        local gdi, user = ffi.load("gdi32"), ffi.load("user32")
        local function copy(alpha, size, numeric, mask_bits)
            local pixels = ffi.new("uint32_t[2]", {alpha * 2^24 + 0xff0000, 0xff0000ff})
            local mask = ffi.gc(gdi.CreateBitmap(2,1,1,1,ffi.new("uint16_t[1]", mask_bits or 0)), gdi.DeleteObject)
            local color = ffi.gc(gdi.CreateBitmap(2,1,1,32,pixels), gdi.DeleteObject)
            assert(mask ~= nil and color ~= nil)
            local info = ffi.new("ICONINFO", {1,0,0,mask,color})
            local h = ffi.gc(user.CreateIconIndirect(info), user.DestroyIcon)
            assert(h ~= nil)
            assert(gdi.DeleteObject(ffi.gc(mask,nil)) ~= 0)
            assert(gdi.DeleteObject(ffi.gc(color,nil)) ~= 0)
            local handle = numeric and tonumber(ffi.cast("uintptr_t", h)) or h
            local ok, view = pcall(island.ui.image, {hicon=handle}, {size=size})
            assert(user.DestroyIcon(ffi.gc(h,nil)) ~= 0)
            assert(ok, view)
            return view
        end
        local a = copy(128, nil)
        local b = copy(128, {w=2,h=1}, true, 0xffff)
        local c = copy(128, {w=0.4,h=1})
        local d = copy(255, nil)
        collectgarbage()
        island.activity {view=function()
            return {compact={leading=a,trailing=b},minimal=c,expanded={center=d}}
        end}
    "#,
    );
    let host = f.start();
    let views = published(&host);
    let original = &image(&views.compact_leading).source;
    let repeated = &image(&views.compact_trailing).source;
    let scaled = &image(&views.minimal).source;
    let opaque = &image(&views.expanded.center).source;
    assert_eq!((original.width, original.height), (2, 1));
    assert_eq!(&*original.bgra, &[0, 0, 128, 128, 255, 0, 0, 255]);
    assert!(Arc::ptr_eq(original, repeated));
    assert_eq!((scaled.width, scaled.height, scaled.bgra.len()), (1, 1, 4));
    assert_eq!(original.source_hash, scaled.source_hash);
    assert_ne!(original.source_hash, opaque.source_hash);
    assert_eq!(&*opaque.bgra, &[0, 0, 255, 255, 255, 0, 0, 255]);
}

#[test]
fn invalid_image_inputs_raise_lua_errors_and_leave_the_decoder_usable() {
    let f = Fixture::new();
    fs::write(f.dir.join("plugins/good.png"), PNG).unwrap();
    f.plugin(
        "bad-images",
        r#"
        local image = island.ui.image
        for _, source in ipairs({"missing.png", {}, {bytes=""}, {bytes="\0bad"}, {hicon=0}}) do
            assert(not pcall(image, source))
        end
        for _, size in ipairs({{}, 0, -1, {w=2}, 0/0, 1/0, {w=1,h=-1}}) do
            assert(not pcall(image, "good.png", {size=size}))
        end
        island.activity {view=function() return {minimal=image("good.png")} end}
    "#,
    );
    let host = f.start();
    assert_eq!(
        &image(&published(&host).minimal).source.bgra[..4],
        &[0, 0, 128, 128]
    );
}
