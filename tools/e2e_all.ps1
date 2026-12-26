# Builds the e2e binary once and runs every in-app e2e script in turn.
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_all.ps1 [-NoBuild]
#
# Exit code 0 when all of them pass.
param([switch]$NoBuild)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e; Build-E2eRelease }
$results = @()
foreach ($s in "e2e_commands", "e2e_multisel", "e2e_grep", "e2e_find", "e2e_json", "e2e_records", "e2e_combined", "e2e_lines", "e2e_searchsort", "e2e_display", "e2e_views", "e2e_workspace", "e2e_panels", "e2e_v05", "e2e_csv", "e2e_plugins", "e2e_macros", "e2e_filetools", "e2e_code", "e2e_gitai", "e2e_agent", "e2e_compare", "e2e_winhelp", "e2e_selection", "e2e_menus", "e2e_custom", "e2e_chords", "e2e_language", "e2e_filetypes", "e2e_groups", "e2e_utf7", "e2e_compare_wrap", "e2e_datafields", "e2e_startup") {
    Write-Host "=== $s"
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "$s.ps1") -NoBuild
    $results += [pscustomobject]@{ Script = $s; Ok = ($LASTEXITCODE -eq 0) }
}
$results | Format-Table -AutoSize
if ($results | Where-Object { -not $_.Ok }) { exit 1 }
exit 0
