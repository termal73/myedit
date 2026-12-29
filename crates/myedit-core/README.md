# myedit-core

**Español** · [English](README.en.md)

Motor de texto de **My Edit**, un editor para Windows pensado para abrir y editar
ficheros enormes (varios GB, más de 100 M de líneas) de forma instantánea.
Este crate no tiene interfaz: la UI (`app`, egui) se escribe aparte contra la API
pública de `Document`.

## Visión general

```
 fichero en disco ──mmap (solo lectura)──► Original ──┐
                                           + índice   │
 texto insertado ──────────────► bloques "add" ───────┼──► árbol de piezas (árbol B persistente)
                                                      │        │
                                                      │        ├─► lectura por líneas / bytes
                                                      │        ├─► búsqueda por ventanas
                                                      │        ├─► deshacer/rehacer (raíces)    
                                                      │        └─► guardado en streaming
```

| Módulo        | Responsabilidad |
|---------------|-----------------|
| `source.rs`   | Abre el fichero con el modo de compartición adecuado y lo proyecta en memoria (`memmap2`). Ficheros temporales propios. |
| `direct.rs`   | Lecturas sin búfer (sin caché) para los recorridos masivos de ficheros mayores que la RAM, búferes alineados y política `ReadMode`. |
| `index.rs`    | Índice de líneas disperso, construido en paralelo y publicado de forma progresiva. |
| `tree.rs`     | Piezas compactas (16 B), resumen (bytes + saltos de línea) y árbol B persistente con copia de camino. |
| `view.rs`     | Consultas de solo lectura: línea↔offset, rangos de línea, segmentos de visualización, iteración de trozos. |
| `encoding.rs` | Detección de codificación, transcodificación a UTF-8 y re-codificación al guardar. |
| `search.rs`   | Búsqueda literal y regex, hacia delante y hacia atrás, con ventanas en paralelo para coincidencias lejanas; palabra completa. |
| `fastscan.rs` | Primitivas SIMD: literal sin mayúsculas/minúsculas ASCII, conteo de fin de línea, límites de palabra. |
| `find_all.rs` | "Buscar todas" en paralelo por trozos con fusión ordenada: resultados en orden del fichero mientras se busca, con número de línea y vista previa; almacenamiento compacto (8–12 bytes por coincidencia). |
| `document.rs` | `Document`: edición, deshacer, guardado, integración de trabajos en segundo plano. |
| `change_log.rs` | Registro acotado de cambios (tramos de bytes + desplazamiento de líneas) que leen `changed_since`, `edits_since`, `map_offsets_since` y `line_changes_since`; los lotes multicursor, deshacer/rehacer y los cambios masivos/desconocidos (reemplazar todo, recargar) quedan registrados. |

## 1. Almacenamiento: mmap + piece table

* El fichero original se abre **en solo lectura** y se proyecta completo
  (`memmap2::Mmap`; en x64 el sistema pagina bajo demanda, así que abrir 2 GB
  cuesta ~2 ms).
* Las ediciones nunca tocan el mapa: el texto nuevo se añade a un buffer
  *append-only* ("add") y el documento es una secuencia de **piezas**
  `(buffer, inicio, longitud)`.
* El buffer add actual es un `Vec<u8>` que crece; cuando hace falta una
  instantánea (guardar, buscar en segundo plano) se **congela** en un
  `Arc<Vec<u8>>` inmutable (sin copiarlo) y se empieza otro; también al llegar
  a 4 MiB, así escribir nunca realoja un buffer enorme. Así las instantáneas son `Send + Sync`
  sin `unsafe` ni bloqueos.
* Cada pieza ocupa **16 bytes**: id de buffer (24 bits) + offset (40 bits),
  longitud de 32 bits y saltos de línea + 3 indicadores en otros 32 (las piezas
  del original miden como mucho 256 MiB; ficheros de hasta 1 TB).
