# NodeLane Island

Windows 11 上的灵动岛。把天气、网速、翻译和其他插件放在桌面顶部，点击展开，拖出后可以单独停放。

**[官网下载](https://island.nodelane.net/)** · [安装与升级](docs/distribution.md) · [插件商店](https://island.nodelane.net/#plugins)

全新安装后首次启动，NodeLane Island 会打开「插件 → 发现」。勾选想用的插件，点击「安装所选」即可一起安装。也可以跳过或关窗，稍后点击系统托盘的黑白 **N**，再进入「插件 → 发现」。在「发现」中点击已安装插件的「打开」即可进入设置。

在「岛与环境」调整缩放。安装版启动时发现新版会提醒一次，在「关于」点击「立即更新」，完成后自动重启。

## 构建与自检

在 Windows 11 x64（Build 22000+）上安装 Rustup、Visual Studio x64 C++ 工具与 Windows SDK。首次检出后在仓库根目录运行：

```powershell
git submodule update --init -- third_party/luajit
```

原地更换工具链时，先清理 `target/<profile>/build/island-luajit` 下的旧构建产物。

本仓库包含宿主、通用 SDK 和独立的 `island-cli.exe`，可以独立构建、测试和[分发](docs/distribution.md)。插件开发指南、随包模块和可运行示例从 `island-plugins` 仓库的 `docs/index.md` 进入。

**[插件 API 参考](docs/plugin-api/index.md)** · [HTTP 请求](docs/plugin-api/http.md) · [呈现模板](docs/plugin-api/views/presentation.md) · [偏好表单](docs/plugin-api/preferences/forms.md) · [Lua 声明](sdk/lua/island.d.lua) · [原生 ABI](sdk/include/island.h)

Dock 的[更多](docs/design/visual-and-motion.md#31-dock-按需唤出与更多)逐行展示隐藏的 Activity。[待阅](docs/design/visual-and-motion.md#32-待阅)单独收纳本次运行内未操作便超时的提醒。

插件沿用 `@api 1`。[临时岛](docs/plugin-api/publication.md#transient)和[画布循环滚动](docs/plugin-api/views/canvas.md#循环滚动)要求 `@min_host 0.2.0`。使用[全幅背景](docs/plugin-api/views/canvas.md#全幅背景)或[滚动正文](docs/plugin-api/views/content.md#滚动正文)时声明 `@min_host 0.3.0`。

插件可用 [`island.notifications.watch`](docs/plugin-api/notifications.md) 接收指定应用的 Windows 通知变化。实验性监听可由插件为具体来源默认开启，在「插件 → 已安装」的插件设置中可按来源开关，不拦截系统横幅。

## 正式宿主

```powershell
cargo build --release --locked -p island -p island-preferences --bin island --bin island-preferences
```

`island.exe` 支持无参数启动、`--stats`（帧统计覆盖层）或传入一个本机 `.island` 文件的绝对路径。同目录放置 `lua51.dll` 和同一构建的 `island-preferences.exe`。后者仅在打开偏好时启动，关窗退出。

## 安装与更新插件

正式模式只按安装记录加载受管插件。发行包默认不带插件；发行方可通过 [`-Plugins`](docs/distribution.md#构建输入) 随附本地签名包，仅首次导入，卸载后不会自动装回。

在「[NodeLane Island 插件与偏好](docs/design/preferences.md) → 插件」管理[插件源](docs/design/updates-and-store.md#插件商店)。可在「已安装」导入本地 `.island`，安装版也可直接双击文件，查看详情后确认安装。

启动时自动检查已安装插件。在「可更新」可逐项或全部更新；搜索或筛选来源后只更新匹配项。「启动时自动更新」默认关闭，开启后从下次启动起自动更新签名公钥不变、兼容且无冲突的插件。

安装记录原子替换后，新版立即生效并热重载，停用或 Safe Mode 状态保留。替换前出错会显示原因，旧版继续运行；新版初始化失败则保留新版，可在「已安装」的插件详情查看诊断并重载。

## 本地开发与 CI

```powershell
cargo build --workspace --locked
cargo run --locked -p island -- --stats
cargo run --locked -p island -- --demo
```

提交前执行以下检查。核对 `island-core` 无依赖，`island-win` 与 `island-script` 互不依赖，宿主不依赖插件仓库。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo tree --locked --workspace -e normal --depth 1 --no-dedupe
```

仅 Debug 或 `dev-tools` 构建支持 `island --dev-plugins DIR`。指定[开发目录](docs/plugin-api/runtime.md)后保存即热重载。打包与发布见 [island-cli.exe](docs/design/plugin-publishing.md#打包与发布)。

默认测试在 Windows 桌面会话中直接启动 `island.exe`：`desktop` 检查真实绘制、Placement 恢复与静止零帧，`plugins` 用隔离的 AppData 检查插件加载、Presentation 回调、热重载和卸载。两项都无需另加 feature。另见 [GPUI 偏好窗口测试与截图](docs/qa-checklist.md#nodelane-island-插件与偏好)。

## Release 自检与测量

在 `--` 前加 `--features dev-tools`。测试偏好前先按正式构建命令生成配套进程。开发版与正式版默认写入同一个 `target/release/island.exe`，制作发行包前应重新运行正式构建命令。

```powershell
cargo run --release --locked -p island --features dev-tools -- --demo
cargo run --release --locked -p island --features dev-tools -- --self-test --idle-seconds 600
cargo run --release --locked -p island --features dev-tools -- --stats --dump-frames target/frames
cargo run --release --locked -p island --features dev-tools -- --cluster-spike
cargo run --release --locked -p island --features dev-tools -- --hit-test-spike
cargo test --release --locked -p island --features dev-tools --test desktop --test plugins
```

`--hit-test-spike` 需要可交互桌面，测量时保持鼠标静止。无 feature 的 Release 测试改为验证宿主拒绝开发参数；要在 Release 跑真实桌面和插件夹具，使用上面的测试命令。
