//! 宿主升级独立于插件源。启动检查只提醒，用户点击更新后才下载安装。
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use island::feed::public_file;
use island_core::{
    activity::{ExpandedSize, ExpandedViews, HostCommand},
    prefs::window::{AppUpdate, Installer},
    stage::Input,
    view::{Align, Color, Size, Stack, TextStyle, View, ViewKind, Width},
};
use island_script::{PluginRouter, package};
use island_win::{
    InputSender, launch_and_wait_ready, named_objects::Event, registry::CurrentUserKey,
};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use std::{
    fs,
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::SystemTime,
};

const INDEX: &str = "https://island.nodelane.net/updates/latest.json";
const PUBLIC_KEY: &str = include_str!("../../update-key.hex");
const MAX_SETUP: u64 = 128 << 20;
const ZONE: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";
// 插件 ID 不含 NUL，宿主按钮不会与任何诊断目标重名。
pub(super) const ACTION: &str = "\0island/update/";

fn announcement(setup: &Installer, notes: &str) -> HostCommand {
    use TextStyle::{Label, Metric, Subtitle, Title};
    let column = |spacing, children| {
        View::new(ViewKind::VStack(Stack {
            spacing,
            align: Align::Start,
            children,
        }))
    };
    let version = format!("v{}  →  v{}", env!("CARGO_PKG_VERSION"), setup.version);
    let size = format!("{:.1} MiB", setup.size as f64 / 1048576.);
    // 岛上只展示两行摘要，保留原始换行和完整说明供「关于」查看。
    let summary = notes.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary = if summary.is_empty() {
        "请前往「关于」更新。更新时应用会暂时退出。"
    } else {
        &summary
    };
    let mut body = View::text_with(summary, Subtitle, Some(Color::rgb(0xD6D6DE)), None);
    if let ViewKind::Text(text) = &mut body.kind {
        text.lines = 2;
    }
    let arrow = View::symbol_with("ChevronRight", Some(12.), None);
    let label = View::hstack(6., vec![View::text("查看更新", Metric), arrow]);
    let mut primary = View::accent_button(label, Color::rgb(0x1569E0)).key(ACTION);
    primary.common.frame.width = Width::Fill;
    primary.common.frame.min.width = 92.;
    // 普通按钮自动结束 Alert；只有带动作 Key 的主按钮才打开偏好窗口。
    let later = View::button(View::text("暂不更新", Label)).frame(Some(112.), None);
    let logo = island_script::decode_image(
        include_bytes!("../../update.png"),
        Some(Size::new(56., 56.)),
    )
    .map(|image| View::image(image, None, Some(0.)))
    .unwrap_or_else(|_| View::symbol("Sync"));
    let actions = View::hstack(10., vec![later, primary]);
    let title = View::text("NodeLane Island 更新", Title);
    let version = View::text_with(&version, Subtitle, Some(Color::rgb(0x77BDFF)), None);
    let download = View::symbol_with("Download", Some(14.), Some(Color::ACCENT_DEFAULT));
    let expanded = ExpandedViews {
        size: ExpandedSize::L,
        leading: Some(logo),
        center: Some(column(2., vec![title, version])),
        trailing: Some(View::hstack(6., vec![download, View::text(&size, Metric)])),
        bottom: Some(column(0., vec![body, View::spacer(0.), actions])),
        ..Default::default()
    };
    island_script::host_alert(&format!("{ACTION}{}", setup.version), expanded)
}

fn filename(version: &str) -> String {
    format!("Island-{version}-windows-x64-setup.exe")
}

fn url(version: &str) -> String {
    format!(
        "https://island.nodelane.net/releases/{version}/{}",
        filename(version)
    )
}

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    channel: String,
    // 只有显式的 null 表示尚未首发，缺字段是无效响应。
    #[serde(deserialize_with = "Option::deserialize")]
    latest: Option<Release>,
}

#[derive(Deserialize)]
struct Release {
    version: String,
    published_at: String,
    notes: String,
    targets: Targets,
}

#[derive(Deserialize)]
struct Targets {
    #[serde(rename = "windows-x64")]
    setup: Setup,
}

#[derive(Deserialize)]
struct Setup {
    url: String,
    size: u64,
    sha256: String,
    signature: String,
}

fn hex<const N: usize>(text: &str) -> Result<[u8; N]> {
    ensure!(
        text.len() == 2 * N && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "更新清单中的十六进制字段无效"
    );
    Ok(std::array::from_fn(|i| {
        u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("已验证十六进制字节")
    }))
}

