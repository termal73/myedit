<p align="center">
  <img src="docs/icon.png" width="112" height="112" alt="Icono de My Edit">
</p>

<h1 align="center">My Edit</h1>

<p align="center">Editor de texto para <b>archivos enormes</b>, en Windows y Linux. Escrito en Rust.</p>

<p align="center">
  <a href="https://github.com/termal73/myedit/releases/latest"><img src="https://img.shields.io/github/v/release/termal73/myedit" alt="Versión"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-blue" alt="Windows y Linux">
  <img src="https://img.shields.io/badge/license-AGPL--3.0-green" alt="AGPL-3.0">
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-stable-orange?logo=rust" alt="Rust"></a>
</p>

<p align="center"><b>Español</b> · <a href="README.en.md">English</a></p>

<p align="center">
  <img src="docs/screenshots/datos-json.png" alt="My Edit filtrando un JSON Lines con el panel Datos" width="900">
</p>

Abre volcados, logs y exportaciones de varios GB sin cargarlos en memoria, y los edita, busca, filtra y guarda como si fueran pequeños.

## Benchmarks

Mismo PC y mismos archivos para los cuatro: Notepad++ 8.8.5, EmEditor 25.3.1, VS Code 1.149.0 y My Edit 0.8.4. En negrita, el mejor de cada fila.

**Hasta que aparece el archivo**

| Archivo | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 100 KB | **0,12 s** | 0,39 s | 0,29 s | 0,94 s |
| 10 MB | **0,12 s** | 0,37 s | 0,32 s | 0,95 s |
| 100 MB | **0,13 s** | 0,52 s | 0,40 s | 0,95 s |
| 1 GB | **0,14 s** | 0,39 s | 1,34 s | 0,94 s |
| 5 GB | **0,14 s** | 0,38 s | — | 0,96 s |

**Hasta que termina de cargar**

| Archivo | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 100 KB | **0,20 s** | 0,41 s | 0,52 s | 4,95 s |
| 10 MB | **0,20 s** | 0,42 s | 0,52 s | 9,61 s |
| 100 MB | **0,21 s** | 0,52 s | 0,61 s | 6,07 s |
| 1 GB | **0,21 s** | 1,02 s | 1,86 s | 10,27 s |
| 5 GB | **0,93 s** | 3,28 s | — | 4,33 s |

**Pico de memoria al abrirlo**

| Archivo | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 100 KB | **15 MB** | 77 MB | 69 MB | 1.467 MB |
| 10 MB | **19 MB** | 130 MB | 94 MB | 1.618 MB |
| 100 MB | **19 MB** | 752 MB | 281 MB | 1.659 MB |
| 1 GB | **22 MB** | 522 MB | 1.168 MB | 2.846 MB |
| 5 GB | **163 MB** | 1.741 MB | — | 1.440 MB |

**Buscar un texto que solo está en la última línea**

| Archivo | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 10 MB | **1 ms** | 2 ms | 24 ms | 14 ms |
| 100 MB | **3 ms** | 15 ms | 220 ms | 259 ms |
| 1 GB | **28 ms** | 162 ms | 2.218 ms | 370 ms |
| 5 GB | **0,71 s** | 0,86 s | — | — |

Cómo se ha medido:

- Ryzen 5 5600X, 16 GB de RAM, SSD NVMe y Windows 11 Pro. Registros de texto con líneas de unos 100 bytes.
- Mediana de 3 aperturas y de 5 búsquedas, con el archivo ya leído una vez y el resto del PC en reposo.
- La memoria es la privada de todos los procesos del editor. No cuenta las páginas del propio archivo proyectado en memoria, que el sistema puede soltar cuando quiera.
- La carga de VS Code incluye el arranque de sus extensiones y servicios.
- El guion (—) indica que no hay resultado: Notepad++ pide confirmación antes de abrir archivos tan grandes y VS Code no dio el de la búsqueda en el tiempo de la prueba.
- My Edit dibuja con el procesador, que es lo normal en Windows. Con la tarjeta gráfica activada gasta más memoria.

Son los resultados de un solo equipo. Para repetirlos en el tuyo: [`tools/bench/editors.py`](tools/bench/editors.py) (apertura) y [`tools/bench/search.py`](tools/bench/search.py) (búsqueda).

## Funciones

