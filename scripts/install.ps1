<#
.SYNOPSIS
  TermLink を安定配置へ導入・更新します。

.DESCRIPTION
  既定の配置先は %LOCALAPPDATA%\TermLink\bin\termlink.exe です。
  hook定義はexeの絶対パスを含むため、配置先を固定すると
  定義が変わらない限り更新時に再信頼が不要になります。

  配置先のexeが実行中の場合は、既定では何もせず終了します。
  GUIは手動で閉じてください。Coreだけが動いている場合は
  -StopCore を付けるとCoreプロセスを停止してから更新します。
  Coreを止めるとCore所有の人間用セッションは終了します。
  実行中のCodexコマンドはProxy経由で継続し、Core不達時は
  ファイル観測へ縮退します（fail-open）。

  既存exeは termlink.exe.bak-<日時> へ控えてから上書きします。

.EXAMPLE
  .\scripts\install.ps1
  .\scripts\install.ps1 -SourceExe .\termlink.exe -StopCore
#>
[CmdletBinding()]
param(
    [string]$SourceExe = "",
    [string]$InstallDir = "",
    [switch]$StopCore
)

$ErrorActionPreference = "Stop"

if (-not $SourceExe) {
    $candidates = @(
        (Join-Path $PSScriptRoot "..\termlink.exe"),
        (Join-Path (Get-Location) "termlink.exe"),
        (Join-Path $PSScriptRoot "..\target\release\termlink.exe")
    )
    $SourceExe = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $SourceExe) {
        throw "source exe not found. Pass -SourceExe <path>."
    }
}
if (-not (Test-Path $SourceExe)) { throw "source exe not found: $SourceExe" }
$SourceExe = (Resolve-Path $SourceExe).Path

if (-not $InstallDir) {
    if (-not $env:LOCALAPPDATA) { throw "LOCALAPPDATA is not set. Pass -InstallDir." }
    $InstallDir = Join-Path $env:LOCALAPPDATA "TermLink\bin"
}
$target = Join-Path $InstallDir "termlink.exe"

if ($SourceExe -eq $target) {
    Write-Host "already installed at $target"
    & $target --version
    return
}

$running = @()
if (Test-Path $target) {
    $running = @(Get-CimInstance Win32_Process -Filter "Name = 'termlink.exe'" |
        Where-Object { $_.ExecutablePath -eq $target })
}
$coreProcs = @($running | Where-Object { $_.CommandLine -match '(^|\s)core(\s|$)' })
$otherProcs = @($running | Where-Object { $_.CommandLine -notmatch '(^|\s)core(\s|$)' })

if ($otherProcs.Count -gt 0) {
    $ids = ($otherProcs | ForEach-Object { $_.ProcessId }) -join ", "
    throw "TermLink GUI/proxy is running from the install path (PID: $ids). Close it and retry. Nothing was changed."
}
if ($coreProcs.Count -gt 0) {
    if (-not $StopCore) {
        $ids = ($coreProcs | ForEach-Object { $_.ProcessId }) -join ", "
        throw "TermLink Core is running (PID: $ids). Retry with -StopCore, or wait for it to exit. Nothing was changed."
    }
    Write-Host "stopping Core (human sessions owned by Core will end)..."
    foreach ($proc in $coreProcs) {
        Stop-Process -Id $proc.ProcessId -Force
    }
    Start-Sleep -Milliseconds 500
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if (Test-Path $target) {
    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $backup = "$target.bak-$stamp"
    Copy-Item $target $backup
    Write-Host "backup  : $backup"
}
Copy-Item $SourceExe $target -Force

$versionLine = & $target --version
if ($LASTEXITCODE -ne 0) { throw "installed exe failed --version ($LASTEXITCODE)" }
Write-Host "installed: $target"
Write-Host "version  : $versionLine"
Write-Host "next     : start the GUI, then register hooks per project from the Codex menu."
Write-Host "           Same-path overwrite keeps the hook definition unchanged,"
Write-Host "           so re-trust is not needed unless the definition itself changed."
