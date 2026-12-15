#![windows_subsystem = "windows"]
#![forbid(unsafe_code)]

// Cargo 的 profile 报告不包含最终 rustc 覆盖；按编译器实际启用的开发入口兜底。
#[cfg(any(debug_assertions, feature = "dev-tools"))]
const _: () = assert!(
    option_env!("ISLAND_PACKAGING").is_none(),
    "发行包不能包含开发入口"
);

mod autostart;
pub mod config_writer;
// 集成测试启动的是 Cargo 构建的普通 exe，没有 cfg(test)。Debug 默认保留工具，Release 显式开启。
#[cfg(any(debug_assertions, feature = "dev-tools"))]
mod demo;
mod logging;
mod placement;
mod plugins;
pub mod runtime_state;
mod single_instance;
#[cfg(any(debug_assertions, feature = "dev-tools"))]
mod smoke;
mod tray;

use anyhow::{Result, bail};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let single = args.len() == 1;
    let mut stats = false;
    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    let mut development = None;
    #[cfg(not(any(debug_assertions, feature = "dev-tools")))]
    let development = None;
    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    let (mut demo, mut test, mut spike, mut smoke) = (false, false, false, smoke::Smoke::default());
    while let Some(arg) = args.next().as_deref() {
        if single && island_win::preferences::is_package_path(arg.as_ref()) {
            return plugins::run(false, None, Some(arg.into()));
        }
        if arg == "--stats" {
            stats = true;
            continue;
        }
        #[cfg(not(any(debug_assertions, feature = "dev-tools")))]
        bail!("usage: island [--stats]");
        #[cfg(any(debug_assertions, feature = "dev-tools"))]
        match arg.to_str() {
            Some("--dev-plugins") => {
                let path = std::path::PathBuf::from(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("缺少插件源码目录"))?,
                );
                anyhow::ensure!(
                    path.is_dir() && development.is_none(),
                    "请指定一个有效的插件源码目录"
                );
                development = Some(path.canonicalize()?);
            }
            Some("--demo") => demo = true,
            Some("--self-test") => test = true,
            Some("--self-test-plugins") => {
                let root = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing plugin fixture directory"))?;
                return plugins::self_test(std::path::Path::new(&root));
            }
            Some("--dump-frames") => {
                smoke.directory = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("expected a PNG output directory"))?
                        .into(),
                );
                test = true;
            }
            Some("--idle-seconds") => {
                let seconds = args
                    .next()
                    .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
                    .filter(|&s| s > 0)
                    .ok_or_else(|| anyhow::anyhow!("expected a positive number of seconds"))?;
                smoke.idle = std::time::Duration::from_secs(seconds.into());
                test = true;
            }
            Some("--cluster-spike") => return Ok(island_win::cluster_spike()?),
            Some("--hit-test-spike") => spike = true,
            Some("--spike-backdrop") => {
                let owner = args
                    .next()
                    .and_then(|s| s.to_str()?.parse().ok())
                    .ok_or_else(|| anyhow::anyhow!("missing spike owner thread"))?;
                return Ok(island_win::spike_backdrop(owner)?);
            }
            _ => bail!(
                "usage: island [--stats] [--dev-plugins DIR | --demo | --self-test] [--dump-frames DIR] [--idle-seconds N] | --hit-test-spike | --cluster-spike"
            ),
        }
    }
    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    if spike {
        return Ok(island_win::hit_test_spike()?);
    } else if test || demo {
        use island_win::{DesktopProbe, Options};
        use smoke::Probe;

        if test {
            let vm =
                std::thread::spawn(|| island_script::verify_runtime().map_err(|e| e.to_string()))
                    .join()
                    .map_err(|_| anyhow::anyhow!("LuaJIT smoke thread panicked"))?
                    .map_err(anyhow::Error::msg)?;
            println!("lua51.dll: {vm}");
        }
        let mut probe = test.then(|| Probe::new(smoke));
        let options = Options {
            stats,
            probe: probe.as_mut().map(|p| p as &mut dyn DesktopProbe),
            ..Default::default()
        };
        demo::run(options, test)?;
        if let Some(p) = probe {
            p.export()?;
        }
        return Ok(());
    }
    plugins::run(stats, development, None)
}
