# In-app e2e of the menu bar (src/v08_e2e.rs, case "menus"): at a
# 1024x600 window every top menu and every submenu, drawn as the menu bar
# draws it, fits inside the window (long menus scroll).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_menus.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when v08_menus_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
. (Join-Path $PSScriptRoot "e2e_v08_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "menus" $Out
Invoke-V08 "menus" $sb
