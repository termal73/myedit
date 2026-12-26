# Ayuda de My Edit

My Edit es un editor de texto pensado para archivos enormes: abre archivos de
varios GB al instante y los edita sin cargarlos en memoria. Esta ayuda va
incluida en el programa y funciona sin conexión. Escribe en el cuadro de
búsqueda para encontrar un tema; *Ayuda › Mapa de teclado* abre la lista
completa de atajos como un documento que se puede imprimir.

Cualquier comando se puede ejecutar desde la paleta de comandos
(`Ctrl+Shift+P`, `tools.command_palette`): escribe parte de su nombre y pulsa
Intro. La paleta hace de lanzador rápido de comandos y opciones.

## Abrir y guardar archivos

*Archivo › Archivo actual › Guardar como binario…* (`file.save_binary`)
guarda los bytes del documento tal cual, sin convertir la codificación ni
los finales de línea. *Abrir avanzado* admite además una *macro del
documento*, que se ejecuta sobre el archivo al terminar de abrirlo.

- *Archivo › Abrir…* (`Ctrl+O`) abre uno o varios archivos. También se pueden
  arrastrar a la ventana.
- Los archivos grandes se abren al momento: el índice de líneas se construye
  en segundo plano y la barra de estado muestra el progreso.
- *Archivo › Guardar* (`Ctrl+S`) y *Guardar como…* (`Ctrl+Shift+S`) permiten
  elegir codificación y fin de línea.
- *Archivo › Abrir recientes* lista los últimos archivos. En Windows también
  aparecen en la lista de saltos del icono de la barra de tareas.
- Desde la línea de órdenes: `myedit archivo.txt:120:5` abre el archivo en la
  línea 120, columna 5.

## Favoritos

Los favoritos son archivos que quieres tener siempre a mano, aparte de la
lista de recientes (que cambia con el uso).

- *Archivo › Favoritos › Añadir a favoritos* (`favorites.add`) añade el
  archivo activo.
- *Archivo › Favoritos* lista los favoritos; un clic abre el archivo.
- *Organizar favoritos…* (`favorites.manage`) permite ordenarlos, quitarlos o
  añadir otros archivos.
- *Ver › Barra de favoritos* (`view.favorites_bar`) muestra una barra con un
  botón por favorito debajo del menú.

## Imprimir y exportar a PDF

*Archivo › Imprimir…* (`Ctrl+P`, `file.print`) abre la vista previa de
impresión: muestra las páginas tal como saldrán, con encabezado (nombre del
archivo y fecha), pie (número de página), números de línea y colores de
sintaxis opcionales.

- El tamaño del papel, la orientación, los márgenes y el tamaño de letra se
  eligen en *Ver › Modo de ajuste › Página…*; el mismo ajuste sirve para el
  modo de ajuste «página».
- *Solo la selección* imprime únicamente el texto seleccionado.
- *Páginas* acepta listas como `1-3, 5, 8-`; vacío imprime todas.
- *Exportar a PDF…* (`file.export_pdf`) guarda las páginas en un PDF con la
  misma fuente del editor; funciona en todos los sistemas.
- *Imprimir ya* (`file.print_now`) imprime todo el documento en la impresora
  predeterminada sin preguntar.
- En Windows se imprime directamente en la impresora elegida; en Linux se
  envía el PDF al sistema de impresión (CUPS, orden `lp`).
- Un trabajo admite como máximo 2.000 páginas: para documentos mayores
  imprime una selección.

## Buscar y reemplazar

- `Ctrl+F` busca, `Ctrl+H` reemplaza, `F3` y `Shift+F3` van a la siguiente y
  la anterior coincidencia.
- *Buscar todas* (`Ctrl+Alt+F`) lista todas las coincidencias en un panel;
  `F8` / `Shift+F8` las recorren.
- *Buscar en archivos* (`Ctrl+Shift+F`) busca en carpetas enteras.
- Las expresiones regulares se prueban en *Herramientas › Asistente de
  expresiones regulares…*.

## Ir a una línea

