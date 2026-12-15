use super::{Element, Kind};
use crate::ui::{options::LIST_KEY_PREFIX, symbol};
use island_core::view::{
    Align, Color, Common,
    ContentTransition::{Fade, Numeric},
    Frame, Insets, Key, Stack, Symbol, TextStyle, View, ViewKind, Width,
};
use mlua::{AnyUserData, Error, Function, Lua, Result, Table, Value};

fn text(t: &Table, field: &str) -> Result<Option<String>> {
    match t.raw_get::<Value>(field)? {
        Value::Nil => return Ok(None),
        Value::String(s) => {
            let s = s.to_str()?;
            if !s.trim().is_empty()
                && !s.contains(char::is_control)
                && !s.contains(['\u{2028}', '\u{2029}'])
            {
                return Ok(Some(s.to_owned()));
            }
        }
        _ => {}
    }
    Err(Error::runtime(format!(
        "ui.list {field} must be a nonempty single-line string"
    )))
}

fn required(t: &Table, field: &str) -> Result<String> {
    text(t, field)?.ok_or_else(|| Error::runtime(format!("ui.list requires {field}")))
}

fn content(item: &Table, icons: bool) -> Result<View> {
    item.for_each(|field: String, _: Value| match field.as_str() {
        "key" | "title" | "subtitle" | "icon" | "trailing" | "on_click" => Ok(()),
        _ => Err(Error::runtime(format!(
            "unknown ui.list item field: {field}"
        ))),
    })?;
    // 固定相对子路径：增删图标不能让标题接管图标的动画；同列有图标时也要对齐。
    let icon = match text(item, "icon")? {
        Some(name) => View::new(ViewKind::Symbol(Symbol {
            id: symbol(&name)?,
            size: Some(16.),
            color: None,
            badge: None,
        }))
        .padding(Insets {
            right: 10.,
            ..Default::default()
        }),
        None => View::spacer(0.).frame(Some(if icons { 26. } else { 0. }), None),
    };
    let mut lines = vec![View::text_with(
        &required(item, "title")?,
        TextStyle::Label,
        None,
        Some(Fade),
    )];
    if let Some(sub) = text(item, "subtitle")? {
        lines.push(View::text_with(
            &sub,
            TextStyle::Caption,
            Some(Color::TEXT_SECONDARY),
            Some(Fade),
        ));
    }
    let mut labels = View::new(ViewKind::VStack(Stack {
        align: Align::Start,
        children: lines,
        ..Default::default()
    }));
    labels.common.frame.width = Width::Fill;
    // 叠放空白为弹性标题列提供基宽；极窄时按 120:88 收窄，读数不能挤掉标题。
    let mut columns = vec![View::zstack(Align::Start, vec![labels, View::spacer(120.)])];
    if let Some(value) = text(item, "trailing")? {
        let transition = if value.bytes().any(|c| c.is_ascii_digit()) {
            Numeric
        } else {
            Fade
        };
        let metric = View::text_with(&value, TextStyle::Metric, None, Some(transition));
        // 沿用顶行 trailing 的宽度上限，超长读数不可挤掉标题。
        columns.push(View::zstack(Align::End, vec![metric]).frame(Some(88.), None));
    }
    let mut body = View::hstack(10., columns);
    body.common.frame.width = Width::Fill;
    Ok(View::hstack(0., vec![icon, body]).padding(Insets::xy(14., 0.)))
}

pub(in crate::ui) fn list(lua: &Lua, args: Table, generation: u64) -> Result<AnyUserData> {
    let key = required(&args, "key")?;
    let mut icons = false;
    let mut items = [None, None];
    args.for_each(|index: Value, value: Value| {
        match (index, value) {
            (Value::String(s), _) if s == "key" => {}
            (Value::Integer(i @ 1..=2), Value::Table(item)) => {
                icons |= !item.raw_get::<Value>("icon")?.is_nil();
                items[i as usize - 1] = Some(item);
            }
            _ => return Err(Error::runtime("ui.list expects key and one or two items")),
        }
        Ok(())
    })?;
    if items[0].is_none() {
        return Err(Error::runtime(
            "ui.list expects one or two consecutive items",
        ));
    }

    let rows = lua.create_table_with_capacity(2, 0)?;
    let mut previous = None;
    for (i, item) in items.into_iter().flatten().enumerate() {
        let id = required(&item, "key")?;
        if previous.as_ref() == Some(&id) {
            return Err(Error::runtime("duplicate ui.list item key"));
        }
        // Key 不含控制字符，用 NUL 隔开列表和项，避免两者都含冒号时串接回调。
        let scoped = Key(format!("{LIST_KEY_PREFIX}{key}\0{id}").into());
        previous = Some(id);
        let child = content(&item, icons)?;
        let click: Option<Function> = item.raw_get("on_click")?;
        let kind = if click.is_some() {
            ViewKind::Button {
                child: Box::new(child),
                options: Default::default(),
                generation,
            }
        } else {
            // 只读行保留与按钮相同的子路径，切换可操作性时内容原地续接。
            View::zstack(Align::Center, vec![child]).kind
        };
        let row = lua.create_any_userdata(Element {
            placed: true,
            common: Common {
                key: Some(scoped),
                frame: Frame {
                    width: Width::Fill,
                    height: Some(38.),
                    ..Default::default()
                },
                ..Default::default()
            },
            kind: Kind::Built(kind),
        })?;
        if let Some(click) = click {
            row.set_nth_user_value(2, click)?;
        }
        rows.raw_set(i + 1, row)?;
    }
    let list = lua.create_any_userdata(Element {
        placed: true,
        common: Common {
            key: Some(Key(key.into())),
            ..Default::default()
        },
        kind: Kind::List,
    })?;
    list.set_user_value(rows)?;
    Ok(list)
}
