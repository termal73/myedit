# In-app e2e check of Git, the explorer / projects and the AI assistant
# (src/gitai_e2e.rs). A temporary repository with a repo-local identity is
# created in %TEMP%; the user's global git configuration is isolated
# (GIT_CONFIG_GLOBAL points to an empty file) and never written. The AI
# requests go to a mock server inside the app on 127.0.0.1; the real API is
# never contacted. APPDATA/LOCALAPPDATA are redirected and update checks are
# off (settings.json without BOM).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_gitai.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when gitai_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
    Write-Host "git no esta instalado: prueba omitida"
    exit 0
}
$sb = New-E2eSandbox "gitai" $Out

# Isolated git configuration for this script and the app it starts.
$emptyCfg = Join-Path $sb.Tmp "empty.gitconfig"
Write-NoBom $emptyCfg ""
$env:GIT_CONFIG_GLOBAL = $emptyCfg
$env:GIT_CONFIG_NOSYSTEM = "1"

$repo = Join-Path $sb.Tmp "repo"
New-Item -ItemType Directory -Force -Path $repo | Out-Null
function Invoke-Git([string[]]$GitArgs) {
    & git -C $repo @GitArgs
    if ($LASTEXITCODE -ne 0) { throw "git $GitArgs fallo" }
}
Invoke-Git @("init", "-q")
Invoke-Git @("symbolic-ref", "HEAD", "refs/heads/main")
Invoke-Git @("config", "user.name", "Prueba E2E")
Invoke-Git @("config", "user.email", "e2e@example.invalid")
Invoke-Git @("config", "commit.gpgsign", "false")
Invoke-Git @("config", "core.autocrlf", "false")
Write-NoBom (Join-Path $repo "a.txt") "uno`ndos`ntres`n"
Invoke-Git @("add", "a.txt")
Invoke-Git @("commit", "-q", "-m", "inicial")
Write-NoBom (Join-Path $repo "a.txt") "uno`nDOS`ntres`ncuatro`n"
Write-NoBom (Join-Path $repo "nuevo.txt") "sin seguimiento`n"

$env:MYEDIT_E2E_GITAI_DIR = $sb.Out
$env:MYEDIT_E2E_GITAI_REPO = $repo
Invoke-MyEdit @((Join-Path $repo "a.txt")) 180
Remove-Item Env:GIT_CONFIG_GLOBAL, Env:GIT_CONFIG_NOSYSTEM -ErrorAction SilentlyContinue

$log = Join-Path $sb.Out "gitai_log.txt"
Show-Log $log
$settings = Get-Content (Join-Path $sb.Tmp "appdata\MyEdit\settings.json") -Raw
if ($settings -match "sk-ant-e2e") { Write-Host "FAIL la clave aparece en settings.json"; exit 1 }
Write-Host "Registro en $log"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