- **Archivos enormes**: el archivo se proyecta en memoria en solo lectura y los cambios van a un árbol de piezas. El índice de líneas se construye en segundo plano. Si el archivo no cabe en la RAM, se lee del disco sin pasar por la caché del sistema.
- **Buscar y reemplazar**: literal, sin distinguir mayúsculas, expresiones regulares y palabra completa; lista de todas las coincidencias en vivo; búsqueda y reemplazo en carpetas.
- **Panel Datos**: estructura, filtros y consultas con sintaxis SQL sobre JSON, JSON Lines, CSV/TSV y volcados SQL. Los resultados se exportan.
- **CSV en rejilla**: ordenar, unir, tablas dinámicas y validación.
- **Edición**: selección múltiple y en columna, plegado, marcadores, minimapa y más de 60 transformaciones de texto.
- **Comparar** dos documentos lado a lado, también en hexadecimal.
- **Código**: resaltado, servidores de lenguaje (LSP), fragmentos, ctags y Git integrado.
- **Macros** en JavaScript y, en Windows, compatibilidad con complementos de EmEditor (desactivada hasta que la enciendas).
- **IA opcional**, apagada hasta que configuras un proveedor (Claude, compatible con OpenAI o local con Ollama o llama.cpp).
- **Guardado seguro**: escribe en un temporal y reemplaza de forma atómica, avisa si otro programa ha cambiado el archivo y recupera los cambios tras un cierre inesperado.
- **Carpetas de confianza**: Git y los servidores de lenguaje no se ejecutan en una carpeta hasta que la apruebas.
- Paleta de comandos, atajos configurables e interfaz en español e inglés.

La ayuda completa está en [docs/help.md](docs/help.md) y los atajos en [docs/keymap.md](docs/keymap.md).

## Capturas

| CSV en rejilla | Comparar |
|---|---|
| ![CSV en rejilla](docs/screenshots/csv.png) | ![Comparar dos archivos](docs/screenshots/comparar.png) |

Vista hexadecimal al final de un archivo de 2,44 GB:

![Vista hexadecimal](docs/screenshots/hexadecimal.png)

## Instalación

Descarga la última versión en [Releases](https://github.com/termal73/myedit/releases/latest).

- **Windows** (x64): `MyEdit-<versión>.exe`. No necesita instalador. El ejecutable no lleva firma de código, así que SmartScreen puede avisar la primera vez.
- **Linux** (x86_64, glibc 2.30 o posterior): `MyEdit-<versión>-x86_64.AppImage`. Dale permiso con `chmod +x` y ejecútala.

`SHA256SUMS` permite comprobar la descarga. La aplicación busca versiones nuevas en este repositorio y verifica su firma ed25519 antes de instalarlas; se puede desactivar en el menú Ayuda.

En Linux está probada en contenedor con pantalla virtual, todavía no en un escritorio real.

## Compilar

Con Rust estable:

```sh
cargo build --release -p myedit-app
cargo test --workspace
```

En Linux hacen falta las cabeceras de X11, Wayland y xkbcommon. La AppImage se genera en un contenedor con `tools/linux/run.sh sh tools/build_appimage.sh`.

## Estructura

| Crate | Contenido |
|---|---|
| `myedit-core` | Motor de texto: proyección en memoria, árbol de piezas, índice, búsqueda y guardado ([detalles](crates/myedit-core/README.md)) |
| `myedit-json`, `myedit-csv` | Filtros, consultas y operaciones sobre datos |
| `myedit-grep`, `myedit-diff`, `myedit-filetools` | Búsqueda en carpetas, comparación y utilidades de archivos |
| `myedit-lsp`, `myedit-git`, `myedit-ai` | Servidores de lenguaje, Git e IA |
| `myedit-plugins` | Anfitrión de complementos (Windows) |
| `app` | Interfaz con egui |

## Licencia

Copyright (C) 2026 Cristian Basso Suñé. [AGPL-3.0](LICENSE) o posterior: puedes usarlo, modificarlo y distribuirlo. Si distribuyes una versión modificada, o la ofreces a otros a través de una red, tienes que darles su código con la misma licencia. Los diccionarios de `crates/myedit-filetools/dict` y el código de `third_party` conservan sus propias licencias, incluidas en sus carpetas.

My Edit está inspirado en EmEditor, con código propio. No tiene relación con Emurasoft, Inc.; «EmEditor» es una marca suya y aquí solo se usa para describir la compatibilidad.