*Buscar › Ir a…* (`Ctrl+G`) salta a una línea (`120`), a una línea y columna
(`120:5` o `120,5`, contando caracteres desde 1) o a una posición en bytes
(`@4096` o `@0x1000`, desde 0). Los marcadores (`Ctrl+F2`) y el filtro de
líneas (`Ctrl+Shift+J`) ayudan a moverse por archivos largos.

- *Atrás* (`Alt+Izquierda`, `search.nav_back`) y *Adelante*
  (`Alt+Derecha`, `search.nav_forward`) recorren los saltos del cursor: a otra
  pestaña o de 10 líneas o más de una vez (Ir a, buscar, marcadores,
  definiciones…). Se recuerdan 100 posiciones, que siguen al texto al editar.
- *Ir a la última posición editada* (`Ctrl+Q`, `search.last_edit`).
- *Editar › Mover el cursor*: inicio y fin lógicos de la línea y línea lógica
  anterior / siguiente (por líneas completas aunque el ajuste de línea las
  parta en filas), y principio / final de la ventana (`Ctrl+RePág` /
  `Ctrl+AvPág`).

## Seleccionar

- *Seleccionar línea* (`Ctrl+L`, `edit.select_line`; repetido añade la
  siguiente) y *Seleccionar palabra* (`edit.select_word`).
- *Modo de selección* (`Ctrl+F8`) y *Modo de selección en columna*
  (`Ctrl+Mayús+F8`): las teclas del cursor amplían la selección sin pulsar
  Mayús hasta pulsar `Esc`.
- *Intercambiar los extremos de la selección* y *Invertir la selección*
  (selecciona todo lo que no estaba seleccionado).
- Con varias selecciones: *Quitar la primera / la última selección* y
  *Cursores al inicio / al final de las líneas seleccionadas*
  (`Alt+Mayús+I`).

## Editar líneas y pegado especial

- `Ctrl+C` / `Ctrl+X` sin nada seleccionado copian / cortan la línea entera;
  al pegar esa copia se inserta como línea encima del cursor.
- `Tab` / `Mayús+Tab` con varias líneas seleccionadas les ponen o quitan la
  sangría.
- *Borrar hasta el final / el principio de la línea* (`Ctrl+Mayús+Supr` /
  `Ctrl+Mayús+Retroceso`).
- *Insertar saltos de línea en los puntos de ajuste* convierte las filas que
  dibuja el ajuste de línea en líneas de verdad; *Quitar los saltos de línea
  de la selección* las vuelve a unir. *Copiar con saltos en los puntos de
  ajuste* copia el texto tal como se ve.
- *Copiado especial* y *Pegado especial*: como HTML y en la codificación del
  sistema (lo que esa página de códigos no tiene pasa a `?`).
- Acentos: `Ctrl+'` pone acento agudo y `` Ctrl+` `` grave en la siguiente
  letra (`Ctrl+'` y luego `e` escribe `é`); el resto de diacríticos y la
  ventana *Símbolos y diacríticos…* están en *Editar › Insertar*.
- *Convertir › Codificar y decodificar*: Base64 desde o hacia un archivo
  binario y nombres universales (`\u00F1`, `\U0001D11E`).
- La reconversión IME (volver a convertir con el IME un texto ya escrito) no
  está disponible: la biblioteca de ventanas no permite pasar el texto al
  IME.

## Comprobación de caracteres

*Buscar › Caracteres de aviso › Comprobación de caracteres…*
(`search.character_check`) revisa todo el documento en segundo plano y cuenta
los caracteres invisibles, de dirección, espacios especiales, controles,
letras de otros alfabetos que se confunden con las latinas y bytes que no son
UTF-8. Un clic en uno de la lista lo selecciona; *Buscar todos* los lista en
el panel de resultados.

En documentos HTML y CSS (por el resaltado o la extensión) la misma ventana
añade la **sintaxis**: etiquetas cerradas en otro orden o sin cerrar, cierres
sin apertura, etiquetas, comentarios y valores de atributo sin terminar,
atributos e `id` repetidos, y en CSS (también dentro de `<style>`) llaves
desparejadas, comentarios y cadenas sin cerrar y declaraciones sin `:` o sin
valor. Se comprueban documentos de hasta 32 MB.

