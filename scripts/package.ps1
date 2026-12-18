<#
.SYNOPSIS
  TermLink のポータブルzip配布パッケージを作成します。

.DESCRIPTION
  リリースビルド（-SkipBuild で省略可）を行い、単一exeと文書を
  dist\termlink-<version>-windows-x64.zip にまとめ、SHA256を
  同名の .sha256 ファイルへ書き出します。
  GitHub Release への公開はこのスクリプトでは行いません。
  公開手順は docs/distribution.md を参照してください。

.EXAMPLE
  .\scripts\package.ps1
  .\scripts\package.ps1 -SkipBuild -TargetDir target-release
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$TargetDir = "target",
    [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
# cargo writes progress to stderr; do not treat that as a
# PowerShell error. The exit code is checked explicitly below.
if (Get-Variable PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}
$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

if (-not $SkipBuild) {
    $previousPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    cargo build --release --target-dir $TargetDir
    $buildExit = $LASTEXITCODE
    $ErrorActionPreference = $previousPreference
    if ($buildExit -ne 0) { throw "cargo build failed ($buildExit)" }
}

$exe = Join-Path $TargetDir "release\termlink.exe"
if (-not (Test-Path $exe)) { throw "exe not found: $exe" }

$versionLine = & $exe --version
if ($LASTEXITCODE -ne 0) { throw "termlink --version failed ($LASTEXITCODE)" }
if ($versionLine -notmatch '^termlink (\S+)$') {
    throw "unexpected --version output: $versionLine"
}
$version = $Matches[1]

$packageName = "termlink-$version-windows-x64"
$stageRoot = Join-Path $OutDir "stage"
$stage = Join-Path $stageRoot $packageName
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage "docs") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage "scripts") | Out-Null

Copy-Item $exe (Join-Path $stage "termlink.exe")
Copy-Item "README.md" (Join-Path $stage "README.md")
Copy-Item "docs\distribution.md" (Join-Path $stage "docs\distribution.md")
Copy-Item "docs\log-policy.md" (Join-Path $stage "docs\log-policy.md")
Copy-Item "scripts\install.ps1" (Join-Path $stage "scripts\install.ps1")

$zip = Join-Path $OutDir "$packageName.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $stage -DestinationPath $zip

$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLowerInvariant()
$hashFile = "$zip.sha256"
"$hash  $packageName.zip" | Set-Content -Encoding ascii $hashFile

$exeSize = (Get-Item (Join-Path $stage "termlink.exe")).Length
$zipSize = (Get-Item $zip).Length
Write-Host "version : $version"
Write-Host "exe     : $exeSize bytes"
Write-Host "package : $zip ($zipSize bytes)"
Write-Host "sha256  : $hash"
Write-Host "note    : GitHub Release publication is a separate, approved step."
