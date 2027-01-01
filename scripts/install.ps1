# Onipa Router Windows Installer Script
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1
#   (Optional) pass -ExePath path\to\onipa.exe

param(
    [string]$ExePath = "",
    [string]$InstallDir = "$env:LOCALAPPDATA\Onipa\bin"
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ExePath)) {
    $candidates = @(
        "target\release\onipa.exe",
        "onipa.exe",
        "..\onipa.exe"
    )
    foreach ($c in $candidates) {
        if (Test-Path $c) {
            $ExePath = (Resolve-Path $c).Path
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($ExePath) -or -not (Test-Path $ExePath)) {
    Write-Error "onipa.exe not found. Build it on Windows with `cargo build --release` or pass -ExePath <path>."
    exit 1
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$dest = Join-Path $InstallDir "onipa.exe"
Copy-Item -Force -Path $ExePath -Destination $dest

# Add install directory to user PATH if missing
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not ($userPath -split ";" | Where-Object { $_ -ieq $InstallDir })) {
    $newPath = if ([string]::IsNullOrWhiteSpace($userPath)) { $InstallDir } else { "$userPath;$InstallDir" }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    Write-Host "Added $InstallDir to your user PATH. Open a new terminal to use 'onipa'."
}

Write-Host "Installed onipa.exe to $dest"
Write-Host "Verify with: onipa --version"
