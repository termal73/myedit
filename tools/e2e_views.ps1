# In-app e2e of the split window, tab groups and hex view
# (src/views_e2e.rs): split, typing in one pane with the other following,
# F6, undo, synchronised scrolling, tab groups, hex editing, byte search,
# and a 2.5 GB sparse file opened as binary (time and peak memory checked;
# the file is deleted afterwards).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_views.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when views_log.txt ends with "RESULT: OK".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "views" $Out

$text = Join-Path $sb.Tmp "texto.txt"
$lines = 1..400 | ForEach-Object { "linea $_ del archivo de prueba de la ventana dividida" }
[System.IO.File]::WriteAllLines($text, $lines)

$bin = Join-Path $sb.Tmp "datos.bin"
$bytes = New-Object byte[] 1024
for ($i = 0; $i -lt $bytes.Length; $i++) { $bytes[$i] = [byte](($i * 7) % 251) }
$bytes[0] = 0; $bytes[1] = 0
$bytes[0x100] = 0xDE; $bytes[0x101] = 0xAD; $bytes[0x102] = 0xBE; $bytes[0x103] = 0xEF
[System.IO.File]::WriteAllBytes($bin, $bytes)

# 2.5 GB sparse file: "HEAD" + zeros + "TAIL", almost no disk space.
$big = Join-Path $sb.Tmp "enorme.bin"
$len = 2500MB
$fs = [System.IO.File]::Create($big)
$fs.Close()
& fsutil sparse setflag $big | Out-Null
$fs = [System.IO.File]::OpenWrite($big)
$fs.Write([byte[]](0x48, 0x45, 0x41, 0x44), 0, 4)
$fs.Seek($len - 4, [System.IO.SeekOrigin]::Begin) | Out-Null
$fs.Write([byte[]](0x54, 0x41, 0x49, 0x4C), 0, 4)
$fs.Close()

$env:MYEDIT_E2E_VIEWS_DIR = $sb.Out
try {
$p = Start-Process -FilePath $E2eExe -ArgumentList "`"$text`" `"$bin`" `"$big`"" -PassThru
# Private bytes = memory the app allocates. The working set also counts the
# file's pages read through the mapping (system cache, reclaimable), which
# grow while the background line index reads the file.
$peak = 0
$peakWs = 0
$sw = [System.Diagnostics.Stopwatch]::StartNew()
while (-not $p.HasExited) {
    try {
        $p.Refresh()
        if ($p.PrivateMemorySize64 -gt $peak) { $peak = $p.PrivateMemorySize64 }
        if ($p.WorkingSet64 -gt $peakWs) { $peakWs = $p.WorkingSet64 }
    } catch {}
    if ($sw.Elapsed.TotalSeconds -gt 180) { $p.Kill(); throw "La app no termino en 180 s" }
    Start-Sleep -Milliseconds 200
}
} finally {
    Remove-Item -Force $big -ErrorAction SilentlyContinue
}
$log = Join-Path $sb.Out "views_log.txt"
Show-Log $log
$peakMb = [math]::Round($peak / 1MB)
Write-Host "Memoria privada maxima: $peakMb MB (working set maximo $([math]::Round($peakWs / 1MB)) MB, incluye paginas del archivo proyectado) con un archivo de $([math]::Round($len / 1MB)) MB"
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: OK") { exit 1 }
if ($peakMb -gt 1024) { Write-Host "FAIL memoria"; exit 1 }
exit 0
