use crate::{
    config_writer::{ConfigWriter, SyntaxError},
    runtime_state,
};
use anyhow::{Context, Result, ensure};
use island_script::{ConfigDiagnostic, PluginRouter, setting_to_toml};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
};

pub(super) struct Writers {
    pub(super) config: Arc<ConfigWriter>,
    _priorities: PriorityStore,
}

struct PriorityStore {
    wake: Option<Arc<SyncSender<()>>>,
    worker: Option<JoinHandle<()>>,
}

impl PriorityStore {
    fn start(
        router: &PluginRouter,
        mut persist: impl FnMut(BTreeMap<String, u8>) + Send + 'static,
    ) -> Result<Self> {
        let (wake, changes) = mpsc::sync_channel(1);
        let wake = Arc::new(wake);
        let source = router.clone();
        let worker = thread::Builder::new()
            .name("Island Priority cache".into())
            .spawn(move || {
                for () in changes {
                    persist(source.reported_priorities());
                }
            })?;
        let installed = router.on_reported_priority(&wake);
        let store = Self {
            wake: Some(wake),
            worker: Some(worker),
        };
        ensure!(installed, "Priority cache already connected");
        Ok(store)
    }
}

impl Drop for PriorityStore {
    fn drop(&mut self) {
        // The router borrows the sender weakly. Closing it drains the final pending wake.
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Connect the installed host's writers on the startup thread and drain both at shutdown.
pub(super) fn connect(mut router: PluginRouter) -> Result<(PluginRouter, Writers)> {
    let config = PathBuf::from(std::env::var_os("APPDATA").context("APPDATA missing")?)
        .join("Island/config.toml");
    let priorities = runtime_state::priorities_path()?;
    let unreadable = match runtime_state::load_priorities(&priorities) {
        Ok(reported) => {
            router.restore_priorities(reported);
            false
        }
        Err(error) => {
            tracing::warn!(%error, "reading last reported Priorities");
            error.is::<std::io::Error>()
        }
    };
    let cleanup = priorities.with_file_name("credential-cleanup.toml");
    let priorities = PriorityStore::start(&router, move |snapshot| {
        // If a lock prevented startup from reading the baseline, the snapshot lacks offline
        // plugins. Merge it with the readable cache so their last observations survive.
        let saved = if unreadable {
            runtime_state::save_priorities(
                &priorities,
                snapshot.iter().map(|(id, &p)| (id.as_str(), p)),
            )
            .map(drop)
        } else {
            runtime_state::save_snapshot(&priorities, snapshot)
        };
        if let Err(error) = saved {
            tracing::warn!(%error, "writing last reported Priorities");
        }
    })?;
    let config = install_writer(&mut router, config, cleanup)?;
    Ok((
        router,
        Writers {
            config,
            _priorities: priorities,
        },
    ))
}

fn install_writer(
    router: &mut PluginRouter,
    config: PathBuf,
    cleanup: PathBuf,
) -> Result<Arc<ConfigWriter>> {
    let catalog = router.clone();
    let live = router.clone();
    let diagnostics = router.clone();
    let config_path = config.clone();
    let diagnostic = move |error: &anyhow::Error| ConfigDiagnostic {
        path: config_path.clone(),
        line: error.downcast_ref::<SyntaxError>().map(|e| e.line),
        reason: format!("{error:#}"),
    };
    let syntax_diagnostic = diagnostic.clone();
    let report_syntax = move |error: &anyhow::Error| {
        if error.is::<SyntaxError>() {
            diagnostics.report_config_error(syntax_diagnostic(error));
        }
    };
    let async_error = report_syntax.clone();
    let errors = router.clone();
    let writer = Arc::new(ConfigWriter::start_with_router(
        router.clone(),
        config,
        Some(cleanup),
        move |plugin, overrides, touched| {
            let spec = catalog
                .plugin_spec(plugin)
                .context("plugin is no longer installed")?;
            Ok(spec.validate_setting_edits(overrides, touched)?)
        },
        move |plugin, snapshot| {
            if let Err(error) =
                live.update_live_settings(plugin, &snapshot.overrides, &snapshot.touched)
            {
                tracing::warn!(plugin, %error, "skipped Settings for a replaced plugin generation");
            }
        },
        move |error| {
            tracing::error!(%error, "saving preference overrides");
            async_error(&error);
            errors.report_writer_error(Some(format!("{error:#}")));
        },
    )?);
    let source = Arc::downgrade(&writer);
    let scanned = source.clone();
    router.set_policy_source(
        move |retry| {
            source
                .upgrade()
                .context("preference writer has stopped")
                .and_then(|writer| writer.policy_source(retry))
                .map_err(|error| diagnostic(&error))
        },
        move || {
            if let Some(writer) = scanned.upgrade() {
                writer.scanned();
            }
        },
    );
    // Revoking the installation also revokes writeback from an abandoned generation.
    let drafts = Arc::downgrade(&writer);
    let syntax = report_syntax.clone();
    router.set_draft_writer(move |draft| {
        drafts
            .upgrade()
            .ok_or("preference writer has stopped")?
            .commit(draft)
            .inspect_err(&syntax)
            .map_err(|e| format!("{e:#}"))
    });
    let target = Arc::downgrade(&writer);
    router.set_config_writer(move |spec, key, value| {
        let setting = spec
            .schema
            .get(key)
            .ok_or_else(|| format!("undeclared Settings key {key:?}"))?;
        let default = setting_to_toml(&setting.default).map_err(|e| e.to_string())?;
        target
            .upgrade()
            .ok_or("preference writer has stopped")?
            .set_setting(&spec.id, key, &default, value.as_ref())
            .inspect_err(&report_syntax)
            .map_err(|e| format!("{e:#}"))
    });
    Ok(writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::tests::{isolated_installation, start_runtime};
    use island_core::{
        activity::HostCommand,
        prefs::{ActionId, PrefsNode, PrefsUpdate, SettingValue},
        stage::Input,
    };
    use island_script::{Credentials, PluginEvent, PrefsSession, Supervisor};
    use std::{
        fs,
        os::windows::fs::OpenOptionsExt,
        time::{Duration, Instant},
    };

    fn entry(id: &str, settings: &str) -> String {
        format!(
            "--[[\n==IslandPlugin==\n@id {id}\n@name {id}\n@version 1\n@api 1\n==/IslandPlugin==\n{settings}]]\n"
        )
    }

    fn marker(plugin: &str, id: &str) -> String {
        entry(plugin, "") + &format!("island.activity {{id='{id}'}}")
    }

    fn amount(n: u8) -> String {
        format!("==Settings==\namount={{type='number',default={n},label='数量'}}\n==/Settings==\n")
    }

    fn wait_input(rx: &mpsc::Receiver<Input>, mut done: impl FnMut(Input) -> bool) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = end
                .checked_duration_since(Instant::now())
                .context("等待插件输入超时")?;
            if done(rx.recv_timeout(remaining)?) {
                return Ok(());
            }
        }
    }

    fn wait_activity(rx: &mpsc::Receiver<Input>, id: &str) -> Result<()> {
        wait_input(rx, |input| {
            matches!(input, Input::Command(HostCommand::Upsert(a)) if a.id.id.as_ref() == id)
        })
        .with_context(|| format!("等待 Activity {id}"))
    }

    fn start(first: &str) -> Result<(PluginRouter, Writers, Supervisor, mpsc::Receiver<Input>)> {
        let (tx, rx) = mpsc::channel();
        let runtime = start_runtime(move |input| tx.send(input).is_ok())?;
        wait_activity(&rx, first)?;
        Ok((runtime.routes, runtime.writers, runtime.supervisor, rx))
    }

    #[test]
    fn priority_worker_coalesces_concurrent_reports_and_drains_the_successor_snapshot() -> Result<()>
    {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let plugins = dir.join("plugins");
        let mut expected = BTreeMap::from([("offline".to_owned(), 50)]);
        for n in 0..5 {
            let id = format!("plugin-{n}");
            let priority = 60 + n;
            let body = format!(
                r#"
                island.on("sample", function()
                    for p = 1, 20 do island.activity {{id="sample", priority=p}} end
                    island.activity {{id="done", priority={priority}}}
                end)
                island.activity {{id="ready", priority=1}}
            "#
            );
            fs::write(plugins.join(format!("{id}.lua")), entry(&id, "") + &body)?;
            expected.insert(id, priority);
        }
        let router = PluginRouter::default();
        router.restore_priorities(BTreeMap::from([("offline".into(), 50)]));
        let path = runtime_state::priorities_path()?;
        let target = path.clone();
        let (enter, entered) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let (write, written) = mpsc::channel();
        let mut first = Some((enter, release));
        let store = PriorityStore::start(&router, move |snapshot| {
            if let Some((enter, release)) = first.take() {
                enter.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            runtime_state::save_snapshot(&target, snapshot).unwrap();
            write.send(()).unwrap();
        })?;
        let (tx, rx) = mpsc::channel();
        let supervisor = Supervisor::development(router.clone(), plugins.clone(), move |event| {
            tx.send(event).is_ok()
        })?;
        let wait_all = |marker: &str| {
            let mut seen = std::collections::BTreeSet::new();
            wait_input(&rx, |input| {
                if let Input::Command(HostCommand::Upsert(a)) = input
                    && a.id.id.as_ref() == marker
                {
                    seen.insert(a.id.plugin);
                }
                seen.len() == 5
            })
            .with_context(|| format!("等待全部插件的 Activity {marker}，已收到 {seen:?}"))
        };
        entered.recv_timeout(Duration::from_secs(5))?;
        wait_all("ready")?;
        for n in 0..5 {
            assert!(router.send(
                &format!("plugin-{n}"),
                PluginEvent::Custom {
                    name: "sample".into(),
                    payload: None
                }
            ));
        }
        wait_all("done")?;
        let old = router.generation("plugin-0").unwrap();
        fs::write(
            plugins.join("plugin-0.lua"),
            entry("plugin-0", "") + "island.activity {id='replacement', priority=97}",
        )?;
        wait_activity(&rx, "replacement")?;
        assert!(!old.is_active());
        expected.insert("plugin-0".into(), 97);
        assert_eq!(router.reported_priorities(), expected);
        assert!(!path.exists());
        supervisor.shutdown()?;
        resume.send(())?;
        drop(store);
        assert_eq!(written.try_iter().count(), 2);
        assert_eq!(runtime_state::load_priorities(&path)?, expected);
        Ok(())
    }

    #[test]
    fn removing_a_header_key_during_debounce_keeps_other_plugins_edits() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let config = dir.join("config.toml");
        fs::write(
            &config,
            concat!(
                "[plugins.first]\nenabled=false\n[plugins.first.settings]\namount = 9 # user\n",
                "[plugins.second]\nenabled=false\n",
                "[plugins.third]\nenabled=false\n[plugins.third.settings]\nunrelated = true # manual\n",
            ),
        )?;
        for id in ["first", "second", "third"] {
            fs::write(dir.join(format!("plugins/{id}.lua")), entry(id, &amount(5)))?;
        }
        let witness = dir.join("plugins/witness.lua");
        fs::write(&witness, marker("witness", "ready"))?;
        let (router, writers, supervisor, rx) = start("ready")?;

        // Pin the old file until the real watcher has scanned the changed Header, even on
        // a slow machine where that scan could outlast the disk debounce.
        let pinned = fs::File::options().read(true).share_mode(1).open(&config)?;
        for id in ["first", "second", "third"] {
            writers
                .config
                .set_setting(id, "amount", &5.into(), Some(&12.into()))?;
        }
        fs::write(dir.join("plugins/first.lua"), entry("first", ""))?;
        fs::write(dir.join("plugins/third.lua"), entry("third", &amount(12)))?;
        fs::write(witness, marker("witness", "rescanned"))?;
        wait_activity(&rx, "rescanned")?;
        let first = router.plugin_spec("first").unwrap();
        assert!(first.schema.is_empty() && first.settings.is_empty());
        assert_eq!(
            router.plugin_spec("third").unwrap().settings,
            toml::toml! { amount = 12 }
        );
        drop(pinned);
        writers.config.flush()?;
        let source = fs::read_to_string(&config)?;
        assert!(source.contains("amount = 9 # user"));
        assert!(source.contains("unrelated = true # manual"));
        let saved: toml::Table = source.parse()?;
        assert_eq!(saved["plugins"]["first"]["settings"]["amount"], 9.into());
        assert!(
            saved["plugins"]["third"]["settings"]
                .get("amount")
                .is_none()
        );
        assert_eq!(
            saved["plugins"]["second"]["settings"]["amount"].as_integer(),
            Some(12)
        );
        assert!(router.diagnostics().config_error.is_none());
        writers.config.scanned();
        writers.config.overrides()?;
        assert!(router.diagnostics().writer_error.is_some());
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn accepted_policy_reaches_stage_before_disk_flush() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let path = dir.join("config.toml");
        let source = "# user notes\n[plugins.first]\npriority = 8\n";
        fs::write(&path, source)?;
        fs::write(dir.join("plugins/first.lua"), marker("first", "first"))?;
        let (router, writers, supervisor, rx) = start("first")?;
        // 固定文件使 400 ms 到期也不能替换，证明重扫消费的是内存策略。
        let pinned = fs::File::options().read(true).share_mode(1).open(&path)?;
        use crate::config_writer::ConfigEdit;
        writers.config.submit(vec![
            ConfigEdit::new(&["plugins", "first", "enabled"], None, Some(&false.into())),
            ConfigEdit::new(&["plugins", "first", "priority"], None, Some(&42.into())),
            ConfigEdit::new(&["idle_visible"], None, Some(&false.into())),
        ])?;
        supervisor.refresh_preferences();
        wait_input(&rx, |input| matches!(input, Input::IdleVisible(false)))?;
        assert_eq!(fs::read_to_string(&path)?, source);
        assert!(router.generation("first").is_none());
        assert!(!supervisor.diagnostics().globals.idle_visible);
        assert_eq!(
            router.plugin_spec("first").unwrap().policy.priority,
            Some(42)
        );
        assert_eq!(
            writers.config.overrides()?["plugins"]["first"]["priority"].as_integer(),
            Some(42)
        );
        drop(pinned);
        writers.config.flush()?;
        let saved = fs::read_to_string(&path)?;
        // 新增全局键须位于首个节之前，原注释仍紧贴它说明的插件节。
        assert!(saved.contains("# user notes\n[plugins.first]\npriority = 42"));
        assert_eq!(saved.parse::<toml::Table>()?, writers.config.overrides()?);
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn failed_replacement_does_not_retrigger_a_scan_inside_the_development_dir() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let path = dir.join("config.toml");
        let source = "# 手写配置\n";
        fs::write(&path, source)?;
        let (tx, scans) = mpsc::channel();
        let mut router = PluginRouter::default();
        router.set_policy_source(|_| Ok(None), move || tx.send(()).unwrap());
        let supervisor = Supervisor::development(router, dir.clone(), |_| true)?;
        scans.recv_timeout(Duration::from_secs(5))?;
        // 此处开发目录与配置目录重叠。写盘失败时只有临时文件变化。
        let replace = || {
            crate::config_writer::update_file(&path, |_| {
                Ok(Some(format!("{source}idle_visible = false\n")))
            })
        };
        let pinned = fs::File::options().read(true).share_mode(1).open(&path)?;
        assert!(replace().is_err());
        assert_eq!(
            scans.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(pinned);
        assert!(replace()?);
        scans.recv_timeout(Duration::from_secs(5))?;
        assert!(!supervisor.diagnostics().globals.idle_visible);
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn channel_conflict_does_not_restart_an_independently_disabled_plugin() -> Result<()> {
        use crate::config_writer::ConfigEdit;
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let path = dir.join("config.toml");
        fs::write(&path, "# initial\n")?;
        for id in ["a", "b"] {
            fs::write(dir.join(format!("plugins/{id}.lua")), marker(id, id))?;
        }
        let (router, writers, supervisor, rx) = start("b")?;
        let disabled = || {
            wait_input(&rx, |input| {
                if let Input::Configure(id, policy) = input
                    && id.as_ref() == "a"
                {
                    assert!(!policy.enabled, "重扫重新启用了 a");
                    assert!(router.generation("a").is_none());
                    return true;
                }
                false
            })
            .context("等待插件 a 的停用策略")
        };
        // 允许外部原地编辑，禁止写入器替换文件，让两笔独立提交都留在内存中。
        let pinned = fs::File::options().read(true).share_mode(3).open(&path)?;
        let off = |keys: &[&str]| ConfigEdit::new(keys, None, Some(&false.into()));
        writers
            .config
            .submit(vec![off(&["plugins", "a", "enabled"])])?;
        supervisor.refresh_preferences();
        disabled()?;
        writers.config.submit(vec![
            off(&["idle_visible"]),
            off(&["plugins", "b", "channels", "alert", "enabled"]),
        ])?;
        let conflict = "plugins.b.channels=0 # 外部修改\n";
        fs::write(&path, conflict)?;
        disabled()?;
        let diag = router.diagnostics();
        assert!(diag.globals.idle_visible, "冲突事务不能只生效一半");
        assert!(diag.rejected.iter().any(|e| e.path == path));
        assert!(diag.writer_error.is_some_and(|e| e.contains("channels")));
        assert_eq!(fs::read_to_string(&path)?, conflict);
        let pending = writers.config.overrides()?;
        assert_eq!(pending["plugins"]["a"]["enabled"], false.into());
        assert!(!pending.contains_key("idle_visible"));
        assert!(writers.config.flush().unwrap_err().is::<std::io::Error>());
        fs::write(&path, "# repaired\n")?;
        drop(pinned);
        // 修复文件与写入器随后发布的差分各触发一次重扫，两次都不能重启 a。
        disabled()?;
        disabled()?;
        let saved: toml::Table = fs::read_to_string(&path)?.parse()?;
        assert_eq!(saved["plugins"]["a"]["enabled"], false.into());
        assert_eq!(
            saved["plugins"]["b"]["channels"]["alert"]["enabled"],
            false.into()
        );
        assert_eq!(saved["idle_visible"], false.into());
        assert!(router.diagnostics().writer_error.is_none());
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn repair_starts_a_non_listening_plugin_with_the_overdue_setting() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let path = dir.join("config.toml");
        fs::write(&path, "plugins.a.settings.amount=12\n")?;
        fs::write(
            dir.join("plugins/a.lua"),
            entry("a", &amount(5)) + "island.activity {id='a-' .. island.settings.amount}",
        )?;
        let (router, writers, supervisor, rx) = start("a-12")?;
        writers
            .config
            .set_setting("a", "amount", &5.into(), Some(&14.into()))?;
        fs::write(&path, "# editing\n[unfinished")?;
        thread::sleep(Duration::from_millis(400));
        let error = writers.config.policy_source(None).unwrap_err();
        assert_eq!(error.downcast_ref::<SyntaxError>().unwrap().line, 2);
        assert!(writers.config.overrides().is_err());
        let diag = router.diagnostics();
        assert_eq!(diag.config_error.unwrap().line, Some(2));
        assert!(diag.writer_error.is_some());
        fs::write(&path, "plugins.a.settings.amount=15 # repaired\n")?;
        // 必须检查第一代的实际输入，不能等到最终正确的 Activity 掩盖中间一次错误执行。
        wait_input(&rx, |input| {
            let Input::Command(HostCommand::Upsert(activity)) = input else {
                return false;
            };
            assert_eq!(activity.id.id.as_ref(), "a-14");
            true
        })
        .context("等待修复后的首个 Activity")?;
        supervisor.shutdown()?;
        Ok(())
    }

    struct TestCredentials {
        store: Credentials,
        _lock: fs::File,
    }

    impl Drop for TestCredentials {
        fn drop(&mut self) {
            for slot in self.store.list().unwrap() {
                self.store.delete(&slot).unwrap();
            }
        }
    }

    fn account_store(source: PathBuf) -> Result<(String, TestCredentials)> {
        // 隔离 APPDATA 的子进程仍共享用户的 CredMan，并行写不同槽也可能读空。
        // 持锁到清理结束；用例内的插件线程和配置写入线程仍并发执行。
        let lock = fs::File::options()
            .read(true)
            .append(true)
            .create(true)
            .open(std::env::current_exe()?.with_extension("credman.lock"))?;
        lock.lock()?;
        let plugin = format!(
            "test-account-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let store = Credentials::with_prefix(&Credentials::file_origin(&source)?, &plugin)?;
        ensure!(store.list()?.is_empty(), "fixture credential collision");
        Ok((plugin, TestCredentials { store, _lock: lock }))
    }

    #[test]
    fn a_managed_secret_cannot_overwrite_a_draft_that_reassigned_its_slot() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let (plugin, cleanup) = account_store(dir.join("plugins/secret.lua"))?;
        let store = &cleanup.store;
        fs::write(dir.join("plugins/secret.lua"), r#"--[[
==IslandPlugin==
@id fixture-id
@name 凭据
@version 1
@api 1
==/IslandPlugin==
==Settings==
token = {type="secret_ref", label="密钥", default=""}
other = {type="secret_ref", label="另一密钥", default="spare"}
==/Settings==
]]
local p = island.prefs
island.on("settings", function() end)
island.preferences { mount=function(ctx)
  return { view=function()
    island.activity {id="mounted"}
    return p.page {tabs={{id="tab",title="test",children={p.action{label="save",on_click="save"}}}}}
  end, actions={save=function()
    ctx.config.commit {settings={token="spare", other="token"}, secrets={token="private-a", spare="private-b"}}
    island.activity {id="saved"}
  end}}
end }
island.activity {id="ready"}
"#.replace("fixture-id", &plugin))?;
        let (routes, writers, supervisor, rx) = start("ready")?;
        let session = routes
            .open_preferences(&plugin)?
            .context("fixture offline")?;
        wait_activity(&rx, "mounted")?;
        let edit = |slot: &str, value| {
            writers.config.secret(
                plugin.as_str().into(),
                "token".into(),
                island_core::prefs::window::SecretSlot {
                    origin: routes.plugin_spec(&plugin).unwrap().origin.clone(),
                    name: slot.into(),
                },
                value,
            )
        };
        edit("token", Some("private-old".into()))?;
        assert!(session.action(ActionId::Named("save".into()), None));
        // 清除先到可以成功，后到必须拒绝；无论先后都不能抹掉草稿刚交给 other 的槽。
        if let Err(e) = edit("token", None) {
            assert!(e.to_string().contains("凭据引用已变更"));
        }
        wait_activity(&rx, "saved")?;
        assert!(edit("token", Some("private-stale".into())).is_err());
        assert_eq!(
            store.get("token")?.as_deref(),
            Some(b"private-a".as_slice())
        );
        assert_eq!(
            store.get("spare")?.as_deref(),
            Some(b"private-b".as_slice())
        );
        edit("spare", None)?;
        assert!(!store.has("spare")? && store.has("token")?);
        assert!(!fs::read_to_string(dir.join("config.toml"))?.contains("private-"));
        drop(session);
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn cleanup_cannot_delete_a_matching_revision_from_another_source() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let source = dir.join("plugins/new.lua");
        let (plugin, cleanup) = account_store(source.clone())?;
        fs::write(source, marker(&plugin, "ready"))?;
        cleanup.store.set("shared", b"fixture")?;
        let revision = cleanup.store.revision("shared")?.unwrap();
        // 令同名槽的版本完全相同，确保仅靠来源就能阻断旧记录的清理请求。
        let original = Credentials::file_origin(&dir.join("plugins/old.lua"))?;
        let backlog = runtime_state::priorities_path()?.with_file_name("credential-cleanup.toml");
        fs::create_dir_all(backlog.parent().unwrap())?;
        fs::write(
            &backlog,
            format!("[plugins.'{plugin}:{original}']\nshared={revision}\n"),
        )?;
        let (routes, writers, supervisor, _rx) = start("ready")?;
        writers.config.scanned();
        writers.config.overrides()?;
        assert!(
            routes
                .diagnostics()
                .writer_error
                .is_some_and(|e| e.contains("来源已变更"))
        );
        supervisor.shutdown()?;
        drop(writers);
        assert!(fs::read_to_string(backlog)?.contains(original.as_ref()));
        assert!(cleanup.store.has("shared")?);
        Ok(())
    }

    #[test]
    fn pending_cleanup_survives_exit_and_rechecks_disk_and_live_refs_after_repair() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let source = dir.join("plugins/cleanup.lua");
        let origin = Credentials::file_origin(&source)?;
        let (plugin, cleanup) = account_store(source)?;
        let store = &cleanup.store;
        for slot in [
            "token",
            "saved",
            "pending",
            "orphan",
            "earlier",
            "protected",
        ] {
            store.set(slot, b"private-fixture")?;
        }
        // 启动期间独占旧记录，退出时解锁。新旧两批待删槽都必须保留到下次启动。
        let backlog = runtime_state::priorities_path()?.with_file_name("credential-cleanup.toml");
        fs::create_dir_all(backlog.parent().unwrap())?;
        let earlier = store.revision("earlier")?.unwrap();
        fs::write(
            &backlog,
            format!("[plugins.'{plugin}:{origin}']\nearlier={earlier}\n"),
        )?;
        let lock = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&backlog)?;
        fs::write(dir.join("plugins/cleanup.lua"), r#"--[[
==IslandPlugin==
@id fixture-id
@name cleanup
@version 1
@api 1
==/IslandPlugin==
==Settings==
token = {type="secret_ref", label="密钥", default=""}
other = {type="secret_ref", label="另一个引用", default="elsewhere"}
name = {type="text", label="名称", default=""}
==/Settings==
]]
local p = island.prefs
island.on("settings", function() end)
island.preferences { mount=function(ctx)
  return { view=function()
    island.activity {id="mounted"}
    return p.page {tabs={{id="tab",title="test",children={p.action{label="remove",on_click="remove"}}}}}
  end, actions={remove=function()
    local ok, e = pcall(ctx.config.commit, {settings={name=""}, remove={
      title="private-title", slots={"token","saved","pending","orphan","protected"}}})
    if not ok then assert(tostring(e):find("凭据仍在使用")) end
    island.activity {id=ok and "removed" or "blocked"}
  end}}
end }
island.activity {id="ready"}
"#.replace("fixture-id", &plugin))?;
        let path = dir.join("config.toml");
        let section = format!("[plugins.{plugin}.settings]\n");
        fs::write(&path, format!("{section}name='original'\n"))?;
        let (routes, writers, supervisor, rx) = start("ready")?;
        let session = routes
            .open_preferences(&plugin)?
            .context("fixture offline")?;
        wait_activity(&rx, "mounted")?;
        assert!(session.action(ActionId::Named("remove".into()), None));
        wait_activity(&rx, "blocked")?;
        assert!(routes.diagnostics().undo.is_none());
        // 未声明的嵌套引用也要阻止删除，不能因插件看不到它就清理对应凭据。
        fs::write(
            &path,
            format!("{section}name='original'\ntoken='spare'\narchive.slot='protected'\n"),
        )?;
        assert!(session.action(ActionId::Named("remove".into()), None));
        wait_activity(&rx, "blocked")?;
        fs::write(&path, format!("{section}name='original'\ntoken='spare'\n"))?;
        assert!(session.action(ActionId::Named("remove".into()), None));
        wait_activity(&rx, "removed")?;
        let undo = routes.diagnostics().undo.unwrap();
        let expiry = undo.expires;
        drop(session);
        // 同一 @id 在撤销期换了入口，仍能看到共享的非敏感设置，但不能撤销旧来源的删除。
        let original = dir.join("plugins/cleanup.lua");
        let replacement = dir.join("plugins/replacement.lua");
        fs::rename(&original, &replacement)?;
        supervisor.refresh_preferences();
        wait_activity(&rx, "ready")?;
        assert_ne!(routes.plugin_spec(&plugin).unwrap().origin, origin);
        assert!(
            writers
                .config
                .undo(undo.id)
                .unwrap_err()
                .to_string()
                .contains("来源已变更")
        );
        supervisor.shutdown()?;
        drop(lock);
        drop(writers);
        fs::rename(&replacement, &original)?;
        let queued = fs::read_to_string(&backlog)?;
        assert!(
            !queued.contains("private-") && queued.contains("earlier") && queued.contains("orphan")
        );
        assert!(store.has("orphan")? && store.has("earlier")?);

