# In-app e2e of "Buscar todas" and "Reemplazar todo" (src/e2e.rs) on a
# synthetic file: find all with live results, jump to a result, replace all
# in the background, then one undo must restore the original length.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_find.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when the counts and the undo check out.
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "find" $Out
$data = Join-Path $sb.Tmp "sintetico.txt"
$lines = 1..50000 | ForEach-Object { if ($_ % 10 -eq 0) { "linea $_ con objetivo" } else { "linea $_ normal" } }
[System.IO.File]::WriteAllLines($data, $lines)
$size = (Get-Item $data).Length

$env:MYEDIT_E2E_FIND = "objetivo"
$env:MYEDIT_E2E_DIR = $sb.Out
$env:MYEDIT_E2E_SHOTS = "3"
$env:MYEDIT_E2E_CLICK_ROW = "2"
$env:MYEDIT_E2E_REPLACE = "OBJ"
Invoke-MyEdit @($data) 180
$log = Join-Path $sb.Out "e2e_log.txt"
Show-Log $log
$text = Get-Content $log -Raw
$ok = $true
if ($text -notmatch "find_all: 5000 matches") { Write-Host "FAIL find_all"; $ok = $false }
if ($text -notmatch "replace_all: \d+ ms, len (\d+), can_undo true") { Write-Host "FAIL replace_all"; $ok = $false }
elseif ([int64]$Matches[1] -ne $size - 5000 * 5) { Write-Host "FAIL longitud tras reemplazar $($Matches[1])"; $ok = $false }
if ($text -notmatch "undo: \d+ us, len \d+ -> (\d+)") { Write-Host "FAIL undo"; $ok = $false }
elseif ([int64]$Matches[1] -ne $size) { Write-Host "FAIL longitud tras deshacer $($Matches[1]) (esperado $size)"; $ok = $false }
Write-Host "Capturas y registro en $($sb.Out)"
if ($ok) { Write-Host "RESULT: PASS"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
