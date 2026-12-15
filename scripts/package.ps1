#Requires -Version 5.1
[CmdletBinding(DefaultParameterSetName = 'Signed')]
param(
    [Parameter(ParameterSetName = 'Signed')][string]$CertificateThumbprint,
    [Parameter(ParameterSetName = 'Signed')][string]$TimestampUrl,
    [Parameter(ParameterSetName = 'Unsigned')][switch]$Unsigned,
    [switch]$Installer,
    [string]$RuntimeCab,
    [string[]]$Plugins = @()
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem

if ($env:RUSTFLAGS -or $env:CARGO_ENCODED_RUSTFLAGS -or $env:CARGO_BUILD_RUSTFLAGS -or $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS) {
    throw '打包使用固定编译参数，请移除环境中的 Rust 编译参数覆盖。'
}
if (!$Unsigned) {
    if ($CertificateThumbprint -notmatch '^[0-9a-f]{40}$' -or
        !(Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object {
            $_.Thumbprint -eq $CertificateThumbprint -and $_.HasPrivateKey
        })) {
        throw '签名包需要 -CertificateThumbprint 指定当前用户的代码签名证书和私钥。无证书时须显式指定 -Unsigned。'
    }
    if ($TimestampUrl -notmatch '^https?://\S+$') { throw '请用 -TimestampUrl 指定 RFC 3161 时间戳服务。' }
}

function Sign-ReleaseFile($Path) {
    # /sha1 只选择证书；文件和时间戳均用 SHA-256。时间戳警告也阻止发布。
    & $signTool sign /sha1 $CertificateThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $Path
    if ($LASTEXITCODE) { throw "签名失败：$Path" }
    & $signTool verify /pa /tw /sha1 $CertificateThumbprint $Path
    if ($LASTEXITCODE) { throw "验签失败：$Path" }
}

function Copy-RequiredCrt($Path) {
    $headers = & $dumpbin /nologo /headers /dependents $Path
    if ($LASTEXITCODE -or !($headers -match '^\s*8664\s+.*\(x64\)')) { throw "不是 x64 PE：$Path" }
    # 递归收齐导入表中的动态 CRT；UCRT 由 Windows 11 提供，绝不从系统目录或 PATH 拾取 DLL。
    foreach ($line in $headers) {
        if ($line -notmatch '^\s+((?:vcruntime|msvcp|concrt|vccorlib|vcomp)\d+\w*\.dll)\s*$') { continue }
        $name = $Matches[1].ToLowerInvariant()
        if ($files.Contains($name)) { continue }
        $dest = Join-Path $stage $name
        if ($RuntimeCab) {
            & "$env:SystemRoot\System32\expand.exe" $runtime "-F:${name}_amd64" $work | Out-Null
            if ($LASTEXITCODE) { throw "无法提取 VC++ 运行库：$name" }
            [IO.File]::Move("$work\${name}_amd64", $dest)
        } else {
            [IO.File]::Copy((Join-Path $crt $name), $dest)
        }
        & $signTool verify /pa /r Microsoft $dest
        if ($LASTEXITCODE) { throw "VC++ 运行库验签失败：$name" }
        $files.Add($name)
        Copy-RequiredCrt $dest
    }
}

function Write-BundleZip($Path, $Hashes) {
    $archive = [IO.Compression.ZipFile]::Open($Path, 'Create')
    try {
        foreach ($name in $files) {
            # ZIP 存储本地墙上时间；固定日期、属性和条目顺序，忽略工作区时间与权限。
            $entry = $archive.CreateEntry($name, 'Optimal')
            $entry.LastWriteTime = [DateTimeOffset]::new(2000, 1, 1, 0, 0, 0, [TimeSpan]::Zero)
            $entry.ExternalAttributes = 0
            $output = $entry.Open()
            $source = [IO.File]::OpenRead((Join-Path $stage $name))
            try { $source.CopyTo($output) } finally { $source.Dispose(); $output.Dispose() }
        }
    } finally { $archive.Dispose() }

    # 回读真实 ZIP，避免把缺项或与清单不一致的字节交给签名步骤。
    $archive = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        if ($archive.Entries.Count -ne $files.Count) { throw 'ZIP 文件数不符。' }
        foreach ($name in $files) {
            $stream = $archive.GetEntry($name).Open()
            try { $hash = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash } finally { $stream.Dispose() }
            if ($hash -ne $Hashes[$name]) { throw "ZIP 内文件校验失败：$name" }
        }
    } finally { $archive.Dispose() }
}

