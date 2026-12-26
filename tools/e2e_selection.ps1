# In-app e2e check of the 0.7.0 selection, navigation and line editing
# commands (src/selection_e2e.rs): select line, "Ir a" with line:column and
# @byte, back / forward and the last edit position, cut of the line with
# nothing selected, Tab / Shift+Tab on selected lines, delete to the line
# end, dead-key accents, the selection mode, swap / invert / remove a
# selection, links and Tag Links, the character check and UCN escapes.
# Driven only by the app's own `e2e` feature: no global keystrokes, no
# mouse input, no screen capture. Config and data live in a temporary
# folder (APPDATA/LOCALAPPDATA redirected, update checks off, settings.json
# without BOM); the sample is synthetic and no link is opened in a browser.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_selection.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when selection_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }

$box = New-E2eSandbox "selection" $Out
$data = Join-Path $box.Tmp "sample.txt"
$lines = 1..2000 | ForEach-Object { "linea $_ del archivo sintetico de prueba" }
$lines[0] = "linea 1 con enlace https://example.com/manual."
$lines[1] = "linea 2 ver sample.txt:3 para el detalle"
$lines[3] = "linea 4 con un espacio" + [char]0x200B + "invisible y una " + [char]0x00F1
$utf8 = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllLines($data, $lines, $utf8)

$env:MYEDIT_E2E_SELECTION_DIR = $box.Out
Invoke-MyEdit @($data) 120
$log = Join-Path $box.Out "selection_log.txt"
Show-Log $log
Write-Host "Capturas y registro en $($box.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
