# In-app e2e of the file tools (src/filetools_e2e.rs): byte and line ranges
# of a 3 GiB sparse file (read-only, written back in place and with a
# different length), fixed-width view, split + combine compared by hash,
# checksums (compared here with Get-FileHash), verify after save,
# statistics and the spell checker.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_filetools.ps1 [-Out dir] [-NoBuild] [-Gb 3]
#
# Exit code 0 when filetools_log.txt ends with "RESULT: PASS" and the
# checksums match. The big test files are deleted afterwards.
param(
    [string]$Out = "",
    [switch]$NoBuild,
    [int]$Gb = 3
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "filetools" $Out
$env:MYEDIT_E2E_FILETOOLS_DIR = $sb.Out
$env:MYEDIT_E2E_FILETOOLS_GB = "$Gb"
$ok = $true
try {
    Invoke-MyEdit @() 600
    $log = Join-Path $sb.Out "filetools_log.txt"
    Show-Log $log
    if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { $ok = $false }
    # Independent checksums of mid.txt.
    $sums = Join-Path $sb.Out "checksums.txt"
    if (-not (Test-Path $sums)) { throw "No se genero checksums.txt" }
    $mid = Join-Path $sb.Out "mid.txt"
    $want = @{
        "MD5"     = (Get-FileHash -Algorithm MD5 $mid).Hash.ToLower()
        "SHA-1"   = (Get-FileHash -Algorithm SHA1 $mid).Hash.ToLower()
        "SHA-256" = (Get-FileHash -Algorithm SHA256 $mid).Hash.ToLower()
    }
    foreach ($line in Get-Content $sums) {
        $name, $hex = $line -split " ", 2
        if ($want.ContainsKey($name)) {
            if ($want[$name] -eq $hex) { Write-Host "PASS $name coincide con Get-FileHash" }
            else { Write-Host "FAIL $name app=$hex Get-FileHash=$($want[$name])"; $ok = $false }
        }
    }
    Write-Host "Registro y captura en $($sb.Out)"
} finally {
    foreach ($f in "big.txt", "mid.txt", "combined.txt", "oneline.txt") {
        Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $sb.Out $f)
    }
    foreach ($d in "split_lines", "split_parts", "split_size", "split_sep") {
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue (Join-Path $sb.Out $d)
    }
}
if (-not $ok) { exit 1 }
exit 0
