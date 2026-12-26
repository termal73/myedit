# Atajos de teclado predeterminados

Tabla generada a partir del registro de comandos (`crates/app/src/app_commands.rs`,
prueba `keymap_doc_is_up_to_date`). Para regenerarla:
`MYEDIT_WRITE_KEYMAP=1 cargo test -p myedit-app keymap_doc`.

Todos los atajos se pueden cambiar en *Herramientas › Atajos de teclado…*
(se guardan en `keybindings.json`). Los comandos sin menú están en la paleta
de comandos (`Ctrl+Shift+P`).

En Windows la tecla AltGr llega como `Ctrl+Alt`: un atajo propio
`Ctrl+Alt+<tecla>` cuya tecla escribe un carácter con AltGr en la
distribución de teclado actual (en español, por ejemplo, `Ctrl+Alt+E` es `€`
y `Ctrl+Alt+2` es `@`) puede impedir escribir ese carácter. Al asignarlo se
avisa (barra de estado y diálogo de atajos); los atajos predeterminados con
`Ctrl+Alt` usan teclas que no escriben nada con AltGr en español.

## Decisiones de 0.4.0

- `Ctrl+D` añade la siguiente coincidencia a la selección (selección múltiple);
`Ctrl+Shift+D` duplica la línea.
- `Ctrl+Shift+F` es *Buscar en archivos* y `Ctrl+Shift+H` *Reemplazar en
archivos*; *Buscar todas* pasa a `Ctrl+Alt+F`. `F4` / `Shift+F4` recorren los
resultados en archivos (`F8` / `Shift+F8` siguen siendo los de *Buscar todas*).
- `Esc` en el editor es un único comando (`edit.escape`): con varias selecciones
deja solo la principal; si no, cierra la barra de búsqueda. *Dejar solo la
selección principal* y *Cerrar la barra de búsqueda* siguen en la paleta sin
atajo propio.
- `Alt+Arriba` / `Alt+Abajo` mueven líneas; `Ctrl+Alt+Arriba` / `Ctrl+Alt+Abajo`
añaden cursores; `Alt+Mayús+flechas` hacen selección en columna.
- El panel de datos (JSON, CSV/TSV, volcados SQL) se abre y cierra con
  `Ctrl+Alt+D` (`datos.panel`; la rama proponía `Ctrl+Shift+D`, que es
  *Duplicar línea*). Sus acciones están en *Herramientas › Datos*.
