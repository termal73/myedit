# In-app e2e (src/v08_e2e.rs, cases "startup_empty" and "startup_missing"): the app starts on a session.json
# without tabs, and on one whose files are all gone. It must stay up with one empty tab.
# Synthetic files only, sandboxed settings and session, no global input.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_startup.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when both logs end with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$ok = $true
foreach ($case in "startup_empty", "startup_missing") {
    Write-Host "=== $case"
    $sb = New-E2eSandbox $case $Out
    $tabs = @()
    if ($case -eq "startup_missing") {
        $tabs = @(
            @{ path = (Join-Path $sb.Tmp "no-existe\a.txt") },
            @{ path = (Join-Path $sb.Tmp "no-existe\b.txt"); pinned = $true }
        )
    }
    $dir = Join-Path $env:LOCALAPPDATA "MyEdit\session"
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $session = @{ version = 1; clean_exit = $true; active = 0; tabs = $tabs }
    Write-NoBom (Join-Path $dir "session.json") (ConvertTo-Json $session -Depth 5)
    $env:MYEDIT_E2E_V08_DIR = $sb.Out
    $env:MYEDIT_E2E_V08_CASE = $case
    Invoke-MyEdit @() 180
    $log = Join-Path $sb.Out "v08_${case}_log.txt"
    if (-not (Test-Path $log)) {
        Write-Host "FAIL la app se cerro al arrancar (sin registro)"
        $ok = $false
        continue
    }
    Show-Log $log
    if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { $ok = $false }
}
if ($ok) { Write-Host "RESULT: OK"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
