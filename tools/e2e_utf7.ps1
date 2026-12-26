# In-app e2e (src/v08_e2e.rs, case "utf7"): a synthetic UTF-7 file opens decoded, is edited and saved back as UTF-7.
# Synthetic files only, sandboxed settings, no global input.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_utf7.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when v08_utf7_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
. (Join-Path $PSScriptRoot "e2e_v08_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "utf7" $Out
Invoke-V08 "utf7" $sb