        let (routes, writers, supervisor, _rx) = start("ready")?;
        // 修复文件本身就会触发重扫。先受理待写引用，允许原地修复但禁止写入器替换磁盘版本。
        let pinned = fs::File::options().read(true).share_mode(3).open(&path)?;
        writers.config.set_setting(
            &plugin,
            "other",
            &"elsewhere".into(),
            Some(&"pending".into()),
        )?;
        fs::write(&path, "[plugins.broken\n")?;
        thread::sleep(expiry.saturating_duration_since(Instant::now()));
        let limit = Instant::now() + Duration::from_secs(5);
        // 待写事务也会因语法错误失败，不能把它误当作到期清理的失败。
        while routes
            .diagnostics()
            .writer_error
            .is_none_or(|e| !e.starts_with("删除到期凭据失败"))
        {
            ensure!(Instant::now() < limit, "missing cleanup error");
            thread::yield_now();
        }
        assert!(store.has("orphan")?);
        // 凭据删完后若记录文件仍被占用，下一次重扫只需补删记录并撤下错误横幅。
        assert!(writers.config.overrides().is_err());
        let record = fs::File::options()
            .read(true)
            .share_mode(1)
            .open(&backlog)?;
        let repaired = format!("{section}token=''\nother='saved'\narchive.slot='protected'\n");
        fs::write(&path, &repaired)?;
        supervisor.refresh_preferences();
        let limit = Instant::now() + Duration::from_secs(5);
        while store.has("orphan")? {
            ensure!(Instant::now() < limit, "cleanup not retried");
            thread::yield_now();
        }
        // 下一条命令返回后再看文件，避免在 Windows 删除挂起期间探测路径收到拒绝访问。
        let live = writers.config.settings_overrides(&plugin)?;
        assert_eq!(live["other"], "pending".into());
        assert_eq!(fs::read_to_string(&path)?, repaired);
        assert!(backlog.try_exists()? && routes.diagnostics().writer_error.is_some());
        drop(record);
        drop(pinned);
        writers.config.scanned();
        writers.config.overrides()?;
        assert!(!backlog.try_exists()?);
        assert!(routes.diagnostics().writer_error.is_none());
        assert_eq!(store.list()?, ["pending", "protected", "saved", "token"]);
        supervisor.shutdown()?;
        Ok(())
    }

    const ACCOUNTS: &str =
        "==Settings==\naccounts={type='custom',label='账号',default=[]}\n==/Settings==\n";

    fn next_update(session: &PrefsSession) -> Result<PrefsUpdate> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(update) = session.try_take() {
                return Ok(update);
            }
            ensure!(Instant::now() < end, "no draft response");
            thread::yield_now();
        }
    }

    #[test]
    fn draft_opened_from_a_failed_collection_refresh_keeps_the_visible_baseline() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        fs::write(
            dir.join("plugins/accounts.lua"),
            entry("accounts", ACCOUNTS)
                + r#"
local f = require "island.forms"
island.on("settings", function() end)
island.preferences {mount=f.page {tabs={{id="list", title="账号", children={
  f.entities {key="accounts", title="账号", item=function(a) return {title=a.name} end,
    editor=f.form {title="编辑", fields={f.text("name","名称")}}},
}}}}}
island.activity {id="ready"}
"#,
        )?;
        let file = dir.join("config.toml");
        let original = "plugins.accounts.settings.accounts=[{id='A',name='原值'}]\n";
        fs::write(&file, original)?;
        let (routes, _writers, supervisor, _rx) = start("ready")?;
        let session = routes.open_preferences("accounts")?.context("offline")?;
        let update = || next_update(&session);
        let PrefsUpdate::Page(page) = update()? else {
            anyhow::bail!("missing account page")
        };
        let PrefsNode::Section { children, .. } = page.tabs[0].children[0].content() else {
            anyhow::bail!("missing account section")
        };
        let PrefsNode::Collection { items, .. } = children[0].content() else {
            anyhow::bail!("missing accounts")
        };
        let edit = items[0].on_edit.clone().context("missing edit")?;
        let duplicate = original.replace(']', ",{id='A',name='外部'}]");
        fs::write(&file, &duplicate)?;
        assert!(matches!(update()?, PrefsUpdate::Failed(e) if e.contains("invalid entity id")));
        // 旧动作捕获的是只有 A 的数组；子视图本身不再构建列表，所以仍能打开。
        assert!(session.action(edit, None));
        assert!(matches!(update()?, PrefsUpdate::Page(p) if p.subview.is_some()));
        assert!(session.action(
            ActionId::Named("draft:1:text:name".into()),
            Some(SettingValue::String("编辑值".into()))
        ));
        assert!(matches!(update()?, PrefsUpdate::Page(_)));
        assert!(session.action(ActionId::Named("draft:1:save".into()), None));
        assert!(matches!(update()?, PrefsUpdate::Failed(e) if e.contains("设置已更新")));
        assert_eq!(fs::read_to_string(&file)?, duplicate);
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn draft_clear_requires_the_last_case_insensitive_slot_reference_to_be_removed() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let source = dir.join("plugins/shared.lua");
        let (plugin, cleanup) = account_store(source.clone())?;
        cleanup.store.set("Shared", b"fixture")?;
        fs::write(
            source,
            entry(&plugin, ACCOUNTS)
                + r#"
local p = island.prefs
island.on("settings", function() end)
island.preferences {mount=function(ctx)
  local function clear(both)
    local accounts = ctx.config.get("accounts")
    local slot = accounts[1].token
    accounts[1].token = nil
    if both then accounts[2].token = nil end
    ctx.config.commit {settings={accounts=accounts}, secrets={[slot]=false}}
    ctx.session:set {}
  end
  return {view=function() return p.page {tabs={{id="list", title="账号", children={
    p.action {label="清除一个", on_click="one"}, p.action {label="清除全部", on_click="both"}
  }}}} end, actions={one=function() clear(false) end, both=function() clear(true) end}}
end}
island.activity {id="ready"}
"#,
        )?;
        let file = dir.join("config.toml");
        let shared = format!(
            "plugins.{plugin}.settings.accounts=[{{id='A',token='Shared'}},{{id='B',token='shared'}}]\n"
        );
        fs::write(&file, &shared)?;
        let (routes, _writers, supervisor, _rx) = start("ready")?;
        let session = routes.open_preferences(&plugin)?.context("offline")?;
        let update = || next_update(&session);
        assert!(matches!(update()?, PrefsUpdate::Page(_)));
        assert!(session.action(ActionId::Named("one".into()), None));
        assert!(matches!(update()?, PrefsUpdate::Failed(e) if e.contains("凭据仍在使用")));
        assert_eq!(fs::read_to_string(&file)?, shared);
        assert_eq!(
            cleanup.store.get("Shared")?.as_deref(),
            Some(b"fixture".as_slice())
        );
        assert!(session.action(ActionId::Named("both".into()), None));
        assert!(matches!(update()?, PrefsUpdate::Page(_)));
        assert!(!fs::read_to_string(&file)?.contains("token"));
        assert!(!cleanup.store.has("Shared")?);
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn account_draft_rolls_back_on_locked_config_and_expires_after_session_close() -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        const SLOT: &str = "account.1";
        const TOKEN: &str = "fixture-only-credential";
        let (plugin, cleanup) = account_store(dir.join("plugins/account.lua"))?;
        let store = &cleanup.store;
        // 固定两个凭据槽，分别模拟编辑、删除与撤销期内新建；仅保留事务测试所需的动作。
        let script = r#"--[[
