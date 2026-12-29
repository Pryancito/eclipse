# LunarTerm GL: el terminal de Eclipse, partiendo de Alacritty

**Esto es un fork de la aplicacion [Alacritty](https://github.com/alacritty/alacritty) 0.17.0**, no solo de su motor. Lo decidio Moebius el 29-dic: «partimos de alacritty». La licencia es la suya, **Apache-2.0**, y los autores se conservan en `Cargo.toml` y en `LICENSE-APACHE`.

| pieza | estado |
|---|---|
| El terminal entero de Alacritty (ventana, teclado, raton, historia, seleccion, copiar y pegar) | traido tal cual, compila y abre |
| Solo Wayland (`x11` existe pero va apagado) | puesto |
| Vestirlo de Eclipse (nombre, paleta `tecno`, fuente) | `src/eclipse.rs`, puesto y comprobado contra el compositor |
| La entrada de menu y el icono | **falta**: va con lo de la imagen |
| Los bloques plegables (OSC 133) | **falta**: hay que traerlos del otro `lunarterm` |
| El cajetin de gemma4 (explicar un error, proponer una orden) | **falta**: igual |
| Meterlo en la imagen | **falta** |

## Por que un fork y no seguir con la ventana de LunUI

El `tools/lunarterm` de al lado ya usaba el **motor** de Alacritty
(`alacritty_terminal` 0.26) y le habia puesto una ventana propia con LunUI: los
bloques, los colores, el cajetin de la IA y plegar con el raton. Lo que faltaba
era todo lo demas de un terminal — historia hacia atras, seleccionar, copiar y
pegar, el raton para los programas de dentro, la fuente configurable — y eso ya
esta escrito y probado en la aplicacion de Alacritty. **Los dos conviven a
proposito** hasta que este lleve los bloques y gemma4; el de LunUI no se borra
antes.

Lo que se pierde con el fork, y hay que decirlo:

- **El dibujo no es LunUI**: Alacritty pinta con **OpenGL 3.3 core** por EGL, con
  sus propios sombreadores (`res/*.glsl`). Nada del tema de Corona ni de los
  controles de FerroUI llega aqui; la paleta hay que ponerla como colores de su
  configuracion.
- **El binario deja de ser un musl estatico**: `crossfont` enlaza FreeType y
  fontconfig, que son C. O sea que la imagen tiene que llevarlas, y las lleva
  porque el escritorio ya las usa.
- Los bloques plegables y el cajetin hay que **rehacerlos aqui**.

## Lo que se midio antes de traerlo

1. **Compila y abre**: `cargo build --release` (1 min 28 s aqui) y el binario de
   8 MB arranca dentro de sway sin pantalla, levanta su contexto de GL, abre la
   ventana, carga DejaVu por fontconfig y corre el programa en su pty.
2. **El OpenGL es lo unico que podia tirar el plan**, asi que es lo que mide el
   test: `tests/abre_en_sway.rs` arranca el binario de verdad con `-e` y exige
   que el programa de dentro escriba su fichero. Sin contexto de GL el terminal
   se va con error y el test lo dice con el error del propio terminal. La
   mutacion que lo sujeta es apuntar a un driver de Mesa que no existe.
3. Las bibliotecas que pide (`ldd`): fontconfig, freetype, png, expat, brotli,
   bz2 y zlib. EGL y Wayland no salen ahi porque glutin y winit los cargan en
   caliente.

## Los tres cambios que se le hicieron al traerlo

Nada mas, para que el diff contra Alacritty siga siendo legible:

1. `Cargo.toml` nuevo: nombre `lunarterm-gl`, binario `lunarterm-gl`, las
   versiones del registro en vez de las rutas del espacio de trabajo de
   Alacritty, y `[workspace]` vacio, que es como las demas crates de `tools/`
   se quedan fuera del espacio de trabajo de Eclipse.
2. Un aviso de clippy que con el clippy de aqui es error (`&` de mas en un
   `debug!`).
3. El test de los completados de consola compara contra los ficheros de
   `extra/completions/`, que en Alacritty viven **por encima** de la crate y
   aqui estan dentro, regenerados ya con el nombre nuevo. Con
   `LUNARTERM_GL_GENERA_COMPLETADOS=1` los vuelve a escribir, que es como se
   rehacen cuando cambie la linea de ordenes.

## Lo que este fork tiene de Eclipse (`src/eclipse.rs`)

Todo lo nuestro en **un** fichero, para que el diff contra Alacritty siga siendo
legible y traerse lo que ellos arreglen no sea una pelea. Los sitios de
Alacritty que lo usan lo nombran y nada mas.

- **El nombre y el identificador**: el titulo de la ventana es `LunarTerm` y el
  `app_id` es `lunarterm`, en minuscula y sin espacios, **porque es por ahi por
  donde labwc empareja la ventana con su `.desktop` y con su icono**. Eso lo
  comprueba el test preguntandole al compositor por su arbol: lo que vale no es
  lo que el programa crea que pidio, sino lo que el compositor dice que ve.
- **La paleta es la del escritorio** (`lunacolor`, la crate sin dependencias),
  con las mismas decisiones que tomo `lunarterm::pintura`, para que los dos
  terminales se vean igual mientras los dos existan. La de arriba: **el negro
  de ANSI es la PLACA y no el FONDO**, o un bloque negro sobre el fondo de la
  ventana no se veria.
- **La fuente es `DejaVu Sans Mono`**, la misma que LunUI pone en el resto del
  escritorio. `monospace` a secas, que es lo que trae Alacritty, deja la
  eleccion a fontconfig y en una imagen minima puede caer en cualquier cosa.
- **El cursor NO se toca**, y es una diferencia con el terminal de LunUI, donde
  era el acento: el de Alacritty invierte la celda, que es lo que hace que la
  letra de debajo se siga leyendo.
- Y los ficheros: la configuracion es `lunarterm.toml` (en
  `~/.config/lunarterm/`, `~/.lunarterm.toml` o `/etc/lunarterm/`), el socket y
  el log llevan el nombre nuevo.

## LOS BLOQUES: LA PTY PASA POR UN LECTOR DE MARCAS

`alacritty_terminal` **no entiende OSC 133** y no hay por donde metérselo: su
`Handler` no tiene gancho y `vte` 0.15 manda esas secuencias a `unhandled()`.
Añadirlo seria forkear dos crates mas.

**No hace falta: el motor lee la pty por el trait `EventedPty`, asi que basta
con envolver la pty.** Eso es `src/pty_marcado.rs`: `PtyMarcada` se pone entre
la pty de verdad y `PtyEventLoop`, se queda las marcas y le pasa al motor los
datos pelados. El motor no se entera de nada.

Las tres cosas que tiene que respetar, y cada una tiene su test:

1. **No entrega ni un byte de detras de una marca sin apuntar.** Al llegar una
   marca se le pregunta a la rejilla por que fila va el cursor, y esa fila es el
   ancla del bloque. Si se entregaran los bytes de detras, el cursor ya estaria
   lineas mas abajo cuando se preguntase, y el bloque empezaria donde no es.
   Lo sujeta `la_fila_es_la_de_la_marca_y_no_la_de_despues`.
2. **Mirar la rejilla se hace con `try_lock_unfair`, NUNCA con `lock`.**
   `event_loop::pty_read` tiene cogido un `lease()` del `FairMutex` mientras
   lee: pedir el cerrojo desde dentro de la lectura seria esperarse a uno mismo.
   Si no se puede mirar, se devuelve `WouldBlock`, que corta la vuelta del motor
   y suelta los cerrojos; se reintenta en la siguiente.
3. **El registro ve los datos cuando SALEN hacia la rejilla, no cuando se leen
   de la pty.** Apuntarlos al leer pone el texto de detras de una marca antes
   que la marca: se midio, y salian **dos** bloques de una orden, con el texto
   en el que no era. El orden es lo unico que distingue un bloque del siguiente.

Una lectura de la pty corta por donde quiere, asi que el escaner tiene memoria
entre llamadas: `una_marca_partida_en_dos_lecturas_sigue_siendo_una_marca` lo
prueba con un bufer de tres bytes.

`src/marcas.rs`, `src/bloques.rs` y `src/interprete.rs` estan portados tal cual
de `tools/lunarterm`: son la mitad pura y no hacia falta reescribirlos. Lo que
todavia no llama a nadie (pintar un bloque, plegarlo, instalar el guion de bash)
llega en la tanda siguiente, y por eso esos tres modulos llevan un
`#[allow(dead_code)]` con su motivo.

## Como se prueba aqui

```
cd tools/lunarterm-gl
cargo test                                  # 131 tests, sin compositor
LUNUI_EXIGE_COMPOSITOR=1 cargo test -- --test-threads=1   # y el de sway
```

En serie, como los de lunui y los del otro lunarterm: los tests que levantan un
compositor tocan variables del proceso.

Para verlo en una maquina con escritorio:

```
cargo build --release
./target/release/lunarterm-gl
```
