# In-app e2e of macros (src/macro_e2e.rs): a macro in the user macro folder
# runs as a command and is undone in one step, recording + replay with
# Ctrl+Shift+R / Alt+Shift+P gives the same text, a runaway macro keeps the
# UI responsive and stops, errors carry their line, confirm() waits. Config
# and macros live in a temporary folder (APPDATA/LOCALAPPDATA redirected,
# update checks off); nothing is sent to the update server.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_macros.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when macro_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "macros" $Out
$data = Join-Path $sb.Tmp "texto.txt"
Write-NoBom $data "alfa beta`r`n    gamma delta`r`nepsilon`r`n"
$env:MYEDIT_E2E_MACRO_DIR = $sb.Out
Invoke-MyEdit @($data) 180
$log = Join-Path $sb.Out "macro_log.txt"
Show-Log $log
Write-Host "Macro grabada:"
Get-Content (Join-Path $sb.Tmp "appdata\MyEdit\Macros\Grabada.jsee") -ErrorAction SilentlyContinue
Write-Host "Captura y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
