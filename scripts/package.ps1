#requires -version 5.1
<#
.SYNOPSIS
    构建 Reachly 并组装可发给别人的安装包。

.DESCRIPTION
    1. 运行 cargo build --release -p reachly-client（只构建客户端，不做 workspace 全量构建）。
    2. 重建 dist\reachly-<version>\，放入 7 个文件：
       Reachly.exe、安装.cmd、卸载.cmd、install.ps1、uninstall.ps1、README.txt、LICENSE。
    3. 压缩成 dist\reachly-<version>.zip（压缩包根目录就是这 7 个文件，解压即用）。
    4. 打印输出路径与大小。

    包名跟版本走：`-Version` 省略时读 workspace 的 Cargo.toml，产物是
    `reachly-0.2.0\` 与 `reachly-0.2.0.zip`，不再写死里程碑名。

.PARAMETER Version
    版本号；省略时取 `Cargo.toml` 的 `[workspace.package] version`。会与 Reachly.exe 的
    版本资源比对，不一致就报错。

.EXAMPLE
    pwsh -File scripts/package.ps1
    pwsh -File scripts/package.ps1 -Version 0.2.0
#>
[CmdletBinding()]
param(
    [string]$Version = ''
)

$ErrorActionPreference = 'Stop'

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DistDir = Join-Path $RepoRoot 'dist'
$BuildPackage = 'reachly-client'
$BuildExe = Join-Path $RepoRoot 'target\release\Reachly.exe'

# 包名按版本：省略 -Version 时从 workspace manifest 读，避免把里程碑名写死在脚本里。
if ([string]::IsNullOrWhiteSpace($Version)) {
    $manifestPath = Join-Path $RepoRoot 'Cargo.toml'
    $manifest = Get-Content -LiteralPath $manifestPath -Raw
    if ($manifest -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    }
    else {
        throw '无法从 Cargo.toml 读取版本号，请用 -Version 显式指定。'
    }
}
$StageDir = Join-Path $DistDir ('reachly-' + $Version)
$ZipPath = Join-Path $DistDir ('reachly-' + $Version + '.zip')

# 安装包内的 5 个脚本/说明文件（加上 exe 与 LICENSE 共 7 个）。
$InstallerFiles = @('安装.cmd', '卸载.cmd', 'install.ps1', 'uninstall.ps1', 'README.txt')

function Get-NormalizedVersion {
    param([string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) {
        return $null
    }
    $parts = $Text.Trim().Split('.')
    if ($parts.Length -ge 3) {
        return ($parts[0..2] -join '.')
    }
    return $Text.Trim()
}

# 本仓库用 x86_64-pc-windows-gnu 构建；mingw 的 dlltool 不在 PATH 里时 windows crate
# 无法编译。Cargo 通常已经在 PATH 上，这里只补两个标准位置（存在才加），不改变其它路径。
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path -LiteralPath (Join-Path $cargoBin 'cargo.exe')) {
    $env:PATH = $cargoBin + ';' + $env:PATH
}
$mingwBin = 'C:\msys64\mingw64\bin'
if (Test-Path -LiteralPath (Join-Path $mingwBin 'dlltool.exe')) {
    $env:PATH = $mingwBin + ';' + $env:PATH
}

try {
    $Version = Get-NormalizedVersion $Version
    if ([string]::IsNullOrWhiteSpace($Version)) {
        throw '版本号不能为空。'
    }

    # 1. 先检查输入，缺文件时不要浪费一次构建。
    $missing = @()
    if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot 'LICENSE'))) {
        $missing += 'LICENSE'
    }
    foreach ($name in $InstallerFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot ('installer\' + $name)))) {
            $missing += ('installer\' + $name)
        }
    }
    if ($missing.Count -gt 0) {
        throw ('打包失败，缺少文件：' + ($missing -join '、'))
    }

    # 2. 构建。只构建客户端，避免磁盘与时间被 workspace 全量构建吃掉。
    Write-Host ('正在构建 ' + $BuildPackage + '（release）...')
    Push-Location $RepoRoot
    try {
        & cargo build --release -p $BuildPackage
        if ($LASTEXITCODE -ne 0) {
            throw ('cargo build 失败（退出码 ' + $LASTEXITCODE + '）。')
        }
    }
    finally {
        Pop-Location
    }

    if (-not (Test-Path -LiteralPath $BuildExe)) {
        throw ('构建成功但找不到 ' + $BuildExe + '。')
    }

    # 3. 版本必须与构建出来的 exe 一致，否则「应用和功能」里会显示错误的版本。
    $exeVersion = Get-NormalizedVersion (Get-Item -LiteralPath $BuildExe).VersionInfo.ProductVersion
    if ($exeVersion -ne $Version) {
        throw ('Reachly.exe 的版本是 ' + $exeVersion + '，与 -Version ' + $Version + ' 不一致。请更新版本号后重新构建，或传入正确的 -Version。')
    }

    # 4. 重建干净的 dist\reachly-<version>。
    New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
    if (Test-Path -LiteralPath $StageDir) {
        Remove-Item -LiteralPath $StageDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

    Copy-Item -LiteralPath $BuildExe -Destination (Join-Path $StageDir 'Reachly.exe') -Force
    Copy-Item -LiteralPath (Join-Path $RepoRoot 'LICENSE') -Destination $StageDir -Force
    foreach ($name in $InstallerFiles) {
        Copy-Item -LiteralPath (Join-Path $RepoRoot ('installer\' + $name)) -Destination (Join-Path $StageDir $name) -Force
    }

    $stageFiles = @(Get-ChildItem -LiteralPath $StageDir -File)
    if ($stageFiles.Count -ne 7) {
        throw ('安装包目录应有 7 个文件，实际 ' + $stageFiles.Count + ' 个。')
    }

    # 5. 压缩。压缩包根目录直接是这 7 个文件。
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    Compress-Archive -Path (Join-Path $StageDir '*') -DestinationPath $ZipPath -CompressionLevel Optimal

    # 6. 打印结果。
    $zipItem = Get-Item -LiteralPath $ZipPath
    $exeItem = Get-Item -LiteralPath (Join-Path $StageDir 'Reachly.exe')
    Write-Host ''
    Write-Host ('Reachly ' + $Version + ' 打包完成。') -ForegroundColor Green
    Write-Host ('安装包目录：' + $StageDir)
    foreach ($file in $stageFiles) {
        Write-Host ('  ' + $file.Name + '  ' + $file.Length.ToString('N0') + ' 字节')
    }
    Write-Host ('压缩包：' + $ZipPath)
    Write-Host ('  大小：' + $zipItem.Length.ToString('N0') + ' 字节（' + [math]::Round($zipItem.Length / 1MB, 2) + ' MiB）')
    Write-Host ('Reachly.exe：' + $exeItem.Length.ToString('N0') + ' 字节（' + [math]::Round($exeItem.Length / 1MB, 2) + ' MiB）')
    Write-Host '解压 zip 后双击 安装.cmd 即可安装；卸载运行安装目录里的 卸载.cmd。'

    exit 0
}
catch {
    Write-Host ''
    Write-Host ('打包失败：' + $_.Exception.Message) -ForegroundColor Red
    exit 1
}
