use super::*;
use crate::plugins::tests::isolated_installation;
use island_script::package;
use std::{
    path::Path,
    time::{Duration, Instant},
};
#[path = "../../feed/test_server.rs"]
mod test_server;

fn package_at(dir: &Path, id: &str, version: &str, seed: u8, body: &str) -> Result<Vec<u8>> {
    let path = dir.join(format!("{id}.lua"));
    fs::write(
        &path,
        format!(
            "--[[\n==IslandPlugin==\n@id {id}\n@name 测试\n@version {version}\n@api 1\n@author 作者\n@license MIT\n@source https://example.org/project\n@tags one two three four\n==/IslandPlugin==\n]]\n{body}"
        ),
    )?;
    Ok(package::pack(&path, &[seed; 32], |_| unreachable!())?)
}

#[test]
fn first_install_accepts_any_author_and_respects_uninstall_markers() -> Result<()> {
    let Some(app) = isolated_installation()? else {
        return Ok(());
    };
    let root = managed::root()?;
    fs::write(
        app.join("config.toml"),
        "[plugins.sample-two]\nenabled=false\npriority=42\n",
    )?;
    let (_, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let startup = || release::startup(&root, &app, &writers.config);
    fs::write(app.join("plugins/unused-0.1.0.island"), "ignored")?;
    fs::write(app.join("manifest.json"), r#"{"sha256":{}}"#)?;
    startup()?;
    assert!(managed::scan(&root)?.is_empty());
    let mut hashes = BTreeMap::new();
    for (id, seed) in [("sample-one", 4), ("sample-two", 5)] {
        let file = format!("{id}-0.1.0.island");
        let bytes = package_at(&app, id, "0.1.0", seed, "")?;
        fs::write(app.join("plugins").join(&file), &bytes)?;
        hashes.insert(format!("plugins/{file}"), package::sha256(&bytes));
    }
    fs::write(
        app.join("manifest.json"),
        serde_json::to_vec(&serde_json::json!({"sha256":hashes}))?,
    )?;
    startup()?;
    let values = writers.config.overrides()?;
    let plugin = &values["plugins"]["sample-two"];
    assert!(plugin.get("enabled").is_none());
    assert_eq!(plugin["priority"].as_integer(), Some(42));
    let records = managed::scan(&root)?;
    assert_eq!(records.len(), 2);
    assert_ne!(
        records[0].current.as_ref().unwrap().key,
        records[1].current.as_ref().unwrap().key
    );
    for record in &records {
        let bundled = Candidate::saved(record.current.as_ref().unwrap())?;
        assert_eq!(bundled.package.release.id, record.id);
    }
    assert!(managed::uninstall(&root, "sample-one")?);
    // 再次启动时既不能复装已卸载的 ID，也不能重置另一个插件的停用选择。
    writers
        .config
        .submit(vec![crate::config_writer::ConfigEdit::new(
            &["plugins", "sample-two", "enabled"],
            None,
            Some(&false.into()),
        )])?;
    startup()?;
    assert_eq!(
        writers.config.overrides()?["plugins"]["sample-two"]["enabled"].as_bool(),
        Some(false)
    );
    let records = managed::scan(&root)?;
    let removed = records.iter().find(|r| r.id == "sample-one").unwrap();
    assert!(removed.current.is_none());
    let other = Candidate::local(&package_at(&app, "sample-one", "1.0.0", 1, "")?, "本地包")?;
    assert_eq!(other.item(Some(removed)).status, Status::Install);
    Ok(())
}

#[test]
fn versions_across_sources_use_one_candidate_and_only_its_download_count() -> Result<()> {
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let make = |name: &str, v: &str, seed, downloads| -> Result<_> {
        let body = if name == "d" { "-- different" } else { "" };
        let p = package::verify_package(&package_at(&dir, "sample", v, seed, body)?)?;
        Candidate::new(
            p,
            Source {
                name: name.into(),
                url: name.into(),
                enabled: true,
            },
            Some(downloads),
        )
    };
    let a = make("a", "1.2.0", 1, 8)?;
    let mirror = make("b", "1.2.0", 1, 45)?;
    let newer = make("c", "1.10.0", 2, 12)?;
    let mut conflict = make("d", "1.10.0", 3, 200)?;
    // 两个来源可以同名，选择必须依据 URL 并绑定到对应票据。
    conflict.source.name.clone_from(&newer.source.name);
    let choose =
        |list: Vec<&Candidate>, url| select(list.into_iter(), None, url, |_| true).unwrap().1;
    let same = choose(vec![&a, &mirror], None);
    assert_eq!(
        (same.status, same.sources.len(), same.downloads),
        (Status::Install, 2, Some(8))
    );
    assert_eq!(choose(vec![&a, &newer], None).ticket, newer.ticket);
    assert_eq!(
        choose(vec![&newer, &conflict], None).status,
        Status::Conflict
    );
    let chosen = choose(vec![&newer, &conflict], Some("d"));
    assert_eq!(chosen.selected_url.as_deref(), Some("d"));
    assert_eq!(chosen.ticket, conflict.ticket);
    assert_ne!(chosen.size, newer.package.release.size);
    assert_eq!(chosen.size, conflict.package.release.size);
    assert_eq!(
        (chosen.source.as_str(), chosen.status, chosen.downloads),
        ("c", Status::Install, Some(200))
    );
    assert_ne!(a.ticket, mirror.ticket);
    let old = package_at(&dir, "sample", "1.2.0", 1, "")?;
    a.install(&managed::root()?, &old, Mode::Manual)?;
    let records = managed::scan(&managed::root()?)?;
    assert_eq!(newer.item(records.first()).status, Status::Update);
    assert!(
        newer
            .install(
                &managed::root()?,
                &old,
                Mode::Update(records[0].current.as_ref().unwrap())
            )
            .is_err()
    );
    assert_eq!(managed::scan(&managed::root()?)?, records);
    Ok(())
}

#[test]
fn missing_config_and_an_explicit_empty_list_are_distinct() -> Result<()> {
    let defaults = source::configured(None)?;
    assert_eq!(defaults[0].url, "https://island.nodelane.net/v3/index.json");
    assert!(source::configured(Some(&toml::Value::Array(Vec::new())))?.is_empty());
    let config = "plugin_sources=[{name='A', url='https://example.org'}, {name='B', url='https://EXAMPLE.org/v3/index.json'}]".parse::<toml::Table>()?;
    assert!(source::configured(config.get("plugin_sources")).is_err());
    Ok(())
}

#[test]
fn cached_and_local_candidates_share_compatibility_and_signature_checks() -> Result<()> {
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let source = source::configured(None)?.remove(0);
    let mut entries = Vec::new();
    for (api, reason) in [("2", "API 2"), ("1\n@min_host 99.0.0", "99.0.0")] {
        let path = dir.join("future.lua");
        fs::write(
            &path,
            format!(
                "--[[\n==IslandPlugin==\n@id future\n@version 2.0.0\n@name Future\n@api {api}\n==/IslandPlugin==\n]]\nerror('不可执行')"
            ),
        )?;
        let bytes = package::pack(&path, &[7; 32], |_| unreachable!())?;
        let local = Candidate::local(&bytes, "本地包")?;
        let item = local.item(None);
        assert_eq!(item.status, Status::Incompatible);
        assert!(item.error.unwrap().contains(reason));
        assert!(
            local
                .install(&managed::root()?, &bytes, Mode::Manual)
                .is_err()
        );
        entries.push(serde_json::json!({"token":local.package.token,"downloads":109}));
    }
    assert!(managed::scan(&managed::root()?)?.is_empty());
    entries.push(serde_json::json!({"token":"bad.signature","downloads":900}));
    fs::write(
        dir.join(package::sha256(source.url.as_bytes())),
        serde_json::to_vec(&entries)?,
    )?;
    let cache = Origin::new(&dir, &source);
    assert_eq!(cache.items["future"].len(), 2);
    let (_, item) = select(cache.items["future"].iter(), None, None, |_| false).unwrap();
    assert_eq!(
        (item.status, item.downloads),
        (Status::Incompatible, Some(109))
    );
    Ok(())
}

fn send(store: &Service, action: Action) -> Result<Arc<Catalog>> {
    store.send(action)?;
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let view = store.snapshot();
        if !view.busy {
            return Ok(view);
        }
        assert!(Instant::now() < end);
        thread::yield_now();
    }
}

fn install_probe(dir: &Path, root: &Path) -> Result<Vec<u8>> {
    let old = package_at(dir, "probe", "0.0.9", 1, "island.activity {priority=17}")?;
    Candidate::local(&old, "QA")?.install(root, &old, Mode::Initial)?;
    package_at(dir, "probe", "0.1.0", 2, "island.activity {priority=80}")
}

#[test]
fn cold_import_is_offline_and_restart_waits_for_an_inflight_refresh() -> Result<()> {
    use std::{io::Read, net::TcpListener};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = server.local_addr()?;
    fs::write(
        dir.join("config.toml"),
        format!("plugin_auto_update=true\nplugin_sources=[{{name='QA',url='http://{url}'}}]"),
    )?;
    let root = managed::root()?;
    let path = dir.join("本地 更新.island");
    fs::write(&path, install_probe(&dir, &root)?)?;
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let supervisor = Supervisor::installed(routes.clone(), |_| true)?;
    let store = Service::start(&routes, &writers.config, &supervisor, Ok(()), false)?;
    let view = send(&store, Action::Import(path.clone()))?;
    assert_eq!(view.detail.as_ref().unwrap().status, Status::Update);
    fs::write(&path, "invalid")?;
    let invalid = send(&store, Action::Import(path))?;
    assert!(invalid.detail.is_none() && invalid.error.is_some());
    assert_eq!(
        managed::scan(&root)?[0].current.as_ref().unwrap().version,
        "0.0.9"
    );

    // 让手动检查停在真实响应之前，确认升级回执没有越过网络请求。
    store.send(Action::Refresh)?;
    let drained = store.drained()?;
    let (mut socket, _) = server.accept()?;
    socket.read_exact(&mut [0; 1])?;
    assert!(matches!(drained.try_recv(), Err(mpsc::TryRecvError::Empty)));
    drop(socket);
    drained.recv_timeout(Duration::from_secs(5))?;
    assert!(!store.snapshot().offline.is_empty());
    drop(store);
    supervisor.shutdown()?;
    Ok(())
}

#[test]
fn startup_updates_continue_after_failure_and_leave_changed_keys_and_stale_cache() -> Result<()> {
    use test_server::{index, reply, server};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let root = managed::root()?;
    let mut packages = BTreeMap::new();
    let mut entries = Vec::new();
    for (id, seed) in [("a", 1), ("b", 1), ("c", 2), ("d", 1)] {
        let old = package_at(&dir, id, "1.0.0", 1, "")?;
        Candidate::local(&old, "QA")?.install(&root, &old, Mode::Initial)?;
        let new = package_at(&dir, id, "2.0.0", seed, "")?;
        entries.push(serde_json::json!({"token":package::verify_package(&new)?.token}));
        packages.insert(id, new);
    }
    let (base, requests) = server(|url| {
        let mut replies = vec![reply(200, &index(url))];
        replies.extend(vec![reply(200, r#"{"totalHits":0,"data":[]}"#); 4]);
        let versions =
            r#"{"items":[{"items":[{"catalogEntry":{"version":"2.0.0","listed":true}}]}]}"#;
        replies.extend(vec![reply(200, versions); 3]);
        // d 注册页失败；a 下载失败，b 仍更新；最后一次响应留给一键重试。
        replies.extend([
            reply(503, ""),
            reply(502, ""),
            reply(200, &packages["b"]),
            reply(200, &packages["a"]),
        ]);
        replies
    });
    let cache = root.with_file_name("store-cache");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join(package::sha256(feed::normalize(&base)?.as_bytes())),
        serde_json::to_vec(&entries)?,
    )?;
    // 同清单的首选镜像只有离线缓存，不能挡住在线源，也不能替换成其他签名。
    let (offline, checks) = server(|_| vec![reply(503, "")]);
    fs::write(
        cache.join(package::sha256(feed::normalize(&offline)?.as_bytes())),
        serde_json::to_vec(&entries)?,
    )?;
    let config = dir.join("config.toml");
    fs::write(
        &config,
        format!(
            "plugin_sources=[{{name='旧镜像',url='{offline}'}},{{name='QA',url='{base}'}}]\n[plugins.b]\nenabled=false\n"
        ),
    )?;
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let mut state = State::new(&routes, &writers.config, || {})?;
    state.sync()?;
    assert_eq!(state.auto_update, Some(false));
    state.handle(Action::AutoUpdate(true))?;
    let saved = || -> Result<_> { Ok(fs::read_to_string(&config)?.parse::<toml::Table>()?) };
    assert_eq!(saved()?["plugin_auto_update"].as_bool(), Some(true));
    let supervisor = Supervisor::installed(routes.clone(), |_| true)?;
    let store = Service::start(&routes, &writers.config, &supervisor, Ok(()), true)?;
    let view = send(&store, Action::UpdateAll(vec![]))?;
    assert!(view.auto_update && view.error.is_none());
    assert_eq!(checks.try_iter().count(), 1);
    assert_eq!(view.updates[0].source, "QA");
    let pending = view.updates.iter().map(|i| i.id.as_str());
    assert!(pending.eq(["a", "c", "d"]));
    assert!(view.updates[0].error.as_ref().unwrap().contains("502"));
    assert_eq!(saved()?["plugins"]["b"]["enabled"].as_bool(), Some(false));
    assert_eq!(requests.try_iter().count(), 11);
    let ticket = view.updates[0].ticket.clone();
    let retry = send(&store, Action::UpdateAll(vec![ticket.clone(), ticket]))?;
    assert_eq!(retry.updates.len(), 2);
    assert_eq!(requests.try_iter().count(), 1);
    assert!(!send(&store, Action::AutoUpdate(false))?.auto_update);
    assert!(!saved()?.contains_key("plugin_auto_update"));
    drop(store);
    supervisor.shutdown()?;
    Ok(())
}

#[test]
fn selected_installs_reject_swapped_packages_continue_and_retry_only_the_failed_item() -> Result<()>
{
    use test_server::{index, reply, server};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let root = managed::root()?;
    install_probe(&dir, &root)?;
    let mut packages = BTreeMap::new();
    let mut entries = vec![];
    let mut hits = vec![];
    for id in ["a", "b", "c", "probe"] {
        let bytes = package_at(&dir, id, "1.0.0", 2, "")?;
        entries.push(serde_json::json!({"token":package::verify_package(&bytes)?.token}));
        hits.push(serde_json::json!({"id":id,"version":"1.0.0"}));
        packages.insert(id, bytes);
    }
    // a 的下载被替换成同 ID 同版本的另一份签名包；b 仍须安装。c 未选，probe 只能更新。
    let swapped = package_at(&dir, "a", "1.0.0", 3, "")?;
    let (base, requests) = server(|url| {
        let page = serde_json::json!({"totalHits":hits.len(),"data":hits});
        let mut replies = vec![reply(200, &index(url)), reply(200, &page.to_string())];
        let versions =
            r#"{"items":[{"items":[{"catalogEntry":{"version":"1.0.0","listed":true}}]}]}"#;
        replies.extend(vec![reply(200, versions); hits.len()]);
        replies.extend([
            reply(200, &swapped),
            reply(200, &packages["b"]),
            reply(200, &packages["a"]),
        ]);
        replies
    });
    let cache = root.with_file_name("store-cache");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join(package::sha256(feed::normalize(&base)?.as_bytes())),
        serde_json::to_vec(&entries)?,
    )?;
    fs::write(
        dir.join("config.toml"),
        format!("plugin_sources=[{{name='QA',url='{base}'}}]\n[plugins.b]\nenabled=false\n"),
    )?;
    let rt = crate::plugins::tests::start_runtime(|_| true)?;
    let view = send(&rt.store, Action::Discover(String::new()))?;
    let [a, b, c, update] = view.items.as_slice() else {
        panic!("发现结果不全")
    };
    assert_eq!(update.status, Status::Update);
    assert_eq!(requests.try_iter().count(), 6);
    let batch = Action::InstallSelected(vec![a.ticket.clone(), a.ticket.clone(), b.ticket.clone()]);
    let first = send(&rt.store, batch)?;
    assert!(first.error.is_none());
    assert!(
        first.items[0]
            .error
            .as_ref()
            .unwrap()
            .contains("签名清单不符")
    );
    assert_eq!(first.items[0].status, Status::Install);
    assert_eq!(first.items[1].status, Status::Installed);
    assert!(!first.managed.contains(&c.id));
    assert_eq!(requests.try_iter().count(), 2);
    assert!(!rt.writers.config.overrides()?.contains_key("plugins"));
    // 已安装、可更新及其他版本的票据都失效，但不阻止有效票据重试。
    let old = Candidate::new(
        package::verify_package(&package_at(&dir, "c", "0.9.0", 2, "")?)?,
        view.sources[0].clone(),
        None,
    )?;
    let retry = Action::InstallSelected(vec![
        a.ticket.clone(),
        b.ticket.clone(),
        update.ticket.clone(),
        old.ticket,
    ]);
    let done = send(&rt.store, retry)?;
    assert!(done.error.is_some());
    assert_eq!(done.items[0].status, Status::Installed);
    assert!(done.items[0].error.is_none());
    assert!(!done.managed.contains(&c.id));
    assert_eq!(done.updates[0].installed.as_deref(), Some("0.0.9"));
    assert_eq!(requests.try_iter().count(), 1);
    assert_eq!(managed::scan(&root)?.len(), 3);
    rt.supervisor.shutdown()?;
    Ok(())
}

#[test]
fn invalid_auto_update_does_not_block_uninstall() -> Result<()> {
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    fs::write(
        dir.join("config.toml"),
        "plugin_auto_update='false'\nplugin_sources=[]",
    )?;
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let mut state = State::new(&routes, &writers.config, || {})?;
    install_probe(&dir, &state.root)?;
    state.sync()?;
    state.publish(false, None);
    let catalog = state.shared.published.lock().unwrap().catalog.clone();
    assert!(!catalog.auto_update && catalog.managed.contains("probe"));
    assert!(catalog.check_errors[0].contains("plugin_auto_update"));
    state.handle(Action::Uninstall("probe".into()))?;
    assert!(state.records["probe"].current.is_none());
    Ok(())
}

#[test]
fn batch_rejects_detail_choices_local_tickets_and_uninstalled_plugins() -> Result<()> {
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    fs::write(
        dir.join("config.toml"),
        "plugin_sources=[{name='A',url='http://127.0.0.1:1'},{name='B',url='http://127.0.0.1:2'}]",
    )?;
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let mut state = State::new(&routes, &writers.config, || {})?;
    let update = install_probe(&dir, &state.root)?;
    state.sync()?;
    let other = package_at(&dir, "probe", "0.1.0", 3, "")?;
    for (source, bytes) in state.sources.iter().zip([&update, &other]) {
        let c = Candidate::new(package::verify_package(bytes)?, source.clone(), None)?;
        let origin = state.origins.get_mut(&source.url).unwrap();
        origin.visible.insert("probe".into());
        origin.items.insert("probe".into(), vec![c]);
    }
    let url = state.sources[0].url.clone();
    state.details("probe".into(), Some(url.clone()))?;
    let online = state.detail.as_ref().unwrap().item.ticket.clone();
    assert!(
        state
            .handle(Action::UpdateAll(vec![online.clone()]))
            .is_err()
    );
    assert!(state.install_errors.is_empty());
    state.filter = Some(url.clone());
    let file = dir.join("local.island");
    fs::write(&file, &update)?;
    state.handle(Action::Import(file))?;
    let local = &state.detail.as_ref().unwrap().item;
    assert_eq!(local.status, Status::Update);
    assert!(
        state
            .handle(Action::UpdateAll(vec![local.ticket.clone()]))
            .is_err()
    );
    assert_eq!(
        state.records["probe"].current.as_ref().unwrap().version,
        "0.0.9"
    );
    // 模拟下载期间被卸载；写锁内复核和下一次旧票据重放都不得重装。
    managed::uninstall(&state.root, "probe")?;
    let (candidate, _) = state.selected("probe", None).unwrap();
    assert!(state.apply_package(candidate, &update).is_err());
    assert!(
        state
            .handle(Action::UpdateAll(vec![online.clone()]))
            .is_err()
    );
    assert!(state.install_errors.is_empty());
    assert!(managed::scan(&state.root)?[0].current.is_none());

    // 卸载后同一票据可用于新装，但不能拿详情选源绕过发现列表中的冲突。
    state.filter = None;
    state.details("probe".into(), Some(url.clone()))?;
    state.publish(false, None);
    assert!(
        state
            .handle(Action::InstallSelected(vec![online.clone()]))
            .is_err()
    );
    assert!(state.install_errors.is_empty());
    state.filter = Some(url);
    state.publish(false, None);
    let (candidate, item) = state.selected("probe", None).unwrap();
    assert_eq!(item.status, Status::Install);
    // 另一份安装在排队或下载时生效，原先的新装动作不能升级它。
    let old = package_at(&dir, "probe", "0.0.9", 1, "")?;
    Candidate::local(&old, "QA")?.install(&state.root, &old, Mode::Manual)?;
    assert!(state.apply_package(candidate, &update).is_err());
    assert!(state.handle(Action::InstallSelected(vec![online])).is_err());
    assert!(state.install_errors.is_empty());
    assert_eq!(
        managed::scan(&state.root)?[0]
            .current
            .as_ref()
            .unwrap()
            .version,
        "0.0.9"
    );
    Ok(())
}

#[test]
fn gallery_reloads_from_cache_without_retaining_previous_pixels() -> Result<()> {
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let mut state = State::new(&routes, &writers.config, || {})?;
    // 两页共用一张 1×1 GIF 的签名摘要。翻回时仍能从缓存解码，但不应保留旧页的像素。
    let gif =
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
    fs::create_dir_all(&state.cache)?;
    fs::write(state.cache.join(package::sha256(gif)), gif)?;
    fs::create_dir(dir.join("probe.store"))?;
    fs::write(
        dir.join("probe.store/screenshots.json"),
        r#"[{"url":"https://example.org/a.gif","alt":"a"},{"url":"https://example.org/b.gif","alt":"b"}]"#,
    )?;
    let entry = dir.join("probe.lua");
    fs::write(
        &entry,
        "--[[\n==IslandPlugin==\n@id probe\n@name Probe\n@version 1.0.0\n@api 1\n==/IslandPlugin==\n]]",
    )?;
    let candidate = Candidate::local(
        &package::pack(&entry, &[7; 32], |_| Ok(gif.to_vec()))?,
        "QA",
    )?;
    let item = candidate.item(None);
    state.open(candidate, item, None);
    for i in [0, 1, 0] {
        state.screenshot(i);
        let shots = &state.detail.as_ref().unwrap().item.screenshots;
        assert!(shots[i].image.is_some() && shots[1 - i].image.is_none());
    }
    Ok(())
}

#[test]
fn failed_lookups_keep_their_cache_and_do_not_block_other_updates() -> Result<()> {
    use test_server::{index, reply, server};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let (base, requests) = server(|url| {
        vec![
            reply(200, &index(url)),
            reply(
                200,
                r#"{"totalHits":3,"data":[{"id":"a","version":"2.0.0"},{"id":"b","version":"2.0.0"},{"id":"probe","version":"0.1.0","totalDownloads":17}]}"#,
            ),
            reply(502, ""),
            reply(
                200,
                r#"{"items":[{"items":[{"catalogEntry":{"version":"2.0.0","listed":true}}]}]}"#,
            ),
            reply(503, ""),
            reply(
                200,
                r#"{"items":[{"items":[{"catalogEntry":{"version":"0.1.0","listed":true}}]}]}"#,
            ),
        ]
    });
    let source = Source {
        name: "QA".into(),
        url: feed::normalize(&base)?,
        enabled: true,
    };
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let mut state = State::new(&routes, &writers.config, || {})?;
    fs::create_dir_all(&state.cache)?;
    let update = install_probe(&dir, &state.root)?;
    state.records()?;
    state.configure(vec![source.clone()]);
    let origin = state.origins.get_mut(&source.url).unwrap();
    for (id, bytes) in [
        ("a", package_at(&dir, "a", "1.0.0", 1, "")?),
        ("b", package_at(&dir, "b", "1.0.0", 2, "")?),
        ("probe", update),
    ] {
        let c = Candidate::new(package::verify_package(&bytes)?, source.clone(), None)?;
        origin.items.insert(id.to_owned(), vec![c]);
    }
    state.query = Some(String::new());
    state.check(false);
    state.publish(false, None);
    let view = state.shared.published.lock().unwrap().catalog.clone();
    assert!(view.offline.is_empty() && !view.more);
    assert_eq!(view.check_errors.len(), 2);
    assert!(view.check_errors[0].contains("502") && view.check_errors[1].contains("503"));
    assert_eq!(view.items.len(), 3);
    let saved = Origin::new(&state.cache, &source);
    for id in ["a", "b"] {
        assert_eq!(saved.items[id][0].package.release.version, "1.0.0");
    }
    assert_eq!(saved.items["probe"][0].downloads, Some(17));
    assert_eq!(view.updates[0].id, "probe");
    assert_eq!(
        state.records["probe"].current.as_ref().unwrap().version,
        "0.0.9"
    );
    assert_eq!(requests.try_iter().count(), 6);
    Ok(())
}

#[test]
fn changed_signer_update_waits_for_click_hot_reloads_and_survives_source_removal() -> Result<()> {
    use island_core::{activity::HostCommand, stage::Input};
    use test_server::{index, reply, server};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let root = managed::root()?;
    let update = install_probe(&dir, &root)?;
    let (base, requests) = server(|url| {
        vec![
            reply(200, &index(url)),
            reply(
                200,
                r#"{"totalHits":1,"data":[{"id":"probe","version":"0.1.0","totalDownloads":17}]}"#,
            ),
            reply(
                200,
                r#"{"items":[{"items":[{"catalogEntry":{"version":"0.1.0","listed":true}}]}]}"#,
            ),
            reply(200, &update),
        ]
    });
    fs::write(
        dir.join("config.toml"),
        format!("plugin_sources=[{{name='QA',url='{base}'}}]"),
    )?;
    let mut candidate = Candidate::local(&update, "QA")?;
    candidate.source.url = feed::normalize(&base)?;
    let cache = root.with_file_name("store-cache");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join(package::sha256(candidate.source.url.as_bytes())),
        serde_json::to_vec(&[serde_json::json!({"token": candidate.package.token})])?,
    )?;
    let (routes, writers) = crate::plugins::preferences::connect(PluginRouter::default())?;
    let (tx, rx) = mpsc::channel();
    let supervisor = Supervisor::installed(routes.clone(), move |input| tx.send(input).is_ok())?;
    let activity = || -> Result<u8> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Input::Command(HostCommand::Upsert(a)) =
                rx.recv_timeout(end.saturating_duration_since(Instant::now()))?
                && a.id.plugin.as_ref() == "probe"
            {
                return Ok(a.priority);
            }
        }
    };
    assert_eq!(activity()?, 17);
    let old = routes.generation("probe").unwrap().handle;
    let origin = routes.plugin_spec("probe").unwrap().origin.clone();
    let store = Service::start(&routes, &writers.config, &supervisor, Ok(()), true)?;
    let view = send(&store, Action::Detail("probe".into()))?;
    assert_eq!(view.updates[0].status, Status::Update);
    assert_eq!(requests.try_iter().count(), 3);
    assert_eq!(routes.generation("probe").unwrap().handle, old);
    let ticket = view.updates[0].ticket.clone();
    let updated = send(&store, Action::Install(ticket.clone()))?;
    assert!(updated.updates.is_empty());
    assert_eq!(updated.last_install, Some((ticket, Ok(()))));
    assert_eq!(activity()?, 80);
    let current = routes.generation("probe").unwrap().handle;
    assert_ne!(current, old);
    assert_ne!(routes.plugin_spec("probe").unwrap().origin, origin);
    assert_eq!(routes.plugin_spec("probe").unwrap().version, "0.1.0");
    let removed = send(&store, Action::RemoveSource(candidate.source.url.clone()))?;
    assert!(removed.sources.is_empty() && removed.managed.contains("probe"));
    assert_eq!(routes.generation("probe").unwrap().handle, current);
    assert_eq!(managed::scan(&root)?[0].current, Some(candidate.release()));
    let received: Vec<_> = requests.try_iter().collect();
    assert_eq!(received.len(), 1);
    assert!(
        received[0]
            .0
            .starts_with("GET /v3/flatcontainer/probe/0.1.0/probe.0.1.0.nupkg ")
    );
    drop(store);
    supervisor.shutdown()?;
    Ok(())
}

