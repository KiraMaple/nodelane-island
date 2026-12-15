//! Plugin-thread View construction. Only the finished core trees leave this LuaJIT VM.
mod canvas;
mod image;
mod options;
#[cfg(test)]
mod tests;
mod tree;
pub use image::decode_image;

pub(crate) use options::{color, flag, read_array};
pub(crate) use tree::{Action, Actions, transient_views, validate_alert, views};

use island_core::view::{
    Color, ContentTransition, MAX_PAGES, Progress, ProgressBar, Series, SeriesKind, Stack, Symbol,
    SymbolId, Text, TextSpan, TextStyle, Truncate, ViewKind,
};
use mlua::{AnyUserData, Error, FromLua, Lua, Result, Table, Value};
use options::{Finite, Options};
use std::path::Path;
use tree::leaf;

pub(crate) fn symbol(name: &str) -> Result<SymbolId> {
    SymbolId::parse(name).ok_or_else(|| Error::runtime(format!("unknown symbol: {name}")))
}

pub(crate) fn install(lua: &Lua, source_dir: &Path, generation: u64) -> Result<Table> {
    let ui = lua.create_table()?;
    for (name, kind) in [
        ("hstack", ViewKind::HStack as fn(Stack) -> ViewKind),
        ("vstack", ViewKind::VStack),
        ("zstack", ViewKind::ZStack),
    ] {
        ui.set(
            name,
            lua.create_function(move |lua, t| tree::stack(lua, t, kind))?,
        )?;
    }
    ui.set(
        "spacer",
        lua.create_function(|lua, (min, opts): (Option<Finite>, Options)| {
            leaf(
                lua,
                &opts,
                ViewKind::Spacer {
                    min: min.map_or(0., |n| n.0),
                },
            )
        })?,
    )?;
    ui.set("text", lua.create_function(text)?)?;
    ui.set(
        "scroll_text",
        lua.create_function(move |lua, args| scroll_text(lua, args, generation))?,
    )?;
    for (name, kind) in [
        ("waveform", SeriesKind::Waveform),
        ("equalizer", SeriesKind::Equalizer),
        ("sparkline", SeriesKind::Sparkline),
    ] {
        ui.set(
            name,
            lua.create_function(move |lua, args| series(lua, args, kind))?,
        )?;
    }
    ui.set(
        "pager",
        lua.create_function(move |lua, args| tree::pager(lua, args, generation))?,
    )?;
    ui.set(
        "page_indicator",
        lua.create_function(|lua, (page, count, opts): (Value, Value, Options)| {
            // 页码按 Lua 原始整数校验，避免转成 DIP 后小数被舍入为合法下标。
            if let (Value::Integer(page), Value::Integer(count)) = (page, count)
                && (1..=MAX_PAGES.into()).contains(&count)
                && (1..=count).contains(&page)
            {
                return leaf(
                    lua,
                    &opts,
                    ViewKind::PageIndicator {
                        index: page as u8 - 1,
                        count: count as u8,
                    },
                );
            }
            Err(Error::runtime(
                "page_indicator requires integers 1 <= page <= count <= 8",
            ))
        })?,
    )?;
    ui.set(
        "symbol",
        lua.create_function(|lua, (name, opts): (String, Options)| {
            let size = opts.number("size")?;
            if size.is_some_and(|n| n <= 0.) {
                return Err(Error::runtime("symbol size must be positive"));
            }
            leaf(
                lua,
                &opts,
                ViewKind::Symbol(Symbol {
                    id: symbol(&name)?,
                    size,
                    color: opts.color("color")?,
                    badge: opts.color("badge")?,
                }),
            )
        })?,
    )?;
    ui.set("progress", lua.create_function(progress)?)?;
    for (name, gauge) in [("ring", false), ("gauge", true)] {
        ui.set(
            name,
            lua.create_function(move |lua, args| tree::ring(lua, args, gauge))?,
        )?;
    }
    ui.set(
        "spinner",
        lua.create_function(|lua, opts: Options| {
            let size = opts.number("size")?;
            if size.is_some_and(|n| n <= 0.) {
                return Err(Error::runtime("spinner size must be positive"));
            }
            leaf(
                lua,
                &opts,
                ViewKind::Spinner {
                    size,
                    color: opts.color("color")?,
                },
            )
        })?,
    )?;
    image::install(lua, &ui, source_dir)?;
    ui.set("canvas", lua.create_function(canvas::canvas)?)?;
    ui.set(
        "list",
        lua.create_function(move |lua, args| tree::list(lua, args, generation))?,
    )?;
    ui.set(
        "button",
        lua.create_function(move |lua, args| tree::button(lua, args, generation))?,
    )?;
    ui.set(
        "toggle",
        lua.create_function(
            move |lua, (value, change, opts): (mlua::Value, mlua::Function, Options)| {
                // mlua 默认把 0 和空字符串也当作真；开关只接受显式布尔值。
                let mlua::Value::Boolean(value) = value else {
                    return Err(Error::runtime("toggle value must be a boolean"));
                };
                let element = leaf(
                    lua,
                    &opts,
                    ViewKind::Toggle {
                        value,
                        color: opts.color("color")?,
                        generation,
                    },
                )?;
                element.set_nth_user_value(2, change)?;
                Ok(element)
            },
        )?,
    )?;
    ui.set(
        "stepper",
        lua.create_function(move |lua, args| tree::stepper(lua, args, generation))?,
    )?;
    ui.set(
        "segmented",
        lua.create_function(move |lua, args| tree::segmented(lua, args, generation))?,
    )?;
    ui.set(
        "slider",
        lua.create_function(
            move |lua, (v, commit, opts): (Finite, mlua::Function, Options)| {
                let element = leaf(
                    lua,
                    &opts,
                    ViewKind::Slider {
                        progress: Progress {
                            value: v.0.clamp(0., 1.),
                            color: opts.color("color")?,
                        },
                        generation,
                    },
                )?;
                element.set_nth_user_value(2, commit)?;
                Ok(element)
            },
        )?,
    )?;
    Ok(ui)
}

