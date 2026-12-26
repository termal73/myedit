# In-app e2e of the compare view (src/compare_e2e.rs): two documents side
# by side with aligned rows, F7 / Shift+F7 / Ctrl+F7 navigation, copy to
# the other side and undo, live re-comparison while typing, synchronised
# scrolling, ignore options, unified and HTML reports, comparison with a
# text (clipboard) and with the saved version.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_compare.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when compare_log.txt ends with "RESULT: OK". Screenshots
# (compare.bmp, nav.bmp, edited.bmp, saved.bmp) are left in the output folder.
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "compare" $Out

$left = Join-Path $sb.Tmp "izquierda.txt"
$right = Join-Path $sb.Tmp "derecha.txt"
$a = 1..300 | ForEach-Object { "linea $_ del archivo" }
$b = New-Object System.Collections.Generic.List[string]
foreach ($i in 1..300) {
    if ($i -eq 120) { foreach ($k in 1..5) { $b.Add("insertada $k") } }
    if ($i -ge 50 -and $i -le 52) { continue }
    if ($i -eq 10) { $b.Add("linea 10 del ARCHIVO cambiado"); continue }
    if ($i -eq 200) { $b.Add("LINEA 200 DEL ARCHIVO"); continue }
    if ($i -eq 250) { $b.Add("linea  250   del archivo"); continue }
    $b.Add("linea $i del archivo")
}
$enc = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllLines($left, $a, $enc)
[System.IO.File]::WriteAllLines($right, $b, $enc)

$env:MYEDIT_E2E_COMPARE_DIR = $sb.Out
Invoke-MyEdit @($left, $right) 180
$log = Join-Path $sb.Out "compare_log.txt"
Show-Log $log
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { exit 1 }
exit 0