* Las piezas viven en un **árbol B persistente** (`Arc<Node>`): hojas con hasta
  64 piezas contiguas en un array y nodos internos con hasta 32 hijos, cada uno
  con el `Summary` de su subárbol: bytes, número de saltos de línea, si empieza por
  `\n`, si acaba en `\r` y cuántas piezas siguen sin indexar. El resumen es un
  monoide: al concatenar `…\r` + `\n…` se descuenta un salto, de modo que un
  CRLF partido entre dos piezas cuenta una sola vez.
* Insertar, borrar, offset→línea y línea→offset son **O(log n)** en número de
  piezas, y la profundidad es de 4-5 niveles incluso con 60 M de piezas.
* Mutación con `Arc::make_mut`: si un nodo no está compartido se modifica en
  sitio; si lo comparte una instantánea o el historial de deshacer, se copia
  solo el camino (copy-on-write). Clonar un árbol es O(1).
* Escribir caracteres seguidos no crea una pieza por tecla: si la pieza anterior
  termina justo donde empieza el texto nuevo en el buffer add, se **alarga**
  (máximo 64 KiB por pieza, para que los escaneos dentro de una pieza sean baratos).

### Ficheros mayores que la RAM: lecturas sin caché

Recorrer un fichero proyectado mete cada página en el *working set* del proceso
y en la caché del sistema. Con un fichero mayor que la RAM (16 GB en un equipo
de 16 GB) eso expulsa a los demás programas y además lee a velocidad de fallo de
página (~1–2 GB/s, muy por debajo de un NVMe). Por eso los **recorridos
masivos** (índice de líneas, buscar siguiente/anterior lejano, buscar todas,
plan de reemplazar todo, guardado, análisis y filtros JSON) leen el fichero
original con `ReadFile` **sin búfer** (`FILE_FLAG_NO_BUFFERING |
FILE_FLAG_OVERLAPPED`, segundo handle obtenido con `ReOpenFile`, mismo modo de
compartición) en búferes alineados a 4 KiB propios de cada hilo:

* nada pasa por la caché ni por el mapa, así que la memoria del proceso queda
  acotada (búferes de 8–16 MB por hilo) y la memoria disponible del sistema no
  se hunde;
* cada lectura es una sola petición de 8–16 MB y los escaneos paralelos tienen
  una en vuelo por hilo, lo que satura el disco (repartir cada lectura en varias
  peticiones concurrentes resultó ser más lento);
* las lecturas de menos de 2 MB (pintar, cursor, vistas previas, consultas del
  índice) siguen usando el mapa: solo tocan las páginas visibles;
* si una lectura sin búfer falla (p. ej. sectores de más de 4 KiB) se vuelve al
  mapa para esa y las siguientes.

La política (`OpenOptions::read_mode`, ajuste "Lectura de archivos grandes" de
la app) es `Auto` por defecto: sin caché si el fichero ocupa al menos el 40 %
de la RAM física o el 60 % de la disponible al abrirlo (y mide ≥ 256 MB); si no,
lecturas por caché, para que las búsquedas repetidas sobre un fichero que cabe
en RAM vayan a velocidad de memoria. `Cached` y `Uncached` fuerzan cada modo.
Los ficheros que otro proceso tiene abiertos para escritura usan siempre el mapa
(una lectura sin búfer no vería sus escrituras aún en caché).

El fichero se sigue proyectando entero para el acceso aleatorio: en x64 la
proyección solo reserva espacio de direcciones y residen únicamente las páginas
que se leen. No se usan vistas deslizantes de 64–128 MB (como EmEditor): toda la
API de lectura presta `&[u8]` del mapa con la vida de la instantánea, y con los
recorridos masivos fuera del mapa el *working set* que queda (pantallas
visitadas) es pequeño (≈20 MB tras 300 saltos aleatorios en 16 GB).

## 2. Índice de líneas

* Terminadores: `\n`, `\r\n` y `\r` aislado. Las líneas se numeran desde 0; un
  fichero que acaba en salto tiene una última línea vacía.
