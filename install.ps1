[CmdletBinding()]
param(
    [string]$InstallDir,
    [switch]$NoPathUpdate,
    [switch]$SkipBuild,
    [switch]$SkipWslSetup,
    [switch]$NoDockerAlias,
    [switch]$NoAutoStart,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Show-Usage {
    @'
vbox installer

Usage:
  .\install.ps1 [-InstallDir <dir>] [-NoPathUpdate] [-SkipBuild] [-SkipWslSetup] [-NoDockerAlias] [-NoAutoStart]

Options:
  -InstallDir     Destination for vbox.exe. Default: %LOCALAPPDATA%\vbox\bin
  -NoPathUpdate   Do not add destination to the current user's PATH.
  -SkipBuild      Reuse an existing target\release\vbox.exe.
  -SkipWslSetup   Do not request the one-time WSL2 feature installation.
  -NoDockerAlias  Do not install docker.exe as a vbox-compatible command alias.
  -NoAutoStart    Do not register a hidden per-user startup task.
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
    if (-not (Get-Command wsl.exe -ErrorAction SilentlyContinue)) {
        throw 'wsl.exe is not available. Use Windows Update or enable WSL, then rerun install.ps1.'
    }

    $status = Get-WslStatus
    $statusText = $status.Text
    $statusReady = $status.ExitCode -eq 0
    foreach ($marker in @(
            'WSL2 could not start',
            'WSL2 cannot start',
            'virtualization is not enabled',
            'WSL2 无法启动',
            '未启用虚拟化'
        )) {
        if ($statusText -match [regex]::Escape($marker)) {
            $statusReady = $false
            break
        }
    }
    if ($statusReady) {
        return
    }

    Write-Host 'WSL2 is not ready. Requesting the standard Windows WSL installation (administrator approval may appear)...'
    $process = Start-Process -FilePath 'wsl.exe' -ArgumentList @('--install', '--no-distribution') -Verb RunAs -Wait -PassThru
    if ($process.ExitCode -ne 0) {
        throw "WSL2 installation failed with exit code $($process.ExitCode)"
    }
    Write-Host 'WSL2 feature installation completed. Windows may require a reboot; reboot, then rerun install.ps1.'
    exit 0
}

function Get-WslStatus {
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = 'wsl.exe'
    $startInfo.Arguments = '--status'
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.StandardOutputEncoding = [Text.Encoding]::Unicode
    $startInfo.StandardErrorEncoding = [Text.Encoding]::Unicode
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    try {
        [void]$process.Start()
        $stdout = $process.StandardOutput.ReadToEnd()
        $stderr = $process.StandardError.ReadToEnd()
        $process.WaitForExit()
        $text = if ([string]::IsNullOrWhiteSpace($stderr)) {
            $stdout
        } elseif ([string]::IsNullOrWhiteSpace($stdout)) {
            $stderr
        } else {
            "$stdout`n$stderr"
        }
        return [pscustomobject]@{ ExitCode = $process.ExitCode; Text = $text }
    } finally {
        $process.Dispose()
    }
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
if (-not $NoDockerAlias) {
    $dockerAlias = Join-Path $InstallDir 'docker.exe'
    Copy-Item -LiteralPath $source -Destination $dockerAlias -Force
    Write-Host "Installed Docker-compatible command alias: $dockerAlias"
}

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
    if (@($env:Path -split ';' | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') }).Count -eq 0) {
        $env:Path = "$InstallDir;$env:Path"
    }
}

Write-Host "Installed vbox.exe: $destination"

if (-not $NoAutoStart) {
    $taskName = 'vbox-management'
    if (Get-Command Register-ScheduledTask -ErrorAction SilentlyContinue) {
        $action = New-ScheduledTaskAction -Execute $destination -Argument 'startup'
        $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
        $settings = New-ScheduledTaskSettingsSet -Hidden -StartWhenAvailable -MultipleInstances Ignore
        $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited
        Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force | Out-Null
    } else {
        $taskCommand = '"' + $destination + '" startup'
        & schtasks.exe /Create /TN $taskName /SC ONLOGON /TR $taskCommand /RL LIMITED /F | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "failed to register Windows startup task: $taskName"
        }
    }
    Write-Host "Registered hidden Windows startup task: $taskName"
}

Write-Host 'PATH is active for this installer process and persisted for new processes.'
