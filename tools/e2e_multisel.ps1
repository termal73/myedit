# In-app e2e of multiple selections (src/multisel_e2e.rs): carets added
# below and typed on, Ctrl+D occurrences, column selection, Alt+F3, each
# checked and undone in one step, on an empty untitled document.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_multisel.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when multisel_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "multisel" $Out
$env:MYEDIT_E2E_MULTISEL_DIR = $sb.Out
Invoke-MyEdit @() 120
$log = Join-Path $sb.Out "multisel_log.txt"
Show-Log $log
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { exit 1 }
exit 0