* Dos tablas de checkpoints:
  * `(línea, offset)` cada 1.024 líneas (≈16 MB para 10⁹ líneas);
  * `L(fin de bloque)` cada 64 KiB, que acota el escaneo cuando las líneas son
    enormes (un fichero de 2 GB con una sola línea).
* Cualquier consulta hace una búsqueda binaria y un escaneo `memchr` (SIMD) de
  como máximo `min(1.024 líneas, 64 KiB)`.
* **Construcción**:
  1. `open()` indexa de forma síncrona el primer MiB → la primera pantalla está
     lista al volver (≈2 ms).
  2. El resto se reparte en segmentos de 4 MiB que procesa un pool de hilos con
     `std::thread::scope` (uno por núcleo, máximo 8; no hace falta `rayon`).
     Cada segmento cuenta líneas con números relativos; el hilo coordinador los
     fusiona **en orden** con una suma de prefijos y publica cada 32 MiB.
  3. Los CRLF partidos entre bloques o segmentos se resuelven porque cada
     escaneo puede mirar el byte siguiente del mapa.
* Mientras se indexa, `line_count()` devuelve `known` (líneas cuyo inicio ya se
  conoce), `complete = false` y `estimated` (extrapolación por bytes) para dimensionar
  la barra de desplazamiento. Las piezas que apuntan a zonas aún no indexadas se
  marcan como incompletas y `poll()` las recalcula.
* Se puede editar mientras se indexa (incluso en la zona sin indexar); los
  números de línea posteriores a la primera pieza incompleta no se exponen hasta
  que termina el índice.

## 3. Codificaciones

Internamente el documento **siempre es UTF-8**:

1. **BOM** UTF-8 / UTF-16 LE / UTF-16 BE.
2. UTF-16 sin BOM, si el patrón de bytes nulos alternos es inequívoco.
3. Validez UTF-8 sobre una muestra de **512 KiB** (secuencia truncada al final
   de la muestra = sigue siendo UTF-8).
4. Si no es UTF-8: **`chardetng`** (detector de Firefox) → Windows-1252, Shift_JIS,
   GBK, windows-1251, ISO-8859-x… (`Encoding::Other(&encoding_rs::Encoding)`).

* Los ficheros UTF-8 se proyectan tal cual (sin conversión). Las secuencias
  inválidas se muestran como U+FFFD pero se guardan byte a byte si no se editan.
* UTF-16 y codificaciones heredadas se **transcodifican a UTF-8 una sola vez**:
  * hasta 16 MiB (`INLINE_TRANSCODE_LIMIT`), en memoria y de forma síncrona;
  * por encima, un hilo en segundo plano escribe un temporal UTF-8 en `%TEMP%`
    (con progreso, `LoadState::Transcoding`), que después se proyecta e indexa.
    Durante la conversión el documento está vacío y es de solo lectura
    (`EditError::NotReady`). El temporal se borra al cerrar el documento.
* Al guardar se **re-codifica a la codificación original** y se conserva el BOM.
  Los caracteres no representables (p. ej. `日` en Windows-1252) se escriben como
  `?` y se informan en `SaveReport::unmappable_chars`.
* Los **finales de línea se conservan byte a byte**. `line_ending()` indica el
  estilo dominante y `newline()` el texto que la UI debe insertar al pulsar Intro.

## 4. API de lectura para la UI

```rust
let mut doc = Document::open(r"C:\logs\enorme.log")?;
// cada frame:
for ev in doc.poll() { /* DocEvent::IndexProgress, Saved, ... → repintar */ }
let lc = doc.line_count();               // LineCount { known, complete, estimated }
let texto = doc.line(n);                 // Option<Cow<str>>, máx. 1 MiB
let trozo = doc.line_slice(n, col, 4096); // ventana de una línea gigante
```

* `line(n)` devuelve un `Cow` **prestado** del mapa cuando la línea es UTF-8
  válido dentro de una sola pieza; se trunca a `MAX_LINE_FETCH` (1 MiB).
