# In-app e2e of the CSV mode (src/csv_e2e.rs): automatic CSV mode, grid
# navigation and inline editing with quoting, column tools as single undo
# steps, multi-key sort, background validation and the problems list, the
# filter bar / Datos panel pre-fill, statistics, pivot and join.
#
# APPDATA/LOCALAPPDATA point to a temporary folder, settings.json (without
# BOM) turns update checks off: nothing is sent to the update server. No
# global keystrokes, no mouse input, no screen capture (screenshots come
# from egui).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_csv.ps1 [-Out dir] [-NoBuild]
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }

$box = New-E2eSandbox "csv" $Out
$Out = $box.Out
$data = Join-Path $box.Tmp "datos.csv"
$cities = Join-Path $box.Tmp "ciudades.csv"
# Must match src/csv_e2e.rs: line 3-4 is one record with a line break; one
# row has a missing column ("Fila corta").
$sb = New-Object System.Text.StringBuilder
[void]$sb.Append("id,nombre,ciudad,importe`r`n")
[void]$sb.Append("1,Ana,Terrassa,10.5`r`n")
# Non-ASCII built from code points (this script has no BOM).
$e = [char]0xE9
[void]$sb.Append("2,`"P${e}rez, Luis`",Zaragoza,7`r`n")
[void]$sb.Append("3,`"Eva`r`nRuiz`",Barcelona,12`r`n")
$names = "Juan", "Marta", "Pau", "Lucia", "Iker", "Nerea"
$towns = "Terrassa", "Zaragoza", "Barcelona", "Lugo"
for ($i = 4; $i -le 80; $i++) {
    $n = $names[$i % $names.Count]
    $c = $towns[$i % $towns.Count]
    $amount = ($i * 37) % 101
    if ($i -eq 40) {
        [void]$sb.Append("$i,Fila corta`r`n")
    } else {
        [void]$sb.Append("$i,$n,$c,$amount`r`n")
    }
}
Write-NoBom $data $sb.ToString()
Write-NoBom $cities "ciudad;provincia`r`nBarcelona;Barcelona`r`nTerrassa;Barcelona`r`nZaragoza;Zaragoza`r`n"

$env:MYEDIT_E2E_CSV_DIR = $Out
Invoke-MyEdit @($data, $cities) 180
$log = Join-Path $Out "csv_log.txt"
Show-Log $log
Write-Host "Registros y capturas en $Out"
if ((Get-Content $log -Tail 1) -eq "RESULT: OK") { Write-Host "RESULT: OK"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
