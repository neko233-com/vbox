[CmdletBinding()]
param(
    [string]$InstallDir,
    [switch]$NoPathUpdate,
    [switch]$SkipBuild,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Show-Usage {
    @'
vbox installer

Usage:
  .\install.ps1 [-InstallDir <dir>] [-NoPathUpdate] [-SkipBuild]

Options:
  -InstallDir     Destination for vbox.exe. Default: %LOCALAPPDATA%\vbox\bin
  -NoPathUpdate   Do not add destination to the current user's PATH.
  -SkipBuild      Reuse an existing target\release\vbox.exe.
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

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'cargo not found. Install Rust from https://rustup.rs/ and reopen PowerShell.'
}

if (-not $SkipBuild) {
    $buildArgs = @('build', '--release', '--manifest-path', $manifest)
    if (Test-Path -LiteralPath (Join-Path $repoDir 'Cargo.lock') -PathType Leaf) {
        $buildArgs += '--locked'
    }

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
Copy-Item -LiteralPath $source -Destination $destination -Force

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
