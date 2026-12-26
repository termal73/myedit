# In-app e2e of the line tools (src/lines_e2e.rs) on a synthetic file of
# 20 000 five-line blocks: filter -> extract to a new document, advanced
# filter (O) and context lines, fold / fold all / next block, bookmarks with
# Ctrl+F2, F2 and Shift+F2 (wrapping) that follow an edit and its undo, a
# word marker with its count, "Contar coincidencias" and narrowing. Shortcuts
# are events added to the app's own egui input; screenshots come from egui
# (no global input, no screen capture). Config lives in a temporary folder
# (APPDATA/LOCALAPPDATA redirected, update checks off).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_lines.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when lines_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "lines" $Out
$data = Join-Path $sb.Tmp "bloques.txt"
$lines = New-Object System.Collections.Generic.List[string]
for ($i = 0; $i -lt 20000; $i++) {
    $n = "{0:D5}" -f $i
    $lines.Add("bloque $n {")
    $lines.Add("    alfa $n")
    $lines.Add("    beta $n")
    $lines.Add("    gamma $n")
    $lines.Add("}")
}
[System.IO.File]::WriteAllLines($data, $lines)
$env:MYEDIT_E2E_LINES_DIR = $sb.Out
Invoke-MyEdit @($data) 240
$log = Join-Path $sb.Out "lines_log.txt"
Show-Log $log
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { exit 1 }
exit 0
