use anyhow::{Context, Result, bail};
use island::feed;
use island_script::package;
use std::{ffi::OsString, path::PathBuf};

pub const HELP: &str = "\
NodeLane Island 插件发布工具

  island-cli login --source URL
  island-cli pack [PATH] [--key FILE] [--output FILE]
  island-cli verify FILE
  island-cli publish [PATH] --source URL [--key FILE]
  island-cli unlist ID VERSION --source URL

login    无回显输入 API 密钥，按源保存在 Windows 凭据管理器。
pack     签名并打包，默认在当前目录生成 <id>-<version>.island。
verify   离线校验 .island 签名、内容和兼容性，输出 <id>-<version>.island。
publish  打包发布并回读确认；现成 .island 原样上传，不接受 --key。
unlist   在指定源下架一个版本。

PATH     单个 .lua 文件或含 init.lua 的目录，省略时使用当前目录。
--source NuGet V3 服务索引 URL（HTTPS，回环地址可用 HTTP）。
--key    从文件只读载入 32 字节 Ed25519 原始种子。省略时首次签名自动生成，
         保存在 Windows 凭据管理器，跨源复用。";

pub enum Command {
    Help,
    Verify(PathBuf),
    Login {
        source: String,
    },
    Pack {
        input: PathBuf,
        key: Option<PathBuf>,
        output: Option<PathBuf>,
    },
    Publish {
        input: PathBuf,
        key: Option<PathBuf>,
        source: String,
    },
    Unlist {
        id: String,
        version: String,
        source: String,
    },
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Command> {
    let Some(verb) = args.next() else {
        return Ok(Command::Help);
    };
    let verb = verb.to_str().context("命令无效")?;
    match verb {
        "help" | "-h" | "--help" => return Ok(Command::Help),
        "login" | "pack" | "verify" | "publish" | "unlist" => {}
        _ => bail!("未知命令，请运行 island-cli --help"),
    }
    let (mut source, mut key, mut output) = (None, None, None);
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"-"))
                .context("选项缺少参数")
        };
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(Command::Help),
            Some("--source")
                if matches!(verb, "login" | "publish" | "unlist") && source.is_none() =>
            {
                let url = value()?;
                source = Some(feed::normalize(url.to_str().context("源地址无效")?)?);
            }
            Some("--key") if matches!(verb, "pack" | "publish") && key.is_none() => {
                key = Some(PathBuf::from(value()?));
            }
            Some("--output") if verb == "pack" && output.is_none() => {
                output = Some(PathBuf::from(value()?));
            }
            // 不回显用户传入的未知选项或其值，避免误把密钥写进日志。
            _ if arg.is_empty() || arg.as_encoded_bytes().starts_with(b"-") => {
                bail!("选项无效或重复，请运行 island-cli --help")
            }
            _ => positional.push(arg),
        }
    }

    let source = || source.context("请用 --source URL 指定插件源");
    match verb {
        "login" if positional.is_empty() => Ok(Command::Login { source: source()? }),
        "verify" if positional.len() == 1 => Ok(Command::Verify(PathBuf::from(&positional[0]))),
        "unlist" if positional.len() == 2 => {
            let id = positional[0].to_str().context("ID 无效")?;
            let version = positional[1].to_str().context("版本无效")?;
            // NuGet 的 ID 范围更宽，下架前按插件发布契约校验。
            package::validate_id(id)?;
            package::version(version)?;
            Ok(Command::Unlist {
                id: id.to_owned(),
                version: version.to_owned(),
                source: source()?,
            })
        }
        "pack" | "publish" if positional.len() <= 1 => {
            let input = positional
                .pop()
                .map(PathBuf::from)
                .unwrap_or_else(|| ".".into());
            if verb == "pack" {
                Ok(Command::Pack { input, key, output })
            } else {
                Ok(Command::Publish {
                    input,
                    key,
                    source: source()?,
                })
            }
        }
        _ => bail!("参数数量有误，请运行 island-cli --help"),
    }
}