$root = Split-Path $PSScriptRoot
$dist = Join-Path $root 'dist'
$work = Join-Path $dist ([guid]::NewGuid().ToString())
$stage = Join-Path $work 'payload'
$notices = Join-Path $PSScriptRoot 'notices.ps1'
if (!(Test-Path -LiteralPath $notices -PathType Leaf)) { throw "缺少许可生成脚本：$notices" }
if ($RuntimeCab) { $RuntimeCab = (Get-Item -LiteralPath $RuntimeCab).FullName }
if ($Installer) {
    $inno = "${env:ProgramFiles(x86)}\Inno Setup 6"
    $iscc = (Get-Item -LiteralPath "$inno\ISCC.exe").FullName
    $language = "$inno\Languages\ChineseSimplified.isl"
    if (!(Test-Path -LiteralPath $language)) { $language = (Get-Item "$dist\ChineseSimplified.isl").FullName }
}

# 在切到仓库根之前按调用方目录解析；不展开通配符，也不扫描插件目录。
$pluginPaths = @(foreach ($path in $Plugins) {
    $item = Get-Item -LiteralPath $path -Force
    if ($item -isnot [IO.FileInfo] -or $item.Extension -ne '.island' -or !$item.Length) {
        throw "请选择非空的 .island 文件：$path"
    }
    $item.FullName
})

