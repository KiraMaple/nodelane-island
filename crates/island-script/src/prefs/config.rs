use super::{PageSlot, Preferences};
use crate::{
    Credentials, GenerationState,
    discovery::{settings_table, settings_value},
};
use mlua::{Error, Lua, Result, Table, Value};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{Arc, Weak},
};

/// 仅传递纯值。凭据不参与 TOML 转换，也不能通过 Debug 意外写入日志。
pub struct PreferenceDraft {
    pub plugin: String,
    pub origin: Arc<str>,
    pub base: toml::Table,
    pub settings: toml::Table,
    pub credentials: Credentials,
    pub secrets: BTreeMap<String, Option<Vec<u8>>>,
    pub remove: Option<Removal>,
    session: Weak<PageSlot>,
}

pub struct Removal {
    pub title: String,
    pub slots: Vec<String>,
}

impl PreferenceDraft {
    /// 排队期间可能发生关窗或换代；写入线程在提交前再次核对。
    pub fn is_open(&self) -> bool {
        self.session.upgrade().is_some_and(|s| s.is_open())
    }
}

fn check_open(slot: &Weak<PageSlot>) -> Result<Arc<GenerationState>> {
    slot.upgrade()
        .and_then(|s| s.open_generation())
        .ok_or_else(|| Error::runtime("preference session is closed"))
}

