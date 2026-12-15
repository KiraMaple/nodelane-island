//! 紧凑菜单与偏好窗口共用的配置入口。所有调用都在后台线程。
use super::Runtime;
use crate::config_writer::ConfigEdit;
use anyhow::{Context, Result, bail, ensure};
use island_core::{
    Hotkey, HotkeyConfig, IslandScale, MonitorPolicy, ReducedMotionPolicy,
    activity::{ChannelId, ChannelPolicy, InterruptionLevel, Residency},
    prefs::{SettingKind, SettingValue, window::ChannelEdit},
};
use island_script::{PluginSpec, setting_to_toml};
use island_win::{HotkeyStatus, InputSender};
use std::sync::Arc;
use toml::Value;

pub(super) fn active_hotkey(status: HotkeyStatus) -> Option<Hotkey> {
    match status {
        HotkeyStatus::Registered(key) => Some(key),
        HotkeyStatus::Conflict { active, .. } => active,
        HotkeyStatus::Disabled => None,
    }
}

fn edit(path: &[&str], default: impl Into<Value>, value: impl Into<Value>) -> ConfigEdit {
    ConfigEdit::new(path, Some(&default.into()), Some(&value.into()))
}

fn channel_edits(spec: &PluginSpec, id: &str, change: ChannelEdit) -> Result<Vec<ConfigEdit>> {
    use ChannelEdit::*;
    let field = |key| ["plugins", spec.id.as_str(), "channels", id, key];
    let (base, prefs) = spec.policy.channel_config(id).context("该渠道已不存在")?;
    let resident = |value| match value {
        Residency::Always => "always",
        Residency::OnDemand => "on_demand",
        Residency::Off => "off",
    };
    let level = |value| match value {
        InterruptionLevel::Peek => "peek",
        InterruptionLevel::Banner => "banner",
        InterruptionLevel::Prominent => "prominent",
    };
    Ok(vec![match (base, change) {
        (ChannelPolicy::Activity { resident: default }, Resident(next)) => {
            edit(&field("resident"), resident(default), resident(next))
        }
        (ChannelPolicy::Alert { enabled, .. }, Enabled(next)) => {
            edit(&field("enabled"), enabled, next)
        }
        (ChannelPolicy::Alert { level: default, .. }, Level(next)) => {
            edit(&field("level"), level(default), level(next))
        }
        (ChannelPolicy::Alert { .. }, BreakFullscreen(next)) => {
            ensure!(
                !next || prefs.apply(base).is_prominent(),
                "仅强提醒支持全屏穿透"
            );
            edit(&field("break_fullscreen"), false, next)
        }
        // 只复原宿主管理的字段，保留用户在本渠道手写的其他键及注释。
        (_, Reset) => {
            return Ok(["resident", "enabled", "level", "break_fullscreen"]
                .map(|name| ConfigEdit::new(&field(name), None, None))
                .into());
        }
        _ => bail!("渠道类型已变更"),
    }])
}

impl Runtime {
    fn spec(&self, id: &str) -> Result<Arc<PluginSpec>> {
        self.routes.plugin_spec(id).context("插件已移除")
    }

    pub(super) fn writable(&self) -> Result<()> {
        ensure!(!self.routes.has_config_error(), "请先修复 config.toml");
        Ok(())
    }