fn series(lua: &Lua, (values, opts): (Table, Options), kind: SeriesKind) -> Result<AnyUserData> {
    // 在 Lua 原始精度下判断范围，先转 f32 会把微小越界值舍入到 0 或 1。
    fn normalized(v: mlua::Value) -> Result<f32> {
        match v {
            mlua::Value::Integer(n @ 0..=1) => Ok(n as f32),
            mlua::Value::Number(n) if (0. ..=1.).contains(&n) => Ok(n as f32),
            _ => Err(Error::runtime("expected a number in [0, 1]")),
        }
    }
    // 限制单个 View 的弹簧数量，按原始下标取值，不静默截断带空洞的 Lua 数组。
    let n = values.raw_len();
    if !(2..=128).contains(&n) {
        return Err(Error::runtime("expected 2–128 samples"));
    }
    let mut samples = vec![f32::NAN; n];
    values.for_each(|index: mlua::Value, value| {
        if let mlua::Value::Integer(i) = index
            && (1..=n as i64).contains(&i)
        {
            samples[i as usize - 1] = normalized(value)?;
            return Ok(());
        }
        Err(Error::runtime(
            "expected a dense array of samples in [0, 1]",
        ))
    })?;
    if samples.iter().any(|v| v.is_nan()) {
        return Err(Error::runtime("missing sample"));
    }
    let progress = opts.get("progress")?.map(normalized).transpose()?;
    if progress.is_some() && kind != SeriesKind::Waveform {
        return Err(Error::runtime("only waveform supports progress"));
    }
    leaf(
        lua,
        &opts,
        ViewKind::Series(Series {
            kind,
            samples: samples.into(),
            color: opts.color("color")?,
            progress: progress.unwrap_or(1.),
            instant: opts.instant_chart()?,
        }),
    )
}

fn progress(lua: &Lua, (v, opts): (Finite, Options)) -> Result<AnyUserData> {
    let progress = Progress {
        value: v.0.clamp(0., 1.),
        color: opts.color("color")?,
    };
    let buffer = opts.number("buffer")?.map(|v| v.clamp(progress.value, 1.));
    let track = opts.color("track")?.unwrap_or(Color::SURFACE_SUBTLE);
    // 按 Lua 原始精度校验，避免接近整数的小数转成 f32 后被接受。
    let segments = match opts.get("segments")? {
        None => 1,
        Some(Value::Integer(n @ 1..=64)) => n as u8,
        Some(Value::Number(n)) if n.fract() == 0. && (1. ..=64.).contains(&n) => n as u8,
        _ => return Err(Error::runtime("segments must be an integer from 1 to 64")),
    };
    let indeterminate = match opts.get("indeterminate")? {
        None => false,
        Some(Value::Boolean(b)) => b,
        _ => return Err(Error::runtime("indeterminate must be a boolean")),
    };
    // 显式传默认值也沿用原绘制路径。
    if buffer.is_none() && track == Color::SURFACE_SUBTLE && segments == 1 && !indeterminate {
        return leaf(lua, &opts, ViewKind::Progress(progress));
    }
    leaf(
        lua,
        &opts,
        ViewKind::ProgressBar(ProgressBar {
            progress,
            buffer,
            track,
            segments,
            indeterminate,
        }),
    )
}