pub(super) fn context(
    lua: &Lua,
    island: &Table,
    session: &Table,
    slot: &Arc<PageSlot>,
    prefs: &Preferences,
    draft_base: &Rc<RefCell<Option<toml::Table>>>,
) -> Result<Table> {
    let spec = &prefs.spec;
    let ctx = lua.create_table()?;
    // 实体 ID 和凭据槽都不能从列表位置生成；删除撤销期间也不能重用。
    ctx.raw_set(
        "new_id",
        lua.create_function(|_, ()| {
            windows::core::GUID::new()
                .map(|id| format!("{id:?}"))
                .map_err(Error::external)
        })?,
    )?;
    ctx.raw_set("session", session)?;
    let settings = settings_table(lua, &spec.borrow().settings)?;
    ctx.raw_set("settings", &settings)?;
    ctx.raw_set("secrets", island.raw_get::<Value>("secrets")?)?;
    let config = lua.create_table()?;
    let get_slot = Arc::downgrade(slot);
    let get_spec = spec.clone();
    config.raw_set(
        "get",
        lua.create_function(move |lua, key: String| {
            check_open(&get_slot)?;
            let effective = get_spec.borrow().settings.get(&key).cloned();
            effective
                .as_ref()
                .map(|v| settings_value(lua, v))
                .transpose()
        })?,
    )?;
    for (name, reset) in [("set", false), ("reset", true)] {
        let slot = Arc::downgrade(slot);
        let spec = spec.clone();
        let writer = prefs.writer.edit.clone();
        let settings = settings.clone();
        config.raw_set(
            name,
            lua.create_function(move |lua, (key, value): (String, Value)| {
                check_open(&slot)?;
                let writer = writer
                    .as_ref()
                    .ok_or_else(|| Error::runtime("configuration writeback is unavailable"))?;
                let intent = if reset {
                    None
                } else {
                    let effective = spec.borrow().settings.get(&key).cloned();
                    Some(to_toml(lua, value, effective.as_ref(), &mut Vec::new())?)
                };
                let generation = check_open(&slot)?;
                let effective = generation
                    .waiting_for_space(|| writer(&spec.borrow(), &key, intent))
                    .map_err(Error::runtime)?;
                let value = settings_value(lua, &effective)?;
                spec.borrow_mut().settings.insert(key.clone(), effective);
                settings.raw_set(key, &value)?;
                Ok(value)
            })?,
        )?;
    }
    let session = Arc::downgrade(slot);
    let spec = spec.clone();
    let commit = prefs.writer.commit.clone();
    let credentials = prefs.credentials.clone();
    let draft_base = draft_base.clone();
    config.raw_set(
        "commit",
        lua.create_function(move |lua, input: Table| {
            check_open(&session)?;
            let commit = commit
                .as_ref()
                .ok_or_else(|| Error::runtime("draft writeback is unavailable"))?;
            let mut draft = PreferenceDraft {
                plugin: spec.borrow().id.clone(),
                origin: spec.borrow().origin.clone(),
                base: toml::Table::new(),
                settings: toml::Table::new(),
                credentials: credentials.clone(),
                secrets: BTreeMap::new(),
                remove: None,
                session: session.clone(),
            };
            input.for_each(|key: mlua::LuaString, _: Value| {
                if !matches!(&*key.to_str()?, "settings" | "secrets" | "remove") {
                    return Err(Error::runtime("unknown draft field"));
                }
                Ok(())
            })?;
            input
                .raw_get::<Table>("settings")?
                .for_each(|key: mlua::LuaString, value| {
                    let key = key.to_str()?.to_owned();
                    let base = draft_base
                        .borrow()
                        .as_ref()
                        .unwrap_or(&spec.borrow().settings)
                        .get(&key)
                        .cloned()
                        .ok_or_else(|| Error::runtime("unknown draft Setting"))?;
                    draft.settings.insert(
                        key.clone(),
                        to_toml(lua, value, Some(&base), &mut Vec::new())?,
                    );
                    draft.base.insert(key, base);
                    Ok(())
                })?;
            if draft.settings.is_empty() {
                return Err(Error::runtime("expected at least one draft Setting"));
            }
            // CredMan 目标名不区分大小写；同一次提交禁止两个操作命中同一槽。
            let mut seen = BTreeSet::new();
            let mut slot_name = |name: Value| {
                let Value::String(name) = name else {
                    return Err(Error::runtime("expected credential slot name"));
                };
                let name = name.to_str()?.to_owned();
                if name.is_empty() || name.contains('\0') || !seen.insert(name.to_uppercase()) {
                    return Err(Error::runtime("invalid or repeated credential slot"));
                }
                Ok(name)
            };
            if let Some(secrets) = input.raw_get::<Option<Table>>("secrets")? {
                secrets.for_each(|key, value| {
                    let bytes = match value {
                        Value::String(s) => Some(s.as_bytes().to_vec()),
                        Value::Boolean(false) => None,
                        _ => return Err(Error::runtime("expected credential bytes or false")),
                    };
                    draft.secrets.insert(slot_name(key)?, bytes);
                    Ok(())
                })?;
            }
            if let Some(remove) = input.raw_get::<Option<Table>>("remove")? {
                let title = remove.raw_get::<String>("title")?;
                let slots = super::page::read_array(remove.raw_get("slots")?, slot_name)?;
                // 纯规则等实体也享有撤销期，只是没有待清理凭据。
                if title.trim().is_empty() || !draft.secrets.is_empty() {
                    return Err(Error::runtime(
                        "removal needs a title and no simultaneous credential edits",
                    ));
                }
                draft.remove = Some(Removal { title, slots });
            }
            let saved_keys = draft.settings.keys().cloned().collect::<Vec<_>>();
            let generation = check_open(&session)?;
            let effective = generation
                .waiting_for_space(|| commit(draft))
                .map_err(Error::runtime)?;
            // 保留 ctx.settings 的表身份；只有完成双端写入后才让当前会话看到结果。
            let merged = settings_table(lua, &effective)?;
            if let Some(base) = draft_base.borrow_mut().as_mut() {
                // 局部保存不代表用户确认了其他键上的并发修改。
                for key in saved_keys {
                    if let Some(value) = effective.get(&key) {
                        base.insert(key, value.clone());
                    }
                }
            }
            spec.borrow_mut().settings = effective;
            settings.clear()?;
            merged.for_each(|k: Value, v: Value| settings.raw_set(k, v))
        })?,
    )?;
    ctx.raw_set("config", config)?;
    Ok(ctx)
}