fn parse(bytes: &[u8], current: &str, key: &str) -> Result<AppUpdate> {
    let manifest: Manifest = serde_json::from_slice(bytes).context("更新清单格式无效")?;
    ensure!(
        manifest.schema == 1 && manifest.channel == "stable",
        "不支持的更新协议或渠道"
    );
    let Some(release) = manifest.latest else {
        return Ok(AppUpdate::Unpublished);
    };
    let version = release.version;
    let number = package::version(&version)?;
    ensure!(
        release
            .published_at
            .parse::<toml::value::Datetime>()
            .is_ok_and(|d| d.offset.is_some()),
        "发布时间无效"
    );
    let setup = release.targets.setup;
    // 完整匹配规范地址，同时锁定 HTTPS、同源、版本目录和文件名，不接受 URL 别名。
    ensure!(
        number.iter().all(|&n| n <= u16::MAX.into())
            && setup.url == url(&version)
            && (1..=MAX_SETUP).contains(&setup.size),
        "安装包地址、版本或大小无效"
    );
    hex::<32>(&setup.sha256)?;
    // 与 scripts/update-manifest.py 共用紧凑 UTF-8 JSON 数组，签名不依赖对象键顺序。
    let message = serde_json::to_vec(&(
        "app",
        1,
        "stable",
        &version,
        release.published_at,
        &release.notes,
        "windows-x64",
        setup.url,
        setup.size,
        &setup.sha256,
    ))?;
    UnparsedPublicKey::new(&ED25519, hex::<32>(key.trim())?)
        .verify(&message, &hex::<64>(&setup.signature)?)
        .map_err(|_| anyhow::anyhow!("更新清单签名无效"))?;
    if number <= package::version(current)? {
        return Ok(AppUpdate::Current);
    }
    let installer = Installer {
        version,
        size: setup.size,
        sha256: setup.sha256,
    };
    Ok(AppUpdate::Available(installer, release.notes))
}

pub(super) fn folder(publishing: bool) -> Result<(PathBuf, [fs::File; 2])> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA missing")?);
    ensure!(base.is_absolute(), "本地数据目录不可用");
    // Shell 会再次按路径打开文件，故从本机数据根逐层锁到安装程序接手。
    let root = base.join("Island");
    fs::create_dir_all(&root)?;
    let island = package::lock_directory(&root, false)?;
    let dir = root.join("updates");
    fs::create_dir_all(&dir)?;
    let updates = package::lock_directory(&dir, publishing)?;
    Ok((dir, [island, updates]))
}

fn newer_than_record(bytes: &[u8], version: &str) -> Result<bool> {
    let next = package::version(version)?;
    let last = str::from_utf8(bytes)
        .ok()
        .and_then(|s| package::version(s).ok());
    Ok(last.is_none_or(|v| v < next))
}

fn should_notify(dir: &Path, version: &str) -> Result<bool> {
    let last = crate::config_writer::read_file(&dir.join("notified"))?;
    newer_than_record(last.as_deref().unwrap_or_default(), version)
}

pub(super) fn mark_notified(dir: &Path, version: &str) -> Result<bool> {
    // 只记最高已提醒版本，清单回退也不重复打扰。
    crate::config_writer::update_file(&dir.join("notified"), |bytes| {
        Ok(newer_than_record(bytes, version)?.then(|| version.to_owned()))
    })
}

fn verify(installer: &Installer, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() as u64 == installer.size, "安装包大小不符");
    ensure!(
        package::sha256(bytes).eq_ignore_ascii_case(&installer.sha256),
        "安装包 SHA-256 不符"
    );
    Ok(())
}

fn save(dir: &Path, installer: &Installer, bytes: &[u8]) -> Result<()> {
    verify(installer, bytes)?;
    // 写完并保留 Windows 的 Internet 来源标记后才发布 .exe；失败不覆盖已有文件。
    // 异常退出的残片即使遇到 PID 复用也不阻断下一次下载，不覆盖来源不明的旧文件。
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let temp = dir.join(format!(".island-{}-{stamp}.part", std::process::id()));
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&temp)?;
    (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::write(temp.with_extension("part:Zone.Identifier"), ZONE)?;
        fs::rename(&temp, dir.join(filename(&installer.version)))?;
        Ok(())
    })()
    .inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

pub(super) fn installation() -> Result<Option<PathBuf>> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("找不到程序目录")?;
    let key = CurrentUserKey::new(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\NodeLane.Island_is1",
    )?;
    // 首启和应用升级只适用于当前用户通过安装程序安装的 Island。
    Ok((exe
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("island.exe"))
        && key.string_eq_ignore_case("Inno Setup: App Path", dir.as_os_str())?)
    .then(|| dir.to_owned()))
}

