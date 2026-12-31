# LunUI

La libreria de dibujo de interfaz de Eclipse: la que tienen que pintar todos
los `lunar*` y Helios, para que un boton sea el mismo boton en todo el
escritorio.

**Base: [FerroUI](https://github.com/wieslawsoltes/FerroUI) (MIT)**, con las
formas de **WinUI 3** y nuestra paleta encima. Lo que hay hoy y lo que falta:

| pieza | estado |
|---|---|
| La pila (propiedades, arbol, reparto, entrada, controles, tema WinUI 3) | de FerroUI, puesta |
| El pintor | `ferroui-vello`, rasterizador de CPU, Rust puro |
| Las letras | `src/letras.rs`: DejaVu del disco, sin fontconfig |
| El moldeado de texto | `src/moldeado.rs`: rustybuzz, Rust puro |
| El tema, como tabla de papeles | `src/tema.rs` + `src/tecno.rs` |
| El panel anclado (`wlr-layer-shell`) | `src/plataforma.rs`, sobre smithay-client-toolkit |
| El `ITopLevelImpl` de FerroUI sobre ese panel | **falta**, y es lo siguiente |
| Ventanas normales (`xdg-shell`) y decoracion del servidor | `src/ventana.rs`, probado dentro de sway; falta montarle FerroUI encima |
| Teclado y raton | `src/plataforma.rs`, `src/teclas.rs` (kbvm, con la ñ) |
| Menus, desplegables y avisos emergentes (`xdg_popup`, con submenus) | `src/emergente.rs` |
| Forma del puntero (`cursor-shape-v1`) | `src/sistema.rs` + `src/plataforma.rs` |
| El bucle del hilo de la interfaz (temporizadores de FerroUI) | `src/bucle.rs` |
| Copiar y pegar (`wl_data_device`, el `IClipboard` de FerroUI) | `src/portapapeles.rs`, probado contra `wl-copy` y `wl-paste` |
| Teclas muertas y tecla Compose (´ + a = á) | `src/teclas.rs`, con la tabla de composicion del sistema |
| El tema «Corona» | **falta** |
| Pasar `lunarbar`, `lunarrun`, `lunarbg` y Helios | **falta**; `lunarbar` el ultimo, que esta siempre en pantalla |

## Las tres cosas que no se pueden tocar sin medir otra vez

1. **Ni Skia ni HarfBuzz.** Son las opciones por defecto de FerroUI y las dos
   son C++. HarfBuzz, ademas, se para cruzando a musl: `failed to find tool
   "x86_64-linux-musl-g++"`. Por eso el pintor es Vello y el moldeador es
   nuestro.
2. **`fontique` va vendorizada** para que no arrastre fontconfig; sin ese
   parche de una linea la crate **no cruza a musl**. Ver
   `vendor/fontique/LEEME-ECLIPSE.md`.
3. **`ferroui-wayland` no sirve para el panel.** Habla xdg-shell, no tiene
   `wlr-layer-shell` y carga libwayland con `dlopen`, que un musl estatico no
   puede. La plataforma del panel es nuestra, sobre
   **smithay-client-toolkit** con `default-features = false`: sus dos features
   por defecto son `xkbcommon` (C, por pkg-config) y `calloop` (un bucle de
   eventos que sobra). Y `smithay` a secas es la mitad de servidor, que es otra
   cosa.
4. **La feature `cliente-c`** cambia la pila de Wayland a libwayland por
   `dlopen`. Solo la enciende quien pinta con wgpu -- Vulkan quiere punteros
   `wl_display`/`wl_surface` de verdad --, y quien la enciende deja de poder
   ser un musl estatico. Los `lunar*` no la encienden.

## El raton

El asiento y el puntero estan en `src/plataforma.rs`, y la traduccion a eventos
de FerroUI en `src/techo.rs`. Dos cosas que conviene saber:

* Los eventos **se apuntan en la cola y se reparten despues**, en
  `atender`, no dentro del manejador de Wayland: atender un clic puede acabar
  pintando, y pintar en mitad del reparto de la cola es como se entra en una
  reentrada o en un prestamo doble.
* **Hasta que el compositor no anuncia que hay raton, los clics se pierden**, y
  sin dejar rastro: no hay objeto al que mandarlos, y lo unico que llega luego
  es el `Enter` de haber aparecido el puntero encima. `Panel::tiene_puntero` lo
  dice. Esto costo media tarde de sondas.

## El teclado, sin xkbcommon

`src/teclas.rs` lee el mapa de teclado que manda el compositor con **kbvm**
(MIT/Apache, la especificacion XKB implementada en Rust), y no con
`libxkbcommon`, que es C y con la que se acaba el musl estatico. Asi la `ñ`, los
acentos y la puntuacion de un teclado español salen **del mapa de verdad**, y no
de adivinar por el codigo de tecla, que es lo que hace `lunarbar::keys` y por lo
que ahi no hay ñ.

Un panel dice si quiere teclado al abrirse (`Teclas`): `No` para una barra, que
no debe robarle las teclas a la ventana en la que se estaba escribiendo;
`CuandoHagaFalta` para una ventana a la que se va con el raton; `Siempre` para un
lanzador tipo dmenu, que se queda el teclado desde que aparece.

**Tener el mapa no es tener el teclado**, y esto costo encontrarlo igual que con
el raton: el mapa llega al crear el objeto y el foco cuando el compositor
decide, y **lo que se pulse antes del foco se pierde** sin error y sin rastro.
`Panel::tiene_foco_de_teclas` lo dice.

**EL MAPA SE LEE CON `pread`, NUNCA CON `read`**, y no es un detalle: el
descriptor que manda el compositor en `wl_keyboard.keymap` **comparte la
posicion de lectura** con el suyo y con el de todos los demas clientes (pasar un
descriptor por el socket lo duplica, y una copia comparte el cursor). El primero
que leyera con `read` lo dejaba al final, y a partir de ahi todo el que pidiera
el mapa se encontraba el fichero agotado: sin mapa no se sabe que tecla es cual
y **las teclas se tiran en silencio**. Visto desde fuera, el primer programa del
escritorio escribia y los de despues no, cada uno con su indicador delante y sin
un solo error que mirar. Medido con tres clientes seguidos en el mismo sway: el
primero leia los 65 745 bytes del mapa y los otros dos contestaban «failed to
fill whole buffer». Lo sujeta `tests/mapa_para_el_segundo_cliente.rs`, que abre
**dos** ventanas y teclea en la segunda: con una sola no se ve nada, porque el
fallo es el de no ser el primero.

**Las teclas muertas** pasan por la tabla de composicion de kbvm (la
caracteristica `compose`): la del idioma del entorno, que respeta
`~/.XCompose`, luego la de `en_US.UTF-8`, y si el sistema no tiene
`/usr/share/X11/locale` (un binario estatico en un sistema minimo), la de
`src/composicion-de-respaldo.txt`, que va dentro del binario con los acentos de
Europa occidental. La tecla muerta sola no escribe; la siguiente escribe la
letra compuesta; una secuencia que no lleva a nada se tira.

**El portapapeles** viaja por tuberias: cada lectura y cada escritura va en su
hilo, para que un programa lento al otro lado no congele la interfaz. Cuando la
seleccion es nuestra se lee de memoria, porque pedirsela al compositor y
servirla desde el mismo hilo se bloquearia. `set_selection` necesita el numero
de serie de una pulsacion de verdad, asi que solo se copia despues de una tecla
o un clic.

Lo que falta: la tecla **fisica** (la posicion, para un atajo que no mire la
disposicion) es otra tabla y va en su tanda.

## Como se prueba aqui

Aqui no hay escritorio ni tarjeta, asi que el aspecto se comprueba
**pintandolo**: la plataforma sin pantalla de FerroUI abre una ventana de
verdad, Vello la rasteriza y los tests leen los pixeles.

El panel se prueba contra un compositor de verdad: **sway sin pantalla**
(`WLR_BACKENDS=headless`), que es de donde sale `zwlr_layer_shell_v1`. Los
tests lo levantan ellos solos; sin sway instalado se saltan, salvo con
`LUNUI_EXIGE_COMPOSITOR=1`, que es como los corre la CI.

```
sudo apt-get install -y sway wl-clipboard fonts-dejavu-core
LUNUI_EXIGE_COMPOSITOR=1 cargo test --manifest-path tools/lunui/Cargo.toml -- --test-threads=1
cargo build --manifest-path tools/lunui/Cargo.toml --target x86_64-unknown-linux-musl
```

El raton de los tests es **un raton de verdad dentro de sway**
(`zwlr_virtual_pointer_v1`, `tests/comun/raton.rs`): se mueve y se pulsa, y lo
que llega al panel son eventos de `wl_pointer` salidos del compositor. Llamar a
nuestro traductor con un evento inventado no probaria ni el protocolo ni el
reparto. Con `LUNUI_LOG_SWAY=/ruta` se guarda el log de sway, que es por donde
se mira lo que el compositor cree que esta pasando.

**Sway no respeta `WAYLAND_DISPLAY`**: elige el primer `wayland-N` libre de su
directorio de ejecucion, asi que el nombre del socket hay que descubrirlo.

## Al subir FerroUI de version

Las crates van clavadas a `~0.6` a proposito: upstream avisa de que la
**0.7.0 puede cambiar la API publica**. Subirla es una tanda suya, no un
cambio de paso.

## El tema es una tabla, y los alias no son opcionales

`src/tema.rs` reparte una `Paleta` (diez papeles y un radio) entre los recursos
de WinUI, y `src/tecno.rs` es solo la tabla de colores. Pero **cambiar los
recursos comunes no basta**: las plantillas de WinUI no nombran
`ControlFillColorDefaultBrush`, nombran `ButtonBackground`, y esa clave la
define el propio tema con un `StaticResource` que se resuelve al cargarlo y
dentro de el. Sin tocar esas claves los controles salen con el gris de
Microsoft encima de nuestro fondo, que es justo lo que pasaba.

Por eso esta `src/tema_alias.rs`: 1059 pares de «clave de control -> clave de
la paleta», **sacados del propio tema** con `alias-winui.py`. No se edita a
mano. Al subir FerroUI de version hay que volver a generarlo, y el test
`cada_alias_apunta_a_un_color_de_la_paleta` avisa si algun destino desaparece.

## La plataforma: como se pide un panel

`src/sistema.rs` registra los servicios que FerroUI pide (quien dibuja, quien
reparte fotogramas, el teclado, el compositor) y sirve **una sola forma de
ventana: el panel**. Pedir una ventana con marco es un panico claro, porque eso
es `xdg-shell` y lo pone otra pieza.

```rust
lunui::constructor::<MiApp>().use_lunar(Opciones::default()).start(..);
let panel = lunui::sistema::montar("lunarbar", Borde::Arriba, 32)?;
panel.raiz.set_content(Some(Control::boxed(mi_barra())));
// y en el bucle de eventos, cuando haya algo pintado:
panel.presentar()?;
```

El reloj de dibujo es de fondo, asi que quien pinta es el hilo de render y
`presentar` lo entrega desde el de la interfaz. Y una raiz **no se apunta sola**
al reparto de fotogramas: sin `start_rendering` el arbol esta montado y medido
y no lo dibuja nadie (en una ventana normal eso lo hace `show`, que un panel no
tiene).

## Dos temas, y por que son dos tablas

`src/tecno.rs` y `src/corona.rs` son **tablas de diez colores y un radio**, y el
reparto entre los recursos de WinUI lo hace `tema.rs` una sola vez. Por eso un
tema nuevo es una tabla y no otra libreria, y por eso hay un test que pinta
Corona: el dia que un tema necesite su propio reparto habra dejado de ser un
tema.

`corona::color_de_carga(0..1)` es la escala que define a Corona -- cian en
reposo, ambar a media, rojo al maximo -- y vive aqui y no en quien la pinta,
para que el anillo del fondo, la barra de un medidor y el aviso de un panel den
el mismo color para la misma carga. La mitad viva de Corona (el fondo animado
con la carga de verdad) la pinta `lunarbg` y va en su tanda, con las tres
condiciones que puso Moebius: **datos reales, tope de gasto, y pararse con algo
a pantalla completa**.

## El techo: una ventana de FerroUI sobre el panel

`src/superficie.rs` es la superficie de dibujo (el `wl_shm` visto como
framebuffer de FerroUI) y `src/techo.rs` el contrato `ITopLevelImpl`. El
reparto es el que pide Wayland: **el que pinta puede ser otro hilo**, pero el
`wl_surface` y el pool solo los toca el hilo de la interfaz, asi que la
superficie se queda el fotograma y `Techo::presentar` es quien lo entrega.

## Los menus son superficies, no dibujos

`src/emergente.rs` es el `IPopupImpl` de FerroUI sobre un `xdg_popup`. Sin el,
FerroUI pinta un menu **dentro** del panel, y un menu que sale de una barra de
32 pixeles se corta en su borde. Con el, el menu es otra superficie: el
compositor la pone donde quepa y un submenu cuelga del menu.

* **El cliente no sabe donde esta.** El menu pide «debajo de este boton» y el
  compositor contesta donde lo puso, relativo al padre. Para FerroUI la
  «pantalla» es la del panel: el panel en (0, 0) y cada menu suma lo suyo.
* **Nada se pinta antes de la configuracion** y **los menus se cierran de
  arriba abajo**: lo contrario son errores de protocolo que cortan la conexion.
* El primer menu **agarra** el raton (`xdg_popup.grab`), y un clic fuera lo
  cierra, como en cualquier escritorio.

## El bucle: sin el, ningun temporizador vence

El bucle de FerroUI duerme en una variable de condicion sin mirar Wayland, y el
de un panel miraba Wayland sin saber de temporizadores. Asi que **ningun
temporizador de FerroUI vencia**: ni el submenu que se abre al dejar el raton
encima, ni el cursor que parpadea en un campo. `src/bucle.rs` es nuestro
`IDispatcherImpl`: duerme en `poll` sobre el descriptor de Wayland y un tubo
propio a la vez, con el plazo del siguiente temporizador. `PanelMontado::atender(true)`
es esa espera.

## La forma del puntero

FerroUI dice que cursor quiere cada control y la plataforma se lo pide al
compositor con `cursor-shape-v1`: el compositor lo pinta con su tema, asi que
el puntero de un `lunar*` es el del resto del escritorio. Sin ese protocolo se
queda la flecha del compositor.

**Un aviso de FerroUI se suelta antes de llamarlo**: `if let Some(f) =
self.aviso.borrow().clone()` mantiene el prestamo durante el cuerpo, y un aviso
que se cambia a si mismo (`closed` lo hace) revienta con «already borrowed».

## La rueda del raton

Un `wl_seat` de version 8 o mas **no manda** `axis_discrete`, sino
`axis_value120` (120 por golpe), y un panel tactil no manda ninguno de los dos,
solo pixeles. LunUI leia solo el primero, asi que la rueda no llegaba nunca a
FerroUI en ningun compositor de hoy. `plataforma::pasos_de_rueda` lee los tres,
en ese orden de preferencia (15 pixeles por golpe para el tactil, lo que da
libinput), y la sirven igual el panel y la ventana.

## Paginas escritas como fichero (`src/pagina/`)

Una pagina es un fichero XAML con controles en español, sin tamaños ni colores:

```xml
<Pagina xmlns="https://github.com/ferroui" Titulo="Dispositivos y drivers" Datos="dispositivos">
  <Tabla Filas="{Binding Funciones}" Elegida="{Binding Elegida}">
    <Columna Titulo="Dispositivo" Texto="{Binding Nombre}" Debajo="{Binding Ids}"/>
    <Columna Titulo="Estado" Texto="{Binding Estado}" Color="{Binding Tono}"/>
  </Tabla>
  <Detalle Titulo="{Binding Elegida.Ids}" Texto="{Binding Elegida.Ayuda}"/>
  <Pie>
    <Cuenta Valor="{Binding Total}" Texto="dispositivos"/>
    <Boton Texto="Instalar driver…" Orden="instalar" Principal="si"/>
  </Pie>
</Pagina>
```

El programa pone los datos (`pagina::Datos`, un arbol de campos con nombre
que avisa al cambiar) y atiende las ordenes de los botones; `PaginaViva` lee el
fichero, lo vuelve a leer al guardarlo, y si el fichero nuevo esta roto deja la
pagina que habia y dice la linea del error. Las medidas salen del texto (cada
columna mide su texto mas largo, la primera se queda lo que sobra) y los
colores, del tema, por su papel (`bien`, `aviso`, `peligro`, `tenue`,
`acento`). `tools/lunarpagina` es el programa que abre una en su ventana.

Lo que costo averiguar, para el que añada un control:

* **El espacio de nombres es el de FerroUI.** Una definicion `xmlns` solo
  enseña los tipos de su propio ensamblado, y `{Binding}` es de FerroUI: con
  un `xmlns` propio, `Binding` no se encuentra. Los controles de LunUI se
  registran **dentro** del de FerroUI (`controles::registrar`).
* **Una propiedad que guarda un `{Binding}` para despues** (las de `Columna`,
  que se aplican a cada fila) se registra con `assign_binding(true)`; sin eso
  FerroUI enlaza la propiedad misma y el control nunca ve el `Binding`.
* **`Mode=TwoWay` escrito en el XAML no llega** con el lector en tiempo de
  ejecucion: `Elegida` es de dos sentidos **por defecto**
  (`default_binding_mode`).
* **Un recurso del tema no se encuentra fuera del arbol.** Si los datos llegan
  antes de que la pagina este en la ventana, un `try_find_resource` da `None`:
  los colores se vuelven a pedir al entrar (`on_attached_to_logical_tree`).
* **Una subclase no hereda el tema de su clase**: `Boton` devuelve
  `Button::TYPE` en `style_key_override`, o sale el texto pelado.
* **Un `Panel` sin fondo no recibe clics** mas que sobre la tinta: la tabla
  lleva fondo transparente.
* **Una celda oculta mide cero.** Las filas de la tabla que no caben no se
  ocultan: se colocan fuera del recorte (`clip_to_bounds`).

### Los controles de editar (`src/pagina/ajustes.rs`)

Una pagina de ajustes no lleva textos: cada control nombra un ajuste por su
clave y lo demas sale de los datos (nombre, ayuda, valores, el valor elegido).

```xml
<Pagina xmlns="https://github.com/ferroui" Titulo="Apariencia" Datos="claves">
  <Campo Texto="{Binding Filtro}" Pista="buscar ajuste"/>
  <Seccion Grupo="fondo">
    <Interruptor Clave="fondo.animado"/>
    <Deslizador Clave="fondo.fps"/>
    <Opciones Clave="fondo.lecturas"/>
    <Interruptores Titulo="En el fondo" Claves="fondo.reloj lectura.*"/>
  </Seccion>
</Pagina>
```

`Interruptor` (un si-no, como llave), `Desplegable` (el `ComboBox` de
FerroUI), `Opciones` (fichas), `Deslizador` (un riel que solo se para en los
valores admitidos), `Interruptores` (rejilla de si-no por patron), `Seccion`
(cabecera del grupo; desaparece si el filtro deja fuera todas sus filas) y
`Campo` (el `TextBox` de FerroUI). Los datos que esperan estan al principio de
`ajustes.rs`; en Eclipse los da la fuente `claves` de `tools/lunarpagina`, que
lee `claves.d` con `lunarbar::claves`, igual que el panel de control.

* **Un control que no cuadra con su ajuste no se esconde**: en su sitio sale
  una linea de aviso (`Interruptor pide un si-no y el bloque es elegir con 6
  valores`).
* **La columna de los controles es una para toda la pagina**: la `Pagina` la
  mide con el control mas ancho (`columna_de_ajustes`).
* **Sin tabla, lo de en medio se desplaza** con la rueda, y el control que
  coge el foco se pone a la vista; titulo y pie se quedan quietos y tapan lo
  que pasa por debajo (fondo de la ventana, `z_index` 1).
* **Para observar un control de FerroUI no hace falta una subclase**:
  `property_changed` en el objeto basta (asi se oye el `SelectedIndex` del
  desplegable y el `Text` del campo).

### Tablas que se editan, fichas sueltas y fichas con QR

`paginas/servicios.xaml` y `paginas/identidad.xaml` (en `tools/lunarpagina`)
usan lo que falta para una pagina que no es de ajustes:

* **`<Fichas Valores="{Binding Filtros}" Valor="{Binding Filtro}"/>`**: las
  fichas sueltas, para un filtro. `Valores` es `valor:Etiqueta` separados por
  espacios (`_` donde la etiqueta lleva uno); `Valor` va en los dos sentidos.
* **Una `Columna` puede llevar mas que texto**: `Punto="si"` (un punto del
  color de la celda), `Firma` (las barras de una huella), `Barra` (lo que le
  queda a algo, de 0 a 1), `Fichas` + `Opciones` (fichas que escriben en su
  fila; `Fijo` las deja quietas), `Marca` (la raya de «sin aplicar») y
  `Tono="acento"` (un color fijo para toda la columna, cuando no lo dice cada
  fila con `Color`).
* **La `Tabla` se maneja con el teclado**: arriba, abajo, Inicio, Fin y las
  paginas eligen fila; izquierda y derecha mueven las fichas de la elegida.
  Las fichas de una celda no cogen el foco: la tabla es una sola parada del
  tabulador.
* **`<Cabecera Qr="{Binding Codigo}">`** pinta el QR del texto (4 px por
  modulo, con los 4 modulos de margen que pide la norma) y pone sus `<Dato>`
  al lado: `Titulo` y `Texto`, `Firma` o `Llave` (una llave enlazada en los
  dos sentidos), con `Debajo` en tenue. Los titulos son una columna que mide
  lo que el mas largo (`src/pagina/identidad.rs`).
* **`<Botones>`** es una fila de botones dentro de la pagina, a la derecha. Un
  `Boton` (o un `Campo`) con `Ver="no"` no se ve ni deja hueco:
  `Ver="{Binding Llave.Raiz}"` lo saca solo con la fila que toca.
* **`<Seccion Nota="...">`** dice la nota a la derecha de la cabecera en vez
  de la cuenta del grupo.
* **Un tono vacio es el color del texto**: `set_foreground(None)` en un
  `TextBlock` lo deja sin pincel, y no se ve.
