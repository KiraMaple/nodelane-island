#![forbid(unsafe_code)]

#[path = "island-cli/args.rs"]
mod args;
#[cfg(test)]
#[path = "island-cli/tests.rs"]
mod tests;

use anyhow::{Context, Result, anyhow, ensure};
use args::Command;
use island::feed::{self, Feed};
use island_script::{Credentials, package, publisher};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

fn main() -> ExitCode {
    match args::parse(std::env::args_os().skip(1)).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("错误：{error}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Help => println!("{}", args::HELP),
        Command::Verify(input) => {
            let r = package::verify_package(&package::read_file(&input)?)?.release;
            if let Some(reason) = package::incompatibility(r.api, r.min_host.as_deref()) {
                anyhow::bail!("{reason}");
            }
            println!("{}-{}.island", r.id, r.version);
        }
        Command::Login { source } => {
            let key =
                publisher::read_api_key().context("未读取到密钥，请在交互式控制台运行 login")?;
            ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
                "API 密钥无效"
            );
            credentials()?
                .set(&api_slot(&source), key.as_bytes())
                .context("无法保存 API 密钥")?;
            println!("已保存此源的 API 密钥。");
        }
        Command::Pack { input, key, output } => {
            let data = pack(&input, key.as_deref())?;
            let output = save_package(&data, output)?;
            println!("已打包：{}", output.display());
        }
        Command::Publish { input, key, source } => {
            let api_key = api_key(&source)?;
            let data = publish_data(&input, key.as_deref())?;
            let local = package::verify_package(&data)?;
            let (id, version) = (&local.release.id, &local.release.version);
            let feed = Feed::connect(&source)?;
            feed.publish(&data, &api_key)?;
            // 源端判定账号归属。首次上传和同版本重试都必须回读，不能仅凭 HTTP 成功确认。
            let xml = feed
                .manifest(id, version)
                .context("未能回读发行清单，请重试发布")?;
            let remote = package::verify_manifest(&xml).context("回读的发行清单验签失败")?;
            confirm(&local, &remote)?;
            println!("已确认发布：{id} {version}");
        }
        Command::Unlist {
            id,
            version,
            source,
        } => {
            let api_key = api_key(&source)?;
            Feed::connect(&source)?.unlist(&id, &version, &api_key)?;
            println!("已下架：{id} {version}");
        }
    }
    Ok(())
}

fn credentials() -> Result<Credentials> {
    Ok(Credentials::with_prefix("Island-publisher", "cli")?)
}

fn api_slot(source: &str) -> String {
    // CredMan 目标名不区分大小写，按规范化后的完整服务索引摘要隔离各源。
    format!("api-{}", package::sha256(source.as_bytes()))
}

fn api_key(source: &str) -> Result<String> {
    let bytes = credentials()?
        .get(&api_slot(source))
        .context("无法读取 API 密钥")?
        .context("此源尚未登录，请先运行 island-cli login --source URL")?;
    String::from_utf8(bytes).map_err(|_| anyhow!("API 密钥无效，请重新登录"))
}

fn signing_seed() -> Result<[u8; 32]> {
    // CredMan 没有“仅不存在时写入”。串行化首次签名，防止并发生成的身份相互覆盖。
    let _guard = island_win::named_objects::create_named_mutex(r"Global\Island.Publisher.Ed25519")?
        .context("另一进程正在读取签名身份，请重试")?;
    let store = credentials()?;
    if let Some(seed) = store.get("ed25519").context("无法读取签名身份")? {
        return seed
            .try_into()
            .map_err(|_| anyhow!("已保存的签名种子长度无效"));
    }
    let seed = publisher::random_seed().context("无法生成签名种子")?;
    store.set("ed25519", &seed).context("无法保存签名身份")?;
    Ok(seed)
}

fn pack(input: &Path, key: Option<&Path>) -> Result<Vec<u8>> {
    let mut file;
    let seed = if let Some(path) = key {
        // 打包结束前独占只读句柄。即使种子被误放进插件目录并改了扩展名，也不能被打进包。
        file = File::options()
            .read(true)
            .share_mode(0)
            .open(path)
            .context("无法打开签名种子文件")?;
        let meta = file.metadata().context("无法读取签名种子文件信息")?;
        ensure!(
            meta.is_file() && meta.len() == 32,
            "--key 须为 32 字节原始种子文件"
        );
        let mut seed = [0; 32];
        file.read_exact(&mut seed).context("无法读取签名种子文件")?;
        seed
    } else {
        signing_seed()?
    };
    Ok(package::pack(input, &seed, |url| {
        feed::screenshot(url).map_err(|error| error.to_string())
    })?)
}

fn save_package(data: &[u8], output: Option<PathBuf>) -> Result<PathBuf> {
    let release = package::verify_package(data)?.release;
    let output =
        output.unwrap_or_else(|| format!("{}-{}.island", release.id, release.version).into());
    // 输出可能误指向源码或 --key；只创建新文件，不截断已有内容。
    let mut file =
        File::create_new(&output).context("无法新建插件包，请检查输出路径或文件是否已存在")?;
    if let Err(error) = file.write_all(data).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&output);
        return Err(error).context("写入插件包失败");
    }
    Ok(output)
}

fn publish_data(input: &Path, key: Option<&Path>) -> Result<Vec<u8>> {
    if input
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("island"))
        && !input.is_dir()
    {
        ensure!(key.is_none(), "现成 .island 原样上传，请移除 --key");
        Ok(package::read_file(input)?)
    } else {
        pack(input, key)
    }
}

fn confirm(local: &package::Verified, remote: &package::Verified) -> Result<()> {
    ensure!(
        local.release.id == remote.release.id && local.release.version == remote.release.version,
        "回读的插件 ID 或版本不符"
    );
    ensure!(
        local.key == remote.key,
        "此版本的签名身份不同，请检查 ID 归属与签名密钥"
    );
    ensure!(
        local.release.sha256 == remote.release.sha256 && local.token == remote.token,
        "此版本已有不同内容，请提高版本号后重新发布"
    );
    Ok(())
}