## Enlaces y cadenas activas

Una cadena activa es un trozo de texto que funciona como enlace: direcciones
web, correos, enlaces `myedit://` y rutas de archivo con número de línea
(como las que escriben los compiladores, `C:\proyecto\main.rs:12:5`).

- `Ctrl+clic` sobre una dirección web o de correo la abre; sobre una
  referencia `archivo:línea` (Tag Link) abre el archivo en esa línea. *Editar
  › Abrir el enlace del cursor* (`edit.open_link`) hace lo mismo con el
  teclado.
- *Editar › Abrir la cadena activa* (`edit.open_active_string`) abre la que
  está bajo el cursor: las direcciones web y de correo con el programa del
  sistema; los enlaces y rutas, en My Edit en la línea indicada.
- *Herramientas › Cadenas activas…* (`tools.active_strings`) permite añadir
  patrones propios: un nombre, una expresión regular y un destino donde `$0`
  es todo el texto encontrado y `$1`, `$2`… sus grupos. Por ejemplo, el
  patrón `CAS-(\d+)` con destino `https://servidor/casos/$1`.
- Solo se abren con el sistema las direcciones `http`, `https` y `mailto`.

## Enlaces myedit://

Los enlaces `myedit://` abren un archivo en una posición desde otros
programas, páginas web o documentos:

- `myedit://open?file=C:/carpeta/archivo.txt&line=12&column=5`
- `myedit:///C:/carpeta/archivo.txt:12:5`

*Archivo › Ruta y carpeta › Copiar enlace myedit://* (`file.copy_link`)
copia el enlace a la posición del cursor. Para que el sistema los abra con My
Edit hay que registrar el esquema en *Herramientas › Asociar extensiones…*
(el instalador de Windows ya lo hace). Solo se aceptan rutas locales
absolutas.

## Asociar extensiones

*Herramientas › Asociar extensiones…* (`tools.associate`) registra My Edit en
el sistema para el usuario actual, sin permisos de administrador:

- En Windows: las extensiones que abre (y si debe ser el programa
  predeterminado), la entrada *Abrir con My Edit* del menú contextual de los
  archivos y el esquema `myedit://`. Al quitar una asociación se recupera el
  programa que había antes.
- En Linux: la entrada del menú de aplicaciones con los tipos de archivo y el
  esquema `myedit://`.

El instalador de Windows (`myedit-setup`) hace lo mismo al instalar y lo
deshace al desinstalar.

## La ventana

- My Edit recuerda la posición, el tamaño y si la ventana estaba maximizada
  (*Ventana › Recordar posición y tamaño*, `window.remember_geometry`). Si el
  monitor donde estaba ya no existe, la ventana se abre en el principal.
- La barra de título está integrada con el menú y los colores del programa:
  el espacio libre se arrastra para mover la ventana y un doble clic la
  maximiza o la restaura. En Windows los bordes, la sombra, el ajuste a los
  lados de la pantalla y los diseños de ajuste del botón maximizar son los
  del sistema; en Linux los bordes de la ventana cambian su tamaño.
- *Ventana › Minimizar todas las ventanas* (`window.minimize_all`) minimiza
  todas las ventanas de My Edit.
- *Ventana › Ventana de inicio* (`window.start`) muestra los recientes, los
  favoritos y las acciones habituales. Aparece al arrancar sin archivos si
  está marcada *Mostrar la ventana de inicio al arrancar*
  (`window.start_on_launch`).
- En Windows, *Ventana › Icono en la bandeja del sistema* (`window.tray`)
  pone el icono en el área de notificación: al minimizar, la ventana se
  oculta ahí; un clic en el icono la vuelve a mostrar y su menú tiene
  *Salir*.

- En Windows el procesador dibuja la ventana, sin usar la tarjeta gráfica:
  My Edit arranca antes y ocupa menos memoria. Para usar la gráfica, marca
  *Preferencias › Dibujar con la tarjeta gráfica* y reinicia.

