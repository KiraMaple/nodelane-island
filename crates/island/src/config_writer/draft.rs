//! 结构性编辑显式保存。写入线程独占撤销记录，关窗或换代不会提前抹掉凭据。
use super::{
    CONFIG_WRITERS, ConfigEdit, LiveSettings, apply_batch, read_file, render_config,
    replace_if_current, same, settings, update_config, update_file,
};
use anyhow::{Context, Result, ensure};
use island_script::{
    Credentials, PluginRouter, PluginSpec, PreferenceDraft, UndoNotice, setting_from_toml,
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use toml::{Table, Value};

pub(super) struct Deleted {
    pub notice: UndoNotice,
    pub plugin: String,
    origin: Arc<str>,
    previous: Vec<ConfigEdit>,
    after: Table,
    slots: Vec<(String, u64)>,
}

const UNDO_WINDOW: Duration = Duration::from_secs(5);

fn apply(
    table: &mut Table,
    spec: &PluginSpec,
    expected: &Table,
    edits: &[ConfigEdit],
) -> Result<LiveSettings> {
    let plugin = spec.id.as_str();
    // 外部编辑可与草稿并存，但不能用过期的整组实体覆盖已经更新的同一键。
    let current = spec.validate_settings(&settings(table, plugin)?.cloned().unwrap_or_default())?;
    ensure!(
        expected
            .iter()
            .all(|(key, old)| current.get(key).is_some_and(|v| same(v, old))),
        "设置已更新，请重新打开编辑"
    );
    let (_, mut touched) = apply_batch(table, edits)?;
    let keys = touched.remove(plugin).context("空草稿")?;
    let overrides = settings(table, plugin)?.cloned().unwrap_or_default();
    Ok(LiveSettings {
        effective: spec.validate_setting_edits(
            &overrides,
            &keys.iter().map(String::as_str).collect::<Vec<_>>(),
        )?,
        overrides,
        touched: keys.into_iter().collect(),
    })
}

pub(super) fn save(
    path: &Path,
    draft: PreferenceDraft,
    router: &PluginRouter,
) -> Result<(LiveSettings, Option<Deleted>)> {
    let plugin = &draft.plugin;
    let spec = router.plugin_spec(plugin).context("插件已移除")?;
    // 重扫可能已公布新来源，但旧会话尚在退役；草稿和删除记录必须属于挂载时的来源。
    ensure!(
        spec.origin == draft.origin,
        "插件来源已变更，请重新打开编辑"
    );
    let defaults = spec.validate_settings(&Table::new())?;
    let edits = draft
        .settings
        .iter()
        .map(|(key, value)| {
            let default = defaults.get(key).context("未声明的设置项")?;
            Ok(ConfigEdit::setting(plugin, key, default, Some(value)))
        })
        .collect::<Result<Vec<_>>>()?;
    let _guard = CONFIG_WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    let original = read_file(path)?;
    let mut previous = Vec::new();
    let mut live = None;
    let next = render_config(path, original.as_deref().unwrap_or_default(), |table| {
        if draft.remove.is_some() {
            let old = settings(table, plugin)?;
            for key in draft.settings.keys() {
                previous.push(ConfigEdit::new(
                    &["plugins", plugin, "settings", key],
                    None,
                    old.and_then(|t| t.get(key)),
                ));
            }
        }
        live = Some(apply(table, &spec, &draft.base, &edits)?);
        Ok(())
    })?;
    let live = live.context("缺少草稿校验结果")?;
    // 单独清除凭据和删除实体都须核对提交后的引用，不能抹掉其他实体共用的槽。
    let check_unused = |slot: &str| -> Result<()> {
        ensure!(
            !referenced(&spec, &live.effective, &live.overrides, slot),
            "凭据仍在使用"
        );
        Ok(())
    };
    for (slot, value) in &draft.secrets {
        if value.is_none() {
            check_unused(slot)?;
        }
    }
    let mut slots = Vec::new();
    if let Some(remove) = &draft.remove {
        ensure!(next.is_some(), "删除必须同时移除对应设置");
        for slot in &remove.slots {
            check_unused(slot)?;
            if let Some(revision) = draft.credentials.revision(slot)? {
                slots.push((slot.clone(), revision));
            }
        }
    }
    // 文件先在内存完成校验和差分；凭据写入后若原文件被替换或发布失败，整批凭据回滚。
    draft.credentials.commit(&draft.secrets, || -> Result<()> {
        ensure!(draft.is_open(), "偏好会话已关闭");
        let current = match next {
            Some(text) => replace_if_current(path, original.as_deref(), text.as_bytes())?,
            None => read_file(path)? == original,
        };
        ensure!(current, "config.toml 已被外部修改，请重试");
        Ok(())
    })?;
    let deleted = draft.remove.map(|remove| {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let after = live
            .touched
            .iter()
            .map(|k| (k.clone(), live.effective[k].clone()))
            .collect();
        Deleted {
            notice: UndoNotice {
                id: NEXT.fetch_add(1, Ordering::Relaxed),
                title: remove.title,
                expires: Instant::now() + UNDO_WINDOW,
            },
            plugin: draft.plugin,
            origin: draft.origin,
            previous,
            after,
            slots,
        }
    });
    Ok((live, deleted))
}

// 槽名由插件明确提供；若外部编辑又引用了它，宁可保留也不能删除在用凭据。
fn referenced(spec: &PluginSpec, effective: &Table, overrides: &Table, slot: &str) -> bool {
    fn contains(value: &Value, slot: &str) -> bool {
        match value {
            Value::String(name) => name.to_uppercase() == slot,
            Value::Array(values) => values.iter().any(|v| contains(v, slot)),
            Value::Table(values) => values.values().any(|v| contains(v, slot)),
            _ => false,
        }
    }
    let slot = slot.to_uppercase();
    // 未声明的配置不进入 Settings，但其中的槽引用仍须阻止误删凭据。
    if overrides
        .iter()
        .any(|(key, value)| !effective.contains_key(key) && contains(value, &slot))
    {
        return true;
    }
    // 托管 secret_ref 为空串时引用的是设置键名；结构化实体的槽则存于嵌套值中。
    effective.iter().any(|(key, value)| {
        contains(value, &slot)
            || value.as_str() == Some("")
                && spec.schema.get(key).is_some_and(|field| {
                    field
                        .secret_slot(key, &setting_from_toml(value))
                        .is_some_and(|name| name.to_uppercase() == slot)
                })
    })
}

impl Deleted {
    pub fn undo(&self, path: &Path, router: &PluginRouter) -> Result<LiveSettings> {
        let spec = router.plugin_spec(&self.plugin).context("插件已移除")?;
        ensure!(spec.origin == self.origin, "插件来源已变更，无法撤销");
        let mut live = None;
        update_config(path, |table| {
            ensure!(Instant::now() < self.notice.expires, "撤销请求已过期");
            live = Some(apply(table, &spec, &self.after, &self.previous)?);
            Ok(())
        })?;
        live.context("缺少撤销校验结果")
    }
}

// 待清理槽按「@id:来源」隔离；二者都不含冒号。不同来源即使时间戳相同也不能互删。
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Cleanup {
    #[serde(default)]
    plugins: BTreeMap<String, BTreeMap<String, u64>>,
    not_before: Option<SystemTime>,
}

impl Cleanup {
    pub fn restore(&mut self, path: &Path) -> Result<bool> {
        let Some(bytes) = read_file(path)? else {
            return Ok(false);
        };
        let mut saved: Self = toml::from_str(std::str::from_utf8(&bytes)?)?;
        // 临时锁可能让恢复晚于本次会话的删除。同槽只保留本次会话的版本。
        for (id, slots) in std::mem::take(&mut self.plugins) {
            saved.plugins.entry(id).or_default().extend(slots);
        }
        *self = saved;
        Ok(true)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if self.plugins.is_empty() {
            if path.try_exists()? {
                std::fs::remove_file(path)?;
            }
        } else {
            update_file(path, |_| Ok(Some(toml::to_string(self)?)))?;
        }
        Ok(())
    }

    pub fn enqueue(&mut self, item: Deleted) {
        if item.slots.is_empty() {
            return;
        }
        if let Some(left) = item.notice.expires.checked_duration_since(Instant::now()) {
            self.not_before = self.not_before.max(Some(SystemTime::now() + left));
        }
        self.plugins
            .entry(format!("{}:{}", item.plugin, item.origin))
            .or_default()
            .extend(item.slots);
    }

    pub fn deadline(&self) -> Option<Instant> {
        if self.plugins.is_empty() {
            return None;
        }
        // 仅重启恢复时换算挂钟；运行期仍只用单调时钟等待，系统回拨最多延后一轮撤销期。
        let left = self
            .not_before
            .and_then(|at| at.duration_since(SystemTime::now()).ok())
            .unwrap_or_default();
        Some(Instant::now() + left.min(UNDO_WINDOW))
    }

    pub fn run(&mut self, disk: &Table, pending: &Table, router: &PluginRouter) -> Result<()> {
        self.not_before = None;
        let mut failed = None;
        self.plugins.retain(|owner, slots| {
            let clean = || -> Result<()> {
                let (plugin, origin) = owner.split_once(':').context("缺少凭据来源")?;
                let spec = router.plugin_spec(plugin).context("插件已移除")?;
                ensure!(spec.origin.as_ref() == origin, "插件来源已变更，保留原凭据");
                let empty = Table::new();
                let saved = settings(disk, plugin)?.unwrap_or(&empty);
                let queued = settings(pending, plugin)?.unwrap_or(&empty);
                let saved_values = spec.validate_settings(saved)?;
                let live_values = spec.validate_settings(queued)?;
                let credentials = Credentials::for_plugin(&spec)?;
                for (slot, revision) in slots.iter() {
                    // 文件被锁时未落盘的编辑仍可能失败；两份配置都不再引用才可清理。
                    if !referenced(&spec, &saved_values, saved, slot)
                        && !referenced(&spec, &live_values, queued, slot)
                    {
                        credentials.delete_if_current(slot, *revision)?;
                    }
                }
                Ok(())
            };
            if let Err(error) = clean() {
                failed = Some(error);
                return true;
            }
            false
        });
        failed.map_or(Ok(()), Err)
    }
}
