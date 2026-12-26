# In-app e2e of the display features (src/display_e2e.rs): opens sample
# files in several languages, shows each one in the light, dark and system
# themes with the ruler, column guides and marks on, and saves an in-app
# screenshot of each (egui's own, no screen capture); then checks language
# detection, bracket jumps, manual highlighting, tab width and the
# character code. Config and data live in a temporary folder
# (APPDATA/LOCALAPPDATA redirected, update checks off).
#
#   powershell -ExecutionPolicy Bypass -File tools\e2e_display.ps1 [-Out dir] [-NoBuild]
#
# Exit code 0 when display_log.txt ends with "RESULT: PASS". The BMP
# screenshots are also converted to PNG.
param(
    [string]$Out = "",
    [switch]$NoBuild
)
. (Join-Path $PSScriptRoot "e2e_common.ps1")
if (-not $NoBuild) { Build-E2e }
$sb = New-E2eSandbox "display" $Out
$d = $sb.Tmp

$samples = [ordered]@{
    "muestra.rs" = @'
// Ejemplo de resaltado: Rust
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct Cuenta<'a> {
    nombre: &'a str,
    saldo: i64,
}

/* Comentario de bloque
   en varias líneas */
fn total(cuentas: &[Cuenta]) -> i64 {
	let mut suma = 0;
    for c in cuentas {
        if c.saldo > 0 {
            suma += c.saldo; // solo positivos
        }
    }
    println!("total = {}\n", suma);
    suma
}
'@
    "muestra.py" = @'
# Ejemplo: Python
import os

@dataclass
class Pedido:
    """Docstring
    de varias líneas."""
    def importe(self, iva: float = 0.21) -> float:
        return round(self.base * (1 + iva), 2)

print(f"Hola {os.name}", None, True, 0x1F)
'@
    "muestra.json" = @'
{
  "nombre": "My Edit",
  "version": 5,
  "activo": true,
  "etiquetas": ["editor", "grande"],
  "padre": null
}
'@
    "muestra.md" = @'
# Título principal

Texto con **negrita**, *cursiva* y `código` en línea, más un [enlace](https://example.com).

- elemento de lista
- otro elemento
> una cita

```rust
let x = 1;
```
'@
    "muestra.csv" = @'
id;nombre;ciudad;importe;fecha
1;Ana;Terrassa;12,50;2024-01-31
2;"Pérez; Luis";Zaragoza;7,00;2024-02-01
3;Marta;Barcelona;100,25;2024-02-02
'@
    "muestra.log" = @'
2024-05-01 10:20:30.123 INFO  [main] Servicio iniciado en http://localhost:8080
2024-05-01 10:20:31.004 WARN  [pool] 3 conexiones lentas
2024-05-01 10:20:32.555 ERROR [db] Fallo al conectar: "timeout" tras 30 s
2024-05-01 10:20:33.000 DEBUG [cache] clave=abc 0x1F
'@
    "muestra.xml" = @'
<?xml version="1.0" encoding="utf-8"?>
<!-- Configuración -->
<config entorno="pro" activo='true'>
  <ruta>C:\datos &amp; más</ruta>
  <![CDATA[ texto <libre> ]]>
</config>
'@
    "muestra.yaml" = @'
# Despliegue
servicio: web
replicas: 3
activo: yes
puertos:
  - 80
  - 443
descripcion: |
  Texto en bloque
  de varias líneas
'@
    "muestra.ps1" = @'
<# Script de ejemplo #>
param([string]$Ruta = ".")
$archivos = Get-ChildItem -Path $Ruta -Recurse | Where-Object { $_.Length -gt 1KB }
if ($archivos.Count -eq 0) { Write-Host "Nada que hacer`n"; exit 0 }
'@
    "muestra.sql" = @'
-- Consulta de ejemplo
SELECT c.id, c.nombre, COUNT(*) AS pedidos
FROM clientes c
JOIN pedidos p ON p.cliente_id = c.id
WHERE c.alta >= '2024-01-01' /* año en curso */
GROUP BY c.id, c.nombre
ORDER BY pedidos DESC;
'@
}
$files = @()
foreach ($k in $samples.Keys) {
    $p = Join-Path $d $k
    Write-NoBom $p $samples[$k]
    $files += $p
}

$env:MYEDIT_E2E_DISPLAY_DIR = $sb.Out
Invoke-MyEdit $files 180
$log = Join-Path $sb.Out "display_log.txt"
Show-Log $log

# PNG copies of the screenshots (easier to view).
Add-Type -AssemblyName System.Drawing
Get-ChildItem $sb.Out -Filter *.bmp | ForEach-Object {
    $img = [System.Drawing.Image]::FromFile($_.FullName)
    $img.Save([System.IO.Path]::ChangeExtension($_.FullName, ".png"), [System.Drawing.Imaging.ImageFormat]::Png)
    $img.Dispose()
}
Write-Host "Capturas y registro en $($sb.Out)"
if ((Get-Content $log -Tail 1) -ne "RESULT: PASS") { exit 1 }
exit 0
