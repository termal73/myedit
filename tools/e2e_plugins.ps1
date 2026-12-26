# In-app e2e of the EmEditor-compatible plug-ins (src/plugins_e2e.rs):
# runs each plug-in's command from inside the app (no OS input), reads
# what its docked bar shows through Win32 on our own windows and checks it
# against the open documents, then closes the window (plug-in shutdown,
# EVENT_CLOSE with several bars open).
#
# Needs the plug-ins of an EmEditor installation; without them the script
# reports SKIP and exits 0.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_plugins.ps1 [-Out dir] [-NoBuild] [-PluginsDir dir]
#
# Exit code 0 when plugins_e2e_log.txt ends with "RESULT PASS" (or SKIP).
param(
    [string]$Out = "",
    [switch]$NoBuild,
    [string]$PluginsDir = (Join-Path $env:LOCALAPPDATA "Programs\EmEditor\PlugIns"),
    [string]$Plugins = "WordCount,Search,OpenDocuments,Explorer,Projects,Snippets,WordComplete,CommitList,WebPreview"
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not (Test-Path (Join-Path $PluginsDir "WordCount.dll"))) {
    Write-Host "SKIP: no hay plug-ins de EmEditor en $PluginsDir"
    exit 0
}
if (-not $NoBuild) { Build-E2e }
# The sandbox redirects LOCALAPPDATA: resolve the folder first.
$PluginsDir = (Resolve-Path $PluginsDir).Path
$sb = New-E2eSandbox "plugins" $Out

$a = Join-Path $sb.Tmp "uno.txt"
$b = Join-Path $sb.Tmp "dos.txt"
Write-NoBom $a "Primera linea con uno dos tres`r`nsegunda linea`r`n# tercera`r`n"
Write-NoBom $b "otra linea`r`nlinea con dos palabras`r`n"

# Plug-ins are off until the user turns each one on.
$on = ($Plugins -split "," | ForEach-Object { "`"$_.dll`": true" }) -join ", "
New-Item -ItemType Directory -Force -Path (Join-Path $sb.Tmp "appdata\MyEdit\plugins") | Out-Null
Write-NoBom (Join-Path $sb.Tmp "appdata\MyEdit\plugins\config.json") "{`"plugins`": {$on}}"

$env:MYEDIT_PLUGINS_DIR = $PluginsDir
$env:MYEDIT_E2E_PLUGINS = $Plugins
$env:MYEDIT_E2E_DIR = $sb.Out
# The host's shutdown trace (stderr) shows whether every plug-in closed or
# the exit watchdog had to end the process.
$env:MYEDIT_PLUGINS_TRACE = "1"
$trace = Join-Path $sb.Out "plugins_stderr.txt"
try {
    $p = Start-Process -FilePath $E2eExe -ArgumentList "`"$a`" `"$b`"" -PassThru -RedirectStandardError $trace
    if (-not $p.WaitForExit(180 * 1000)) {
        $p.Kill()
        throw "La app no termino en 180 s"
    }
} finally {
    Remove-Item Env:MYEDIT_PLUGINS_DIR, Env:MYEDIT_PLUGINS_TRACE -ErrorAction SilentlyContinue
}
$log = Join-Path $sb.Out "plugins_e2e_log.txt"
Show-Log $log
$closeLines = @(Get-Content $trace -ErrorAction SilentlyContinue | Where-Object { $_ -match "cierre|barra|se fuerza" })
$closeLines | ForEach-Object { Write-Host "    $_" }
$watchdog = [bool]($closeLines -match "se fuerza")
$delivered = [bool]($closeLines -match "eventos entregados")
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT PASS") { exit 1 }
if ($watchdog -or -not $delivered) {
    Write-Host "FAIL: un plug-in no termino de cerrarse (el vigilante de salida termino el proceso)"
    exit 1
}
exit 0
