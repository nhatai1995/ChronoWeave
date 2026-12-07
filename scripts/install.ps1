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

# Isolate strict mode, preferences, and helper functions so `irm ... | iex`
# never leaks shell settings into the caller's PowerShell session.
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

    function Invoke-NativeQuiet {
        param(
            [string]$Exe,
            [string[]]$Arguments
        )
        $prevErr = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            $out = & $Exe @Arguments 2>$null
            $code = $LASTEXITCODE
            return @{ Output = $out; ExitCode = $code }
        } finally {
            $ErrorActionPreference = $prevErr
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
        $release = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "chronoweave-installer" }
        if (-not $release.tag_name) {
            throw "Could not resolve latest release tag from $apiUrl"
        }
        $ResolvedVersion = [string]$release.tag_name
    }

    $Archive = "chronoweave-$ResolvedVersion-$Target.zip"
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

        $Bins = @("cw.exe", "chronoweave-daemon.exe", "chronoweave-mcp.exe")
        foreach ($bin in $Bins) {
            $src = Join-Path $ExtractDir $bin
            if (-not (Test-Path $src)) {
                throw "Expected binary '$bin' missing from archive $Archive"
            }
        }

        New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

        # Clean up leftover .old / .new files belonging strictly to ChronoWeave binaries.
        Get-ChildItem -Path $InstallDir -File -ErrorAction SilentlyContinue | Where-Object {
            $_.Name -match '^(cw|chronoweave-daemon|chronoweave-mcp)\.exe\.old(\.[0-9a-f]{6})?$' -or
            $_.Name -match '^\.(cw|chronoweave-daemon|chronoweave-mcp)\.exe\.new$'
        } | ForEach-Object {
            Remove-Item -Force $_.FullName -ErrorAction SilentlyContinue
        }

        $WasDaemonRunning = $false
        $ExistingCw = Join-Path $InstallDir "cw.exe"
        if (Test-Path $ExistingCw) {
            try {
                $statusRes = Invoke-NativeQuiet -Exe $ExistingCw -Arguments @("daemon", "status")
                if (($statusRes.Output -join "`n") -match '(?m)^status=running\b') {
                    $WasDaemonRunning = $true
                }
            } catch {
                $WasDaemonRunning = $false
            }
            if ($WasDaemonRunning) {
                try {
                    $null = Invoke-NativeQuiet -Exe $ExistingCw -Arguments @("daemon", "stop")
                } catch {
                    # Best-effort stop before upgrading binaries.
                }
                Start-Sleep -Milliseconds 300
            }
        }

        # Stage all binaries inside $InstallDir first, then move existing binaries to *.old
        # before placing the new ones (full transactional rollback on any failure).
        $StagedBins = @{}
        foreach ($bin in $Bins) {
            $src = Join-Path $ExtractDir $bin
            $staged = Join-Path $InstallDir (".$bin.new")
            Copy-Item -Force $src $staged
            $StagedBins[$bin] = $staged
        }

        $BackedUp = @{}
        $PlacedBins = New-Object System.Collections.Generic.List[string]
        $KeptOld = New-Object System.Collections.Generic.List[string]

        try {
            foreach ($bin in $Bins) {
                $dest = Join-Path $InstallDir $bin
                $staged = $StagedBins[$bin]
                if (Test-Path $dest) {
                    $oldPath = Join-Path $InstallDir ("$bin.old")
                    if (Test-Path $oldPath) {
                        $oldPath = Join-Path $InstallDir ("$bin.old." + [Guid]::NewGuid().ToString("N").Substring(0, 6))
                    }
                    Move-Item -Force $dest $oldPath -ErrorAction Stop
                    $BackedUp[$bin] = $oldPath
                }
                Move-Item -Force $staged $dest -ErrorAction Stop
                $PlacedBins.Add($bin)
            }
        } catch {
            foreach ($bin in $PlacedBins) {
                $dest = Join-Path $InstallDir $bin
                Remove-Item -Force $dest -ErrorAction SilentlyContinue
            }
            foreach ($bin in $BackedUp.Keys) {
                $dest = Join-Path $InstallDir $bin
                if (Test-Path $BackedUp[$bin]) {
                    Move-Item -Force $BackedUp[$bin] $dest -ErrorAction SilentlyContinue
                }
            }
            foreach ($bin in $Bins) {
                $staged = $StagedBins[$bin]
                if (Test-Path $staged) {
                    Remove-Item -Force $staged -ErrorAction SilentlyContinue
                }
            }
            if ($WasDaemonRunning -and (Test-Path $ExistingCw)) {
                try {
                    $null = Invoke-NativeQuiet -Exe $ExistingCw -Arguments @("daemon", "start")
                } catch {
                    # Best-effort restore of previous daemon state.
                }
            }
            throw
        }

        foreach ($bin in $Bins) {
            if ($BackedUp.ContainsKey($bin) -and (Test-Path $BackedUp[$bin])) {
                try {
                    Remove-Item -Force $BackedUp[$bin] -ErrorAction Stop
                } catch {
                    $KeptOld.Add($bin)
                }
            }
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

        if ($WasDaemonRunning) {
            try {
                $startRes = Invoke-NativeQuiet -Exe (Join-Path $InstallDir "cw.exe") -Arguments @("daemon", "start")
                if ($startRes.ExitCode -eq 0) {
                    Write-Output "Restarted ChronoWeave background daemon."
                } else {
                    Write-Warning "Daemon was stopped for upgrade but could not be restarted automatically; run 'cw daemon start'."
                }
            } catch {
                Write-Warning "Daemon was stopped for upgrade but could not be restarted automatically; run 'cw daemon start'."
            }
        }

        if ($KeptOld.Count -gt 0) {
            Write-Output ("Note: running processes held locks on: " + ($KeptOld -join ", ") + ". Moved old binaries to *.old; restart Claude Code/Cursor to load the updated MCP server.")
        }

        Write-Output "Installed ChronoWeave ($ResolvedVersion) into $InstallDir"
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
}