* `line_slice(n, col_start, max_bytes)` permite recorrer una línea de 2 GB.
* **Segmentos de visualización** para líneas muy largas:
  `display_segment_count(n)` y `display_segment(n, k)` cortan la línea en trozos
  virtuales de `DISPLAY_SEGMENT_BYTES` (32 KiB, ajustados a límites UTF-8). Solo
  existen en la vista: no se insertan en el texto ni se escriben al guardar, y
  concatenados reproducen la línea exacta.
* `offset_of_line`, `line_of_offset`, `line_range`, `line_len`, `byte_len`,
  `bytes(range)`, `text(range)`, `chunks(range)` (iteración sin copias).

## 5. Edición y deshacer

* `insert(offset, &str)`, `delete(range)`, `replace(range, &str)`.
  Los offsets deben caer en límites de carácter UTF-8 (`EditError::NotCharBoundary`).
* **Deshacer/rehacer** guarda versiones del árbol (su raíz), que comparten todos
  los nodos no modificados: deshacer o rehacer es un intercambio de raíz O(1),
  incluso tras reemplazar 30 M de coincidencias.
* Agrupación: la escritura continua se fusiona en un solo paso
  (`break_undo_coalescing()` corta la racha), y `begin_undo_group()` /
  `end_undo_group()` agrupan explícitamente. "Reemplazar todo" es un único paso.
* **Ediciones por lotes** (varios cursores / selección en columna):
  `apply_edits(&[(rango, texto)])` aplica de forma atómica rangos ordenados y sin
  solaparse (offsets previos al lote) como **un único paso** de deshacer. Hasta 64
  ediciones (o pocas respecto al número de piezas) se aplican una a una dentro de
  un grupo; los lotes grandes se empalman en un árbol nuevo en una pasada
  O(piezas + ediciones) y se guardan como intercambio de versión: deshacer y
  rehacer siguen siendo O(1) con miles de cursores.
* `is_dirty()` compara con la marca del último guardado.
* **Límite de memoria del deshacer**: `DEFAULT_UNDO_LIMIT` = 200 MB, configurable
  con `set_undo_limit()`. Cada paso cuenta solo la memoria que mantiene vivo él
  solo: el texto insertado, los nodos copiados por sus ediciones (copia de camino)
  y las piezas que eliminó. Al superarlo se descartan (hasta bajar al 75 %) primero
  los pasos de rehacer y después los pasos de deshacer **más antiguos** (siempre se conserva el último paso aunque por
  sí solo supere el límite); `poll()` emite `DocEvent::UndoTrimmed { dropped }`.
  Los bloques add y originales antiguos que ya nadie referencia se liberan. Si el
  estado guardado deja de ser alcanzable, el documento queda "sucio".
* **Límite de disco del deshacer**: la salida de las transformaciones enormes se
  vuelca a temporales `%TEMP%\.myedit-{pid}-{n}.tmp`; sus bytes se cargan al paso
  que los creó frente a `DEFAULT_UNDO_DISK_LIMIT` = 8 GB (`set_undo_disk_limit()`),
  con las mismas reglas que el límite de memoria. Los temporales que ya nadie
  referencia se borran al recortar el historial, al descartar los pasos de rehacer
  (editar tras deshacer), con `clear_undo()` y tras el remapeo posterior al guardado.
* **Restos de un cierre forzado**: al arrancar, la app borra en segundo plano
  (`remove_stale_temp_files()`) los `.myedit-{pid}-{n}.tmp` del directorio temporal
  cuyo proceso ya no existe; nunca los de un proceso vivo (ni si no se puede saber).

## 6. Búsqueda

* `SearchQuery::plain(..)` / `SearchQuery::regex(..)` (+ `.case_insensitive()`) →
  `compile()` → `Matcher` (`Send + Sync`, reutilizable).
* Literal sensible a mayúsculas: `memchr::memmem` (SIMD, ~17 GB/s). Literal sin
  distinguir mayúsculas y regex: crate `regex` sobre bytes, en modo multilínea y
  con CRLF (`^`/`$` por línea).
