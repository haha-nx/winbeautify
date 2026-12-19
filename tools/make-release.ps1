<#
.SYNOPSIS
    Build the standalone Windows NSIS installer and its SHA-256 sidecar.

.DESCRIPTION
    Builds `winbeautify.exe` and `beautify_taskbar_tap.dll` in release mode and
    packs `WinBeautify_<version>_x64-setup.exe` + `.sha256` (used for both
    fresh/overwrite installation and in-app silent self-update).

.EXAMPLE
    pwsh tools/make-release.ps1            # -> target/release/dist/
#>
param(
    # Where the installer and sha256 sidecar land (relative to repo root).
    [string]$OutDir = "target/release/dist"
)

$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

$version = (Select-String -Path Cargo.toml -Pattern '^\s*version\s*=\s*"(\d+\.\d+\.\d+)"').Matches[0].Groups[1].Value
$tag = "v$version"
$setupName = "WinBeautify_${version}_x64-setup.exe"

function Resolve-Makensis {
    if ($env:MAKENSIS -and (Test-Path $env:MAKENSIS)) {
        return $env:MAKENSIS
    }
    $cmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }
    $candidates = @(
        (Join-Path $env:LOCALAPPDATA "tauri\NSIS\makensis.exe"),
        "C:\Program Files (x86)\NSIS\makensis.exe",
        "C:\Program Files\NSIS\makensis.exe"
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path $candidate)) {
            return $candidate
        }
    }
    throw "Could not locate makensis.exe. Install NSIS 3.x or set `$env:MAKENSIS."
}

$makensis = Resolve-Makensis

Write-Host "== building winbeautify $tag =="
cargo build --release -p winbeautify -p beautify-taskbar-tap
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

# Stage the runtime payload and font notice so the installer never picks up build noise.
$stage = Join-Path ([IO.Path]::GetTempPath()) "winbeautify-release-$version"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage | Out-Null
Copy-Item "target/release/winbeautify.exe" $stage
Copy-Item "target/release/beautify_taskbar_tap.dll" $stage
Copy-Item "crates/beautify-ui/assets/fonts/NOTICE-MiSans.txt" $stage

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$outAbs = (Resolve-Path $OutDir).Path
$setup = Join-Path $outAbs $setupName

$iconAbs = (Resolve-Path "app/icons/icon.ico").Path
& $makensis `
    /V3 `
    /INPUTCHARSET UTF8 `
    "/DVERSION=$version" `
    "/DBINARY_DIR=$stage" `
    "/DICON_PATH=$iconAbs" `
    "/DOUTPUT_FILE=$setup" `
    "tools\installer.nsi"
if ($LASTEXITCODE -ne 0) { throw "makensis failed with exit code $LASTEXITCODE" }

$setupHash = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -Path "$setup.sha256" -Value "$setupHash  $setupName"

Remove-Item $stage -Recurse -Force

Write-Host ""
Write-Host "发布产物就绪:"
Write-Host "  安装包: $setup"
Write-Host "  校验文件: $setup.sha256 ($setupHash)"
Write-Host "上传以上文件至 GitHub Release (tag $tag) 即可。"