#[test]
fn a_failed_download_reports_the_selected_source_without_retrying_a_mirror() -> Result<()> {
    use test_server::{index, reply, server};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let root = managed::root()?;
    let update = install_probe(&dir, &root)?;
    let newer = package_at(&dir, "probe", "9.0.0", 9, "")?;
    // 两源都有多个签名者的相同发行包，按版本选取，只从选定源下载。
    let page = reply(
        200,
        r#"{"totalHits":1,"data":[{"id":"probe","version":"9.0.0","totalDownloads":5}]}"#,
    );
    let versions = reply(
        200,
        r#"{"items":[{"items":[{"catalogEntry":{"version":"0.1.0","listed":true}},{"catalogEntry":{"version":"9.0.0","listed":true}}]}]}"#,
    );
    let (a, first) = server(|url| {
        vec![
            reply(200, &index(url)),
            page.clone(),
            versions.clone(),
            reply(502, ""),
            reply(200, &index(url)),
            reply(200, r#"{"totalHits":0,"data":[]}"#),
            reply(404, "{}"),
        ]
    });
    let (b, second) = server(|url| {
        vec![
            reply(200, &index(url)),
            page.clone(),
            versions.clone(),
            reply(200, &index(url)),
            page,
            versions,
            reply(503, ""),
            reply(200, &newer),
        ]
    });
    fs::write(
        dir.join("config.toml"),
        format!("plugin_sources=[{{name='A',url='{a}'}},{{name='B',url='{b}'}}]"),
    )?;
    let cache = root.with_file_name("store-cache");
    fs::create_dir_all(&cache)?;
    let entries = [&update, &newer]
        .map(|bytes| serde_json::json!({"token":package::verify_package(bytes).unwrap().token}));
    for url in [&a, &b] {
        fs::write(
            cache.join(package::sha256(feed::normalize(url)?.as_bytes())),
            serde_json::to_vec(&entries)?,
        )?;
    }
    let (tx, rx) = mpsc::channel();
    let rt = crate::plugins::tests::start_runtime(move |i| tx.send(i).is_ok())?;
    // 开发夹具不联网启动；手动检查两个源后再打开详情。
    send(&rt.store, Action::Refresh)?;
    let view = send(&rt.store, Action::Detail("probe".into()))?;
    let item = &view.updates[0];
    assert!(item.sources.len() == 2 && item.source == "A" && item.version == "9.0.0");
    let failed = send(&rt.store, Action::Install(item.ticket.clone()))?;
    let error = failed.updates[0].error.as_deref().unwrap();
    assert_eq!(
        failed.last_install,
        Some((item.ticket.clone(), Err(error.into())))
    );
    assert!(error.contains("「A」") && error.contains("502"), "{error}");
    assert!(failed.error.is_none());
    while !matches!(rx.recv_timeout(Duration::from_secs(5))?,
        island_core::stage::Input::Command(island_core::activity::HostCommand::Upsert(a)) if a.priority == 17)
    {
    }
    let live = rt.routes.generation("probe").unwrap().handle;
    let requests: Vec<_> = first.try_iter().collect();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[3]
            .0
            .starts_with("GET /v3/flatcontainer/probe/9.0.0/probe.9.0.0.nupkg ")
    );
    assert_eq!(second.try_iter().count(), 3);
    // A 不再列出此 ID 时，A 的旧缓存不能盖过 B，也不能自动从 B 重试。
    let refreshed = send(&rt.store, Action::Refresh)?;
    let item = &refreshed.updates[0];
    assert_eq!(item.source, "B");
    assert_eq!(item.sources.len(), 1);
    assert_eq!(second.try_iter().count(), 3);
    let retry = Action::Install(item.ticket.clone());
    let failed = send(&rt.store, retry.clone())?;
    assert!(failed.updates[0].error.as_ref().unwrap().contains("503"));
    assert_eq!(rt.routes.generation("probe").unwrap().handle, live);
    assert_eq!(
        managed::scan(&root)?[0].current.as_ref().unwrap().version,
        "0.0.9"
    );
    assert!(send(&rt.store, retry)?.updates.is_empty());
    assert_eq!(
        managed::scan(&root)?[0].current.as_ref().unwrap().version,
        "9.0.0"
    );
    assert_eq!(second.try_iter().count(), 2);
    rt.supervisor.shutdown()?;
    Ok(())
}