==IslandPlugin==
@id fixture-id
@name Draft
@version 1
@api 1
==/IslandPlugin==
==Settings==
account = {type="custom", default={}, label="账号"}
enabled = {type="toggle", default=false, label="启用"}
==/Settings==
]]
local p = island.prefs
island.preferences {mount=function(ctx)
  local key, slot
  local function cancel() key=nil; ctx.session:set{editing=false} end
  return {
    actions={
      edit=function()
        slot=ctx.settings.account.slot or (ctx.secrets.has("account.1") and "account.2" or "account.1")
        ctx.session:set{editing=true, name=""}
      end,
      cancel=cancel,
      name=function(v) ctx.session:set{name=v} end,
      secret=function(v) key=v; ctx.session:set{} end,
      save=function()
        ctx.config.commit{settings={account={name=ctx.session.state.name, slot=slot}, enabled=true},
                          secrets={[slot]=key}}
        cancel()
      end,
    },
    view=function(s)
      local a=ctx.settings.account
      local item=a.name and p.entity_item{id=a.slot, title=a.name, on_edit="edit", on_delete=function()
        ctx.config.commit{settings={account={},enabled=false}, remove={title=a.name,slots={a.slot}}}
        ctx.session:set{}
      end}
      return p.page{tabs={{id="draft",title="事务",children={p.collection{items={item}},
        p.action{label="编辑",on_click="edit"}}}},
        subview=s.editing and p.subview{title="草稿", on_close="cancel", children={
          p.text{label="名称",value=s.name,on_change="name"},
          p.secret{label="凭据",has_value=key~=nil,on_change="secret",on_clear="cancel"},
        },footer_actions={p.action{label="保存",on_click="save"}}} or nil}
    end,
  }
end}
island.on("settings", function(s) island.activity {id = s.enabled and "active" or "removed"} end)
island.on("sync", function() island.activity {id="synced"} end)
island.activity {id = "ready"}
"#.replace("fixture-id", &plugin);
        let file = dir.join("config.toml");
        let original = "# 手写配置\n";
        fs::write(dir.join("plugins/account.lua"), script)?;
        fs::write(&file, original)?;
        let (routes, writers, supervisor, rx) = start("ready")?;
        let session = routes
            .open_preferences(&plugin)?
            .context("fixture not running")?;
        let update = || -> Result<_> {
            let update = next_update(&session)?;
            ensure!(!format!("{update:?}").contains(TOKEN), "secret in snapshot");
            Ok(update)
        };
        let action = |name: &str, text: Option<&str>| {
            assert!(session.action(
                ActionId::Named(name.into()),
                text.map(|s| SettingValue::String(s.into()))
            ));
        };
        let synced_page = || -> Result<_> {
            // settings 回调先发布 Activity、再重建页面；下一条事件才能确认最新内联动作已生效。
            assert!(routes.send(
                &plugin,
                PluginEvent::Custom {
                    name: "sync".into(),
                    payload: None
                }
            ));
            wait_activity(&rx, "synced")?;
            let PrefsUpdate::Page(page) = update()? else {
                anyhow::bail!("missing account page")
            };
            Ok(page)
        };
        let delete_id = || -> Result<_> {
            let page = synced_page()?;
            let PrefsNode::Collection { items, .. } = &page.tabs[0].children[0] else {
                anyhow::bail!("missing accounts")
            };
            let id = items[0].on_delete.clone().context("missing delete")?;
            assert!(matches!(id, ActionId::Inline(_)));
            Ok(id)
        };
        let delete = || -> Result<()> {
            assert!(session.action(delete_id()?, None));
            wait_activity(&rx, "removed")
        };
        let draft = || -> Result<()> {
            action("edit", None);
            assert!(matches!(update()?, PrefsUpdate::Page(p) if p.subview.is_some()));
            action("name", Some("工作"));
            let PrefsUpdate::Page(p) = update()? else {
                anyhow::bail!("missing account form")
            };
            let PrefsNode::SecretInput { on_change, .. } = &p.subview.as_ref().unwrap().children[1]
            else {
                anyhow::bail!("missing credential input")
            };
            assert!(session.action(on_change.clone(), Some(SettingValue::String(TOKEN.into()))));
            let PrefsUpdate::Page(p) = update()? else {
                anyhow::bail!("missing draft")
            };
            assert!(matches!(
                p.subview.as_ref().unwrap().children[1],
                PrefsNode::SecretInput {
                    has_value: true,
                    ..
                }
            ));
            Ok(())
        };
        let initial = update()?;
        assert!(matches!(initial, PrefsUpdate::Page(_)), "{initial:?}");
        draft()?;
        action("cancel", None);
        assert!(matches!(update()?, PrefsUpdate::Page(p) if p.subview.is_none()));
        assert!(!store.has(SLOT)?);
        assert_eq!(fs::read_to_string(&file)?, original);

        draft()?;
        store.set(SLOT, b"prior")?;
        let external = format!(
            "{original}[plugins.{plugin}.settings]\naccount = {{ name='外部', slot='{SLOT}' }}\n"
        );
        fs::write(&file, &external)?;
        wait_activity(&rx, "removed")?;
        assert!(matches!(update()?, PrefsUpdate::Page(p) if p.subview.is_some()));
        action("save", None);
        assert!(
            matches!(update()?, PrefsUpdate::Failed(message) if message.contains("设置已更新"))
        );
        assert_eq!(fs::read_to_string(&file)?, external);
        assert_eq!(store.get(SLOT)?.as_deref(), Some(b"prior".as_slice()));
        action("cancel", None);
        assert!(matches!(update()?, PrefsUpdate::Page(p) if p.subview.is_none()));
        draft()?;
        // 允许读和校验，在最后的原子替换制造真实共享冲突。
        let pinned = fs::File::options().read(true).share_mode(1).open(&file)?;
        action("save", None);
        assert!(matches!(update()?, PrefsUpdate::Failed(message) if message.contains("replacing")));
        assert_eq!(store.get(SLOT)?.as_deref(), Some(b"prior".as_slice()));
        assert_eq!(fs::read_to_string(&file)?, external);
        drop(pinned);
        action("save", None);
        wait_activity(&rx, "active")?;
        let saved = fs::read_to_string(&file)?;
        assert!(saved.contains("工作") && saved.contains(SLOT) && !saved.contains(TOKEN));
        assert_eq!(store.get(SLOT)?.as_deref(), Some(TOKEN.as_bytes()));
        // TOML 与 custom 值有效，但空实体 ID 会使换页失败，旧页面仍可操作。
        let stale = delete_id()?;
        let invalid_page = saved.replace(SLOT, "").replace("工作", "另一个账号");
        fs::write(&file, &invalid_page)?;
        wait_activity(&rx, "active")?;
        assert!(matches!(update()?, PrefsUpdate::Failed(_)));
        assert!(session.action(stale, None));
        assert!(
            matches!(update()?, PrefsUpdate::Failed(message) if message.contains("设置已更新"))
        );
        assert_eq!(fs::read_to_string(&file)?, invalid_page);
        assert!(routes.diagnostics().undo.is_none());
        fs::write(&file, &saved)?;
        wait_activity(&rx, "active")?;
        delete()?;
        let undo = routes.diagnostics().undo.context("missing undo")?;
        assert_eq!(undo.title, "工作");
        assert!(store.has(SLOT)?);
        assert!(writers.config.undo(undo.id + 1).is_err());
        writers.config.undo(undo.id)?;
        wait_activity(&rx, "active")?;
        assert!(routes.diagnostics().undo.is_none());
        assert_eq!(saved.parse::<toml::Table>()?, writers.config.overrides()?);
        delete()?;
        let last = routes.diagnostics().undo.unwrap();
        assert_ne!(last.id, undo.id);
        // 撤销期内添加未填密钥的账号，不能接管已删除账号的凭据。
        synced_page()?;
        action("edit", None);
        assert!(matches!(update()?, PrefsUpdate::Page(p) if p.subview.is_some()));
        action("name", Some("新账号"));
        assert!(matches!(update()?, PrefsUpdate::Page(_)));
        action("save", None);
        wait_activity(&rx, "active")?;
        let current = writers.config.overrides()?;
        let target = current["plugins"][&plugin]["settings"]["account"]["slot"]
            .as_str()
            .unwrap();
        assert_ne!(target, SLOT);
        assert!(!store.has(target)?);
        assert!(writers.config.undo(last.id).is_err());
        drop(session);
        assert!(store.has(SLOT)?);
        thread::sleep(last.expires.saturating_duration_since(Instant::now()));
        assert!(writers.config.undo(last.id).is_err());
        // 通过下一条命令与到期清理同步，不给计时器额外留固定的时间裕量。
        assert_eq!(writers.config.overrides()?, current);
        assert!(routes.diagnostics().undo.is_none() && !store.has(SLOT)?);
        supervisor.shutdown()?;
        Ok(())
    }

    #[test]
    fn installed_session_writes_overrides_tracks_external_edits_and_remembers_priority()
    -> Result<()> {
        let Some(dir) = isolated_installation()? else {
            return Ok(());
        };
        let file = dir.join("config.toml");
        fs::write(
            &file,
            "# hand edited\r\n[plugins.roundtrip.settings]\r\nunrelated = 'keep' # manual\r\n",
        )?;
        fs::write(
            dir.join("plugins/roundtrip.lua"),
            r#"--[[
==IslandPlugin==
@id roundtrip
@name Round trip
@version 1
@api 1
==/IslandPlugin==
==Settings==
amount = { type="number", label="数量", default=5, min=1, max=99 }
==/Settings==
]]
local function ack(id) island.activity { id=id, priority=24 } end
assert(island.settings.unrelated == nil)
island.on("settings", function(settings)
  assert(settings.unrelated == nil)
  ack("live-" .. settings.amount)
end)
island.preferences {
  mount = function(ctx)
    assert(ctx.settings.unrelated == nil and ctx.config.get("unrelated") == nil)
    assert(not pcall(ctx.config.set, "unrelated", "new"))
    assert(not pcall(ctx.config.reset, "unrelated"))
    assert(not pcall(ctx.config.commit, {settings={unrelated="new"}}))
    local p = island.prefs
    return {
      actions = {
        edit = function(v)
          local ok, amount = pcall(ctx.config.set, "amount", v)
          if ok then assert(amount == v) else ack("refused") end
        end,
        reset = function() assert(ctx.config.reset("amount") == 5) end,
      },
      view = function()
        ack("mounted")
        return p.page { tabs = {{id="main", title="偏好", children={
          p.action {label="保存", on_click="edit"}, p.action {label="复原", on_click="reset"},
        }}} }
      end,
    }
  end,
}
ack("ready")
"#,
        )?;
        let cache = runtime_state::priorities_path()?;
        runtime_state::save_priorities(&cache, [("offline", 41)])?;
        let locked = fs::File::options().read(true).share_mode(0).open(&cache)?;
        let (routes, writers) = connect(PluginRouter::default())?;
        drop(locked);
        let (tx, rx) = mpsc::channel();
        let supervisor = Supervisor::development(routes.clone(), dir.join("plugins"), move |i| {
            tx.send(i).is_ok()
        })?;
        let wait = |id: &str| wait_activity(&rx, id);
        wait("ready")?;
        let stale = routes
            .update_live_settings("roundtrip", &toml::Table::new(), &["removed".into()])
            .unwrap_err();
        assert_eq!(stale.key, "removed");
        let session = routes
            .open_preferences("roundtrip")?
            .context("fixture not running")?;
        wait("mounted")?;
        let generation = routes.generation("roundtrip").unwrap().handle;
        let edit = |value| {
            session.action(
                ActionId::Named("edit".into()),
                Some(island_core::prefs::SettingValue::Integer(value)),
            )
        };
        assert!(edit(12));
        wait("live-12")?;
        writers.config.flush()?;
        let saved = fs::read_to_string(&file)?;
        assert!(saved.starts_with("# hand edited\r\n"));
        assert!(saved.contains("unrelated = 'keep' # manual\r\n"));
        assert_eq!(
            saved.parse::<toml::Table>()?["plugins"]["roundtrip"]["settings"]["amount"]
                .as_integer(),
            Some(12)
        );

        let broken = "# repairing\r\n[plugins.roundtrip\r\n";
        writers
            .config
            .set_setting("roundtrip", "amount", &5.into(), Some(&14.into()))?;
        fs::write(&file, broken)?;
        // 让实时推送和写盘都遇到写保护，再只靠 WatchSet 恢复。
        thread::sleep(Duration::from_millis(400));
        assert!(edit(16));
        wait("refused")?;
        let error = supervisor
            .diagnostics()
            .config_error
            .context("missing write protection")?;
        assert_eq!(error.path, file);
        assert_eq!(error.line, Some(2));
        assert!(writers.config.overrides().is_err());
        assert!(routes.diagnostics().writer_error.is_some());
        assert_eq!(fs::read(&file)?, broken.as_bytes());
        fs::write(&file, saved)?;
        wait("live-14")?;
        let pending = writers.config.overrides()?;
        assert_eq!(fs::read_to_string(&file)?.parse::<toml::Table>()?, pending);
        let recovered = routes.diagnostics();
        assert!(recovered.config_error.is_none());
        assert!(recovered.writer_error.is_none());
        fs::write(
            &file,
            "# repaired\r\n[plugins.roundtrip.settings]\r\namount = 18 # note\r\nunrelated = +42 # keep\r\n",
        )?;
        wait("live-18")?;
        assert!(supervisor.diagnostics().config_error.is_none());
        assert!(session.action(ActionId::Named("reset".into()), None));
        wait("live-5")?;
        writers.config.flush()?;
        let restored = fs::read_to_string(&file)?;
        assert!(restored.contains("# repaired") && restored.contains("# note"));
        assert!(restored.contains("unrelated = +42 # keep\r\n"));
        assert_eq!(
            restored.parse::<toml::Table>()?,
            toml::toml! { [plugins.roundtrip.settings] unrelated = 42 }
        );
        assert_eq!(routes.generation("roundtrip").unwrap().handle, generation);
        drop(session);
        supervisor.shutdown()?;
        drop(writers);
        assert_eq!(
            runtime_state::load_priorities(&cache)?,
            BTreeMap::from([("offline".into(), 41), ("roundtrip".into(), 24)])
        );
        Ok(())
    }
}
