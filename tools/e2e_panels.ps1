# In-app e2e check of the panels and web content features
# (src/panels_e2e.rs): Markdown / HTML editing and conversions, the preview,
# the open documents panel, following a growing file (tail), the deletion
# warning of the notification bar, bookmarks kept after closing a file, the
# new-and-paste variants and the Nuevo pop-up menu, the integrated web panel
# (local file: pages only, no network), smooth scrolling and the memory
# limits of Preferencias › Paneles y memoria.
#
# APPDATA/LOCALAPPDATA point to a temporary folder, settings.json (without BOM)
# turns update checks off: nothing is sent to the update server. Only
# synthetic files are used. No global keystrokes, no mouse input, no screen
# capture (screenshots come from egui).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_panels.ps1 [-Out dir] [-NoBuild]
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }

$box = New-E2eSandbox "panels" $Out
$tmp = $box.Tmp
$Out = $box.Out
$data = Join-Path $tmp "data"
New-Item -ItemType Directory -Force -Path $data | Out-Null

Write-NoBom (Join-Path $data "doc.md") "Titulo`n`nUn texto con una palabra clave y un [enlace](pagina1.html).`n`n- uno`n- dos`n"
$sb = New-Object System.Text.StringBuilder
for ($i = 1; $i -le 200; $i++) { [void]$sb.Append("2026-12-08 10:00:{0:D2} INFO registro $i`n" -f ($i % 60)) }
Write-NoBom (Join-Path $data "app.log") $sb.ToString()
Write-NoBom (Join-Path $data "otro.txt") "uno`r`ndos`r`ntres`r`ncuatro`r`n"
Write-NoBom (Join-Path $data "borrar.txt") "este archivo se borra durante la prueba`n"
Write-NoBom (Join-Path $data "pagina1.html") "<!DOCTYPE html><html><head><title>Pagina uno</title><script>alert(1)</script></head><body><h1>Uno</h1><p>Texto <b>importante</b> y <a href=`"pagina2.html`">la segunda</a>.</p></body></html>"
Write-NoBom (Join-Path $data "pagina2.html") "<!DOCTYPE html><html><head><title>Pagina dos</title></head><body><h2>Dos</h2><ul><li>a</li><li>b</li></ul></body></html>"

$env:MYEDIT_E2E_PANELS_DIR = $Out
$env:MYEDIT_E2E_PANELS_DATA = $data

$files = @("doc.md", "app.log", "otro.txt", "borrar.txt") | ForEach-Object { Join-Path $data $_ }
Invoke-MyEdit $files 150
$log = Join-Path $Out "panels_log.txt"
Show-Log $log
$ok = (Get-Content $log -Tail 1) -eq "RESULT: PASS"
Write-Host "Registros y capturas en $Out"
if ($ok) { Write-Host "RESULT: PASS"; exit 0 }
Write-Host "RESULT: FAIL"
exit 1