## Pestañas, divisiones y grupos

- `Ctrl+Tab` y `Ctrl+Shift+Tab` cambian de pestaña; `Ctrl+W` la cierra y
  `Ctrl+Shift+T` reabre la última cerrada.
- `Ctrl+F12` y `Ctrl+Shift+F12` dividen la vista; `Shift+F12` la une; `F6`
  pasa al otro panel.
- *Ventana › Grupos de pestañas* admite hasta cuatro grupos: *Mover la
  pestaña a un grupo nuevo* crea otro y los grupos se colocan en columnas,
  en filas, en mosaico o en cascada. Los diseños guardados (*Ventana ›
  Diseños*) recuerdan cuántos grupos hay y cómo están colocados.

## Comparar

*Herramientas › Comparar* pone dos documentos lado a lado con las filas
alineadas. En *Opciones de comparación*:

- *Ajuste de línea al comparar* (`compare.wrap`) ajusta las líneas largas en
  los dos lados sin perder la alineación.
- *Ignorar la codificación* (`compare.ignore_encoding`, activada): las líneas
  se comparan siempre por su texto (los documentos se leen ya decodificados).
  Desactivada, si el texto es igual pero la codificación o el BOM no, el
  resultado no dice «iguales» sino «El texto es igual pero la codificación es
  distinta: A / B». Para comparar los bytes, *Comparar en hexadecimal*.
- *Comparar en hexadecimal* (`compare.hex`) compara los bytes de los dos
  documentos como volcados hexadecimales de 16 bytes por línea, en dos
  pestañas de solo lectura (hasta 16 MB por lado).

## Macros y objetos COM

*Macros › Instalar las macros de ejemplo* copia a tu carpeta de macros
cuatro ejemplos propios: *Sum* (suma los números de la selección o del
documento), *WrapTags* (rodea la selección con una etiqueta), *IPTip*
(información de una dirección IPv4, con máscara y red si lleva prefijo) y
*ValidateXml* (comprueba que el XML está bien formado y lleva el cursor al
primer error). No sobrescribe archivos que ya existan. Las macros VBScript
de EmEditor no se pueden ejecutar.

Las macros (*Macros*, `macro.run`) son JavaScript compatible con las de
EmEditor. En Windows pueden crear objetos COM con
`new ActiveXObject("ProgID")` (`Scripting.FileSystemObject`, `WScript.Shell`,
`ADODB.Stream`...), igual que en EmEditor. Esos objetos actúan con los permisos
de tu usuario y fuera del control de My Edit: pueden leer y escribir archivos,
ejecutar programas y conectarse a la red (por ejemplo con
`WinHttp.WinHttpRequest.5.1` o `MSXML2.XMLHTTP`). Ejecuta solo macros de
confianza; la IA nunca ejecuta una macro sin tu aprobación.

## Atajos de teclado

Todos los atajos se pueden cambiar en *Herramientas › Atajos de teclado…*
(`tools.keybindings`); se guardan en `keybindings.json`.

*Ayuda › Mapa de teclado* (`help.keymap`) abre en una pestaña nueva la lista
de todos los comandos con sus atajos actuales (incluidos los que hayas
cambiado), agrupada por menú. Se puede imprimir con `Ctrl+P` o guardar.

## Personalizar barras, menús e idioma

- *Ver › Barras* muestra la barra de herramientas y la barra de funciones;
  *Herramientas › Personalizar barras y menús…* (`tools.customize`) elige sus
  botones, crea barras propias y menús de usuario, edita el menú contextual
  del editor (`Mayús+F10`) y oculta entradas de los menús (los comandos
  siguen en la paleta, `Ctrl+Shift+P`).
- Los menús con muchas entradas agrupan lo menos usado en submenús; si un
  menú no cabe en la ventana, se desplaza.
- Atajos de dos pulsaciones: tras `Ctrl+K` la barra de estado espera la
  segunda tecla (`Ctrl+K, Ctrl+C` comenta, `Ctrl+K, Ctrl+U` descomenta,
  `Ctrl+K, M` abre el menú de usuario; `Esc` cancela).
