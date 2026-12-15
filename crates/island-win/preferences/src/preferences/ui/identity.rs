use super::*;
use island_core::prefs::PluginIcon;
use std::sync::Arc;

pub fn tile_icon(
    c: Colors,
    id: &str,
    symbol: Option<&PluginIcon>,
    image: Option<&Arc<RenderImage>>,
    size: Pixels,
) -> Div {
    let tile = row()
        .size(size)
        .justify_center()
        .rounded(size * tile::ICON_RADIUS)
        .flex_shrink_0()
        .overflow_hidden();
    if let Some(image) = image {
        return tile.child(
            img(image.clone())
                .size_full()
                .object_fit(ObjectFit::Contain),
        );
    }
    let glyph = match symbol {
        Some(PluginIcon::Symbol(s)) => s.glyph(),
        _ => '\u{eca5}',
    };
    let (ink, background) = c.tile_colors(id);
    tile.bg(background).text_color(ink).child(
        icon(glyph.to_string())
            .text_size(size * tile::GLYPH_SIZE)
            .line_height(size * tile::GLYPH_LINE),
    )
}

pub fn plugin_size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.),
    }
}

pub fn version(c: Colors, installed: Option<&str>, target: &str) -> Div {
    let from = installed.filter(|v| !v.is_empty() && *v != target);
    row()
        .gap(tile::VERSION_GAP)
        .text_color(c.secondary)
        .when_some(from, |r, v| r.child(v.to_owned()).child("→"))
        .child(
            div()
                .when(from.is_some(), |d| {
                    d.text_color(c.accent).font_weight(typography::EMPHASIS)
                })
                .child(target.to_owned()),
        )
}

pub fn tile_link(
    c: Colors,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui_base::Button {
    // 卡片的打开区域和尾部动作是同级焦点，开关、安装按钮不会同时打开详情。
    focus_target(gpui_base::Button::new(id))
        .accessibility_label(label)
        .w_full()
        .flex_col()
        .flex_grow(1.)
        .items_start()
        .justify_start()
        .rounded(radius::CARD - stroke::LINE)
        .border(stroke::STRONG)
        .border_color(transparent_black())
        .hover(move |d| d.bg(c.hover))
        .active(move |d| d.bg(c.pressed))
        .focus_visible(move |d| d.border_color(c.accent))
        .p(tile::link_inset())
        .gap(space::MD)
        .line_height(typography::BODY_LINE)
}
