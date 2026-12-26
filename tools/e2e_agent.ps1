# In-app e2e check of the AI agent panel and the MCP server
# (src/agent_e2e.rs). The "model" is a fake OpenAI-compatible server inside
# the app on 127.0.0.1; no real AI service is contacted. APPDATA/LOCALAPPDATA
# are redirected and update checks are off (settings.json without BOM).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_agent.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when agent_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "agent" $Out

$file = Join-Path $sb.Tmp "notas.txt"
Write-NoBom $file "uno`ndos`ntres`n"

$env:MYEDIT_E2E_AGENT_DIR = $sb.Out
$env:MYEDIT_NO_SECRET_SERVICE = "1"
Invoke-MyEdit @($file) 120
Remove-Item Env:MYEDIT_E2E_AGENT_DIR, Env:MYEDIT_NO_SECRET_SERVICE -ErrorAction SilentlyContinue

$log = Join-Path $sb.Out "agent_log.txt"
Show-Log $log
Write-Host "Registro en $log"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
