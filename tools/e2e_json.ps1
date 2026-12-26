# In-app e2e of the JSON panel (src/json_e2e.rs) on a synthetic JSON Lines
# file: structure analysis, a filter built from a field, live results, a
# jump to a record (the selected text is written to json_jump.txt) and an
# export.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_json.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when the screenshots exist and the jump selected a record.
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "json" $Out
$data = Join-Path $sb.Tmp "registros.jsonl"
$cities = @("Terrassa", "Sabadell", "Girona", "Lleida")
$lines = 1..20000 | ForEach-Object {
    '{"id":' + $_ + ',"ciudad":"' + $cities[$_ % 4] + '","importe":' + ($_ % 97) + ',"activo":' + (($_ % 2) -eq 0).ToString().ToLower() + '}'
}
[System.IO.File]::WriteAllLines($data, $lines)

$env:MYEDIT_E2E_JSON_DIR = $sb.Out
$env:MYEDIT_E2E_JSON_FIELD = ".ciudad"
$env:MYEDIT_E2E_JSON_ROW = ".importe|>=|50"
$env:MYEDIT_E2E_JSON_EXPORT = "1"
Invoke-MyEdit @($data) 180

$ok = $true
foreach ($s in "02_structure", "03_builder", "05_results", "06_record") {
    $f = Join-Path $sb.Out "$s.bmp"
    if (Test-Path $f) { Write-Host "OK   $s.bmp" } else { Write-Host "FAIL falta $s.bmp"; $ok = $false }
}
$jump = Join-Path $sb.Out "json_jump.txt"
if (Test-Path $jump) {
    $sel = Get-Content $jump -Raw
    Write-Host "Salto al registro: $sel"
    if (-not ($sel.StartsWith("{") -and $sel.Contains('"ciudad"'))) { $ok = $false }
    # The app starts the jump from three selections: only one may be left.
    $n = (Get-Content (Join-Path $sb.Out "json_jump_sels.txt") -Raw).Trim()
    Write-Host "Selecciones tras el salto: $n"
    if ($n -ne "1") { $ok = $false }
} else {
    Write-Host "FAIL no hubo salto a un registro"
    $ok = $false
}
Write-Host "Capturas en $($sb.Out)"
if ($ok) { Write-Host "RESULT: PASS"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
