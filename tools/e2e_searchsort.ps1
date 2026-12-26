# In-app e2e of the search modes and sort tools (src/searchsort_e2e.rs) on a
# synthetic file: number range, approximate and advanced-regex "Buscar
# todas", warning characters, a batch of replaces (and its undo), sort by
# frequency, by IPv4 and with several keys, bookmarking and deleting
# duplicate lines. Everything runs inside the app (no global input, no
# screen capture; screenshots come from egui). Config lives in a temporary
# folder (APPDATA/LOCALAPPDATA redirected, update checks off).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_searchsort.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when ss_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "searchsort" $Out
$data = Join-Path $sb.Tmp "busqueda_orden.txt"
$lines = New-Object System.Collections.Generic.List[string]
for ($i = 0; $i -lt 1000; $i++) {
    $w = if ($i % 2 -eq 0) { "kolor" } else { "color" }
    $zw = if ($i -eq 500) { [string][char]0x200B } else { "" }
    $lines.Add("precio $($i % 250) ip 10.0.$($i % 7).$($i % 200) $w cod$i$zw")
}
for ($j = 0; $j -lt 50; $j++) { $lines.Add("duplicada $($j % 10)") }
[System.IO.File]::WriteAllLines($data, $lines, (New-Object System.Text.UTF8Encoding($false)))
$env:MYEDIT_E2E_SS_DIR = $sb.Out
Invoke-MyEdit @($data) 240
$log = Join-Path $sb.Out "ss_log.txt"
Show-Log $log
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { exit 1 }
exit 0
