[CmdletBinding()]
param(
    [string]$InstallDir,
    [switch]$NoPathUpdate,
    [switch]$SkipBuild,
    [switch]$SkipWslSetup,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Show-Usage {
    @'
vbox installer

Usage:
  .\install.ps1 [-InstallDir <dir>] [-NoPathUpdate] [-SkipBuild] [-SkipWslSetup]

Options:
  -InstallDir     Destination for vbox.exe. Default: %LOCALAPPDATA%\vbox\bin
  -NoPathUpdate   Do not add destination to the current user's PATH.
  -SkipBuild      Reuse an existing target\release\vbox.exe.
  -SkipWslSetup   Do not request the one-time WSL2 feature installation.
  -Help           Show this help.
'@ | Write-Host
}

if ($Help) {
    Show-Usage
    exit 0
}

$repoDir = (Split-Path -Parent $MyInvocation.MyCommand.Path)
$manifest = Join-Path $repoDir 'Cargo.toml'

if (-not (Test-Path -LiteralPath $manifest -PathType Leaf)) {
    throw "Cargo.toml not found in repository root: $repoDir"
}

function Ensure-Wsl2 {
    if ($SkipWslSetup) {
        return
    }
    $wslPath = Join-Path $env:WINDIR 'System32\wsl.exe'
    if (-not (Test-Path -LiteralPath $wslPath -PathType Leaf)) {
        throw "wsl.exe is not available at the expected system path: $wslPath"
    }

    & $wslPath --status 2>$null | Out-Null
    if ($LASTEXITCODE -eq 0) {
        return
    }

    Write-Host 'WSL2 is not ready. Requesting the standard Windows WSL installation (administrator approval may appear)...'
    $process = Start-Process -FilePath $wslPath -ArgumentList @('--install', '--no-distribution') -Verb RunAs -Wait -PassThru
    if ($process.ExitCode -notin @(0, 3010)) {
        throw "WSL2 installation failed with exit code $($process.ExitCode)"
    }
    Write-Host 'WSL2 feature installation completed. Windows may require a reboot; reboot, then rerun install.ps1.'
    exit 0
}

Ensure-Wsl2

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:VBOX_INSTALL_DIR)) {
        $InstallDir = $env:VBOX_INSTALL_DIR
    } elseif (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $InstallDir = Join-Path $env:LOCALAPPDATA 'vbox\bin'
    } else {
        $InstallDir = Join-Path $env:USERPROFILE 'AppData\Local\vbox\bin'
    }
}

$InstallDir = [Environment]::ExpandEnvironmentVariables($InstallDir)
$InstallDir = [IO.Path]::GetFullPath($InstallDir)

if (-not $SkipBuild) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo not found. Install Rust from https://rustup.rs/ and reopen PowerShell.'
    }
    $buildArgs = @('build', '--release', '--locked', '--manifest-path', $manifest)

    Push-Location $repoDir
    try {
        Write-Host 'Building vbox in release mode...'
        & cargo @buildArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$targetDir = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    if ([IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
        $env:CARGO_TARGET_DIR
    } else {
        Join-Path $repoDir $env:CARGO_TARGET_DIR
    }
} else {
    Join-Path $repoDir 'target'
}
$source = Join-Path $targetDir 'release\vbox.exe'

if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
    throw "Build artifact not found: $source"
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$destination = Join-Path $InstallDir 'vbox.exe'
$temporary = Join-Path $InstallDir ('.vbox.exe.' + [Guid]::NewGuid().ToString('N') + '.tmp')
try {
    Copy-Item -LiteralPath $source -Destination $temporary -Force
    Move-Item -LiteralPath $temporary -Destination $destination -Force
} finally {
    if (Test-Path -LiteralPath $temporary) {
        Remove-Item -LiteralPath $temporary -Force -ErrorAction SilentlyContinue
    }
}

& $destination --version | Write-Host

if (-not $NoPathUpdate) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $pathParts = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $pathParts = @($userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }

    $alreadyPresent = $pathParts | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') }
    if (-not $alreadyPresent) {
        $newPath = (($pathParts + $InstallDir) -join ';')
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Host "Added to user PATH: $InstallDir"
    }
}

Write-Host "Installed vbox.exe: $destination"
Write-Host 'Open a new PowerShell window before running: vbox --help'
