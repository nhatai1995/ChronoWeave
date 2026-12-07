<#
.SYNOPSIS
    ChronoWeave Pro CLI installer for Windows (SHA256-verified, PowerShell 5.1 & 7+).

.EXAMPLE
    irm https://chronoweave.devry.online/install-pro.ps1 | iex

.EXAMPLE
    .\install-pro.ps1 -Version v0.1.2 -InstallDir "$env:LOCALAPPDATA\ChronoWeave\bin"
#>
param(
    [string]$Version = "latest",
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "ChronoWeave\bin"),
    [string]$Repo = "nhatai1995/ChronoWeave-Releases",
    [string]$FromDir = "",
    [switch]$DryRun,
    [switch]$NoPathUpdate
)

& {
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $ProgressPreference = "SilentlyContinue"

    $currentProto = [int][Net.ServicePointManager]::SecurityProtocol
    if ($currentProto -ne 0 -and ($currentProto -band [int][Net.SecurityProtocolType]::Tls12) -eq 0) {
        [Net.ServicePointManager]::SecurityProtocol = (
            [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        )
    }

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
    $ResolvedVersion = $Version

    if ($ResolvedVersion -eq "latest") {
        if ($FromDir) {
            throw "-Version <vX.Y.Z> is required when using -FromDir"
        }
        if ($DryRun) {
            Write-Output "[dry-run] repo=$Repo target=$Target version=latest install_dir=$InstallDir"
            return
        }
        $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
        $release = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "chronoweave-pro-installer" }
        if (-not $release.tag_name) {
            throw "Could not resolve latest release tag from $apiUrl"
        }
        $ResolvedVersion = [string]$release.tag_name
    }

    $Archive = "chronoweave-pro-$ResolvedVersion-$Target.zip"
    $BaseUrl = "https://github.com/$Repo/releases/download/$ResolvedVersion"

    if ($DryRun) {
        Write-Output "[dry-run] version=$ResolvedVersion target=$Target archive=$Archive install_dir=$InstallDir"
        if ($FromDir) {
            Write-Output "[dry-run] source=$(Join-Path $FromDir $Archive)"
        } else {
            Write-Output "[dry-run] url=$BaseUrl/$Archive"
        }
        return
    }

    $TmpDir = Join-Path ([IO.Path]::GetTempPath()) ("cw-pro-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

    try {
        $ArchivePath = Join-Path $TmpDir $Archive
        $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

        if ($FromDir) {
            Copy-Item -Force (Join-Path $FromDir $Archive) $ArchivePath
            Copy-Item -Force (Join-Path $FromDir "SHA256SUMS.txt") $SumsPath
        } else {
            Write-Output "Downloading $Archive..."
            Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -Headers @{ "User-Agent" = "chronoweave-pro-installer" }
            Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -Headers @{ "User-Agent" = "chronoweave-pro-installer" }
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

        $BinName = "cw-pro.exe"
        $SrcBin = Join-Path $ExtractDir $BinName
        if (-not (Test-Path $SrcBin)) {
            throw "Expected binary '$BinName' missing from archive $Archive"
        }

        New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

        Get-ChildItem -Path $InstallDir -File -ErrorAction SilentlyContinue | Where-Object {
            $_.Name -match '^cw-pro\.exe\.old(\.[0-9a-f]{6})?$' -or
            $_.Name -eq '.cw-pro.exe.new'
        } | ForEach-Object {
            Remove-Item -Force $_.FullName -ErrorAction SilentlyContinue
        }

        $DestBin = Join-Path $InstallDir $BinName
        $StagedBin = Join-Path $InstallDir (".$BinName.new")
        Copy-Item -Force $SrcBin $StagedBin

        $OldBin = $null
        try {
            if (Test-Path $DestBin) {
                $OldBin = Join-Path $InstallDir "$BinName.old"
                if (Test-Path $OldBin) {
                    $OldBin = Join-Path $InstallDir ("$BinName.old." + [Guid]::NewGuid().ToString("N").Substring(0, 6))
                }
                Move-Item -Force $DestBin $OldBin -ErrorAction Stop
            }
            Move-Item -Force $StagedBin $DestBin -ErrorAction Stop
        } catch {
            if ($OldBin -and (Test-Path $OldBin) -and -not (Test-Path $DestBin)) {
                Move-Item -Force $OldBin $DestBin -ErrorAction SilentlyContinue
            }
            if (Test-Path $StagedBin) {
                Remove-Item -Force $StagedBin -ErrorAction SilentlyContinue
            }
            throw
        }

        if ($OldBin -and (Test-Path $OldBin)) {
            Remove-Item -Force $OldBin -ErrorAction SilentlyContinue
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
                Write-Output "Added $InstallDir to your User PATH."
            }

            $procEntries = ($env:Path -split ';') | Where-Object { $_ -ne '' }
            $inProc = $false
            foreach ($entry in $procEntries) {
                if ($entry.TrimEnd('\').Equals($InstallDir.TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase)) {
                    $inProc = $true
                    break
                }
            }
            if (-not $inProc) {
                $env:Path = "$InstallDir;$env:Path"
            }
        }

        Write-Output "Installed ChronoWeave Pro ($ResolvedVersion) into $InstallDir"
        Write-Output ""
        Write-Output "Next steps to activate your offline license:"
        Write-Output "  1. Verify binary: cw-pro version"
        Write-Output "  2. Save license.json to: $env:LOCALAPPDATA\ChronoWeave\pro\license.json"
        Write-Output "  3. Verify license: cw-pro license verify path\to\license.json"
        Write-Output "  4. Check status:   cw-pro license status"
    }
    finally {
        if (Test-Path $TmpDir) {
            Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
        }
    }
}
