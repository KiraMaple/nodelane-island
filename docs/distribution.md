# NodeLane Island 分发

## Windows 11 x64 安装程序

从[官网](https://island.nodelane.net/)获取 `Island-<版本>-windows-x64-setup.exe`，已有实例时先从托盘退出。安装仅对当前用户生效，无需管理员权限。在「选择目标位置」可将默认的 `%LOCALAPPDATA%\Programs\NodeLane Island` 改为本用户可写的本机空目录。使用完整长路径，避开目录联接，程序目录不得与两处 NodeLane Island 用户数据目录相同或相互包含。

应用内更新仅安装版提供。在「关于」点击「立即更新」，安装完成后自动重启，沿用原安装目录，保留设置、插件和自启项。要换位置，请先按默认选项卸载并保留数据，再选择新目录重装，按需重新开启自启。

全新安装后，首次正常启动会自动打开插件选择页。勾选需要的插件，点击「安装所选」即可一键安装；也可以点击「跳过」或直接关窗。安装完成时没有立即运行，或先双击了 `.island`，选择页会留到首次正常启动。以后可点击托盘 **N**，在「插件 → 发现」安装插件。

覆盖安装、应用内更新和保留用户数据重装不会再次打开选择页。卸载时清空用户数据后再安装，可重新选择。从 ZIP 版迁移时，先在旧版「岛与环境」关闭开机自启并退出，安装后按需在新版重新开启。

安装程序在开始菜单创建「NodeLane Island」快捷方式，为当前用户注册 `.island` 打开方式，尊重已有默认选择。双击本地插件包会打开或前置安装确认页。

在 Windows「已安装的应用」中选择「NodeLane Island」卸载。**默认和静默卸载保留用户数据**，仅移除程序、快捷方式、应用注册的文件关联和指向本副本的自启项。要重置当前用户的应用数据，勾选「同时清空所有 NodeLane Island 用户数据」并确认卸载。在确认或退出运行中实例的提示处取消，均不会清空数据。

**同一用户的安装版与 ZIP 版共享数据，清空后无法撤销。** 清空会重置随包初装记录，移除以下内容：

- `%APPDATA%\Island` 下的 `config.toml` 和宿主写入配置的临时文件。
- `%LOCALAPPDATA%\Island` 下的 `packages`（受管插件和安装记录）、`state`（含 Placement 和 Safe Mode）、`logs`、`store-cache`、`shadow`、`updates`（下载的更新安装包）六个专用目录。
- Windows 凭据管理器中受管插件和开发插件的[本机凭据](plugin-api/preferences/storage.md)，包括已卸载插件和旧签名的账号凭据。保留 `island-cli` 的发布密钥和签名身份。

旧 `plugins` 源码、外部自定义路径和两处数据根目录中的其他内容保留。清理不会沿目录联接删除目标。遇到数据根目录重定向、文件占用或权限不足等情况会提示未完全清空；请核对上述位置，已删除的部分不会回滚。

首版安装程序没有 Windows 代码签名，系统可能显示「未知发布者」。官网下载可核对 SHA-256。应用内[升级](design/updates-and-store.md#应用升级)使用独立签名验证发布信息和安装包，插件沿用各自的签名。

在下述构建环境加装 Inno Setup 6.5+。缺少简体中文语言文件时，将 [ChineseSimplified.isl](https://raw.githubusercontent.com/jrsoftware/issrc/6ef32198ef1f7b7b375cd4b6b90896c2a58eb4c2/Files/Languages/ChineseSimplified.isl) 放到 `dist/`。打包命令加 `-Installer` 复用同一份经检查的载荷，生成安装程序和 `.exe.sha256`。

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\package.ps1 -Unsigned -Installer
```

仅有预览编译工具时须通过 `-RuntimeCab` 传入微软正式版 VC++ 14.51.36247 x64 安装缓存中的 `vcRuntimeMinimum_amd64\cab1.cab`。脚本核对固定摘要、CAB 和 DLL 的 Microsoft 签名。发布前在临时目录测试首装、覆盖和卸载，按[升级协议](design/updates-and-store.md#应用升级)先上传安装程序和摘要，公网回读核对后再切换签名清单。

## 构建 Windows 11 x64 ZIP

在 Windows 11 x64（Build 22000+）上使用 64 位 Windows PowerShell 5.1、Git、仓库固定的 Rust MSVC 工具链、Visual Studio x64 C++ 工具（含 Redist）和 Windows SDK（含 `rc.exe`、`signtool.exe`）。在宿主仓库根目录执行：

```powershell
git submodule update --init -- third_party/luajit
$env:CARGO_BUILD_JOBS = '2'

# 正式包：指定 CurrentUser\My 中带私钥的代码签名证书指纹和 RFC 3161 时间戳服务。
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\package.ps1 -CertificateThumbprint $thumbprint -TimestampUrl $timestampUrl

# 未签名的 ZIP 仅供本地验收。
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\package.ps1 -Unsigned
```

`-ExecutionPolicy` 仅作用于本次 PowerShell 进程。正式包为 `dist/Island-<版本>-windows-x64.zip`，`island.exe` 直接位于 ZIP 根目录。旁置同名 `.zip.sha256` 和 `.zip.cat`。缺少证书、签名、时间戳或验签失败均中止。验收包文件名带 `-UNSIGNED`，清单中 `signer` 为 `UNSIGNED`，没有 `.cat`；`-Unsigned` 不免除插件包签名。仅使用本次成功输出的整套文件。

### 构建输入

默认 ZIP 包含 `island.exe`、`island-preferences.exe`、`lua51.dll`、所需 VC++ 运行库、`THIRD-PARTY-NOTICES.txt` 和 `manifest.json`。默认不带插件。作者工具 [island-cli.exe](design/plugin-publishing.md#打包与发布) 单独构建和分发。

可选参数 `-Plugins` 接受本地 `.island` 路径数组。用 **64 位 Windows PowerShell 5.1** 直接调用脚本传递数组：

```powershell
$packages = @('D:\packages\quota.island', 'D:\packages\renamed.island')
& .\scripts\package.ps1 -CertificateThumbprint $thumbprint -TimestampUrl $timestampUrl -Plugins $packages
```

任意作者的包均可选用，输入文件可改名。脚本验签并检查内核 API 与最低宿主版本兼容性，按包内签名清单命名为 `plugins/<id>-<version>.island`，保留原包字节。验签失败、不兼容或同批 ID 重复（即使版本不同）均中止。插件自带所需原生模块，发行方只需提供签好的包。装配与向插件源发布是独立操作。

- 脚本固定 Rust 编译参数，拒绝环境里的 `RUSTFLAGS` 等覆盖；开发入口（`dev-tools` 或调试断言）会阻断打包。Rust 源码路径重映射用户目录与仓库根目录，自建 PE 只记录 PDB 文件名。
- 按本次 Cargo 报告取 `island.exe`、`island-preferences.exe` 和 `island-script` 实际链接的 `lua51.dll`。两个 EXE 的 `FileVersion`、`ProductVersion` 来自 workspace，数值版为 `主.次.补丁.0`。
- [第三方声明](third-party.md)按锁定发行依赖图离线生成，缺件或输入变更即失败。
- `dumpbin` 检查 x64 和导入表，按需从正式版 VS 的 `VC\Redist\MSVC\<默认版本>\x64\Microsoft.VC*.CRT` 或指定的正式版 `-RuntimeCab` 随附运行库，保留并验证 Microsoft 签名。发布者须具备对应 VS 版本的再分发许可。UCRT 由 Windows 11 提供。

### 签名与完整性

先对宿主、偏好程序与 LuaJIT 做 SHA-256 Authenticode 签名，逐一验证信任链、指定指纹和时间戳。再生成清单并从 ZIP 回读核对。最后以 SHA-256 创建并签署整个 ZIP 的 Windows 安全目录文件 `.zip.cat`，使选配插件、许可和清单也受签名保护。

- ZIP 根目录的 `manifest.json` 是 UTF-8 对象：`layout: 2` 要求两个同版 EXE，回退时没有 `layout` 字段的旧清单沿用单 EXE 布局。`version` 为 workspace 版本字符串，`target` 为 `x86_64-pc-windows-msvc`，`signer` 为大写证书指纹或 `UNSIGNED`，`sha256` 是从相对路径（如 `lua51.dll`）到 64 位大写十六进制 SHA-256 的映射，覆盖签名后的全部文件，清单自身除外。
- `.zip.sha256` 只有一行：整个 ZIP 的 64 位大写十六进制 SHA-256、两个空格、ZIP 文件名、LF。

### 首装、升级与回退

从可信发布渠道独立取得 ZIP 的 SHA-256、发布证书指纹和对应的仓库提交。随包摘要和清单本身不能证明来源。保留 ZIP 原名和旁置的 `.zip.cat`。从可信仓库检出核实过的提交，使用同版 `scripts/switch-package.ps1` 和 `scripts/test-switch.ps1`；ZIP 的签名目录不覆盖这两个外部脚本。

在 **64 位 Windows PowerShell 5.1** 中从仓库根目录执行下列命令。`-ExecutionPolicy RemoteSigned` 只作用于此次子进程。浏览器下载的脚本或从下载的压缩包解出的脚本可能带 Internet 来源标记（`Zone.Identifier`），此时未签脚本会被拦截。优先使用上述 Git 检出；如须解除标记，先与可信提交逐文件核对，再仅对已确认的脚本使用 `Unblock-File -LiteralPath`。

先在托盘菜单选择「退出 NodeLane Island」。脚本在程序目录外运行，目标父目录须已存在，首装时目标目录须不存在。使用本地卷的盘符和完整长目录名；程序目录不得与 `%APPDATA%\Island` 或 `%LOCALAPPDATA%\Island` 相同或相互包含。脚本按卷比较路径，拒绝 `SUBST` 子目录映射、各级尾点、尾空格、短名别名及路径上的重解析点（如目录联接）。

**首装或升级**：将 `$zip`、`$digest`、`$thumbprint` 设为本次正式包路径、独立取得的摘要和指纹。仅在切换进程成功退出后启动 NodeLane Island。

```powershell
$ps51 = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$target = Join-Path $env:LOCALAPPDATA 'IslandApp'
& $ps51 -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\switch-package.ps1 `
    -Archive $zip -Sha256 $digest -CertificateThumbprint $thumbprint -Destination $target
if ($? -and $LASTEXITCODE -eq 0) { & "$target\island.exe" }
```

脚本先验目录签名和发布者指纹，确认目录仅含一个与 ZIP 同名且 SHA-256 符合预期的条目，再用同一只读流复核 ZIP 摘要并解压。在同卷临时目录核对架构、版本、必需组件、逐文件摘要与签名，校验失败不替换现用版本。切换时先将原目录改名为 `IslandApp.previous-<随机值>`，再将新目录改为原名；第二步失败尝试立即还原。两次改名之间断电时，确认目标目录不存在后可将备份目录手工改回。验证成功后再决定是否删除备份。

**回退**：退出 NodeLane Island，沿用 `$ps51` 和同一 `$target`，改用旧版 ZIP、配套的 `.zip.cat`、旧版摘要和指纹。只切换程序文件，回退不倒退个人数据。跨版本变更 Settings 前，另存配置及相关插件数据。不要把用户文件放入程序目录，也不要混用两版 DLL。

```powershell
& $ps51 -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\switch-package.ps1 `
    -Archive $oldZip -Sha256 $oldDigest -CertificateThumbprint $oldThumbprint -Destination $target
if ($? -and $LASTEXITCODE -eq 0) { & "$target\island.exe" }
```

**临时目录演练**：沿用 `$ps51`，按包类型选择一条命令。省略 `-Previous` 时用同一包演练首装、升级和回退。演练自行计算摘要。仅本地未签验收包可用 `-Unsigned` 代替 `-CertificateThumbprint`，不能覆盖已签安装。

```powershell
# 两个正式包均须配套签名目录，并使用同一发布证书。
& $ps51 -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\test-switch.ps1 `
    -Archive $zip -Previous $oldZip -CertificateThumbprint $thumbprint

# 两个本地未签构建；另测未签目录、篡改和缺件拒收。
& $ps51 -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\test-switch.ps1 `
    -Archive $unsignedZip -Previous $oldUnsignedZip -Unsigned
```

### 数据归属与移除

- 初装只导入 `manifest.json` 列出的选配插件包，核对摘要、签名、兼容性、ID 和版本；已有记录（含已卸载）的 ID 跳过。正式模式只按 `%LOCALAPPDATA%\Island\packages\index.toml` 的安装记录加载受管插件。开发调试见 [`--dev-plugins DIR`](plugin-api/runtime.md)。
- 卸载插件后，安装记录只保留 ID 标记、代次和退役清单，升级或回退宿主不会自动复装。非敏感 Settings、Channel 策略与 Placement 按 ID 保存；[本机凭据](plugin-api/preferences/storage.md)另按签名公钥隔离。
- 保持原路径升级时沿用已启用的自启项。移动前在「[NodeLane Island 插件与偏好 → 岛与环境](design/preferences.md#布局与导航)」关闭开机自启，退出后移动整个目录，再由新副本按需开启。自启项为 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `NodeLane Island` 值，关闭时只移除命令完整匹配当前程序的项。
- 移除 ZIP 版时先关闭自启并退出，删除专用程序目录与不再需要的备份。默认保留[配置、受管插件、Placement、日志及本机凭据](ARCHITECTURE.md#配置与目录)。如需手动清空，先备份用户数据，逐项核对[安装程序的清理范围](#windows-11-x64-安装程序)。

商店、随包初装和本地导入共用[客户端插件检查](design/updates-and-store.md#客户端插件检查)。插件版本独立于宿主版本，以安装记录原子替换为唯一生效点。

### 可复现范围

在相同 PowerShell / .NET 压缩实现下，给定相同的最终文件字节、版本和签名信息，ZIP 可逐字节复现。路径按 `StringComparer.Ordinal` 排序，使用 `/`、固定时间 `2000-01-01 00:00:00` 和固定属性。连续执行两次 `-Unsigned`，比较两次 ZIP 的 SHA-256。此保证只适用于**装配**；重新编译的 MSVC / LuaJIT 产物、构建路径、工具链与 Redist 版本、检出换行符、重新签名及时间戳都可能改变输入。原地更换工具链后需清理对应 `target/<profile>/build/island-luajit` 缓存。

## 发布宿主更新清单

对通过验收的最终 **EXE 安装包**，在 Windows 上用 Python 3.11+、`cryptography` 40+ 运行下列命令。`$key` 指向发布机上单独保管的应用 Ed25519 原始 32 字节种子文件，私钥不入库、不随产物发布。

```powershell
python .\scripts\update-manifest.py --setup .\dist\Island-0.4.1-windows-x64-setup.exe --key $key --notes '更新说明'
```

版本随 workspace 替换。脚本核对安装包文件名、PE 的 `FileVersion` / `ProductVersion`、大小和[内置公钥](../crates/island/update-key.hex)，对最终字节计算 SHA-256，生成同目录的 `latest.json`。当前安装包无 Windows 代码签名；[应用升级协议](design/updates-and-store.md#应用升级)通过独立的 Ed25519 签名校验发布来源与安装包摘要。

先把安装包按原名上传到 `https://island.nodelane.net/releases/<版本>/` 并回读核对大小和摘要，再原子替换 `https://island.nodelane.net/updates/latest.json`。已发布的安装包不原地覆盖。用户操作见[应用升级](design/updates-and-store.md#应用升级)。