fn verified_file(path: &Path, installer: &Installer) -> Result<[fs::File; 2]> {
    let (mut file, size) = package::lock_file(path)?.context("安装包路径无效")?;
    ensure!(size == installer.size, "安装包大小不符");
    let mut bytes = Vec::with_capacity(installer.size as usize);
    file.read_to_end(&mut bytes)?;
    verify(installer, &bytes)?;
    // 来源标记是独立数据流，需要单独锁到 Shell 完成检查。
    let (mut zone, _) =
        package::lock_file(&path.with_extension("exe:Zone.Identifier"))?.context("来源标记无效")?;
    bytes.clear();
    (&mut zone)
        .take(ZONE.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes == ZONE, "安装包来源标记已改变");
    Ok([file, zone])
}

pub(super) struct Service(Arc<Mutex<AppUpdate>>);

impl Default for Service {
    fn default() -> Self {
        let state = match installation() {
            Ok(Some(_)) => AppUpdate::Idle,
            _ => AppUpdate::Disabled,
        };
        Self(Arc::new(Mutex::new(state)))
    }
}

impl Service {
    pub fn snapshot(&self) -> AppUpdate {
        self.0.lock().expect("app update").clone()
    }

    pub fn check(&self, routes: &PluginRouter, startup: Option<InputSender>) {
        self.start(routes, AppUpdate::Checking, move || {
            let data = public_file(INDEX, 64 << 10).context("无法获取更新清单")?;
            let update = parse(&data, env!("CARGO_PKG_VERSION"), PUBLIC_KEY)?;
            // 全屏、暂停或排队过期都不算看过；首帧回执交给宿主后台写入。
            if let (Some(ui), AppUpdate::Available(setup, notes)) = (startup, &update)
                && folder(true)
                    .and_then(|(dir, _locks)| should_notify(&dir, &setup.version))
                    .unwrap_or(false)
            {
                ui.send(Input::Command(announcement(setup, notes)))?;
            }
            Ok(update)
        });
    }

    pub fn install(
        &self,
        routes: &PluginRouter,
        installer: Installer,
        ui: InputSender,
        drained: mpsc::Receiver<()>,
    ) -> Result<()> {
        ensure!(
            matches!(self.snapshot(), AppUpdate::Available(shown, _) if shown == installer),
            "版本已变化，请重新检查更新"
        );
        self.start(routes, AppUpdate::Installing, move || {
            let bytes =
                public_file(&url(&installer.version), installer.size).context("无法下载更新")?;
            save(&folder(true)?.0, &installer, &bytes)?;
            drop(bytes);
            // Inno 给宿主的退出时间有限，先在后台等商店空闲，再启动安装程序。
            drained.recv().context("插件商店已停止")?;
            let (updates, _locks) = folder(false)?;
            let path = updates.join(filename(&installer.version));
            let _file = verified_file(&path, &installer).context("更新文件已改变，请重试")?;
            // 重试须有自己的握手事件，上一轮超时后的迟到信号不能令宿主退出。
            let attempt = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_nanos();
            let id = format!("{}.{attempt}", std::process::id());
            let ready = Event::auto_reset(Some(&format!(r"Local\Island.Update.{id}")))?;
            let dir = installation()?.context("找不到 NodeLane Island 的安装位置")?;
            let args = format!(
                r#"/SILENT /NORESTART /NOCLOSEAPPLICATIONS /ISLANDUPDATE={id} /DIR="{}""#,
                dir.to_str().context("无法识别安装路径")?
            );
            launch_and_wait_ready(&path, &args, &ready)?;
            ui.quit()?;
            Ok(AppUpdate::Installing)
        });
        Ok(())
    }

    fn start(
        &self,
        routes: &PluginRouter,
        pending: AppUpdate,
        work: impl FnOnce() -> Result<AppUpdate> + Send + 'static,
    ) {
        // 单次工作持有快照和事件源，不持有 Runtime；关偏好不取消，宿主退出不等网络。
        let mut state = self.0.lock().expect("app update");
        if matches!(*state, AppUpdate::Disabled) || state.busy() {
            return;
        }
        *state = pending;
        let result = self.0.clone();
        let routes = routes.clone();
        if let Err(error) = thread::Builder::new()
            .name("Island update".into())
            .spawn(move || {
                let next = work().unwrap_or_else(|e| AppUpdate::Failed(format!("{e:#}")));
                *result.lock().expect("app update") = next;
                routes.notify_diagnostics();
            })
        {
            *state = AppUpdate::Failed(format!("无法启动更新任务：{error}"));
        }
    }
}