Push-Location -LiteralPath $root
$encoding = [Console]::OutputEncoding
$linkFlags = $env:_LINK_
$packaging = $env:ISLAND_PACKAGING
try {
    # Windows PowerShell 默认按 OEM 代码页解码，而 Cargo 总是输出 UTF-8 路径。
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    # 正式包只取正式版 Redist，避免已安装的 Insiders 抢占正式工具链。
    $vsArgs = @('-utf8', '-latest', '-products', '*', '-requires', 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64', '-property', 'installationPath')
    $vs = & $vswhere @vsArgs
    if (!$vs -and $Unsigned -and (!$Installer -or $RuntimeCab)) { $vs = & $vswhere @vsArgs -prerelease }
    if (!$vs -or $LASTEXITCODE) { throw '未找到适用的 Visual Studio x64 C++ 工具；正式包须使用正式版 Redist。' }
    $tools = (Get-Content "$vs\VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt" -Raw).Trim()
    $dumpbin = "$vs\VC\Tools\MSVC\$tools\bin\Hostx64\x64\dumpbin.exe"
    $kits = Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' KitsRoot10
    $signTool = Get-Item (Join-Path $kits 'bin\*\x64\signtool.exe') |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1 -ExpandProperty FullName
    [void][IO.Directory]::CreateDirectory($stage)
    if ($RuntimeCab) {
        # 编译器与再分发包分开安装时，只从已审计的正式版 x64 Redist 提取所需 DLL。
        $runtime = Join-Path $work 'runtime.cab'
        [IO.File]::Copy($RuntimeCab, $runtime)
        if ((Get-FileHash $runtime).Hash -ne '6E8EE73933678C55973E83366E48E948B394C7A36743A36B7224C95DE979B13F') {
            throw '需要 VC++ 14.51.36247 x64 正式版 vcRuntimeMinimum_amd64\cab1.cab。'
        }
        & $signTool verify /pa /r Microsoft $runtime
        if ($LASTEXITCODE) { throw 'VC++ 运行库 CAB 验签失败。' }
    } else {
        $redist = (Get-Content "$vs\VC\Auxiliary\Build\Microsoft.VCRedistVersion.default.txt" -Raw).Trim()
        $crt = (Get-Item "$vs\VC\Redist\MSVC\$redist\x64\Microsoft.VC*.CRT").FullName
    }

    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE) { throw '无法读取 workspace 版本。' }
    $product = $metadata.packages | Where-Object name -eq 'island'
    $preferences = $metadata.packages | Where-Object name -eq 'island-preferences'
    $version = $product.version
    $scriptId = ($metadata.packages | Where-Object name -eq 'island-script').id
    # 固定最终 rustc 参数，路径含空格也作为单个参数。PDB 仍保留在构建机，PE 只记录文件名。
    $env:ISLAND_PACKAGING = '1'
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        "--remap-path-prefix=$env:USERPROFILE=/build"
        "--remap-path-prefix=$root=/island"
    ) -join [char]31
    $env:_LINK_ = "$linkFlags /PDBALTPATH:%_PDB%"
    # 选了随包插件才构建校验工具，与宿主共用本次构建的版本和编译参数。
    $extraTargets = @()
    if ($pluginPaths.Count) { $extraTargets = '--bin', 'island-cli' }
    $messages = cargo build --release --locked --message-format=json-render-diagnostics -p island -p island-preferences --bin island --bin island-preferences @extraTargets
    if ($LASTEXITCODE) { throw '生产构建失败。' }

    # 只认本次构建报告（包括 Cargo 判定可复用的产物），不扫描输出目录或 PATH。
    $binaries = @{}
    foreach ($message in ($messages | ConvertFrom-Json)) {
        if ($message.reason -eq 'compiler-artifact') {
            if ($message.features -contains 'dev-tools') { throw "生产构建启用了 dev-tools：$($message.package_id)" }
            if ($message.target.name -in 'island', 'island-preferences', 'island-cli', 'island_script', 'island_win' -and $message.profile.debug_assertions) {
                throw "生产构建启用了调试断言及开发入口：$($message.package_id)"
            }
            if ($message.package_id -cin @($product.id, $preferences.id) -and $message.target.kind -contains 'bin') {
                $binaries["$($message.target.name).exe"] = $message.executable
            }
        } elseif ($message.reason -eq 'build-script-executed' -and $message.package_id -eq $scriptId) {
            # 取 island-script 实际链接的那份 LuaJIT，而非上回运行留在宿主旁的副本。
            $link = @($message.linked_paths -match '^native=')
            if ($link.Count -ne 1) { throw '无法唯一确定 LuaJIT 链接目录。' }
            $binaries['lua51.dll'] = Join-Path $link[0].Substring(7) 'lua51.dll'
        }
    }
    foreach ($name in 'island.exe', 'island-preferences.exe') {
        if (!$binaries[$name]) { throw "Cargo 未报告产物：$name" }
        $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($binaries[$name])
        if ($info.FileVersion -cne $version -or $info.ProductVersion -cne $version) { throw "$name 版本应为 $version。" }
    }

    $files = [Collections.Generic.List[string]]::new()
    $verified = @{}
    if ($pluginPaths.Count) {
        $cli = $binaries['island-cli.exe']
        if (!$cli) { throw 'Cargo 未报告产物：island-cli.exe' }
        [void][IO.Directory]::CreateDirectory("$stage\plugins")
        $ids = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        # 验签和兼容性由 CLI 负责；其标准输出只能是一个可直接作路径末段的规范文件名。
        $number = '(?:0|[1-9][0-9]{0,9})'
        $pluginName = "\A([a-z0-9]+(?:-[a-z0-9]+)*)-$number\.$number\.$number\.island\z"
        $pending = "$work\verify.island"
        foreach ($path in $pluginPaths) {
            # 只验暂存副本。持有只读句柄到摘要生成，ZIP 回读时再与这份已验字节比对。
            [IO.File]::Copy($path, $pending)
            $stream = [IO.File]::OpenRead($pending)
            try {
                $result = @(& $cli verify $pending)
                if ($LASTEXITCODE -ne 0 -or $result.Count -ne 1 -or $result[0] -cnotmatch $pluginName) {
                    throw "随包插件校验失败或未返回规范文件名：$path"
                }
                if (!$ids.Add($Matches[1])) { throw "随包插件 ID 重复：$($Matches[1])" }
                $name = "plugins/$($result[0])"
                $verified[$name] = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
            } finally { $stream.Dispose() }
            [IO.File]::Move($pending, (Join-Path $stage $name))
            $files.Add($name)
        }
    }

    & $notices -OutputFile "$stage\THIRD-PARTY-NOTICES.txt"
    if (!$? -or !(Get-Item -LiteralPath "$stage\THIRD-PARTY-NOTICES.txt").Length) { throw '第三方许可生成失败或为空。' }
    $files.Add('THIRD-PARTY-NOTICES.txt')

    foreach ($name in 'island.exe', 'island-preferences.exe', 'lua51.dll') {
        $dest = Join-Path $stage $name
        if (!$binaries[$name]) { throw "Cargo 未报告产物：$name" }
        [IO.File]::Copy($binaries[$name], $dest)
        Copy-RequiredCrt $dest
        if (!$Unsigned) { Sign-ReleaseFile $dest }
        $files.Add($name)
    }

    # 签名会改变 PE 字节。清单只覆盖最终载荷，不自列；ZIP 整体由外部目录文件签名。
    $hashes = [ordered]@{}
    $files.Sort([StringComparer]::Ordinal)
    foreach ($name in $files) {
        $hashes[$name] = if ($verified.ContainsKey($name)) { $verified[$name] }
                         else { (Get-FileHash -LiteralPath (Join-Path $stage $name) -Algorithm SHA256).Hash }
    }
    $manifest = [ordered]@{
        layout = 2
        version = $version
        target = 'x86_64-pc-windows-msvc'
        signer = if ($Unsigned) { 'UNSIGNED' } else { $CertificateThumbprint.ToUpperInvariant() }
        sha256 = $hashes
    }
    [IO.File]::WriteAllText("$stage\manifest.json", ($manifest | ConvertTo-Json -Depth 3) + "`n")
    $hashes['manifest.json'] = (Get-FileHash -LiteralPath "$stage\manifest.json" -Algorithm SHA256).Hash
    $files.Add('manifest.json')
    $files.Sort([StringComparer]::Ordinal)
    $stem = "Island-$version-windows-x64"
    if ($Unsigned) { $stem += '-UNSIGNED' }
    $zip = Join-Path $work "$stem.zip"
    Write-BundleZip $zip $hashes
    if (!$Unsigned) {
        New-FileCatalog -Path $zip -CatalogFilePath "$zip.cat" -CatalogVersion 2.0 | Out-Null
        Sign-ReleaseFile "$zip.cat"
        if ((Test-FileCatalog -Path $zip -CatalogFilePath "$zip.cat") -ne 'Valid') { throw '签名目录与 ZIP 不匹配。' }
    }
    $digest = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    [IO.File]::WriteAllText("$zip.sha256", "$digest  $stem.zip`n")
    if ($Installer) {
        $setup = "Island-$version-windows-x64-setup"
        & $iscc /Q "/O$work" "/F$setup" "/DVersion=$version" "/DPayload=$stage" "/DChinese=$language" "$PSScriptRoot\island.iss"
        if ($LASTEXITCODE) { throw '生成安装程序失败。' }
        $exe = "$work\$setup.exe"
        if (!$Unsigned) { Sign-ReleaseFile $exe }
        $hash = (Get-FileHash -LiteralPath $exe).Hash
        [IO.File]::WriteAllText("$exe.sha256", "$hash  $setup.exe`n")
        Move-Item -LiteralPath "$exe.sha256", $exe -Destination $dist -Force
        Write-Output "$hash  $dist\$setup.exe"
    }
    if (!$Unsigned) { Move-Item -LiteralPath "$zip.cat" -Destination $dist -Force }
    Move-Item -LiteralPath "$zip.sha256", $zip -Destination $dist -Force
    Write-Output "$digest  $dist\$stem.zip"
} finally {
    $env:_LINK_ = $linkFlags
    $env:ISLAND_PACKAGING = $packaging
    $env:CARGO_ENCODED_RUSTFLAGS = $null
    [Console]::OutputEncoding = $encoding
    Pop-Location
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Force -Recurse }
}