* El documento se recorre en **ventanas de 8 MiB** solapadas
  (`longitud del patrón − 1` para literales, 64 KiB para regex), y cada
  coincidencia la acepta solo la ventana en cuya parte no solapada empieza: no
  hay duplicados ni pérdidas en las fronteras de ventana o de pieza. Si el
  documento no está editado, la ventana se lee directamente del mapa sin copiar.
* `find_next(&m, desde)`, `find_prev(&m, antes_de)`.
* `find_all(&m, Some(MAX_HIGHLIGHT_MATCHES))`: hilo en segundo plano sobre una
  instantánea, con cancelación (`Arc<AtomicBool>`), progreso y resultados por un
  canal. Entrega como mucho `report_limit` rangos (10.000 para resaltar) pero
  **sigue contando** hasta el final (`found()`).
* `replace_all(&m, "texto")` (en regex admite `$1`, `${nombre}`) construye un
  nuevo conjunto de piezas en O(piezas + coincidencias); el texto de reemplazo
  literal se añade una sola vez al buffer add y todas las coincidencias lo
  comparten. Las coincidencias no se guardan en ninguna lista: el escaneo va
  alimentando un constructor que llena hojas del árbol B de abajo arriba (cada
  tramo sin cambios del original es una sola pieza). 30,7 M de reemplazos sobre
  2 GB: ~1 GB de piezas. `Snapshot::plan_replace_all_tracked` informa de la fase
  (`ReplacePhase::Searching` con bytes escaneados → `Applying` → `Done`).
  `replace_ranges(&rangos, "texto")` reemplaza rangos ya encontrados.

## 7. Guardado

1. Se toma una instantánea O(1) y un hilo escribe las piezas en un temporal
   **en la misma carpeta** (`.<nombre>.<pid>-<n>.myedit.tmp`) con un `BufWriter`
   de 4 MiB, re-codificando por bloques. El temporal hereda los atributos
   oculto/sistema/archivo y la fecha de creación del original.
2. `sync_all()` (FlushFileBuffers).
3. `rename` sobre el original, con **un reintento a los 50 ms** si falla por
   acceso denegado o violación de compartición (antivirus, indexador).
4. Se proyecta el fichero nuevo y se indexa en segundo plano; cuando termina, si
   no ha habido ediciones mientras tanto, el documento pasa a apuntar a él
   (`DocEvent::Remapped`, una sola pieza otra vez).

**El mmap del original y Windows.** Abrimos el original con
`FILE_SHARE_READ | FILE_SHARE_DELETE`. Con esa compartición, `std::fs::rename`
(que en Windows 10+ usa `FileRenameInfoEx` con semántica POSIX) **puede
reemplazar el fichero aunque esté proyectado**: el nombre pasa a apuntar al
fichero nuevo y nuestra proyección sigue leyendo los bytes antiguos hasta que la
soltamos (comprobado en NTFS). Gracias a eso el historial de deshacer sobrevive
al guardado. Si el sistema de ficheros no lo permite (FAT32/exFAT, algunos
recursos de red), se aplica el camino de respaldo: se **sueltan todas las
proyecciones** del original (lo que vacía el historial de deshacer), se reintenta
el rename y se reabre el fichero. Si aun así falla, el documento pasa a proyectar
el temporal ya escrito para no perder el contenido y se devuelve el error.

* `save()` / `save_as(ruta, SaveOptions)` en segundo plano (progreso con
  `save_progress()`, fin con `DocEvent::Saved`/`SaveFailed`); `save_blocking()` y
  `save_as_blocking()` para guardar de forma síncrona. Se puede seguir editando
  durante el guardado.
* `SaveOptions { encoding, bom }` permite convertir al guardar como.
* Las ACL no se copian: el fichero nuevo hereda las de la carpeta.

## 8. Modificaciones externas

* El original se abre **sin** compartición de escritura: otros procesos pueden
  leerlo, renombrarlo o borrarlo, pero no modificarlo mientras lo tenemos
  proyectado, así que el índice y la vista nunca quedan inconsistentes.
