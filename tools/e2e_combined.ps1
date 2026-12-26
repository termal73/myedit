# Combined in-app e2e of 0.4.0 (src/combo_e2e.rs): opens a synthetic file,
# runs a transform from the command palette, adds 3 selections with Ctrl+D
# and types on them, undoes everything, checks go to line, find and replace
# all + undo, then runs "Buscar en archivos" (Ctrl+Shift+F) on a temp folder
# and saves. Key/text events go to the app's own egui input only.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_combined.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when combo_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "combo" $Out

$data = Join-Path $sb.Tmp "sintetico.txt"
$lines = @("alfa beta gamma", "foo uno foo dos", "foo tres") + (1..3000 | ForEach-Object { "relleno $_" })
[System.IO.File]::WriteAllLines($data, $lines)

$grep = Join-Path $sb.Tmp "carpeta"
New-Item -ItemType Directory -Force -Path (Join-Path $grep "sub") | Out-Null
Write-NoBom (Join-Path $grep "a.txt") "una aguja`nnada`n"
Write-NoBom (Join-Path $grep "sub\b.txt") "aguja y otra aguja`n"
Write-NoBom (Join-Path $grep "c.txt") "sin coincidencias`n"

$env:MYEDIT_E2E_COMBO_DIR = $sb.Out
$env:MYEDIT_E2E_COMBO_GREP = $grep
$env:MYEDIT_E2E_COMBO_GREP_FIND = "aguja"
$env:MYEDIT_E2E_COMBO_GREP_EXPECT = "2:3"
Invoke-MyEdit @($data) 120
$log = Join-Path $sb.Out "combo_log.txt"
Show-Log $log
Write-Host "Captura y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
