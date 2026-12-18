<#
.SYNOPSIS
    Extract release notes for a specific version from CHANGELOG.md.

.DESCRIPTION
    Reads the matching `## [X.Y.Z]` section from CHANGELOG.md, appends standard
    WinBeautify download guidance (plus SHA-256 checksums if `-DistDir` is supplied),
    and writes UTF-8 (no BOM) output or prints to stdout.
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [string]$ChangelogPath = "CHANGELOG.md",
    [string]$DistDir = "",
    [string]$OutFile = ""
)

$ErrorActionPreference = "Stop"
$ver = $Version.Trim().TrimStart('v')
if ($ver -notmatch '^\d+\.\d+\.\d+$') {
    throw "Invalid semantic version '$Version' (expected X.Y.Z or vX.Y.Z)"
}
if (-not (Test-Path $ChangelogPath)) {
    throw "Changelog file not found: $ChangelogPath"
}

$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$lines = [System.IO.File]::ReadAllLines((Resolve-Path $ChangelogPath).Path, $utf8NoBom)

$inSection = $false
$sectionLines = [System.Collections.Generic.List[string]]::new()
foreach ($line in $lines) {
    if ($line -match '^##\s+\[?v?(\d+\.\d+\.\d+)\]?(?:\s|$|-)') {
        $foundVer = $Matches[1]
        if ($inSection) {
            break
        }
        if ($foundVer -eq $ver) {
            $inSection = $true
            continue
        }
    } elseif ($inSection) {
        $sectionLines.Add($line)
    }
}

if (-not $inSection) {
    throw "Version [$ver] not found in $ChangelogPath"
}

$body = ($sectionLines -join "`n").Trim()
if ([string]::IsNullOrWhiteSpace($body)) {
    throw "Changelog section [$ver] in $ChangelogPath is empty"
}

$setupName = "WinBeautify_${ver}_x64-setup.exe"
$zipName = "WinBeautify-v${ver}-x64.zip"

$notes = @"
$body

## 下载说明

- **首次安装 / 覆盖安装**：下载 ``$setupName``
- **应用内自更新**：用于软件自动检测/单次重启更新（``$zipName`` + ``.sha256``）
"@

if ($DistDir -and (Test-Path $DistDir)) {
    $checksumLines = [System.Collections.Generic.List[string]]::new()
    foreach ($asset in @($setupName, $zipName)) {
        $shaFile = Join-Path $DistDir "$asset.sha256"
        if (Test-Path $shaFile) {
            $raw = ([System.IO.File]::ReadAllText((Resolve-Path $shaFile).Path, $utf8NoBom)).Trim()
            if ($raw) {
                $checksumLines.Add($raw)
            }
        }
    }
    if ($checksumLines.Count -gt 0) {
        $notes += "`n`n## 校验信息 (SHA-256)`n`n``````text`n$($checksumLines -join "`n")`n``````"
    }
}

$notes = $notes.TrimEnd() + "`n"
if ($OutFile) {
    $parent = Split-Path -Parent $OutFile
    if ($parent -and -not (Test-Path $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    [System.IO.File]::WriteAllText($OutFile, $notes, $utf8NoBom)
} else {
    Write-Output $notes
}
