# Shared runner of the 0.8.0 in-app e2e flows (src/v08_e2e.rs): each
# script picks a case (MYEDIT_E2E_V08_CASE), prepares its synthetic files
# and calls Invoke-V08. Dot-source after e2e_common.ps1.
function Invoke-V08([string]$Case, [hashtable]$Sb, [string[]]$Files = @(), [int]$TimeoutSec = 180) {
    $env:MYEDIT_E2E_V08_DIR = $Sb.Out
    $env:MYEDIT_E2E_V08_CASE = $Case
    Invoke-MyEdit $Files $TimeoutSec
    $log = Join-Path $Sb.Out "v08_${Case}_log.txt"
    Show-Log $log
    Write-Host "Registro en $($Sb.Out)"
    if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { exit 1 }
    exit 0
}
