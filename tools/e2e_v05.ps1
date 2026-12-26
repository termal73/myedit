# Combined 0.5.0 in-app e2e (src/v05_e2e.rs): two starts of the app in the
# same sandbox.
#
#   1. opens a synthetic Rust file, checks the highlighting, folds a block,
#      filters, splits the window, edits in pane 2, sets a bookmark and
#      closes with unsaved changes (hot exit);
#   2. checks that the content, the bookmark, the fold and the split came
#      back from the session.
#
# APPDATA/LOCALAPPDATA point to a temporary folder, settings.json (without
# BOM) turns update checks off: nothing is sent to the update server. No
# global keystrokes, no mouse input, no screen capture (screenshots come
# from egui).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_v05.ps1 [-Out dir] [-NoBuild]
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }

$box = New-E2eSandbox "v05" $Out
$Out = $box.Out
$rs = Join-Path $box.Tmp "muestra.rs"
# Must match FUNCS in src/v05_e2e.rs: a comment line, then 60 functions of
# 4 lines each, then the empty last line.
$sb = New-Object System.Text.StringBuilder
[void]$sb.Append("// archivo de prueba de My Edit 0.5.0`n")
for ($i = 0; $i -lt 60; $i++) {
    [void]$sb.Append("fn f$i() -> u32 {`n    let v = $i;`n    v + 1`n}`n")
}
Write-NoBom $rs $sb.ToString()

$env:MYEDIT_E2E_V05_DIR = $Out
$ok = $true
foreach ($phase in "1", "2") {
    Write-Host "=== fase $phase"
    $env:MYEDIT_E2E_V05_PHASE = $phase
    if ($phase -eq "1") {
        Invoke-MyEdit @($rs) 150
    } else {
        Invoke-MyEdit @() 150
    }
    $log = Join-Path $Out "v05_log_$phase.txt"
    Show-Log $log
    if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { $ok = $false }
}
Write-Host "Registros y capturas en $Out"
if ($ok) { Write-Host "RESULT: OK"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
