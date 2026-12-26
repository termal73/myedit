# In-app e2e (src/v08_e2e.rs, case "compare_wrap"): compare with word wrap: the long lines wrap and both sides stay aligned.
# Synthetic files only, sandboxed settings, no global input.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_compare_wrap.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when v08_compare_wrap_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
. (Join-Path $PSScriptRoot "e2e_v08_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "compare_wrap" $Out
Invoke-V08 "compare_wrap" $sb