- `Ctrl+Intro` / `Ctrl+Mayús+Intro` insertan una línea vacía debajo / encima.
- Archivos y sesiones (0.5.0): `Ctrl+Mayús+T` reabre la última pestaña cerrada,
`Ctrl+Mayús+V` abre el historial del portapapeles, `Ctrl+Mayús+W` cierra todas
(menos las fijadas), `Ctrl+Alt+S` guarda todo, `F5` inserta fecha y hora,
`Ctrl+Mayús+G` repite el último comando, `Ctrl+,` abre *Preferencias* y
`Ctrl+Mayús+O` busca en ellas, `Alt+Mayús+E` abre la carpeta del archivo.
- Macros: `Ctrl+Mayús+R` inicia o detiene la grabación, como en EmEditor;
*Ejecutar la macro actual* es `Alt+Mayús+P` porque `Ctrl+Mayús+P` (el de
EmEditor) es la paleta de comandos; la vista previa pasa a `Alt+Mayús+V`
para dejar `Ctrl+Mayús+R` a la grabación.
- Código (LSP, 0.6.0) respeta los atajos de 0.5.0: *Cambiar el nombre del
símbolo* es `Mayús+F6` (`F2` es *Marcador siguiente*), *Buscar referencias*
`Alt+Mayús+F12` (`Mayús+F12` quita la división), *Ir a un símbolo del
documento* `Alt+Mayús+O` (`Ctrl+Mayús+O` busca en las preferencias),
*Información del símbolo* `Ctrl+Mayús+I` (`Ctrl+I` es el código del
carácter), *Problemas* `Alt+Mayús+M` (`Ctrl+Mayús+M` pliega todo) y
*Problema siguiente / anterior* `Alt+F8` / `Alt+Mayús+F8` (ningún
comando de 0.5.0 los usa).
- Explorador y Git (0.6.0): `Ctrl+Mayús+E` abre el explorador de archivos,
como en VS Code (el panel de documentos abiertos queda sin atajo, en *Ver*
y en la paleta); el panel de Git es `Alt+Mayús+G` porque `Ctrl+Mayús+G`
repite el último comando.
- Selección, navegación y edición de líneas (0.7.0) usan teclas libres:
`Ctrl+L` selecciona la línea (repetido, añade la siguiente); `Ctrl+F8` y
`Ctrl+Mayús+F8` son los modos de selección normal y en columna (`F8` /
`Mayús+F8` siguen siendo resultado siguiente / anterior y `Alt+F8` el
problema siguiente); `Alt+Mayús+I` pone cursores al final de las líneas
seleccionadas; `Alt+Izquierda` / `Alt+Derecha` son *Atrás* / *Adelante*;
`Ctrl+Q` vuelve a la última posición editada; `Ctrl+RePág` / `Ctrl+AvPág`
van al principio / final de la ventana; `Ctrl+Mayús+Supr` /
`Ctrl+Mayús+Retroceso` borran hasta el final / el principio de la línea;
`Ctrl+'` y `` Ctrl+` `` ponen acento agudo / grave en la siguiente letra.
`Tab` / `Mayús+Tab` con varias líneas seleccionadas sangran / quitan la
sangría. El resto (seleccionar palabra, quitar la primera / última
selección, intercambiar extremos, invertir, movimientos lógicos, copiado y
pegado especial, saltos en los puntos de ajuste, Base64 de archivos,
comprobación de caracteres, nombres universales) queda sin atajo, en los
menús y en la paleta (`Ctrl+Mayús+P`).
- Cada macro de la carpeta de macros es un
comando `macro.user.<nombre>` al que se le puede asignar un atajo.
- `Ctrl+Shift+A` abre y cierra el *Panel de IA* (`ai.panel`); estaba libre. Los
comandos de IA que necesitan una conexión no aparecen en menús, paleta ni
atajos hasta que se conecta una IA (*Herramientas › IA › Conectar IA…*).
- Comparar (0.6.0): `Alt+F5` / `Alt+Mayús+F5` recorren las diferencias (como
*Ir al cambio siguiente* de VS Code; `F7` / `Mayús+F7` son del corrector
ortográfico, como en Office) y `Ctrl+F7` / `Ctrl+Mayús+F7` los caracteres
cambiados.
*Volver a comparar* no tiene atajo (`F5` ya inserta fecha y hora).
- Ningún atajo predeterminado se repite ni ocupa las teclas propias del editor
(flechas, Inicio/Fin, RePág/AvPág, Retroceso, Supr, Intro, Tab, con Mayús o
Ctrl): lo comprueban las pruebas `app_registry_is_consistent` y
`editor_keys_are_not_shadowed`.

## Decisiones de 0.8.0 (personalización)

- Atajos de dos pulsaciones: `Ctrl+K` estaba libre y es la única primera
pulsación predeterminada (`Ctrl+K, Ctrl+C` comenta, `Ctrl+K, Ctrl+U`
descomenta, como en Visual Studio; `Ctrl+K, M` abre el *Menú de
usuario*). Tras `Ctrl+K` la barra de estado espera la segunda tecla (`Esc`
cancela). Una primera pulsación que también es un atajo propio sigue
siendo ese atajo y la secuencia no se usa (aviso), así que una secuencia
nunca tapa una tecla; lo comprueban `editor_keys_are_not_shadowed` y las
pruebas de `keybindings.rs`. En `keybindings.json` se escriben
`"Ctrl+K, Ctrl+C"`.
- `Mayús+F10` abre el menú contextual del editor (estaba libre; `F10` es el
salto a etiqueta). Barra de herramientas, barra de funciones, barras
personalizadas, idioma, mosaico y cascada no tienen atajo: están en los
menús y en la paleta.

## Decisiones de 0.8.0 (resto)

- Menús: como mucho 20 entradas por nivel (prueba `menu_levels_are_short`);
lo menos usado pasa a submenús temáticos y todo menú o submenú más alto que
la ventana se desplaza. Ningún comando pierde su entrada
(`every_menu_entry_is_kept`); `Ctrl+Shift+P` sigue listándolos todos.
- Hasta 4 grupos de pestañas (en columnas, filas, mosaico o cascada); los
diseños guardados recuerdan cuántos grupos y su disposición.
- Inglés: el catálogo `i18n/en.tsv` está indexado por el texto español; la
prueba `every_text_has_english` exige traducción para todos los menús,
submenús, nombres de comando, descripciones y textos `tr("…")`.
- Tipos de archivo (`tools.file_types`): valores por extensión que mandan
sobre los generales mientras la pestaña tiene ese archivo (tabulación,
ajuste, resaltado); la codificación solo se aplica al abrir archivos sin
BOM y el fin de línea y la codificación solo a documentos vacíos.
- Sincronizar ajustes: copia simple de `settings.json` y `keybindings.json`
a una carpeta (sin servicios en la nube), comparando por SHA-256 con el
estado de la última sincronización; si cambiaron los dos lados se pregunta
mostrando las fechas. La clave `sync` (la carpeta, propia de cada equipo)
no se copia.
- Comparar: ajuste de línea con las filas alineadas (cada fila tan alta como
la más alta de los dos lados); comparar en hexadecimal hasta 16 MB por
lado (volcados en memoria); el plegado no se usa al comparar (las filas
alineadas muestran todas las líneas).
- Macros: se incluyen Sum, WrapTags, IPTip y ValidateXml propias
(`macro.install_samples`). Sin VBScript: no hay intérprete propio y My
Edit nunca ejecuta Windows Script Host. La tabla de identificadores EEID
es una sola para macros y plug-ins.
- Todos los comandos nuevos que escriben en disco, abren archivos o
guardan ajustes piden aprobación cuando los lanza la IA.

## Decisiones de 0.5.0 (líneas: filtro, marcadores, plegado)

- *Filtro* es `Ctrl+Shift+J` (`Ctrl+Shift+D`, el de EmEditor, es *Duplicar
línea*).
- Marcadores como en EmEditor: `Ctrl+F2` pone o quita, `F2` / `Shift+F2`
recorren (dando la vuelta) y `Ctrl+Shift+F2` los quita todos;
`Alt+F2` / `Alt+Shift+F2` pasan por los de todas las pestañas.
- Plegado: `Ctrl+M` pliega o despliega el bloque del cursor y
`Ctrl+Shift+M` pliega todo o despliega todo. Ir al bloque siguiente /
anterior es `Alt+AvPág` / `Alt+RePág` (`Alt+Abajo` / `Alt+Arriba` mueven
líneas).
- Marcadores de palabras: `F9` marca o desmarca la palabra del cursor,
`Shift+F9` los quita todos. `Ctrl+F3` / `Ctrl+Shift+F3` buscan la palabra
del cursor.

| Id | Nombre | Atajo | Menú |
|---|---|---|---|
| `file.new` | Nuevo | `Ctrl+N` | Archivo |
| `file.open` | Abrir… | `Ctrl+O` | Archivo |
| `file.clear_recent` | Borrar la lista de archivos recientes | — | — (paleta, Archivo) |
| `file.save` | Guardar | `Ctrl+S` | Archivo |
| `file.save_as` | Guardar como… | `Ctrl+Shift+S` | Archivo |
| `file.reload` | Recargar desde el disco | — | Archivo › Archivo actual |
| `file.close_tab` | Cerrar pestaña | `Ctrl+W` | Archivo |
| `file.exit` | Salir | `Alt+F4` (sistema) | Archivo |
| `edit.undo` | Deshacer | `Ctrl+Z` | Editar |
| `edit.redo` | Rehacer | `Ctrl+Y`, `Ctrl+Shift+Z` | Editar |
| `edit.cut` | Cortar | `Ctrl+X` | Editar |
| `edit.copy` | Copiar | `Ctrl+C` | Editar |
| `edit.paste` | Pegar | `Ctrl+V` | Editar |
| `edit.select_all` | Seleccionar todo | `Ctrl+A` | Editar |
| `edit.toggle_overwrite` | Modo sobrescribir (Insert) | `Insert` | Editar |
| `search.find` | Buscar… | `Ctrl+F` | Buscar |
| `search.replace` | Reemplazar… | `Ctrl+H` | Buscar |
| `search.find_next` | Buscar siguiente | `F3` | Buscar |
| `search.find_prev` | Buscar anterior | `Shift+F3` | Buscar |
| `search.find_all` | Buscar todas… | `Ctrl+Alt+F` | Buscar |
| `search.next_result` | Resultado siguiente | `F8` | Buscar |
| `search.prev_result` | Resultado anterior | `Shift+F8` | Buscar |
| `search.goto_line` | Ir a… | `Ctrl+G` | Buscar |
| `search.close_find_bar` | Cerrar la barra de búsqueda | — | — (paleta, Buscar) |
| `view.word_wrap` | Ajuste de línea | — | Ver |
| `view.show_whitespace` | Mostrar espacios en blanco | — | Ver |
| `view.results_panel` | Resultados de búsqueda | — | Ver › Paneles |
| `view.zoom_in` | Acercar | `Ctrl+Plus`, `Ctrl+Equals` | Ver › Zoom |
| `view.zoom_out` | Alejar | `Ctrl+Minus` | Ver › Zoom |
| `view.zoom_reset` | Restablecer zoom | `Ctrl+0` | Ver › Zoom |
| `view.theme.system` | Tema: según el sistema | — | Ver › Tema |
| `view.theme.light` | Tema: claro | — | Ver › Tema |
| `view.theme.dark` | Tema: oscuro | — | Ver › Tema |
| `view.large_reads.auto` | Lectura de archivos grandes: automático | — | Ver › Lectura de archivos grandes |
| `view.large_reads.cached` | Lectura de archivos grandes: usar caché | — | Ver › Lectura de archivos grandes |
| `view.large_reads.uncached` | Lectura de archivos grandes: sin caché | — | Ver › Lectura de archivos grandes |
| `tools.command_palette` | Paleta de comandos… | `Ctrl+Shift+P` | Herramientas |
| `tools.keybindings` | Atajos de teclado… | — | Herramientas |
| `window.next_tab` | Pestaña siguiente | `Ctrl+Tab` | Ventana |
| `window.prev_tab` | Pestaña anterior | `Ctrl+Shift+Tab` | Ventana |
| `help.check_updates` | Buscar actualizaciones… | — | Ayuda |
| `help.check_updates_on_start` | Buscar actualizaciones al iniciar | — | Ayuda |
| `help.about` | Acerca de My Edit | — | Ayuda |
| `edit.add_caret_above` | Añadir cursor en la línea anterior | `Ctrl+Alt+Up` | Editar › Selección múltiple |
| `edit.add_caret_below` | Añadir cursor en la línea siguiente | `Ctrl+Alt+Down` | Editar › Selección múltiple |
| `edit.add_next_occurrence` | Añadir la siguiente coincidencia a la selección | `Ctrl+D` | Editar › Selección múltiple |
| `edit.select_all_occurrences` | Seleccionar todas las coincidencias | `Alt+F3` | Editar › Selección múltiple |
| `edit.column_select_up` | Selección en columna hacia arriba | `Alt+Shift+Up` | Editar › Selección múltiple |
| `edit.column_select_down` | Selección en columna hacia abajo | `Alt+Shift+Down` | Editar › Selección múltiple |
| `edit.column_select_left` | Selección en columna hacia la izquierda | `Alt+Shift+Left` | Editar › Selección múltiple |
| `edit.column_select_right` | Selección en columna hacia la derecha | `Alt+Shift+Right` | Editar › Selección múltiple |
| `edit.single_selection` | Dejar solo la selección principal | — | Editar › Selección múltiple |
| `edit.escape` | Esc: dejar solo la selección principal o cerrar la búsqueda | `Escape` | — (solo atajo) |
| `convert.upper` | MAYÚSCULAS | `Ctrl+Shift+U` | Convertir › Mayúsculas y minúsculas |
| `convert.lower` | minúsculas | `Ctrl+U` | Convertir › Mayúsculas y minúsculas |
| `convert.title` | Tipo Título | — | Convertir › Mayúsculas y minúsculas |
| `convert.invert_case` | iNVERTIR mayúsculas | — | Convertir › Mayúsculas y minúsculas |
| `convert.snake` | snake_case | — | Convertir › Mayúsculas y minúsculas |
| `convert.camel` | camelCase | — | Convertir › Mayúsculas y minúsculas |
| `convert.pascal` | PascalCase | — | Convertir › Mayúsculas y minúsculas |
| `convert.kebab` | kebab-case | — | Convertir › Mayúsculas y minúsculas |
| `convert.constant` | CONSTANTE_MAYÚSCULAS | — | Convertir › Mayúsculas y minúsculas |
| `convert.base64_encode` | Codificar Base64 | — | Convertir › Codificar y decodificar |
| `convert.base64_decode` | Decodificar Base64 | — | Convertir › Codificar y decodificar |
| `convert.base64url_encode` | Codificar Base64 (URL) | — | Convertir › Codificar y decodificar |
| `convert.base64url_decode` | Decodificar Base64 (URL) | — | Convertir › Codificar y decodificar |
| `convert.url_encode` | Codificar URL (porcentaje) | — | Convertir › Codificar y decodificar |
| `convert.url_decode` | Decodificar URL (porcentaje) | — | Convertir › Codificar y decodificar |
| `convert.html_encode` | Codificar entidades HTML | — | Convertir › Codificar y decodificar |
| `convert.html_encode_numeric` | Codificar entidades HTML (numéricas) | — | Convertir › Codificar y decodificar |
| `convert.html_decode` | Decodificar entidades HTML | — | Convertir › Codificar y decodificar |
| `convert.json_escape` | Escapar cadena JSON | — | Convertir › Codificar y decodificar |
| `convert.json_unescape` | Desescapar cadena JSON | — | Convertir › Codificar y decodificar |
| `convert.ucn_encode` | Escapar como nombres universales (\uXXXX) | — | Convertir › Codificar y decodificar |
| `convert.ucn_decode` | Desescapar nombres universales (\uXXXX) | — | Convertir › Codificar y decodificar |
| `convert.nfc` | Normalizar Unicode NFC | — | Convertir › Unicode y ancho de caracteres |
| `convert.nfd` | Normalizar Unicode NFD | — | Convertir › Unicode y ancho de caracteres |
| `convert.nfkc` | Normalizar Unicode NFKC | — | Convertir › Unicode y ancho de caracteres |
| `convert.nfkd` | Normalizar Unicode NFKD | — | Convertir › Unicode y ancho de caracteres |
| `convert.fullwidth` | A ancho completo | — | Convertir › Unicode y ancho de caracteres |
| `convert.halfwidth` | A ancho medio | — | Convertir › Unicode y ancho de caracteres |
| `convert.tabify` | Espacios a tabuladores (sangría) | — | Convertir › Espacios y sangría |
| `convert.untabify` | Tabuladores a espacios | — | Convertir › Espacios y sangría |
| `edit.duplicate_line` | Duplicar línea | `Ctrl+Shift+D` | Convertir › Líneas |
| `edit.duplicate_selection` | Duplicar selección | — | Convertir › Líneas |
| `edit.delete_line` | Eliminar línea | `Ctrl+Shift+K` | Convertir › Líneas |
| `edit.move_line_up` | Mover línea arriba | `Alt+Up` | Convertir › Líneas |
| `edit.move_line_down` | Mover línea abajo | `Alt+Down` | Convertir › Líneas |
| `edit.insert_line_above` | Insertar línea vacía arriba | `Ctrl+Shift+Enter` | Convertir › Líneas |
| `edit.insert_line_below` | Insertar línea vacía debajo | `Ctrl+Enter` | Convertir › Líneas |
| `edit.join_lines` | Unir líneas | `Ctrl+J` | Convertir › Líneas |
| `edit.split_lines` | Dividir líneas por delimitador | — | Convertir › Líneas |
| `edit.wrap_lines` | Ajustar líneas al ancho | — | Convertir › Líneas |
| `edit.reverse_lines` | Invertir orden de las líneas | — | Convertir › Líneas |
| `edit.reverse_each_line` | Invertir caracteres de cada línea | — | Convertir › Líneas |
| `edit.trim_trailing` | Quitar espacios al final | — | Convertir › Espacios y sangría |
| `edit.trim_leading` | Quitar espacios al principio | — | Convertir › Espacios y sangría |
| `edit.trim_both` | Quitar espacios a ambos lados | — | Convertir › Espacios y sangría |
| `edit.remove_empty_lines` | Eliminar líneas vacías | — | Convertir › Espacios y sangría |
| `edit.collapse_blank_lines` | Contraer líneas vacías consecutivas | — | Convertir › Espacios y sangría |
| `edit.indent` | Aumentar sangría | — | Convertir › Espacios y sangría |
| `edit.outdent` | Reducir sangría | — | Convertir › Espacios y sangría |
| `edit.toggle_comment` | Alternar comentario de línea | `Ctrl+Slash` | Convertir › Comentarios |
| `edit.comment` | Comentar líneas | `Ctrl+K, Ctrl+C` | Convertir › Comentarios |
| `edit.uncomment` | Descomentar líneas | `Ctrl+K, Ctrl+U` | Convertir › Comentarios |
| `sort.asc` | Ordenar líneas ascendente | — | Convertir › Ordenar |
| `sort.desc` | Ordenar líneas descendente | — | Convertir › Ordenar |
| `sort.ignore_case` | Ordenar sin distinguir mayúsculas | — | Convertir › Ordenar |
| `sort.natural` | Ordenar en orden natural | — | Convertir › Ordenar |
| `sort.numeric` | Ordenar numéricamente | — | Convertir › Ordenar |
| `sort.length` | Ordenar por longitud | — | Convertir › Ordenar |
| `sort.column` | Ordenar por columna | — | Convertir › Ordenar |
| `sort.column_numeric` | Ordenar por columna (numérico) | — | Convertir › Ordenar |
| `sort.shuffle` | Orden aleatorio | — | Convertir › Ordenar |
| `sort.unique` | Ordenar y quitar duplicadas | — | Convertir › Quitar duplicados |
| `sort.dedupe_adjacent` | Quitar duplicadas consecutivas | — | Convertir › Quitar duplicados |
| `sort.dedupe_global` | Quitar duplicadas (conservar la primera) | — | Convertir › Quitar duplicados |
| `sort.words` | Ordenar por número de palabras (menos a más) | — | Convertir › Ordenar por tipo de dato |
| `sort.words_desc` | Ordenar por número de palabras (más a menos) | — | Convertir › Ordenar por tipo de dato |
| `sort.word` | Ordenar por la palabra N (la del cursor) | — | Convertir › Ordenar por tipo de dato |
| `sort.date` | Ordenar por fecha y hora (antiguas primero) | — | Convertir › Ordenar por tipo de dato |
| `sort.date_desc` | Ordenar por fecha y hora (recientes primero) | — | Convertir › Ordenar por tipo de dato |
| `sort.frequency` | Ordenar por frecuencia (menos frecuentes primero) | — | Convertir › Ordenar por tipo de dato |
| `sort.frequency_desc` | Ordenar por frecuencia (más frecuentes primero) | — | Convertir › Ordenar por tipo de dato |
| `sort.ipv4` | Ordenar direcciones IPv4 ascendente | — | Convertir › Ordenar por tipo de dato |
| `sort.ipv4_desc` | Ordenar direcciones IPv4 descendente | — | Convertir › Ordenar por tipo de dato |
| `sort.ipv6` | Ordenar direcciones IPv6 ascendente | — | Convertir › Ordenar por tipo de dato |
| `sort.ipv6_desc` | Ordenar direcciones IPv6 descendente | — | Convertir › Ordenar por tipo de dato |
| `sort.similarity` | Ordenar por similitud con la línea del cursor | — | Convertir › Ordenar por tipo de dato |
| `sort.group_similar` | Agrupar líneas similares | — | Convertir › Ordenar por tipo de dato |
| `sort.locale` | Ordenar alfabéticamente (regional, sin acentos ni mayúsculas) | — | Convertir › Ordenar |
| `sort.locale_desc` | Ordenar alfabéticamente descendente (regional) | — | Convertir › Ordenar |
| `sort.locale_es` | Ordenar alfabéticamente (español: ñ después de n) | — | Convertir › Ordenar |
| `sort.advanced_repeat` | Repetir la última ordenación avanzada | — | Convertir › Ordenar |
| `sort.dedupe_last` | Quitar duplicadas (conservar la última) | — | Convertir › Quitar duplicados |
| `sort.dedupe_options` | Quitar duplicadas con las opciones avanzadas | — | Convertir › Quitar duplicados |
| `sort.split_sort` | Ordenar cadenas divididas (en la selección) | — | Convertir › Ordenar por tipo de dato |
| `sort.split_dedupe` | Quitar cadenas divididas duplicadas (en la selección) | — | Convertir › Quitar duplicados |
| `sort.unique_count` | Contar líneas únicas | — | Convertir › Quitar duplicados |
| `grep.find` | Buscar en archivos… | `Ctrl+Shift+F` | Buscar |
| `grep.replace` | Reemplazar en archivos… | `Ctrl+Shift+H` | Buscar |
| `grep.next` | Siguiente resultado de archivos | `F4` | Buscar › Más opciones de búsqueda |
| `grep.prev` | Anterior resultado de archivos | `Shift+F4` | Buscar › Más opciones de búsqueda |
| `grep.cancel` | Cancelar búsqueda en archivos | — | — (paleta, Buscar) |
| `grep.toggle_results` | Mostrar u ocultar resultados de archivos | — | Ver › Paneles |
| `datos.panel` | Datos: mostrar u ocultar el panel (JSON, CSV, SQL) | `Ctrl+Alt+D` | Ver › Paneles |
| `datos.filtrar` | Datos: ejecutar la consulta | — | Herramientas › Datos |
| `datos.limpiar` | Datos: limpiar el filtro y los resultados | — | Herramientas › Datos |
| `datos.sintaxis` | Datos: alternar la sintaxis de la consulta (filtro / SQL) | — | Herramientas › Datos |
| `datos.reanalizar` | Datos: reanalizar el documento | — | Herramientas › Datos |
| `datos.exportar_csv` | Datos: exportar los resultados a CSV | — | Herramientas › Datos |
| `search.find_word_next` | Buscar la palabra del cursor | `Ctrl+F3` | Buscar › Más opciones de búsqueda |
| `search.find_word_prev` | Buscar la palabra del cursor hacia atrás | `Ctrl+Shift+F3` | Buscar › Más opciones de búsqueda |
| `search.count` | Contar coincidencias | — | Buscar › Más opciones de búsqueda |
| `search.in_selection` | Buscar solo en la selección | — | Buscar › Más opciones de búsqueda |
| `search.incremental` | Resaltar las coincidencias mientras escribes | — | Buscar › Más opciones de búsqueda |
| `search.escapes` | Secuencias de escape en texto normal (\n, \t, \xNN, \uNNNN) | — | Buscar › Más opciones de búsqueda |
| `search.all_tabs` | Buscar en todas las pestañas abiertas | — | Buscar › Más opciones de búsqueda |
| `search.clear_highlight` | Borrar el resaltado de búsqueda | — | Buscar › Más opciones de búsqueda |
| `search.bookmark_all` | Marcar todas las líneas que coinciden | — | Buscar › Más opciones de búsqueda |
| `filter.open` | Filtro… | `Ctrl+Shift+J` | Buscar › Filtro |
| `filter.word` | Filtrar por la palabra del cursor | — | Buscar › Filtro |
| `filter.clear` | Quitar el filtro | — | Buscar › Filtro |
| `filter.extract` | Extraer las líneas filtradas a un documento nuevo | — | Buscar › Filtro |
| `bookmark.toggle` | Poner o quitar marcador | `Ctrl+F2` | Buscar › Marcadores |
| `bookmark.next` | Marcador siguiente | `F2` | Buscar › Marcadores |
| `bookmark.prev` | Marcador anterior | `Shift+F2` | Buscar › Marcadores |
| `bookmark.next_all_tabs` | Marcador siguiente (todas las pestañas) | `Alt+F2` | Buscar › Marcadores |
| `bookmark.prev_all_tabs` | Marcador anterior (todas las pestañas) | `Alt+Shift+F2` | Buscar › Marcadores |
| `bookmark.clear` | Quitar todos los marcadores | `Ctrl+Shift+F2` | Buscar › Marcadores |
| `bookmark.clear_all_tabs` | Quitar los marcadores de todas las pestañas | — | Buscar › Marcadores |
| `bookmark.invert` | Invertir marcadores | — | Buscar › Marcadores |
| `bookmark.select` | Seleccionar las líneas marcadas | — | Buscar › Marcadores |
| `bookmark.copy` | Copiar las líneas marcadas | — | Buscar › Marcadores |
| `bookmark.cut` | Cortar las líneas marcadas | — | Buscar › Marcadores |
| `bookmark.delete` | Eliminar las líneas marcadas | — | Buscar › Marcadores |
| `bookmark.extract` | Extraer las líneas marcadas a un documento nuevo | — | Buscar › Marcadores |
| `wordmark.toggle` | Marcar o desmarcar la palabra del cursor | `F9` | Buscar › Marcadores de palabras |
| `wordmark.clear` | Quitar todos los marcadores de palabras | `Shift+F9` | Buscar › Marcadores de palabras |
| `fold.toggle` | Plegar o desplegar el bloque | `Ctrl+M` | Ver › Plegado y esquema |
| `fold.toggle_all` | Plegar todo o desplegar todo | `Ctrl+Shift+M` | Ver › Plegado y esquema |
| `fold.all` | Plegar todo | — | Ver › Plegado y esquema |
| `fold.unfold_all` | Desplegar todo | — | Ver › Plegado y esquema |
| `fold.level1` | Plegar el nivel 1 | — | Ver › Plegado y esquema |
| `fold.level2` | Plegar el nivel 2 | — | Ver › Plegado y esquema |
| `fold.level3` | Plegar el nivel 3 | — | Ver › Plegado y esquema |
| `fold.level4` | Plegar el nivel 4 | — | Ver › Plegado y esquema |
| `fold.level5` | Plegar el nivel 5 | — | Ver › Plegado y esquema |
| `fold.level6` | Plegar el nivel 6 | — | Ver › Plegado y esquema |
| `fold.level7` | Plegar el nivel 7 | — | Ver › Plegado y esquema |
| `fold.level8` | Plegar el nivel 8 | — | Ver › Plegado y esquema |
| `fold.next_node` | Ir al bloque siguiente | `Alt+PageDown` | Ver › Plegado y esquema |
| `fold.prev_node` | Ir al bloque anterior | `Alt+PageUp` | Ver › Plegado y esquema |
| `outline.move_up` | Mover el bloque arriba | — | Ver › Plegado y esquema |
| `outline.move_down` | Mover el bloque abajo | — | Ver › Plegado y esquema |
| `view.narrow` | Estrechar: mostrar solo las líneas seleccionadas | — | Ver › Plegado y esquema |
| `view.widen` | Ampliar: mostrar todo | — | Ver › Plegado y esquema |
| `tools.stats` | Estadísticas: cadenas frecuentes y líneas más largas… | — | Herramientas › Utilidades |
| `tools.regex` | Asistente de expresiones regulares… | — | Herramientas › Utilidades |
| `view.minimap` | Minimapa | — | Ver › Ayudas visuales |
| `view.scroll_marks` | Marcas en la barra de desplazamiento | — | Ver › Ayudas visuales |
| `view.bookmarks_panel` | Lista de marcadores | — | Ver › Paneles |
| `view.outline_panel` | Esquema (bloques) | — | Ver › Paneles |
| `view.markers_panel` | Lista de marcadores de palabras | — | Ver › Paneles |
| `search.mode_text` | Buscar texto o expresión regular | — | Buscar › Modo de búsqueda |
| `search.mode_number_range` | Buscar números en un rango (100..250) | — | Buscar › Modo de búsqueda |
| `search.mode_fuzzy` | Búsqueda aproximada (con diferencias) | — | Buscar › Modo de búsqueda |
| `search.mode_warning` | Buscar caracteres de aviso | — | Buscar › Modo de búsqueda |
| `search.advanced_regex` | Regex avanzada (lookaround y retroreferencias) | — | Buscar › Modo de búsqueda |
| `search.dot_all` | El punto (.) también coincide con los saltos de línea | — | Buscar › Modo de búsqueda |
| `search.overlapping` | Coincidencias solapadas | — | Buscar › Modo de búsqueda |
| `search.next_warning` | Siguiente carácter de aviso | — | Buscar › Caracteres de aviso |
| `search.prev_warning` | Carácter de aviso anterior | — | Buscar › Caracteres de aviso |
| `search.all_warnings` | Buscar todos los caracteres de aviso | — | Buscar › Caracteres de aviso |
| `search.batch` | Lote de búsquedas y reemplazos… | — | Buscar › Más opciones de búsqueda |
| `sort.advanced` | Ordenación avanzada (varias claves)… | — | Convertir › Ordenar |
| `sort.duplicates_advanced` | Duplicados avanzado… | — | Convertir › Quitar duplicados |
| `sort.bookmark_duplicates` | Marcar las líneas duplicadas (opciones de Duplicados avanzado) | — | Convertir › Quitar duplicados |
| `view.wrap.none` | Sin ajuste de línea | — | Ver › Modo de ajuste |
| `view.wrap.window` | Ajustar al ancho de la ventana | — | Ver › Modo de ajuste |
| `view.wrap.column` | Ajustar a un número de columnas | — | Ver › Modo de ajuste |
| `view.wrap.page` | Ajustar al ancho de la página | — | Ver › Modo de ajuste |
| `view.wrap.page_setup` | Página… | — | Ver › Modo de ajuste |
| `view.wrap.set_column` | Columnas del ajuste… | — | Ver › Modo de ajuste |
| `view.wrap.indent` | Sangría del ajuste | — | Ver › Modo de ajuste |
| `view.marks.spaces` | Marcas: espacios | — | Ver › Marcas |
| `view.marks.tabs` | Marcas: tabuladores | — | Ver › Marcas |
| `view.marks.eol` | Marcas: fin de línea (CR+LF ↵, LF ↓, CR ←) | — | Ver › Marcas |
| `view.marks.eof` | Marcas: fin del archivo | — | Ver › Marcas |
| `view.marks.control` | Marcas: caracteres de control | — | Ver › Marcas |
| `view.marks.wide` | Marcas: espacios anchos y de no separación | — | Ver › Marcas |
| `view.line_numbers` | Números de línea | — | Ver |
| `view.relative_numbers` | Números de línea relativos | — | Ver › Ayudas visuales |
| `view.ruler` | Regla | — | Ver › Ayudas visuales |
| `view.current_line` | Resaltar la línea actual | — | Ver › Ayudas visuales |
| `view.indent_guides` | Guías de sangría | — | Ver › Ayudas visuales |
| `view.column_guides` | Guías de columna | — | Ver › Ayudas visuales |
| `view.column_guides.edit` | Columnas de las guías… | — | Ver › Ayudas visuales |
| `view.highlight_word` | Resaltar la palabra bajo el cursor | — | Ver › Ayudas visuales |
| `view.change_marks` | Marcar las líneas cambiadas | — | Ver › Ayudas visuales |
| `view.bracket_match` | Resaltar paréntesis parejos | — | Ver › Ayudas visuales |
| `view.syntax` | Resaltado de sintaxis | — | Ver › Resaltado |
| `view.syntax.auto` | Resaltado: automático (por extensión) | — | Ver › Resaltado |
| `view.syntax.plain` | Resaltado: Texto sin formato | — | — (paleta, Ver) |
| `view.syntax.rust` | Resaltado: Rust | — | — (paleta, Ver) |
| `view.syntax.c` | Resaltado: C | — | — (paleta, Ver) |
| `view.syntax.cpp` | Resaltado: C++ | — | — (paleta, Ver) |
| `view.syntax.csharp` | Resaltado: C# | — | — (paleta, Ver) |
| `view.syntax.java` | Resaltado: Java | — | — (paleta, Ver) |
| `view.syntax.javascript` | Resaltado: JavaScript | — | — (paleta, Ver) |
| `view.syntax.typescript` | Resaltado: TypeScript | — | — (paleta, Ver) |
| `view.syntax.python` | Resaltado: Python | — | — (paleta, Ver) |
| `view.syntax.go` | Resaltado: Go | — | — (paleta, Ver) |
| `view.syntax.php` | Resaltado: PHP | — | — (paleta, Ver) |
| `view.syntax.sql` | Resaltado: SQL | — | — (paleta, Ver) |
| `view.syntax.json` | Resaltado: JSON | — | — (paleta, Ver) |
| `view.syntax.xml` | Resaltado: XML | — | — (paleta, Ver) |
| `view.syntax.html` | Resaltado: HTML | — | — (paleta, Ver) |
| `view.syntax.css` | Resaltado: CSS | — | — (paleta, Ver) |
| `view.syntax.markdown` | Resaltado: Markdown | — | — (paleta, Ver) |
| `view.syntax.yaml` | Resaltado: YAML | — | — (paleta, Ver) |
| `view.syntax.toml` | Resaltado: TOML | — | — (paleta, Ver) |
| `view.syntax.ini` | Resaltado: INI / configuración | — | — (paleta, Ver) |
| `view.syntax.shell` | Resaltado: Shell (sh, bash) | — | — (paleta, Ver) |
| `view.syntax.powershell` | Resaltado: PowerShell | — | — (paleta, Ver) |
| `view.syntax.batch` | Resaltado: Batch (cmd, bat) | — | — (paleta, Ver) |
| `view.syntax.log` | Resaltado: Registro (log) | — | — (paleta, Ver) |
| `view.syntax.csv` | Resaltado: CSV | — | — (paleta, Ver) |
| `view.syntax.tsv` | Resaltado: TSV | — | — (paleta, Ver) |
| `view.tab.2` | Ancho de tabulación: 2 | — | Ver › Tabulación y sangría |
| `view.tab.4` | Ancho de tabulación: 4 | — | Ver › Tabulación y sangría |
| `view.tab.8` | Ancho de tabulación: 8 | — | Ver › Tabulación y sangría |
| `view.tab.spaces` | Insertar espacios en lugar de tabuladores | — | Ver › Tabulación y sangría |
| `view.theme_colors` | Colores del tema… | — | Ver › Tema |
| `view.font` | Fuente… | — | Ver › Fuente y representación |
| `view.fallback_font` | Fuente para otros alfabetos… | — | Ver › Fuente y representación |
| `view.fallback_font_reset` | Quitar la fuente para otros alfabetos | — | Ver › Fuente y representación |
| `view.render_hinting` | Texto ajustado a los píxeles | — | Ver › Fuente y representación |
| `view.render_subpixel` | Posición de las letras por subpíxeles | — | Ver › Fuente y representación |
| `view.render_antialias` | Suavizado de bordes | — | Ver › Fuente y representación |
| `view.fullscreen` | Pantalla completa | `F11` | Ver |
| `view.always_on_top` | Siempre encima | — | Ver |
| `view.char_code` | Código del carácter bajo el cursor | `Ctrl+I` | Ver › Ayudas visuales |
| `search.goto_bracket` | Ir al paréntesis pareja | `Ctrl+CloseBracket` | Buscar › Ir a |
| `search.select_to_bracket` | Seleccionar hasta el paréntesis pareja | `Ctrl+Shift+CloseBracket` | Buscar › Ir a |
| `window.layouts` | Diseños de ventana… | — | Ventana |
| `window.split_horizontal` | Dividir horizontalmente | `Ctrl+F12` | Ventana › División |
| `window.split_vertical` | Dividir verticalmente | `Ctrl+Shift+F12` | Ventana › División |
| `window.unsplit` | Quitar la división | `Shift+F12` | Ventana › División |
| `window.sync_scroll` | Desplazamiento sincronizado | — | Ventana › División |
| `window.next_pane` | Cambiar de panel | `F6` | Ventana |
| `window.move_to_other_group` | Mover la pestaña al grupo siguiente | — | Ventana › Grupos de pestañas |
| `window.move_to_new_group` | Mover la pestaña a un grupo nuevo | — | Ventana › Grupos de pestañas |
| `window.arrange_columns` | Grupos: en columnas | — | Ventana › Grupos de pestañas |
| `window.arrange_rows` | Grupos: en filas | — | Ventana › Grupos de pestañas |
| `window.tile` | Grupos: mosaico | — | Ventana › Grupos de pestañas |
| `window.cascade` | Grupos: cascada | — | Ventana › Grupos de pestañas |
| `window.join_groups` | Unir los grupos de pestañas | — | Ventana › Grupos de pestañas |
| `view.hex` | Vista hexadecimal | `Ctrl+Shift+X` | Ver |
| `view.hex_for_binary` | Abrir los archivos binarios en vista hexadecimal | — | Ver › Lectura de archivos grandes |
| `hex.goto` | Ir al desplazamiento… | — | Buscar › Hexadecimal |
| `hex.find` | Buscar bytes… | — | Buscar › Hexadecimal |
| `hex.find_next` | Buscar bytes siguiente | — | Buscar › Hexadecimal |
| `hex.copy_hex` | Copiar como hexadecimal | — | Editar › Copiado especial |
| `hex.copy_text` | Copiar como texto | — | Editar › Copiado especial |
| `file.open_binary` | Abrir como binario… | — | Archivo › Abrir especial |
| `file.reopen_binary` | Reabrir como binario | — | Archivo › Abrir especial |
| `file.reopen_text` | Reabrir como texto | — | Archivo › Abrir especial |
| `compare.with_tab` | Comparar con la otra pestaña | — | Herramientas › Comparar |
| `compare.hex` | Comparar en hexadecimal | — | Herramientas › Comparar |
| `compare.with_file` | Comparar con… | — | Herramientas › Comparar |
| `compare.with_saved` | Comparar con la versión guardada | — | Herramientas › Comparar |
| `compare.with_clipboard` | Comparar con el portapapeles | — | Herramientas › Comparar |
| `compare.rescan` | Volver a comparar | — | Herramientas › Comparar |
| `compare.reset` | Terminar la comparación | — | Herramientas › Comparar |
| `compare.next` | Diferencia siguiente | `Alt+F5` | Herramientas › Comparar |
| `compare.prev` | Diferencia anterior | `Alt+Shift+F5` | Herramientas › Comparar |
| `compare.next_line` | Línea cambiada siguiente | — | Herramientas › Comparar |
| `compare.prev_line` | Línea cambiada anterior | — | Herramientas › Comparar |
| `compare.next_char` | Carácter cambiado siguiente | `Ctrl+F7` | Herramientas › Comparar |
| `compare.prev_char` | Carácter cambiado anterior | `Ctrl+Shift+F7` | Herramientas › Comparar |
| `compare.jump_to_other` | Ir al otro documento | — | Herramientas › Comparar |
| `compare.copy_to_other` | Copiar al otro lado | — | Herramientas › Comparar |
| `compare.copy_all_to_other` | Copiar todo al otro lado | — | Herramientas › Comparar |
| `compare.bookmark_changes` | Marcar las líneas cambiadas | — | Herramientas › Comparar |
| `compare.report` | Generar informe (diff unificado) | — | Herramientas › Comparar |
| `compare.report_html` | Generar informe HTML… | — | Herramientas › Comparar |
| `compare.ignore_case` | Ignorar mayúsculas y minúsculas | — | Herramientas › Opciones de comparación |
| `compare.ws_exact` | Espacios: comparar todos | — | Herramientas › Opciones de comparación |
| `compare.ws_edges` | Espacios: ignorar al principio y al final | — | Herramientas › Opciones de comparación |
| `compare.ws_amount` | Espacios: ignorar la cantidad | — | Herramientas › Opciones de comparación |
| `compare.ws_all` | Espacios: ignorar todos | — | Herramientas › Opciones de comparación |
| `compare.ignore_eol` | Ignorar los fines de línea | — | Herramientas › Opciones de comparación |
| `compare.ignore_blank_lines` | Ignorar las líneas en blanco | — | Herramientas › Opciones de comparación |
| `compare.ignore_comments` | Ignorar los comentarios | — | Herramientas › Opciones de comparación |
| `compare.ignore_encoding` | Ignorar la codificación | — | Herramientas › Opciones de comparación |
| `compare.wrap` | Ajuste de línea al comparar | — | Herramientas › Opciones de comparación |
| `compare.sync_carets` | Sincronizar los cursores | — | Herramientas › Opciones de comparación |
| `file.new_paste` | Nuevo y pegar | — | Archivo › Nuevo especial |
| `file.open_read_only` | Abrir como solo lectura… | — | Archivo › Abrir especial |
| `file.reopen_closed` | Reabrir pestaña cerrada | `Ctrl+Shift+T` | Archivo › Abrir recientes |
| `file.save_all` | Guardar todo | `Ctrl+Alt+S` | Archivo |
| `file.save_with_encoding` | Guardar con codificación… | — | Archivo › Archivo actual |
| `file.eol.crlf` | Convertir fin de línea a CRLF (Windows) | — | Archivo › Archivo actual |
| `file.eol.lf` | Convertir fin de línea a LF (Unix) | — | Archivo › Archivo actual |
| `file.eol.cr` | Convertir fin de línea a CR (Mac clásico) | — | Archivo › Archivo actual |
| `file.eol.cancel` | Cancelar la conversión de fin de línea | — | — (paleta, Archivo) |
| `file.rename` | Renombrar… | — | Archivo › Archivo actual |
| `file.verify` | Verificar con el archivo en disco (SHA-256) | — | Archivo › Archivo actual |
| `file.read_only` | Solo lectura | — | Archivo › Archivo actual |
| `file.properties` | Propiedades del archivo… | — | Archivo › Archivo actual |
| `file.copy_path` | Copiar ruta completa | — | Archivo › Ruta y carpeta |
| `file.copy_name` | Copiar nombre del archivo | — | Archivo › Ruta y carpeta |
| `file.copy_dir` | Copiar carpeta | — | Archivo › Ruta y carpeta |
| `file.reveal` | Abrir carpeta contenedora | `Alt+Shift+E` | Archivo › Ruta y carpeta |
| `file.terminal` | Abrir terminal aquí | — | Archivo › Ruta y carpeta |
| `workspace.save` | Guardar espacio de trabajo… | — | Archivo › Espacios de trabajo |
| `workspace.open` | Abrir espacio de trabajo… | — | Archivo › Espacios de trabajo |
| `file.save_close` | Guardar y cerrar | — | Archivo › Cerrar varias |
| `file.close_all` | Cerrar todas | `Ctrl+Shift+W` | Archivo › Cerrar varias |
| `file.close_others` | Cerrar las demás | — | Archivo › Cerrar varias |
| `file.close_unmodified` | Cerrar las que no tienen cambios | — | Archivo › Cerrar varias |
| `edit.undo_history` | Historial de deshacer… | — | Editar › Historial y repetición |
| `edit.repeat_last` | Repetir el último comando | `Ctrl+Shift+G` | Editar › Historial y repetición |
| `edit.repeat_n` | Repetir acción N veces… | — | Editar › Historial y repetición |
| `edit.paste_history` | Historial del portapapeles… | `Ctrl+Shift+V` | Editar › Pegado especial |
| `edit.paste_quoted` | Pegar entre comillas (> ) | — | Editar › Pegado especial |
| `edit.paste_single_line` | Pegar como una sola línea | — | Editar › Pegado especial |
| `edit.auto_copy` | Copiar al seleccionar | — | Editar › Pegado especial |
| `insert.datetime` | Fecha y hora | `F5` | Editar › Insertar |
| `insert.file_name` | Nombre del archivo | — | Editar › Insertar |
| `insert.file_path` | Ruta completa del archivo | — | Editar › Insertar |
| `insert.uuid` | GUID / UUID | — | Editar › Insertar |
| `insert.char_code` | Carácter por código… | — | Editar › Insertar |
| `insert.sequence` | Secuencia numérica… | — | Editar › Insertar |
| `insert.repeat` | Texto repetido… | — | Editar › Insertar |
| `insert.file` | Archivo… | — | Editar › Insertar |
| `tools.preferences` | Preferencias… | `Ctrl+Comma` | Herramientas |
| `tools.search_settings` | Buscar en las preferencias… | `Ctrl+Shift+O` | Herramientas |
| `tools.external` | Herramientas externas… | — | Herramientas › Integración con el sistema |
| `tools.export_settings` | Exportar ajustes… | — | Herramientas › Ajustes |
| `tools.import_settings` | Importar ajustes… | — | Herramientas › Ajustes |
| `tools.reset_settings` | Restablecer todos los ajustes… | — | Herramientas › Ajustes |
| `window.pin_tab` | Fijar pestaña | — | Ventana |
| `window.move_tab_left` | Mover pestaña a la izquierda | — | Ventana |
| `window.move_tab_right` | Mover pestaña a la derecha | — | Ventana |
| `window.sort_tabs.name` | Ordenar pestañas por nombre | — | Ventana › Ordenar pestañas |
| `window.sort_tabs.type` | Ordenar pestañas por tipo | — | Ventana › Ordenar pestañas |
| `window.sort_tabs.modified` | Ordenar pestañas por fecha de modificación | — | Ventana › Ordenar pestañas |
| `window.sort_tabs.path` | Ordenar pestañas por ruta | — | Ventana › Ordenar pestañas |
| `edit.select_word` | Seleccionar palabra | — | Editar › Seleccionar |
| `edit.select_line` | Seleccionar línea | `Ctrl+L` | Editar › Seleccionar |
| `edit.selection_mode` | Modo de selección | `Ctrl+F8` | Editar › Seleccionar |
| `edit.box_selection_mode` | Modo de selección en columna | `Ctrl+Shift+F8` | Editar › Seleccionar |
| `edit.swap_selection_ends` | Intercambiar los extremos de la selección | — | Editar › Seleccionar |
| `edit.invert_selection` | Invertir la selección | — | Editar › Seleccionar |
| `edit.deselect_first` | Quitar la primera selección | — | Editar › Selección múltiple |
| `edit.deselect_last` | Quitar la última selección | — | Editar › Selección múltiple |
| `edit.carets_line_starts` | Cursores al inicio de las líneas seleccionadas | — | Editar › Selección múltiple |
| `edit.carets_line_ends` | Cursores al final de las líneas seleccionadas | `Alt+Shift+I` | Editar › Selección múltiple |
| `edit.logical_home` | Inicio lógico de la línea | — | Editar › Mover el cursor |
| `edit.logical_end` | Fin lógico de la línea | — | Editar › Mover el cursor |
| `edit.logical_line_up` | Línea lógica anterior | — | Editar › Mover el cursor |
| `edit.logical_line_down` | Línea lógica siguiente | — | Editar › Mover el cursor |
| `edit.window_top` | Principio de la ventana | `Ctrl+PageUp` | Editar › Mover el cursor |
| `edit.window_bottom` | Final de la ventana | `Ctrl+PageDown` | Editar › Mover el cursor |
| `search.nav_back` | Atrás (posición anterior) | `Alt+Left` | Buscar › Ir a |
| `search.nav_forward` | Adelante (posición siguiente) | `Alt+Right` | Buscar › Ir a |
| `search.last_edit` | Ir a la última posición editada | `Ctrl+Q` | Buscar › Ir a |
| `edit.open_link` | Abrir el enlace del cursor | — | Editar › Enlaces y cadenas activas |
| `edit.delete_to_line_end` | Borrar hasta el final de la línea | `Ctrl+Shift+Delete` | Editar › Líneas y ajuste |
| `edit.delete_to_line_start` | Borrar hasta el principio de la línea | `Ctrl+Shift+Backspace` | Editar › Líneas y ajuste |
| `edit.insert_wrap_breaks` | Insertar saltos de línea en los puntos de ajuste | — | Editar › Líneas y ajuste |
| `edit.remove_line_breaks` | Quitar los saltos de línea de la selección | — | Editar › Líneas y ajuste |
| `edit.copy_html` | Copiar como HTML | — | Editar › Copiado especial |
| `edit.copy_system_encoding` | Copiar en la codificación del sistema | — | Editar › Copiado especial |
| `edit.copy_with_wraps` | Copiar con saltos en los puntos de ajuste | — | Editar › Copiado especial |
| `edit.paste_html` | Pegar el HTML del portapapeles | — | Editar › Pegado especial |
| `edit.paste_system_encoding` | Pegar en la codificación del sistema | — | Editar › Pegado especial |
| `insert.accent_acute` | Acento agudo (´) en la siguiente letra | `Ctrl+Quote` | Editar › Insertar |
| `insert.accent_grave` | Acento grave (`) en la siguiente letra | `Ctrl+Backtick` | Editar › Insertar |
| `insert.accent_circumflex` | Circunflejo (^) en la siguiente letra | — | Editar › Insertar |
| `insert.accent_diaeresis` | Diéresis (¨) en la siguiente letra | — | Editar › Insertar |
| `insert.accent_tilde` | Tilde (~) en la siguiente letra | — | Editar › Insertar |
| `insert.accent_cedilla` | Cedilla (¸) en la siguiente letra | — | Editar › Insertar |
| `insert.accent_ring` | Anillo (˚) en la siguiente letra | — | Editar › Insertar |
| `insert.accent_caron` | Carón (ˇ) en la siguiente letra | — | Editar › Insertar |
| `insert.symbol` | Símbolos y diacríticos… | — | Editar › Insertar |
| `convert.base64_to_file` | Decodificar Base64 a un archivo binario… | — | Convertir › Codificar y decodificar |
| `convert.base64_from_file` | Codificar un archivo binario en Base64… | — | Convertir › Codificar y decodificar |
| `file.save_binary` | Guardar como binario… | — | Archivo › Archivo actual |
| `search.character_check` | Comprobación de caracteres… | — | Buscar › Caracteres de aviso |
| `file.new_menu` | Menú Nuevo… | `Ctrl+Alt+N` | Archivo › Nuevo especial |
| `file.new_paste_quoted` | Nuevo y pegar como cita | — | Archivo › Nuevo especial |
| `file.new_paste_markdown` | Nuevo y pegar como Markdown | — | Archivo › Nuevo especial |
| `file.new_paste_html` | Nuevo y pegar como HTML | — | Archivo › Nuevo especial |
| `file.follow` | Seguir el final del archivo | `Ctrl+F5` | Archivo › Archivo actual |
| `markup.bold` | Negrita | `Ctrl+B` | Editar › Markdown / HTML |
| `markup.italic` | Cursiva | — | Editar › Markdown / HTML |
| `markup.strike` | Tachado | — | Editar › Markdown / HTML |
| `markup.code` | Código en línea | — | Editar › Markdown / HTML |
| `markup.clear_formatting` | Quitar el formato | — | Editar › Markdown / HTML |
| `markup.heading.0` | Párrafo (sin título) | — | Editar › Títulos (Markdown / HTML) |
| `markup.heading.1` | Título 1 | — | Editar › Títulos (Markdown / HTML) |
| `markup.heading.2` | Título 2 | — | Editar › Títulos (Markdown / HTML) |
| `markup.heading.3` | Título 3 | — | Editar › Títulos (Markdown / HTML) |
| `markup.heading.4` | Título 4 | — | Editar › Títulos (Markdown / HTML) |
| `markup.heading.5` | Título 5 | — | Editar › Títulos (Markdown / HTML) |
| `markup.heading.6` | Título 6 | — | Editar › Títulos (Markdown / HTML) |
| `markup.quote` | Cita | — | Editar › Markdown / HTML |
| `markup.bullets` | Lista con viñetas | — | Editar › Markdown / HTML |
| `markup.numbering` | Lista numerada | — | Editar › Markdown / HTML |
| `markup.code_block` | Bloque de código | — | Editar › Markdown / HTML |
| `markup.link` | Enlace | — | Editar › Markdown / HTML |
| `markup.image` | Imagen | — | Editar › Markdown / HTML |
| `markup.remove_links` | Quitar los enlaces | — | Editar › Markdown / HTML |
| `markup.table` | Insertar tabla | — | Editar › Markdown / HTML |
| `markup.format_table` | Alinear la tabla de Markdown | — | Editar › Markdown / HTML |
| `markup.toc` | Insertar índice de títulos | — | Editar › Markdown / HTML |
| `convert.md_to_html` | Markdown a HTML | — | Convertir › Markdown y HTML |
| `convert.html_to_md` | HTML a Markdown | — | Convertir › Markdown y HTML |
| `convert.md_to_text` | Markdown a texto sin formato | — | Convertir › Markdown y HTML |
| `convert.html_to_text` | HTML a texto sin formato | — | Convertir › Markdown y HTML |
| `convert.md_to_html_page` | Markdown a página HTML (pestaña nueva) | — | Convertir › Markdown y HTML |
| `view.preview` | Vista previa (Markdown / HTML) | `Alt+Shift+V` | Ver › Vista previa y web |
| `view.preview_sync` | Sincronizar el desplazamiento de la vista previa | — | Ver › Vista previa y web |
| `view.web` | Navegador web integrado | — | Ver › Vista previa y web |
| `web.open_selection` | Abrir la dirección seleccionada en el navegador integrado | — | Ver › Vista previa y web |
| `view.open_docs` | Panel de documentos abiertos | — | Ver › Paneles |
| `view.notifications` | Barra de notificaciones | — | Ver › Barras |
| `view.smooth_scroll` | Desplazamiento suave | — | Ver › Ayudas visuales |
| `bookmark.forget_saved` | Olvidar los marcadores guardados de archivos cerrados | — | Buscar › Marcadores |
| `csv.toggle` | Modo CSV/TSV (cuadrícula) | `Ctrl+Alt+V` | CSV |
| `csv.format.comma` | Formato: CSV (coma) | — | CSV › Formato |
| `csv.format.semicolon` | Formato: CSV (punto y coma) | — | CSV › Formato |
| `csv.format.tab` | Formato: TSV (tabulador) | — | CSV › Formato |
| `csv.format.pipe` | Formato: DSV (barra vertical \|) | — | CSV › Formato |
| `csv.format.custom` | Formato definido por el usuario… | — | CSV › Formato |
| `csv.header` | La primera fila es la cabecera | — | CSV |
| `csv.show_quotes` | Mostrar comillas (texto sin procesar) | — | CSV |
| `csv.auto_mode` | Abrir .csv y .tsv en modo CSV | — | CSV |
| `csv.labels.one` | Encabezados: 1, 2, 3… | — | CSV › Encabezados de columna |
| `csv.labels.letters` | Encabezados: A, B, C… | — | CSV › Encabezados de columna |
| `csv.labels.zero` | Encabezados: 0, 1, 2… | — | CSV › Encabezados de columna |
| `csv.freeze_here` | Inmovilizar hasta la celda actual | — | CSV › Inmovilizar paneles |
| `csv.freeze_rows.0` | Filas inmovilizadas: 0 | — | CSV › Inmovilizar paneles |
| `csv.freeze_rows.1` | Filas inmovilizadas: 1 | — | CSV › Inmovilizar paneles |
| `csv.freeze_rows.2` | Filas inmovilizadas: 2 | — | CSV › Inmovilizar paneles |
| `csv.freeze_rows.3` | Filas inmovilizadas: 3 | — | CSV › Inmovilizar paneles |
| `csv.freeze_rows.4` | Filas inmovilizadas: 4 | — | CSV › Inmovilizar paneles |
| `csv.freeze_cols.0` | Columnas inmovilizadas: 0 | — | CSV › Inmovilizar paneles |
| `csv.freeze_cols.1` | Columnas inmovilizadas: 1 | — | CSV › Inmovilizar paneles |
| `csv.freeze_cols.2` | Columnas inmovilizadas: 2 | — | CSV › Inmovilizar paneles |
| `csv.freeze_cols.3` | Columnas inmovilizadas: 3 | — | CSV › Inmovilizar paneles |
| `csv.freeze_cols.4` | Columnas inmovilizadas: 4 | — | CSV › Inmovilizar paneles |
| `csv.edit_cell` | Editar celda… (F2) | — | CSV › Celdas |
| `csv.clear_cells` | Borrar el contenido de las celdas | — | CSV › Celdas |
| `csv.select_column` | Seleccionar la columna | — | CSV › Celdas |
| `csv.next_cell` | Celda siguiente | — | CSV › Celdas |
| `csv.prev_cell` | Celda anterior | — | CSV › Celdas |
| `csv.insert_left` | Insertar columna a la izquierda | — | CSV › Columnas |
| `csv.insert_right` | Insertar columna a la derecha | — | CSV › Columnas |
| `csv.add_column` | Añadir columna al final | — | CSV › Columnas |
| `csv.duplicate_columns` | Duplicar columnas | — | CSV › Columnas |
| `csv.delete_columns` | Eliminar columnas | — | CSV › Columnas |
| `csv.move_left` | Mover columnas a la izquierda | — | CSV › Columnas |
| `csv.move_right` | Mover columnas a la derecha | — | CSV › Columnas |
| `csv.move_copy` | Mover o copiar columnas… | — | CSV › Columnas |
| `csv.extract_columns` | Extraer columnas a un documento nuevo | — | CSV › Columnas |
| `csv.copy_columns` | Copiar columnas | — | CSV › Columnas |
| `csv.cut_columns` | Cortar columnas | — | CSV › Columnas |
| `csv.paste_columns` | Pegar columnas (delante de la actual) | — | CSV › Columnas |
| `csv.combine` | Combinar columnas… | — | CSV › Contenido de las columnas |
| `csv.split` | Dividir columna… | — | CSV › Contenido de las columnas |
| `csv.fill` | Rellenar columna… | — | CSV › Contenido de las columnas |
| `csv.flash_fill` | Flash Fill (rellenar según los ejemplos) | — | CSV › Contenido de las columnas |
| `csv.trim` | Quitar espacios de las celdas | — | CSV › Contenido de las columnas |
| `csv.upper` | Columnas en MAYÚSCULAS | — | CSV › Contenido de las columnas |
| `csv.lower` | Columnas en minúsculas | — | CSV › Contenido de las columnas |
| `csv.title` | Columnas en Tipo Título | — | CSV › Contenido de las columnas |
| `csv.clear_columns` | Borrar el contenido de las columnas | — | CSV › Contenido de las columnas |
| `csv.delete_empty_columns` | Eliminar columnas vacías | — | CSV › Columnas |
| `csv.hide_columns` | Ocultar columnas | — | CSV › Ancho y alineación |
| `csv.unhide_columns` | Mostrar todas las columnas | — | CSV › Ancho y alineación |
| `csv.reset_width` | Restablecer el ancho de las columnas | — | CSV › Ancho y alineación |
| `csv.wider` | Ensanchar columnas | — | CSV › Ancho y alineación |
| `csv.narrower` | Estrechar columnas | — | CSV › Ancho y alineación |
| `csv.align` | Alinear columnas (rellenar con espacios) | — | CSV › Ancho y alineación |
| `csv.align_right` | Alinear columnas a la derecha | — | CSV › Ancho y alineación |
| `csv.unalign` | Quitar la alineación (espacios de todas las celdas) | — | CSV › Ancho y alineación |
| `csv.sort_asc` | Ordenar por la columna A → Z | — | CSV › Ordenar filas y columnas |
| `csv.sort_desc` | Ordenar por la columna Z → A | — | CSV › Ordenar filas y columnas |
| `csv.sort` | Ordenación avanzada (varias columnas)… | — | CSV › Ordenar filas y columnas |
| `csv.dedupe` | Quitar filas duplicadas por columnas… | — | CSV › Ordenar filas y columnas |
| `csv.sort_columns` | Ordenar las columnas por nombre (A → Z) | — | CSV › Ordenar filas y columnas |
| `csv.sort_columns_desc` | Ordenar las columnas por nombre (Z → A) | — | CSV › Ordenar filas y columnas |
| `csv.same_columns` | Igualar el número de columnas | — | CSV › Avanzado |
| `csv.remove_quotes` | Quitar comillas innecesarias | — | CSV › Avanzado |
| `csv.quote_all` | Entrecomillar todas las celdas | — | CSV › Avanzado |
| `csv.remove_newlines` | Quitar saltos de línea dentro de las celdas | — | CSV › Avanzado |
| `csv.combine_lines` | Combinar líneas con la misma clave… | — | CSV › Avanzado |
| `csv.transpose` | Transponer (filas ↔ columnas) | — | CSV › Avanzado |
| `csv.add_header` | Añadir fila de cabecera… | — | CSV › Avanzado |
| `csv.remove_header` | Quitar la primera fila | — | CSV › Avanzado |
| `csv.convert` | Convertir a otro formato… | — | CSV › Avanzado |
| `csv.from_fixed` | Columnas de ancho fijo a CSV… | — | CSV › Avanzado |
| `csv.pivot` | Tabla dinámica… | — | CSV › Avanzado |
| `csv.unpivot` | Anular dinamización (Unpivot)… | — | CSV › Avanzado |
| `csv.join` | Combinar con otro CSV (Join)… | — | CSV › Avanzado |
| `csv.statistics` | Estadísticas por columna | — | CSV › Avanzado |
| `csv.validate` | Comprobar la sintaxis CSV | — | CSV › Validación |
| `csv.problems` | Lista de problemas CSV | — | CSV › Validación |
| `csv.next_problem` | Problema CSV siguiente | — | CSV › Validación |
| `csv.filter_column` | Filtrar por la columna actual | — | CSV |
| `csv.datos_column` | Consultar la columna en el panel Datos | — | CSV |
| `file.print` | Imprimir… | `Ctrl+P` | Archivo › Imprimir y exportar |
| `file.print_now` | Imprimir ya | — | Archivo › Imprimir y exportar |
| `file.export_pdf` | Exportar a PDF… | — | Archivo › Imprimir y exportar |
| `file.copy_link` | Copiar enlace myedit:// | — | Archivo › Ruta y carpeta |
| `favorites.add` | Añadir a favoritos | — | Archivo › Favoritos |
| `favorites.manage` | Organizar favoritos… | — | Archivo › Favoritos |
| `view.favorites_bar` | Barra de favoritos | — | Ver › Barras |
| `edit.open_active_string` | Abrir la cadena activa | — | Editar › Enlaces y cadenas activas |
| `tools.associate` | Asociar extensiones… | — | Herramientas › Integración con el sistema |
| `tools.active_strings` | Cadenas activas… | — | Herramientas › Integración con el sistema |
| `window.start` | Ventana de inicio | — | Ventana › Ventana e inicio |
| `window.minimize_all` | Minimizar todas las ventanas | — | Ventana › Ventana e inicio |
| `window.remember_geometry` | Recordar posición y tamaño | — | Ventana › Ventana e inicio |
| `window.start_on_launch` | Mostrar la ventana de inicio al arrancar | — | Ventana › Ventana e inicio |
| `help.contents` | Ayuda | `F1` | Ayuda |
| `help.keymap` | Mapa de teclado | — | Ayuda |
| `help.feedback` | Enviar comentarios… | — | Ayuda |
| `macro.run` | Ejecutar la macro actual | `Alt+Shift+P` | Macros |
| `macro.record` | Iniciar o detener la grabación | `Ctrl+Shift+R` | Macros |
| `macro.run_with_args` | Ejecutar con argumentos… | — | Macros |
| `macro.run_file` | Ejecutar archivo de macro… | — | Macros |
| `macro.run_clipboard` | Ejecutar macro del portapapeles | — | Macros |
| `macro.stop` | Detener la macro | — | Macros |
| `macro.edit` | Editar la macro actual | — | Macros |
| `macro.save_recorded` | Guardar la macro grabada como… | — | Macros |
| `macro.output` | Panel de salida de macros | — | Macros |
| `macro.open_folder` | Abrir la carpeta de macros | — | Macros |
| `macro.install_samples` | Instalar las macros de ejemplo | — | Macros |
| `macro.refresh` | Actualizar la lista de macros | — | Macros |
| `macro.settings` | Opciones de macros… | — | Macros |
| `file.open_range` | Abrir rango de archivo… | — | Archivo › Abrir especial |
| `file.open_advanced` | Abrir avanzado (líneas de ancho fijo)… | — | Archivo › Abrir especial |
| `file.range_edit` | Permitir editar el rango | — | Archivo › Abrir especial |
| `file.verify_after_save` | Verificar tras guardar | — | Archivo › Archivo actual |
| `file.verify_now` | Verificar el archivo guardado | — | Archivo › Archivo actual |
| `file.split` | Dividir archivo… | — | Archivo › Archivo actual |
| `file.combine` | Combinar archivos… | — | Archivo › Archivo actual |
| `tools.checksum` | Sumas de comprobación (MD5, SHA, CRC32)… | — | Herramientas › Utilidades |
| `tools.word_count` | Contar palabras y caracteres… | — | Herramientas › Utilidades |
| `tools.spell_toggle` | Corrector ortográfico | `F7` | Herramientas › Corrector ortográfico |
| `tools.spell_next` | Siguiente error ortográfico | `Alt+F7` | Herramientas › Corrector ortográfico |
| `tools.spell_suggest` | Sugerencias para la palabra del cursor | `Shift+F7` | Herramientas › Corrector ortográfico |
| `tools.spell_folder` | Carpeta de diccionarios del usuario… | — | Herramientas › Corrector ortográfico |
| `code.goto_definition` | Ir a la definición | `F12` | Buscar › Ir a |
| `code.find_references` | Buscar referencias | `Alt+Shift+F12` | Buscar › Ir a |
| `code.document_symbols` | Ir a un símbolo del documento… | `Alt+Shift+O` | Buscar › Ir a |
| `code.workspace_symbols` | Ir a un símbolo del área de trabajo… | `Ctrl+T` | Buscar › Ir a |
| `code.tag_jump` | Salto a etiqueta (archivo:línea bajo el cursor) | `F10` | Buscar › Ir a |
| `code.next_problem` | Problema siguiente | `Alt+F8` | Buscar › Ir a |
| `code.prev_problem` | Problema anterior | `Alt+Shift+F8` | Buscar › Ir a |
| `code.next_location` | Ubicación siguiente (referencias) | — | — (paleta, Buscar) |
| `code.prev_location` | Ubicación anterior (referencias) | — | — (paleta, Buscar) |
| `code.complete` | Sugerencias de completado | `Ctrl+Space` | Editar › Código |
| `code.complete_word` | Completar palabra (documentos abiertos) | — | Editar › Código |
| `code.signature_help` | Mostrar parámetros | `Ctrl+Shift+Space` | Editar › Código |
| `code.hover` | Información del símbolo | `Ctrl+Shift+I` | Editar › Código |
| `code.code_actions` | Acciones de código… | `Ctrl+Period` | Editar › Código |
| `code.rename` | Cambiar el nombre del símbolo… | `Shift+F6` | Editar › Código |
| `code.insert_snippet` | Insertar fragmento… | — | Editar › Código |
| `code.format_document` | Formatear documento | `Alt+Shift+F` | Convertir |
| `code.format_selection` | Formatear selección | — | Convertir |
| `code.problems` | Problemas (diagnósticos) | `Alt+Shift+M` | Ver › Paneles |
| `code.locations` | Ubicaciones (referencias y símbolos) | — | Ver › Paneles |
| `code.snippets` | Fragmentos… | — | Herramientas › Código |
| `code.servers` | Servidores de lenguaje… | — | Herramientas › Código |
| `code.toggle_lsp` | Usar servidores de lenguaje | — | Herramientas › Código |
| `code.restart_servers` | Reiniciar servidores de lenguaje | — | Herramientas › Código |
| `code.generate_tags` | Generar archivo de etiquetas (ctags -R) | — | Herramientas › Código |
| `explorer.toggle` | Explorador de archivos | `Ctrl+Shift+E` | Ver › Paneles |
| `explorer.open_folder` | Abrir carpeta en el explorador… | — | Archivo › Abrir especial |
| `explorer.reveal` | Mostrar el archivo actual en el explorador | — | Ver › Paneles |
| `explorer.projects` | Proyectos | — | Ver › Paneles |
| `git.panel` | Panel de Git | `Alt+Shift+G` | Ver › Paneles |
| `git.gutter` | Marcas de cambios de Git en el margen | — | Herramientas › Git |
| `git.blame` | Mostrar autoría (blame) | — | Herramientas › Git |
| `git.file_diff` | Ver cambios del archivo | — | Herramientas › Git |
| `git.commit` | Confirmar cambios (commit)… | — | Herramientas › Git |
| `git.stage_file` | Preparar el archivo actual (stage) | — | Herramientas › Git |
| `git.history` | Historial de commits | — | Herramientas › Git |
| `git.branches` | Ramas | — | Herramientas › Git |
| `git.fetch` | Fetch | — | Herramientas › Git |
| `git.pull` | Pull (solo avance rápido) | — | Herramientas › Git |
| `git.push` | Push | — | Herramientas › Git |
| `git.refresh` | Actualizar el estado de Git | — | Herramientas › Git |
| `ai.ask` | Preguntar a la IA sobre la selección… | — | Herramientas › IA |
| `ai.rewrite` | Reescribir selección con instrucciones… | — | Herramientas › IA |
| `ai.explain` | Explicar código | — | Herramientas › IA |
| `ai.generate` | Generar texto en el cursor… | — | Herramientas › IA |
| `ai.translate` | Traducir selección… | — | Herramientas › IA |
| `ai.spelling` | Corregir ortografía con IA | — | Herramientas › IA |
| `ai.cancel` | Detener la IA | — | Herramientas › IA |
| `ai.panel` | Panel de IA | `Ctrl+Shift+A` | Ver › Paneles |
| `ai.new_chat` | Nueva conversación con la IA | — | Herramientas › IA |
| `ai.connect` | Conectar IA… | — | Herramientas › IA |
| `ai.mcp` | Servidor MCP para agentes externos… | — | Herramientas › IA |
| `trust.folder` | Confianza de la carpeta… | — | Herramientas |
| `view.toolbar` | Barra de herramientas | — | Ver › Barras |
| `view.function_bar` | Barra de funciones | — | Ver › Barras |
| `edit.context_menu` | Menú contextual | `Shift+F10` | — (paleta, Editar) |
| `tools.user_menu` | Menú de usuario | `Ctrl+K, M` | Herramientas |
| `tools.customize` | Personalizar barras y menús… | — | Herramientas |
| `tools.language.es` | Idioma: español | — | Herramientas › Idioma de la interfaz |
| `tools.language.en` | Idioma: English | — | Herramientas › Idioma de la interfaz |
| `tools.file_types` | Tipos de archivo… | — | Herramientas › Ajustes |
| `tools.sync_settings` | Sincronizar ajustes… | — | Herramientas › Ajustes |
| `tools.sync_now` | Sincronizar ajustes ahora | — | Herramientas › Ajustes |
| `plugins.manage` | Administrar plug-ins… | — | Herramientas › Plug-ins (solo Windows) |
| `window.tray` | Icono en la bandeja del sistema | — | Ventana › Ventana e inicio (solo Windows) |
