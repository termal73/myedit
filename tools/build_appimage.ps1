<#
.SYNOPSIS
  Builds the Linux AppImage of My Edit from Windows, in the Linux build
  container (tools/linux/Dockerfile) run by Kiri inside a WSL 2 distro.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File tools\build_appimage.ps1
  powershell -ExecutionPolicy Bypass -File tools\build_appimage.ps1 -E2e -Smoke
  powershell -ExecutionPolicy Bypass -File tools\build_appimage.ps1 -Run 'cargo test --workspace --release'

.NOTES
  Needs: WSL 2 with the distro that hosts Kiri's engine (-Distro, default
  Ubuntu-22.04, or $env:MYEDIT_WSL_DISTRO) and a docker CLI inside it
  (tools/linux/run.sh talks to Kiri's socket in that distro). Output goes to
  dist\ in the repository.
#>
param(
  [string]$Distro = $(if ($env:MYEDIT_WSL_DISTRO) { $env:MYEDIT_WSL_DISTRO } else { "Ubuntu-22.04" }),
  # Build the test-automation variant (cargo feature e2e). Never publish it.
  [switch]$E2e,
  # After building with -E2e, run tools/linux/smoke_e2e.sh (2 GB file, Xvfb).
  [switch]$Smoke,
  # Run this command in the container instead of building the AppImage.
  [string]$Run
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
# WSL may print warnings on stderr (e.g. "Failed to start the systemd user
# session"): with "Stop", PowerShell turns them into terminating errors once
# the output is redirected. Only the exit code decides.
$wslRoot = (& { $ErrorActionPreference = "Continue"; wsl.exe -d $Distro -u root wslpath -a ($root -replace '\\', '/') 2>$null } | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or -not $wslRoot) { throw "WSL distro '$Distro' is not available" }

# The command goes to the container in a script file (target\, ignored by
# git) instead of being spliced into nested sh -c quotes, so commands with
# quotes, $ or ; run exactly as written.
function Invoke-InContainer([string]$Command) {
  $dir = Join-Path $root "target"
  New-Item -ItemType Directory -Force $dir | Out-Null
  $name = "run-in-container-$PID-$([guid]::NewGuid().ToString('N').Substring(0, 8)).sh"
  $file = Join-Path $dir $name
  [IO.File]::WriteAllText($file, "set -e`n$Command`n", (New-Object Text.UTF8Encoding $false))
  try {
    & { $ErrorActionPreference = "Continue"; wsl.exe -d $Distro -u root -- sh -c "cd '$wslRoot' && sh tools/linux/run.sh sh target/$name" }
    if ($LASTEXITCODE -ne 0) { throw "failed in the container: $Command" }
  } finally {
    Remove-Item -Force -ErrorAction SilentlyContinue $file
  }
}

if ($Run) { Invoke-InContainer $Run; return }
if ($E2e) {
  Invoke-InContainer "sh tools/build_appimage.sh --e2e"
  if ($Smoke) {
    $img = Get-ChildItem (Join-Path $root "dist") -Filter "MyEdit-*-e2e-x86_64.AppImage" |
      Sort-Object LastWriteTime | Select-Object -Last 1
    Invoke-InContainer "sh tools/linux/smoke_e2e.sh dist/$($img.Name)"
  }
} else {
  Invoke-InContainer "sh tools/build_appimage.sh"
}
