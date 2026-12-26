# In-app e2e check of sessions, hot exit, crash-safe recovery, single
# instance, line ending conversion and the clipboard history
# (src/ws_e2e.rs). Three starts of the app in the same sandbox:
#
#   1. opens crlf.txt, converts line endings, copies and pastes from the
#      clipboard history, toggles read-only, forwards otro.txt:3:2 -r through
#      the single-instance pipe, converts mixto.txt (10 MB) in the background,
#      edits grande.log (24 MB) and closes WITH unsaved changes (hot exit).
#   2. checks that tabs, pins, read-only, carets and the unsaved changes came
#      back, and that the recovery files hold deltas only; closes again.
#   3. after this script changes grande.log on disk, checks that its delta is
#      refused (the other recovered changes are kept).
#
# APPDATA/LOCALAPPDATA point to a temporary folder, settings.json (without BOM)
# turns update checks off: nothing is sent to the update server. No global
# keystrokes, no mouse input, no screen capture (screenshots come from egui).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_workspace.ps1 [-Out dir] [-NoBuild]
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }

$box = New-E2eSandbox "workspace" $Out
$tmp = $box.Tmp
$Out = $box.Out
$data = Join-Path $tmp "data"
New-Item -ItemType Directory -Force -Path $data | Out-Null

# crlf.txt: CRLF with a few lone LF / CR (mixed).
$sb = New-Object System.Text.StringBuilder
for ($i = 1; $i -le 300; $i++) {
    $eol = "`r`n"
    if ($i % 50 -eq 0) { $eol = "`n" }
    if ($i % 77 -eq 0) { $eol = "`r" }
    [void]$sb.Append("linea $i del documento de prueba$eol")
}
Write-NoBom (Join-Path $data "crlf.txt") $sb.ToString()
Write-NoBom (Join-Path $data "otro.txt") "uno`r`ndos`r`ntres tres`r`ncuatro`r`n"

# mixto.txt (~10 MB) and grande.log (~24 MB), streamed.
function Write-Big([string]$Path, [int]$Lines, [bool]$Mixed) {
    $w = New-Object System.IO.StreamWriter($Path, $false, (New-Object System.Text.UTF8Encoding($false)))
    try {
        for ($i = 0; $i -lt $Lines; $i++) {
            $eol = "`r`n"
            if ($Mixed -and ($i % 3 -eq 1)) { $eol = "`n" }
            $w.Write(("{0:D8} 2026-11-30 12:00:00 INFO registro de prueba con texto{1}" -f $i, $eol))
        }
    } finally {
        $w.Close()
    }
}
Write-Big (Join-Path $data "mixto.txt") 150000 $true
Write-Big (Join-Path $data "grande.log") 360000 $false

$env:MYEDIT_E2E_WS_DIR = $Out
$env:MYEDIT_E2E_WS_DATA = $data

$ok = $true
foreach ($phase in "1", "2", "2c") {
    Write-Host "=== fase $phase"
    $env:MYEDIT_E2E_WS_PHASE = $phase
    if ($phase -eq "2c") {
        # Change grande.log on disk: its saved delta must be refused.
        Add-Content -Path (Join-Path $data "grande.log") -Value "linea añadida por otro programa" -Encoding UTF8
    }
    if ($phase -eq "1") {
        Invoke-MyEdit @((Join-Path $data "crlf.txt")) 150
    } else {
        Invoke-MyEdit @() 150
    }
    $log = Join-Path $Out "ws_log_$phase.txt"
    Show-Log $log
    if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { $ok = $false }
    $session = Join-Path $tmp "localappdata\MyEdit\session\session.json"
    if (-not (Test-Path $session)) {
        Write-Host "FAIL no se guardó session.json"
        $ok = $false
    } else {
        $s = Get-Content $session -Raw | ConvertFrom-Json
        Write-Host ("session.json: clean_exit={0}, {1} pestañas" -f $s.clean_exit, $s.tabs.Count)
        if (-not $s.clean_exit) { $ok = $false }
    }
}
Write-Host "Registros y capturas en $Out"
if ($ok) { Write-Host "RESULT: PASS"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
