# In-app e2e of find / replace in files (src/grep_e2e.rs) on a temporary
# folder of synthetic files: search (expected files:matches), replace every
# match, search again (must find nothing).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_grep.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when grep_e2e_log.txt reports PASS.
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "grep" $Out
$dir = Join-Path $sb.Tmp "carpeta"
New-Item -ItemType Directory -Force -Path (Join-Path $dir "sub"), (Join-Path $dir "skip") | Out-Null
Write-NoBom (Join-Path $dir "uno.txt") "rojo verde`nazul rojo`n"
Write-NoBom (Join-Path $dir "sub\dos.log") "rojo`n"
Write-NoBom (Join-Path $dir "sub\tres.txt") "nada que ver`n"
Write-NoBom (Join-Path $dir "skip\cuatro.txt") "rojo excluido`n"
[System.IO.File]::WriteAllBytes((Join-Path $dir "binario.bin"), [byte[]](0, 1, 2, 0x72, 0x6F, 0x6A, 0x6F, 0))

$env:MYEDIT_E2E_GREP_DIR = $dir
$env:MYEDIT_E2E_GREP_FIND = "rojo"
$env:MYEDIT_E2E_GREP_EXCLUDE = "skip"
$env:MYEDIT_E2E_GREP_EXPECT = "2:3"
$env:MYEDIT_E2E_GREP_REPLACE = "granate"
$env:MYEDIT_E2E_DIR = $sb.Out
Invoke-MyEdit @() 120
$log = Join-Path $sb.Out "grep_e2e_log.txt"
Show-Log $log
$after = Get-Content (Join-Path $dir "uno.txt") -Raw
Write-Host "uno.txt tras reemplazar: $after"
if (-not (Select-String -Path $log -Pattern "^PASS " -Quiet)) { exit 1 }
if ($after -ne "granate verde`nazul granate`n") { exit 1 }
exit 0
