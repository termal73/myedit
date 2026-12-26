# In-app e2e of code intelligence (src/code_e2e.rs) against the bundled fake
# language server (crates/myedit-lsp/src/bin/fake_lsp.rs): diagnostics with
# emoji/CJK positions, hover, definition, references, symbols, format, code
# actions, completion with snippets and tab stops at several carets,
# signature help, rename, problems panel, Tag Jump (F10), word completion,
# the ctags fallback, the size limit and user snippets. Config and data live
# in a temporary folder (APPDATA/LOCALAPPDATA redirected, update checks off,
# settings.json written without BOM); nothing is sent anywhere.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_code.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when code_log.txt ends with "RESULT: PASS".
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
# The fake server is always (re)built: it is tiny.
Push-Location $E2eRoot
try {
    & cargo build -p myedit-lsp --bin myedit-fake-lsp --target-dir (Join-Path $E2eRoot "target\e2e")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Pop-Location
}
$fake = Join-Path $E2eRoot "target\e2e\debug\myedit-fake-lsp.exe"
if (-not (Test-Path $fake)) { throw "No existe $fake" }

$sb = New-E2eSandbox "code" $Out
$work = Join-Path $sb.Tmp "proyecto"
New-Item -ItemType Directory -Force -Path $work | Out-Null

# Settings: the fake server for Rust; real servers off (clangd so that C uses
# the tags file), no mouse hover popups.
$settings = @{
    check_updates = $false
    codigo = @{
        info_al_pasar = $false
        servidores = @(
            @{ name = "fake"; languages = @("rust"); command = $fake; root_markers = @("Cargo.toml") },
            @{ name = "rust-analyzer"; enabled = $false },
            @{ name = "clangd"; enabled = $false }
        )
    }
} | ConvertTo-Json -Depth 6
Write-NoBom (Join-Path $sb.Tmp "appdata\MyEdit\settings.json") $settings

# Only a trusted project gets the server; loose files do not.
Write-NoBom (Join-Path $work "Cargo.toml") ""
$canon = "\\?\" + (Get-Item $work).FullName
$trust = @{ trusted = @(@{ path = $canon; subfolders = $true }) } | ConvertTo-Json -Depth 6
Write-NoBom (Join-Path $sb.Tmp "appdata\MyEdit\trusted_folders.json") $trust

$main = "struct Punto" + [char]::ConvertFromUtf32(0x1F600) + " {`n    fn norma(&self) {}`n}`nfn principal() {`n    let " + [string][char]0x540D + [char]0x524D + " = `"" + [char]::ConvertFromUtf32(0x1F389) + "`"; error TODO   `n    norma(); principal();`n}`n"
Write-NoBom (Join-Path $work "main.rs") $main
Write-NoBom (Join-Path $work "notes.txt") "main.rs:4:4: error: algo`nsintetico_largo palabra`n"
Write-NoBom (Join-Path $work "lib.c") "int ayuda(void) {`n  return 1;`n}`nint main(void) { return ayuda(); }`n"
Write-NoBom (Join-Path $work "tags") "!_TAG_FILE_SORTED`t1`t//`nayuda`tlib.c`t/^int ayuda(void) {`$/;`"`tf`n"
# Above the 16 MB limit.
$line = "// relleno para superar el limite de tamano del servidor de lenguaje`n"
$big = New-Object System.Text.StringBuilder
while ($big.Length -lt 17MB) { [void]$big.Append($line) }
Write-NoBom (Join-Path $work "big.rs") $big.ToString()

$env:MYEDIT_E2E_CODE_DIR = $sb.Out
$env:MYEDIT_E2E_CODE_WORK = $work
Invoke-MyEdit @((Join-Path $work "main.rs")) 600
$log = Join-Path $sb.Out "code_log.txt"
Show-Log $log
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
