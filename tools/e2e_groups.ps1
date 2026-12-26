# In-app e2e (src/v08_e2e.rs, case "groups"): four tab groups arranged as tile, cascade, rows and columns, then joined.
# Synthetic files only, sandboxed settings, no global input.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_groups.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when v08_groups_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
. (Join-Path $PSScriptRoot "e2e_v08_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "groups" $Out
Invoke-V08 "groups" $sb
