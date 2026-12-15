use super::*;

// scripts/update-manifest.py 用独立测试种子 bytes(range(32)) 对 b"abc" 生成。
const KEY: &str = "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8";
const SIGNED: &str = r#"{
    "schema":1, "channel":"stable", "latest":{
        "version":"1.10.2", "published_at":"2026-12-14T01:02:03Z", "notes":"Island\n\"更新\"",
        "targets":{"future":{}, "windows-x64":{
            "url":"https://island.nodelane.net/releases/1.10.2/Island-1.10.2-windows-x64-setup.exe",
            "size":3, "sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "signature":"c47909877350a49c42c0b032cde622e71c51dc8b0ec51fad9f919c310c06973a8a7dbfb2b12537f0d5d7c07303147213d1d335818c28e20f9395ee740586c00b"
        }}
    }
}"#;

#[test]
fn only_explicit_empty_or_signed_stable_is_valid() -> Result<()> {
    let check = |data: &str| parse(data.as_bytes(), "2.0.0", KEY);
    let empty = r#"{"schema":1,"channel":"stable","latest":null}"#;
    assert!(matches!(check(empty)?, AppUpdate::Unpublished));
    assert!(check(r#"{"schema":1,"channel":"stable"}"#).is_err());
    assert!(matches!(check(SIGNED)?, AppUpdate::Current));
    assert!(parse(SIGNED.as_bytes(), "1.0.0", PUBLIC_KEY).is_err());
    // 截图允许 CDN 查询参数，安装包仍须在验签前逐字匹配规范地址。
    let query = SIGNED.replace("-setup.exe", "-setup.exe?v=2");
    assert!(matches!(check(&query), Err(e) if e.to_string().contains("安装包地址")));
    for (old, new) in [
        ("schema\":1", "schema\":2"),
        ("stable", "beta"),
        ("1.10.2", "1.01.2"),
        ("1.10.2", "1.10.3"),
        ("2026-", "2027-"),
        ("更新", "修改"),
        ("windows-x64\"", "windows-arm64\""),
        ("https://", "http://"),
        ("nodelane.net", "nodelane.net.example"),
        ("-setup.exe", ".zip"),
        ("size\":3", "size\":4"),
        ("ba7816", "ca7816"),
        ("signature", "unknown"),
        ("c47909", "xxxxx"),
    ] {
        assert!(check(&SIGNED.replace(old, new)).is_err(), "{old}");
    }
    Ok(())
}

#[test]
fn a_failed_check_wakes_preferences_and_can_retry() -> Result<()> {
    use std::time::{Duration, Instant};

    let routes = PluginRouter::default();
    // 测试程序不在登记的安装目录内，连手动请求也不能启动更新任务。
    let unpacked = Service::default();
    unpacked.check(&routes, None);
    assert!(matches!(unpacked.snapshot(), AppUpdate::Disabled));
    let service = Service(Arc::new(Mutex::new(AppUpdate::Idle)));
    let events = routes.subscribe_diagnostics()?;
    events.try_take(None);
    let next = || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while events.try_take(None).is_none() {
            assert!(Instant::now() < deadline, "未通知偏好窗口");
            thread::yield_now();
        }
        service.snapshot()
    };
    let (send, wait) = std::sync::mpsc::channel();
    service.start(&routes, AppUpdate::Checking, move || {
        wait.recv()?;
        anyhow::bail!("离线")
    });
    assert!(service.snapshot().busy());
    send.send(())?;
    assert!(matches!(next(), AppUpdate::Failed(e) if e == "离线"));
    service.start(&routes, AppUpdate::Checking, || {
        parse(SIGNED.as_bytes(), "1.9.9", KEY)
    });
    assert!(matches!(next(), AppUpdate::Available(..)));
    Ok(())
}

#[test]
fn bad_or_incomplete_download_never_replaces_an_existing_file() -> Result<()> {
    let dir = std::env::current_exe()?.with_extension(format!("update-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let AppUpdate::Available(setup, _) = parse(SIGNED.as_bytes(), "1.0.0", KEY)? else {
        panic!("测试清单须有新版");
    };
    let path = dir.join(filename(&setup.version));
    let publish = package::lock_directory(&dir, true)?;
    assert!(should_notify(&dir, "1.9.3")?);
    assert!(!dir.join("notified").exists());
    assert!(mark_notified(&dir, "1.9.3")?);
    assert!(should_notify(&dir, "1.10.2")?);
    assert!(mark_notified(&dir, "1.10.2")?);
    assert!(!mark_notified(&dir, "1.9.9")?);
    assert!(!should_notify(&dir, "1.10.2")?);
    assert!(!should_notify(&dir, "1.9.9")?);
    assert_eq!(fs::read_to_string(dir.join("notified"))?, "1.10.2");
    let stale = dir.join(format!(".island-{}.part", std::process::id()));
    fs::write(&stale, b"old")?;
    save(&dir, &setup, b"abc")?;
    assert_eq!(fs::read(stale)?, b"old");
    assert!(save(&dir, &setup, b"ab").is_err());
    assert!(save(&dir, &setup, b"abd").is_err());
    assert_eq!(fs::read(&path)?, b"abc");
    drop(publish);
    let zone = path.with_extension("exe:Zone.Identifier");
    {
        let _directory = package::lock_directory(&dir, false)?;
        let _files = verified_file(&path, &setup)?;
        assert!(fs::rename(&dir, dir.with_extension("moved")).is_err());
        assert!(fs::write(&path, b"xyz").is_err());
        assert!(fs::write(&zone, b"").is_err());
    }
    fs::write(&zone, b"ZoneId=0")?;
    assert!(verified_file(&path, &setup).is_err());
    fs::write(&zone, ZONE)?;
    fs::hard_link(&path, dir.join("other.exe"))?;
    assert!(verified_file(&path, &setup).is_err());
    fs::remove_file(dir.join("other.exe"))?;
    fs::write(&path, b"xyz")?;
    assert!(verified_file(&path, &setup).is_err());
    fs::remove_dir_all(dir)?;
    Ok(())
}