- *Herramientas › Idioma* cambia la interfaz entre español e inglés al
  momento.

## Tipos de archivo

*Herramientas › Ajustes › Tipos de archivo…* (`tools.file_types`) define
configuraciones por extensión (por ejemplo `md markdown`): ancho de
tabulación, si Tab inserta espacios, ajuste de línea y resaltado mandan
sobre los generales mientras la pestaña tiene un archivo de ese tipo; la
codificación se usa al abrir archivos sin BOM, y el fin de línea y la
codificación al crear un archivo vacío de ese tipo.

## Fuente y representación

*Ver › Fuente y representación* elige la fuente del texto, una **fuente para
otros alfabetos** (la que se usa para los caracteres que no tiene la del
texto: chino, japonés, coreano, árabe, hebreo…) y cómo se dibuja: texto
ajustado a los píxeles, posición por subpíxeles y suavizado de bordes.

## Sincronizar ajustes

*Herramientas › Ajustes › Sincronizar ajustes…* (`tools.sync_settings`)
copia `settings.json` y `keybindings.json` a una carpeta que elijas (una
carpeta compartida de un NAS, una unidad USB…) y desde ella, sin servicios
en la nube. Cada archivo se compara con el de la carpeta y con el de la
última sincronización: si solo cambió uno de los dos lados se copia; si
cambiaron los dos, se muestran las fechas y eliges cuál se queda.
*Sincronizar ajustes ahora* (`tools.sync_now`) repite la sincronización con
la misma carpeta.

Se quedan en cada equipo, y tampoco se importan de un archivo: la conexión
de la IA, el servidor MCP, las herramientas externas y los servidores de
lenguaje. Así nadie que pueda escribir en la carpeta añade programas.

## Carpetas de confianza

- Git y los servidores de lenguaje pueden ejecutar programas que vengan en
  la carpeta de un archivo. My Edit no los usa en un repositorio o proyecto
  hasta que respondes *Confiar* en la barra que aparece sobre el texto.
  Mientras tanto el archivo se edita con normalidad.
- La respuesta se recuerda por carpeta. Un repositorio dentro de otra
  carpeta se pregunta aparte.
- La carpeta del usuario, Descargas, Escritorio, Documentos, OneDrive, la
  temporal y la raíz de un disco nunca dan permiso a lo que hay dentro.
- Para un archivo suelto no se pregunta: *Herramientas › Confianza de la
  carpeta…* activa en su carpeta los de JSON, CSS y HTML. Los demás (Rust,
  Python, TypeScript, Go, C…) solo arrancan en un proyecto, porque buscan
  proyectos en las subcarpetas o ejecutan programas de ellas. Los servidores
  que añades tú también: arrancan en un repositorio o, si indicas
  `root_markers`, donde esté uno de esos archivos.
- *Preferencias › General y sesión › Carpetas de confianza* las muestra y
  permite quitarlas.

## Preferencias y ajustes

*Herramientas › Preferencias…* (`Ctrl+,`) reúne las opciones del programa. Los
ajustes se guardan en `settings.json` (en Windows dentro de
`%APPDATA%\MyEdit`; en Linux en `~/.config/myedit`) y se pueden exportar e
importar desde *Herramientas › Ajustes*.

## Actualizaciones

*Ayuda › Buscar actualizaciones…* (`help.check_updates`) comprueba si hay una
versión nueva; la descarga está firmada y se verifica antes de instalarla.
La búsqueda automática al iniciar se puede desactivar en el mismo menú.

## Enviar comentarios

*Ayuda › Enviar comentarios…* (`help.feedback`) prepara un informe con tu
mensaje, la versión del programa y el sistema (nunca nombres ni contenido de
archivos). No se envía nada por internet: el informe se copia al
portapapeles o se guarda en un archivo para que lo mandes por el canal que
prefieras.

## Licencia y registro

My Edit es software libre (AGPL-3.0): no tiene licencias de pago,
registro, cuentas de usuario ni verificación en dos pasos. *Ayuda › Acerca
de My Edit* muestra la versión.