fn text_style(opts: &Options) -> Result<TextStyle> {
    Ok(match opts.get::<String>("style")?.as_deref() {
        None | Some("label") => TextStyle::Label,
        Some("metric") => TextStyle::Metric,
        Some("title") => TextStyle::Title,
        Some("subtitle") => TextStyle::Subtitle,
        Some("kpi") => TextStyle::Kpi,
        Some("caption") => TextStyle::Caption,
        _ => return Err(Error::runtime("unknown text style")),
    })
}

fn valid_key(s: &str) -> bool {
    !s.trim().is_empty() && !s.contains('\0')
}

fn scroll_text(lua: &Lua, (content, args): (Value, Table), generation: u64) -> Result<AnyUserData> {
    let Value::String(content) = content else {
        return Err(Error::runtime("scroll_text requires a UTF-8 string"));
    };
    if !matches!(args.raw_get("key")?, Value::String(s) if valid_key(s.to_str()?.as_ref())) {
        return Err(Error::runtime(
            "scroll_text requires a nonempty string key without NUL",
        ));
    }
    let opts = Options(Some(args));
    for field in ["lines", "truncate", "transition"] {
        if opts.get::<Value>(field)?.is_some() {
            return Err(Error::runtime(format!(
                "scroll_text does not support {field}"
            )));
        }
    }
    leaf(
        lua,
        &opts,
        ViewKind::ScrollText {
            content: content.to_str()?.as_ref().into(),
            style: text_style(&opts)?,
            color: opts.color("color")?,
            generation,
        },
    )
}

fn text(lua: &Lua, (content, opts): (Value, Options)) -> Result<AnyUserData> {
    let (content, spans) = match content {
        Value::Table(parts) => text_parts(parts)?,
        // 保留原来 mlua 对单个字符串（含数字转换）的语义。
        value => (String::from_lua(value, lua)?, Vec::new()),
    };
    let truncate = match opts.get::<String>("truncate")?.as_deref() {
        None | Some("tail") => Truncate::Tail,
        Some("head") => Truncate::Head,
        Some("middle") => Truncate::Middle,
        _ => return Err(Error::runtime("truncate must be head, middle or tail")),
    };
    let style = text_style(&opts)?;
    let transition = match opts.get::<String>("transition")?.as_deref() {
        None => None,
        Some("numeric") => Some(ContentTransition::Numeric),
        Some("fade") => Some(ContentTransition::Fade),
        Some("none") => Some(ContentTransition::Instant),
        _ => return Err(Error::runtime("unknown text transition")),
    };
    let lines = opts.number("lines")?.unwrap_or(1.);
    if lines.fract() != 0. || !(1. ..=255.).contains(&lines) {
        return Err(Error::runtime("lines must be an integer from 1 to 255"));
    }
    leaf(
        lua,
        &opts,
        ViewKind::Text(Text {
            content: content.into(),
            spans: spans.into(),
            truncate,
            style,
            color: opts.color("color")?,
            lines: lines as u8,
            transition,
        }),
    )
}

fn text_parts(parts: Table) -> Result<(String, Vec<TextSpan>)> {
    // 每段都可能需要独立的画刷和跨行命中测试，限制单个 View 的开销。
    if !(1..=64).contains(&parts.raw_len()) {
        return Err(Error::runtime("text requires 1–64 parts"));
    }
    let mut content = String::new();
    let mut offset = 0;
    let mut spans = read_array(parts, |part| {
        let (value, color, highlight) = match part {
            Value::String(s) => (s, None, false),
            Value::Table(t) => {
                let Value::String(s) = t.raw_get("text")? else {
                    return Err(Error::runtime("text part requires a text string"));
                };
                let highlight = flag(&t, "highlight")?.unwrap_or(false);
                (s, Options(Some(t)).color("color")?, highlight)
            }
            _ => return Err(Error::runtime("expected a string or a text part")),
        };
        let s = value.to_str()?;
        let start = offset;
        offset += s.encode_utf16().count();
        let end = u32::try_from(offset).map_err(|_| Error::runtime("text is too long"))?;
        content.push_str(&s);
        Ok(TextSpan {
            range: start as u32..end,
            color,
            highlight,
        })
    })?;
    // 无修饰的片段拼接后与普通字符串共享缓存和数字过渡。
    spans.retain(|s| !s.range.is_empty() && (s.color.is_some() || s.highlight));
    Ok((content, spans))
}
