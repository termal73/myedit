# Shared helpers for the in-app e2e scripts (dot-source this file).
#
# Every run gets its own temporary folder with APPDATA/LOCALAPPDATA redirected
# into it and a settings.json (written WITHOUT a BOM) that turns update checks
# off, so nothing is ever sent to the update server. The app is driven only by
# its own `e2e` feature: no global keystrokes, no mouse input, no screen
# capture.

$ErrorActionPreference = "Stop"
# Test windows open on the second monitor (falls back to the normal place
# with a single monitor); set MYEDIT_TEST_MONITOR=1 to keep the main one.
if (-not $env:MYEDIT_TEST_MONITOR) { $env:MYEDIT_TEST_MONITOR = "2" }
$E2eRoot = Split-Path -Parent $PSScriptRoot
$E2eExe = Join-Path $E2eRoot "target\e2e\debug\myedit.exe"

function Build-E2e {
    Push-Location $E2eRoot
    try {
        & cargo build -p myedit-app --features e2e --target-dir (Join-Path $E2eRoot "target\e2e")
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
}

# Release build of the e2e binary (target/e2e/release), used by
# tools\e2e_records.ps1 for its 200 000-row files.
function Build-E2eRelease {
    Push-Location $E2eRoot
    try {
        & cargo build --release -p myedit-app --features e2e --target-dir (Join-Path $E2eRoot "target\e2e")
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
}

function Write-NoBom([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

# Creates the sandbox and points APPDATA/LOCALAPPDATA at it. Clears every
# MYEDIT_E2E_* variable so scripts run one after another do not mix.
function New-E2eSandbox([string]$Name, [string]$Out = "") {
    Get-ChildItem Env: | Where-Object { $_.Name -like "MYEDIT_E2E_*" } | ForEach-Object {
        Remove-Item ("Env:" + $_.Name)
    }
    $tmp = Join-Path $env:TEMP ("myedit-$Name-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    if ($Out -eq "") { $Out = Join-Path $tmp "out" }
    New-Item -ItemType Directory -Force -Path (Join-Path $tmp "appdata\MyEdit"), (Join-Path $tmp "localappdata"), $Out | Out-Null
    Write-NoBom (Join-Path $tmp "appdata\MyEdit\settings.json") '{"check_updates": false}'
    $env:APPDATA = Join-Path $tmp "appdata"
    $env:LOCALAPPDATA = Join-Path $tmp "localappdata"
    return @{ Tmp = $tmp; Out = $Out }
}

# Starts the e2e build with the given file arguments and waits for the
# script inside the app to close the window.
function Invoke-MyEdit([string[]]$Files = @(), [int]$TimeoutSec = 120) {
    if (-not (Test-Path $E2eExe)) { throw "No existe $E2eExe" }
    $argList = ($Files | ForEach-Object { "`"$_`"" }) -join " "
    if ($argList -eq "") {
        $p = Start-Process -FilePath $E2eExe -PassThru
    } else {
        $p = Start-Process -FilePath $E2eExe -ArgumentList $argList -PassThru
    }
    if (-not $p.WaitForExit($TimeoutSec * 1000)) {
        $p.Kill()
        throw "La app no termino en $TimeoutSec s"
    }
}

function Show-Log([string]$Path) {
    if (-not (Test-Path $Path)) { throw "No se genero $Path" }
    Get-Content $Path
}