    fn submit(&self, edits: Vec<ConfigEdit>) -> Result<()> {
        self.writable()?;
        self.writers.config.submit(edits)?;
        // 重扫叠加未落盘的策略，仍由 Supervisor 独占启停、Safe Mode 与 Stage 配置顺序。
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn channel(&self, channel: &ChannelId, change: ChannelEdit) -> Result<()> {
        let spec = self.spec(&channel.plugin)?;
        self.submit(channel_edits(&spec, &channel.channel, change)?)
    }

    pub(super) fn enable(&self, id: &str, enabled: bool) -> Result<()> {
        self.spec(id)?;
        self.submit(vec![edit(&["plugins", id, "enabled"], true, enabled)])
    }

    pub(super) fn notification_source(
        &self,
        generation: u64,
        source: String,
        enabled: bool,
    ) -> Result<()> {
        // 由宿主按用户看到的代次找回身份，迟到的点击不能给换签后的插件授权。
        let snapshot = self.routes.diagnostics();
        let plugin = snapshot
            .plugins
            .into_iter()
            .find(|p| {
                p.generation == Some(generation) && p.notification_sources.contains_key(&source)
            })
            .context("插件订阅已变化，请重新打开设置")?;
        self.writable()?;
        self.writers.config.notification_source(
            plugin.spec.notification_key(),
            source,
            enabled,
            plugin.notification_defaults,
        )?;
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn priorities(&self, changes: Vec<(Arc<str>, Option<u8>)>) -> Result<()> {
        let catalog = self.routes.diagnostics();
        let mut edits = Vec::with_capacity(changes.len());
        for (id, priority) in changes {
            let plugin = catalog.plugin(&id).context("插件已移除，请重新排列")?;
            ensure!(plugin.health.running(), "插件已停止，请重新排列");
            ensure!(
                plugin
                    .spec
                    .policy
                    .preference_channels(&plugin.activities, None)
                    .any(|c| matches!(c.policy, ChannelPolicy::Activity { .. })),
                "纯 Alert 插件没有 Dock 顺位"
            );
            ensure!(priority.is_none_or(|p| p <= 100), "Priority 超出 0–100");
            // 从未自报时的 50 只是参考值，不能据此删除用户明确设置的 50。
            edits.push(ConfigEdit::new(
                &["plugins", &id, "priority"],
                plugin.reported_priority.map(Value::from).as_ref(),
                priority.map(Value::from).as_ref(),
            ));
        }
        self.submit(edits)
    }

    pub(super) fn setting(&self, id: &str, key: &str, value: Option<SettingValue>) -> Result<()> {
        self.writable()?;
        let spec = self.spec(id)?;
        let setting = spec.schema.get(key).context("设置项已移除")?;
        // secret_ref 在 TOML 中只能是引用；结构化数据只能由插件事务提交。
        ensure!(
            value.is_none()
                || !matches!(
                    setting.kind,
                    SettingKind::SecretRef { .. } | SettingKind::Custom
                ),
            "请使用此设置项的专用编辑器"
        );
        let value = value.as_ref().map(setting_to_toml).transpose()?;
        self.writers.config.set_setting(
            id,
            key,
            &setting_to_toml(&setting.default)?,
            value.as_ref(),
        )?;
        Ok(())
    }

    pub(super) fn idle_visible(&self, visible: bool) -> Result<()> {
        self.submit(vec![edit(&["idle_visible"], true, visible)])
    }

    pub(super) fn fullscreen_hide(&self, hide: bool) -> Result<()> {
        self.submit(vec![edit(&["fullscreen_hide"], true, hide)])
    }

    pub(super) fn monitor(&self, policy: MonitorPolicy) -> Result<()> {
        let value = match policy {
            MonitorPolicy::Primary => "primary",
            MonitorPolicy::Cursor => "cursor",
            MonitorPolicy::Foreground => "foreground",
        };
        self.submit(vec![edit(&["monitor_policy"], "primary", value)])
    }

    pub(super) fn scale(&self, scale: IslandScale) -> Result<()> {
        let value = scale.percent().map(Value::from);
        let edit = ConfigEdit::new(&["scale_percent"], None, value.as_ref());
        self.submit(vec![edit])
    }

    pub(super) fn motion(&self, policy: ReducedMotionPolicy) -> Result<()> {
        let value = match policy {
            ReducedMotionPolicy::System => "system",
            ReducedMotionPolicy::Reduced => "reduced",
            ReducedMotionPolicy::Full => "full",
        };
        self.submit(vec![edit(&["reduced_motion"], "system", value)])
    }

    pub(super) fn hotkey(&self, ui: &InputSender, next: HotkeyConfig) -> Result<()> {
        self.writable()?;
        let previous = active_hotkey(ui.hotkey_status());
        if matches!(ui.apply_hotkey(next)?, HotkeyStatus::Conflict { .. }) {
            // 注册状态订阅已把冲突交给录制器原地提示，不提交也不重复弹出全局错误。
            return Ok(());
        }
        // 先握手再写入。注册成功到提交之间若配置被锁定，回退到之前实际持有的键。
        self.submit(vec![
            edit(&["hotkey_enabled"], true, next.enabled),
            edit(
                &["hotkey"],
                HotkeyConfig::default().binding.to_string(),
                next.binding.to_string(),
            ),
        ])
        .inspect_err(|_| {
            let _ = ui.apply_hotkey(HotkeyConfig {
                enabled: previous.is_some(),
                binding: previous.unwrap_or_default(),
            });
        })
    }
}
