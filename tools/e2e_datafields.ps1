# In-app e2e (src/v08_e2e.rs, case "datafields"): Datos panel: one click on a field of a CSV, a JSON and a SQL file adds it to the filter, once.
# Synthetic files only, sandboxed settings, no global input.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_datafields.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when v08_datafields_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
. (Join-Path $PSScriptRoot "e2e_v08_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "datafields" $Out
Invoke-V08 "datafields" $sb