* Si otro proceso ya lo tiene abierto para escribir (un log vivo), la apertura
  sin compartición de escritura fallaría; entonces se reintenta concediéndola y
  `shared_write()` devuelve `true`. En ese modo, lo que el otro proceso añada no
  se ve hasta `reload()`, y Windows le impide truncar el fichero mientras esté
  proyectado.
* `check_external_change()` compara tamaño y fecha de modificación con los del
  momento de abrir/guardar (también detecta si otro programa lo reemplazó por
  rename); `reload()` descarta los cambios y vuelve a abrir.

## Concurrencia

`Document`, `Snapshot` y `Matcher` son `Send + Sync`. Los métodos de lectura usan
`&self`; los trabajos largos (índice, transcodificación, guardado, buscar todo)
corren en sus propios hilos y se integran con `poll()`, que es barato y está
pensado para llamarse una vez por frame.

## Rendimiento

Medido con `cargo run --release -p myedit-core --example bench_open -- --save`
(fichero generado de 2 GiB, 37,9 M de líneas, en caché del SO; Windows 11):

| Operación | Tiempo |
|---|---|
| `Document::open()` | 0,7–0,9 ms |
| Primera pantalla (open + 60 líneas) | 0,8–0,9 ms (18.588 líneas ya conocidas, ~38 M estimadas) |
| Índice completo (paralelo, 8 hilos) | 180–186 ms (≈11,5–12 GB/s); secuencial antes: 0,95 s |
| `line(n)` aleatorio | 4,5 µs |
| `line_of_offset` aleatorio | 1,35 µs |
| Insertar en línea aleatoria (10.000 ediciones) | 11 µs/edición; `line(n)` después: 7 µs |
| Deshacer 10.000 pasos | 8 ms |
| `find_next` literal, fichero completo | 137–153 ms (14–15,6 GB/s) |
| `find_next` sin distinguir mayúsculas | 214 ms (10 GB/s) |
| `find_all` regex `^\d{5}77777 ` | 147 ms (14,6 GB/s, 379 coincidencias) |
| `find_all` literal frecuente | 405 ms (348.966 coincidencias, 10.000 entregadas) |
| `save_as` 2 GiB (bloqueante, incluye fsync) | 1,0–1,4 s (1,5–2,2 GB/s) |

Con el fichero fuera de la caché, el índice queda limitado por la velocidad del disco.

Fichero mayor que la RAM (`--example bench_huge`; JSON de 15,65 GiB y 677 M de
líneas, 16 GB de RAM, NVMe Crucial P5 Plus con techo medido de 4,2–5,5 GB/s en
lectura sin búfer):

| Operación | v0.2.0 (mmap) | lecturas sin caché |
|---|---|---|
| Índice completo | 10,9 s (1,5 GB/s) | 3,7 s (4,5 GB/s) |
| `find_next` sin coincidencias | 5,7 s | 4,3 s (3,9 GB/s) |
| `find_all` literal / regex | 5,2–6,2 s | 3,7 s (4,5 GB/s) |
| *Working set* máximo del proceso | 12,6 GB | 0,27 GB |
| Memoria disponible del sistema (mínimo) | ~0 MB | ~9,9 GB (sin cambios) |

## Limitaciones conocidas

* Las coincidencias regex de más de 64 KiB que cruzan una frontera de ventana
  pueden perderse o truncarse. `find_prev` con regex usa iteración hacia delante
  dentro de cada ventana.
* Los ficheros UTF-16 y de codificaciones heredadas mayores de 16 MiB pasan por
  una conversión completa antes de poder mostrarse (con progreso).
* El texto de los bloques add se libera por bloques completos: un bloque solo se
  libera cuando ninguna pieza del documento ni del historial lo referencia.
* ISO-2022-JP y otras codificaciones de 7 bits son UTF-8 válido y se detectan
  como UTF-8; hay que forzarlas con `OpenOptions { encoding: Some(..) }`.
* No se detectan ficheros binarios (se abren como UTF-8/Windows-1252 y se
  guardan intactos si no se editan).
* Las ACL del fichero no se conservan al guardar.
