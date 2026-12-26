<#
.SYNOPSIS
  In-app e2e of the "Datos" panel on CSV and SQL dumps (cargo feature e2e).

.DESCRIPTION
  Generates synthetic files in a temp folder, runs My Edit built with
  `--features e2e` (target\e2e) once per scenario with APPDATA redirected
  to the temp folder (check_updates = false, no network), lets
  src/json_e2e.rs drive the panel (no global input, screenshots taken by
  egui itself) and asserts on the result file it writes. The temp folder is
  deleted at the end unless -Keep.

    powershell -ExecutionPolicy Bypass -File tools\e2e_records.ps1 [-Rows 200000] [-Keep] [-NoBuild]
#>
param(
    [int]$Rows = 200000,
    [switch]$Keep,
    [switch]$NoBuild
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$env:CARGO_TARGET_DIR = Join-Path $repo 'target\e2e'
if (-not $NoBuild) {
    cargo build --release -p myedit-app --features e2e --manifest-path (Join-Path $repo 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'build failed' }
}
$exe = Join-Path $env:CARGO_TARGET_DIR 'release\myedit.exe'
$work = Join-Path ([IO.Path]::GetTempPath()) ("myedit-e2e-records-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force $work | Out-Null
$appdata = Join-Path $work 'appdata'
New-Item -ItemType Directory -Force (Join-Path $appdata 'MyEdit') | Out-Null
$localappdata = Join-Path $work 'localappdata'
New-Item -ItemType Directory -Force $localappdata | Out-Null
[IO.File]::WriteAllText((Join-Path $appdata 'MyEdit\settings.json'), '{"check_updates": false}')

$utf8 = New-Object System.Text.UTF8Encoding($false)
$cities = @('Barcelona', 'Madrid', 'Zaragoza', 'Girona')

# --- synthetic CSV: quoted fields with ; and line breaks every 50 rows ---
$csv = Join-Path $work 'personas.csv'
$sb = New-Object System.Text.StringBuilder
[void]$sb.Append("id;nombre completo;ciudad;edad;importe;nota`r`n")
$expectCsv = 0
for ($i = 0; $i -lt $Rows; $i++) {
    $city = $cities[$i % 4]
    $age = 18 + ($i % 60)
    if ($city -eq 'Girona' -and $age -ge 70) { $expectCsv++ }
    $note = if ($i % 50 -eq 0) { "`"línea 1`nlínea 2; `"`"cita`"`"`"" } else { "n$i" }
    [void]$sb.Append("$i;Persona $i;$city;$age;$($i % 1000),$('{0:D2}' -f ($i % 100));$note`r`n")
}
[IO.File]::WriteAllText($csv, $sb.ToString(), $utf8)

# --- synthetic MySQL dump: two tables, extended inserts, escapes ---
$sql = Join-Path $work 'tienda.sql'
$sb = New-Object System.Text.StringBuilder
[void]$sb.Append("-- MySQL dump 10.13`n/*!40101 SET NAMES utf8mb4 */;`n")
[void]$sb.Append("CREATE TABLE ``clientes`` (``id`` int NOT NULL, ``nombre`` varchar(50), ``ciudad`` varchar(50), PRIMARY KEY (``id``)) ENGINE=InnoDB;`n")
[void]$sb.Append("INSERT INTO ``clientes`` VALUES (1,'Ana','Madrid'),(2,'O\'Neil','Bcn'),(3,'Eva; \`"la\`"','Girona');`n")
[void]$sb.Append("CREATE TABLE ``pedidos`` (``id`` int NOT NULL, ``cliente`` int, ``total`` decimal(10,2), ``nota`` text) ENGINE=InnoDB;`n")
$expectSql = 0
$firstSql = $null
$id = 0
for ($s = 0; $s -lt [math]::Ceiling($Rows / 1000); $s++) {
    [void]$sb.Append("INSERT INTO ``pedidos`` VALUES ")
    for ($k = 0; $k -lt 1000; $k++) {
        $cli = 1 + ($id % 3)
        $total = ($id * 7) % 100
        # The value written is total.25, so 50.25 > 50 matches.
        if ($total -ge 50 -and ($cli -eq 1 -or $cli -eq 3)) {
            $expectSql++
            if ($null -eq $firstSql) { $firstSql = "($id,$cli,$total.25,'it\'s; pedido $id')" }
        }
        if ($k -gt 0) { [void]$sb.Append(',') }
        [void]$sb.Append("($id,$cli,$total.25,'it\'s; pedido $id')")
        $id++
    }
    [void]$sb.Append(";`n")
}
[IO.File]::WriteAllText($sql, $sb.ToString(), $utf8)

function Invoke-Scenario($name, $file, [hashtable]$vars) {
    $shots = Join-Path $work "shots-$name"
    New-Item -ItemType Directory -Force $shots | Out-Null
    $result = Join-Path $work "$name.result.txt"
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $exe
    $psi.Arguments = "`"$file`""
    $psi.UseShellExecute = $false
    $psi.EnvironmentVariables['APPDATA'] = $appdata
    $psi.EnvironmentVariables['LOCALAPPDATA'] = $localappdata
    $psi.EnvironmentVariables['MYEDIT_E2E_JSON_DIR'] = $shots
    $psi.EnvironmentVariables['MYEDIT_E2E_JSON_RESULT'] = $result
    foreach ($k in $vars.Keys) { $psi.EnvironmentVariables[$k] = $vars[$k] }
    $t = [Diagnostics.Stopwatch]::StartNew()
    $p = [Diagnostics.Process]::Start($psi)
    $peak = 0
    while (-not $p.WaitForExit(200)) {
        try { $p.Refresh(); if ($p.PeakWorkingSet64 -gt $peak) { $peak = $p.PeakWorkingSet64 } } catch {}
        if ($t.Elapsed.TotalSeconds -gt 300) { $p.Kill(); throw "${name}: timeout" }
    }
    if (-not (Test-Path $result)) { throw "${name}: no result file (exit $($p.ExitCode))" }
    $r = @{}
    foreach ($line in Get-Content $result -Encoding UTF8) {
        $i = $line.IndexOf('=')
        if ($i -gt 0) { $r[$line.Substring(0, $i)] = $line.Substring($i + 1) }
    }
    $shotsN = (Get-ChildItem $shots -Filter *.bmp).Count
    # Selections left after the jump to a record (the app starts it from
    # three selections; the jump must keep only one).
    $sels = Join-Path $shots 'json_jump_sels.txt'
    if (Test-Path $sels) { $r['jump_selections'] = (Get-Content $sels -Raw).Trim() }
    Write-Host ("[{0}] {1:N1} s, pico WS {2:N0} MB, {3} capturas: {4}" -f $name, $t.Elapsed.TotalSeconds, ($peak / 1MB), $shotsN, (($r.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' | '))
    return $r
}

function Assert-Equal($what, $got, $want) {
    if ("$got" -ne "$want") { throw "FALLO ${what}: obtenido '$got', esperado '$want'" }
    Write-Host "  ok $what = $want"
}

try {
    $r = Invoke-Scenario 'csv-native' $csv @{ 'MYEDIT_E2E_JSON_QUERY' = '.ciudad == "Girona" and .edad >= 70'; 'MYEDIT_E2E_JSON_FIELD' = '.ciudad' }
    Assert-Equal 'csv formato' $r['format'] 'CSV'
    Assert-Equal 'csv registros' $r['records'] $Rows
    Assert-Equal 'csv coincidencias' $r['matched'] $expectCsv
    Assert-Equal 'csv salto: una sola seleccion' $r['jump_selections'] 1

    $r = Invoke-Scenario 'csv-sql' $csv @{ 'MYEDIT_E2E_JSON_QUERY' = "SELECT ciudad, COUNT(*), AVG(edad) FROM personas GROUP BY ciudad ORDER BY 2 DESC" }
    Assert-Equal 'csv sql agregado filas' $r['aggregate_rows'] 4
    Assert-Equal 'csv sql modo' $r['sql_mode'] 'true'

    $r = Invoke-Scenario 'sql-dump' $sql @{ 'MYEDIT_E2E_JSON_TABLE' = 'pedidos'; 'MYEDIT_E2E_JSON_QUERY' = 'total > 50 AND cliente IN (1, 3)' }
    Assert-Equal 'sql formato' $r['format'] 'SQL'
    Assert-Equal 'sql tabla' $r['table'] 'pedidos'
    Assert-Equal 'sql registros' $r['records'] ([math]::Ceiling($Rows / 1000) * 1000)
    Assert-Equal 'sql coincidencias' $r['matched'] $expectSql
    Assert-Equal 'sql primer registro (bytes exactos)' $r['first_record'] $firstSql
    $bytes = [IO.File]::ReadAllBytes($sql)
    $start = [int64]$r['first_start']
    $len = $utf8.GetByteCount($firstSql)
    Assert-Equal 'sql offset en el fichero' ($utf8.GetString($bytes, $start, $len)) $firstSql
    Assert-Equal 'sql salto: una sola seleccion' $r['jump_selections'] 1

    $r = Invoke-Scenario 'sql-from' $sql @{ 'MYEDIT_E2E_JSON_QUERY' = "SELECT * FROM clientes WHERE nombre = 'O''Neil'" }
    Assert-Equal 'sql FROM tabla' $r['table'] 'clientes'
    Assert-Equal 'sql FROM coincidencias' $r['matched'] 1
    Assert-Equal 'sql FROM registro' $r['first_record'] "(2,'O\'Neil','Bcn')"
    Write-Host "`nE2E de registros: todo correcto"
}
finally {
    if ($Keep) { Write-Host "Ficheros en $work" } else { Remove-Item -Recurse -Force $work }
}
