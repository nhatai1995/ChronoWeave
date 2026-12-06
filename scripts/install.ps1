<#
.SYNOPSIS
    ChronoWeave installer for Windows (SHA256-verified, PowerShell 5.1 & 7+).

.EXAMPLE
    irm https://github.com/nhatai1995/ChronoWeave/releases/latest/download/install.ps1 | iex

.EXAMPLE
    .\scripts\install.ps1 -Version v0.5.0 -InstallDir "$env:LOCALAPPDATA\ChronoWeave\bin"
#>
param(
    [string]$Version = "latest",
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "ChronoWeave\bin"),
    [string]$Repo = "nhatai1995/ChronoWeave",
    [string]$FromDir = "",
    [switch]$DryRun,
    [switch]$NoPathUpdate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Get-Sha256Hex {
    param([string]$Path)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $bytes = $sha.ComputeHash($stream)
        return [System.BitConverter]::ToString($bytes).Replace("-", "").ToLowerInvariant()
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
}

$Target = "x86_64-pc-windows-msvc"

if ($Version -eq "latest") {
    if ($FromDir) {
        throw "-Version <vX.Y.Z> is required when using -FromDir"
    }
    if ($DryRun) {
        Write-Output "[dry-run] repo=$Repo target=$Target version=latest install_dir=$InstallDir"
        exit 0
    }
    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    $release = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "chronoweave-installer" }
    if (-not $release.tag_name) {
        throw "Could not resolve latest release tag from $apiUrl"
    }
    $Version = [string]$release.tag_name
}

$Archive = "chronoweave-$Version-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Version"

if ($DryRun) {
    Write-Output "[dry-run] version=$Version target=$Target archive=$Archive install_dir=$InstallDir"
    if ($FromDir) {
        Write-Output "[dry-run] source=$(Join-Path $FromDir $Archive)"
    } else {
        Write-Output "[dry-run] url=$BaseUrl/$Archive"
    }
    exit 0
}

$TmpDir = Join-Path ([IO.Path]::GetTempPath()) ("cw-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

    if ($FromDir) {
        Copy-Item -Force (Join-Path $FromDir $Archive) $ArchivePath
        Copy-Item -Force (Join-Path $FromDir "SHA256SUMS.txt") $SumsPath
    } else {
        Write-Output "Downloading $Archive..."
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -Headers @{ "User-Agent" = "chronoweave-installer" }
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -Headers @{ "User-Agent" = "chronoweave-installer" }
    }

    $ExpectedSha = $null
    foreach ($line in [System.IO.File]::ReadAllLines($SumsPath)) {
        if ([string]::IsNullOrWhiteSpace($line)) {
            continue
        }
        $cleanLine = $line.TrimStart([char]0xFEFF)
        if ($cleanLine -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2].Trim() -eq $Archive) {
                $ExpectedSha = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }

    if (-not $ExpectedSha) {
        throw "Checksum entry for $Archive not found in SHA256SUMS.txt"
    }

    $ActualSha = Get-Sha256Hex -Path $ArchivePath
    if ($ExpectedSha -ne $ActualSha) {
        throw "SHA256 mismatch for $Archive (expected $ExpectedSha, got $ActualSha)"
    }
    Write-Output "Verified SHA256: $ActualSha"

    $ExtractDir = Join-Path $TmpDir "extract"
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::ExtractToDirectory($ArchivePath, $ExtractDir)

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

    $ExistingCw = Join-Path $InstallDir "cw.exe"
    if (Test-Path $ExistingCw) {
        try {
            & $ExistingCw daemon stop 2>$null | Out-Null
        } catch {
            # Best-effort stop before upgrading binaries.
        }
    }

    foreach ($bin in @("cw.exe", "chronoweave-daemon.exe", "chronoweave-mcp.exe")) {
        $src = Join-Path $ExtractDir $bin
        if (-not (Test-Path $src)) {
            throw "Expected binary '$bin' missing from archive $Archive"
        }
        Copy-Item -Force $src (Join-Path $InstallDir $bin)
    }

    if (-not $NoPathUpdate) {
        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = @()
        if ($userPath) {
            $entries = $userPath -split ';' | Where-Object { $_ -ne '' }
        }
        $alreadyInPath = $false
        foreach ($entry in $entries) {
            if ($entry.TrimEnd('\').Equals($InstallDir.TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase)) {
                $alreadyInPath = $true
                break
            }
        }
        if (-not $alreadyInPath) {
            $newPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
            [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
            Write-Output "Added $InstallDir to your User PATH (restart terminal to take effect)."
        }
    }

    Write-Output "Installed ChronoWeave ($Version) into $InstallDir"
    Write-Output ""
    Write-Output "Next steps:"
    Write-Output "  cw version"
    Write-Output "  cw init; cw setup"
}
finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
    }
}
