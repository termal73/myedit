# In-app e2e check of the command infrastructure (src/cmd_e2e.rs): runs
# commands by id, opens the command palette with Ctrl+Shift+P (an event added
# to the app's own egui input, no global keystrokes), types a query, runs the
# match with Enter and checks the result. Config and data live in a temporary
# folder (APPDATA/LOCALAPPDATA redirected, update checks off); nothing is sent
# to the update server.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_commands.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when cmd_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $NoBuild) {
    Push-Location $root
    try {
        & cargo build -p myedit-app --features e2e --target-dir (Join-Path $root "target\e2e")
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
}
$exe = Join-Path $root "target\e2e\debug\myedit.exe"
if (-not (Test-Path $exe)) { throw "No existe $exe" }

$tmp = Join-Path $env:TEMP ("myedit-cmd-e2e-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
if ($Out -eq "") { $Out = Join-Path $tmp "out" }
New-Item -ItemType Directory -Force -Path (Join-Path $tmp "appdata\MyEdit"), (Join-Path $tmp "localappdata"), $Out | Out-Null
# Without BOM: a BOM would make the file unreadable and re-enable update checks.
[System.IO.File]::WriteAllText((Join-Path $tmp "appdata\MyEdit\settings.json"), '{"check_updates": false}', (New-Object System.Text.UTF8Encoding($false)))
$data = Join-Path $tmp "sample.txt"
$lines = 1..2000 | ForEach-Object { "linea $_ del archivo sintetico de prueba" }
[System.IO.File]::WriteAllLines($data, $lines)

$env:APPDATA = Join-Path $tmp "appdata"
$env:LOCALAPPDATA = Join-Path $tmp "localappdata"
$env:MYEDIT_E2E_CMD_DIR = $Out
$env:MYEDIT_E2E_CMD_RUN = "view.zoom_out,view.show_whitespace,edit.select_all"
$env:MYEDIT_E2E_CMD_PALETTE = "acercar"
$env:MYEDIT_E2E_CMD_EXPECT = "view.zoom_in"

$p = Start-Process -FilePath $exe -ArgumentList "`"$data`"" -PassThru
if (-not $p.WaitForExit(90000)) {
    $p.Kill()
    throw "La app no termino en 90 s"
}
$log = Join-Path $Out "cmd_log.txt"
if (-not (Test-Path $log)) { throw "No se genero $log" }
Get-Content $log
$recent = Get-Content (Join-Path $tmp "appdata\MyEdit\settings.json") -Raw | ConvertFrom-Json
Write-Host "recent_commands guardados: $($recent.recent_commands -join ', ')"
Write-Host "Capturas y registro en $Out"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