// 每层数组只索引一次。仅当旧值全部具有唯一的非空字符串 ID 时，才把它视为实体集合。
fn entity_hints(value: &toml::Value) -> Option<BTreeMap<&str, &toml::Value>> {
    let mut by_id = BTreeMap::new();
    for item in value.as_array()? {
        let id = item.get("id")?.as_str()?;
        if id.trim().is_empty() || by_id.insert(id, item).is_some() {
            return None;
        }
    }
    Some(by_id)
}

/// 日期、整数值和无标记的 Lua 空表需参考旧 TOML 类型。
fn to_toml(
    lua: &Lua,
    value: Value,
    hint: Option<&toml::Value>,
    ancestors: &mut Vec<Table>,
) -> Result<toml::Value> {
    use toml::Value as Toml;
    match value {
        Value::Boolean(b) => Ok(Toml::Boolean(b)),
        Value::Integer(i) if matches!(hint, Some(Toml::Float(_))) => Ok(Toml::Float(i as f64)),
        Value::Integer(i) => Ok(Toml::Integer(i)),
        Value::Number(n) => Ok(Toml::Float(n)),
        Value::String(s) => {
            let s = s.to_str()?;
            if matches!(hint, Some(Toml::Datetime(_)))
                && let Ok(date) = s.parse()
            {
                Ok(Toml::Datetime(date))
            } else {
                Ok(Toml::String(s.to_owned()))
            }
        }
        Value::Other(_) => {
            // settings_value uses LuaJIT int64_t for TOML integers outside f64 precision.
            let exact: Option<String> = lua
                .load(
                    r#"
                local v = ...
                local ffi = require "ffi"
                if ffi.istype("int64_t", v) or ffi.istype("uint64_t", v) then
                    return tostring(v)
                end
            "#,
                )
                .call(value)?;
            exact
                .as_deref()
                .and_then(|s| s.trim_end_matches(['U', 'L']).parse().ok())
                .map(Toml::Integer)
                .ok_or_else(|| Error::runtime("expected an exact TOML integer"))
        }
        Value::Table(t) => {
            if ancestors.iter().any(|a| a.to_pointer() == t.to_pointer()) {
                return Err(Error::runtime("cyclic configuration value"));
            }
            ancestors.push(t.clone());
            let mut fields = toml::Table::new();
            let mut items = BTreeMap::new();
            let mut entities = hint.and_then(entity_hints);
            t.for_each(|key: Value, value| {
                match key {
                    Value::String(s) if items.is_empty() => {
                        let key = s.to_str()?;
                        let child = hint.and_then(|h| h.get(&*key));
                        fields.insert(key.to_owned(), to_toml(lua, value, child, ancestors)?);
                    }
                    Value::Integer(i) if i > 0 && fields.is_empty() => {
                        // 旧实体的类型提示只能用一次；新实体不能继承原位置的日期或浮点类型。
                        let child = match (&mut entities, &value) {
                            (Some(by_id), Value::Table(item)) => match item.raw_get("id")? {
                                Value::String(id) => by_id.remove(&*id.to_str()?),
                                _ => None,
                            },
                            _ => hint.and_then(|h| h.get(i as usize - 1)),
                        };
                        items.insert(i, to_toml(lua, value, child, ancestors)?);
                    }
                    _ => {
                        return Err(Error::runtime(
                            "expected a string-keyed table or a dense array",
                        ));
                    }
                }
                Ok(())
            })?;
            ancestors.pop();
            // 无 ID 数组重排后位置提示可能失效，空表的显式标记（含 false）优先于旧值。
            let empty_array = items.is_empty()
                && fields.is_empty()
                && t.metatable()
                    .map(|m| m.raw_get::<Value>("__island_array"))
                    .transpose()?
                    .and_then(|v| v.as_boolean())
                    .unwrap_or(matches!(hint, Some(Toml::Array(_))));
            if items.is_empty() && !empty_array {
                Ok(Toml::Table(fields))
            } else if items.keys().copied().eq(1..=items.len() as i64) {
                Ok(Toml::Array(items.into_values().collect()))
            } else {
                Err(Error::runtime("configuration arrays must be dense"))
            }
        }
        _ => Err(Error::runtime("expected a TOML configuration value")),
    }
}
