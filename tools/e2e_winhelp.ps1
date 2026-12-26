# In-app e2e check of the window / desktop / help features
# (src/winhelp_e2e.rs): myedit:// launch link, integrated title bar, start
# window, favorites, print preview and PDF export, help (F1) and its search,
# keyboard map, active strings, associations (on a test registry key, never
# the real ones), feedback dialog and the remembered window geometry.
# Driven only by the app's own `e2e` feature: no global keystrokes, no
# mouse input, no screen capture. Config and data live in a temporary
# folder (APPDATA/LOCALAPPDATA redirected, update checks off, settings.json
# without BOM); nothing is sent to the update server and no printer is used.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_winhelp.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when winhelp_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }

$box = New-E2eSandbox "winhelp" $Out
$data = Join-Path $box.Tmp "sample.txt"
$lines = 1..2000 | ForEach-Object { "linea $_ del archivo sintetico de prueba" }
[System.IO.File]::WriteAllLines($data, $lines)

$testKey = "Software\MyEditTest\e2e-" + [guid]::NewGuid().ToString("N").Substring(0, 8)
$env:MYEDIT_E2E_WINHELP_DIR = $box.Out
$env:MYEDIT_E2E_WINHELP_LINE = "7"
$env:MYEDIT_E2E_ASSOC_ROOT = $testKey

# The file is passed as a myedit:// link (what the shell or a browser does).
$link = "myedit://open?file=" + [System.Uri]::EscapeDataString($data) + "&line=7"
try {
    Invoke-MyEdit @($link) 120
} finally {
    $left = "HKCU:\" + $testKey
    $leftover = Test-Path $left
    if ($leftover) { Remove-Item $left -Recurse -Force }
    $parent = "HKCU:\Software\MyEditTest"
    if ((Test-Path $parent) -and -not (Get-ChildItem $parent)) { Remove-Item $parent -Force }
}
$log = Join-Path $box.Out "winhelp_log.txt"
Show-Log $log
if ($leftover) { Write-Host "FAIL la clave de prueba $testKey no se borro"; exit 1 }
Write-Host "Capturas, PDF y registro en $($box.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
