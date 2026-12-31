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

## Y SE VEN: LA CABECERA DE CADA BLOQUE, SOBRE LA PLACA DEL TEMA

`src/cabeceras.rs` es la mitad **pura**: dice que fila de la pantalla es
cabecera de un bloque y con que fondo, traduciendo la fila ABSOLUTA que apunto
el registro (contada desde el principio de la historia, porque la pantalla se
desplaza) a la fila que se esta viendo. `Display::draw` tiñe esas filas.

- **La franja llega de borde a borde**, y eso cuesta un apaño: Alacritty solo
  entrega las celdas que tienen algo, asi que una orden corta dejaba la placa
  cortada a mitad de pantalla (1410 pixeles en vez de 34 000, medido). A las
  filas de cabecera se les añaden celdas con un espacio donde no habia nada.
- **Solo se tiñe la celda que no trae fondo propio.** Pisar el suyo borraria el
  color de un `ls` que cayera en esa fila; es la leccion de los colores del otro
  lunarterm.
- **La orden que fallo lleva barra en la primera columna, no la fila teñida de
  rojo**: un bloque que fallo se busca con el rabillo del ojo, y teñir la fila
  entera la vuelve lo mas llamativo de la pantalla cuando lo que hay que leer es
  la salida.
- Y el fotograma **se marca como dañado cuando cambian las franjas**: una
  cabecera aparece cuando llega su marca, que puede ser despues de que el
  indicador este pintado, y entonces el motor no repintaria esa fila.

### El test mira PIXELES, y por eso encontro un fallo de verdad

`tests/bloques_en_sway.rs` arranca el terminal dentro de sway y **le pide una
foto al compositor** (`grim -t ppm`, que se lee a mano y no mete un
descodificador de PNG en el crate): los pixeles de la ventana de otro cliente no
se pueden leer de ninguna otra forma. Cuenta los de la PLACA y los del PELIGRO.

Con eso salio **un fallo que ningun test de unidad podia ver**: el motor
sujeta la rejilla mientras parsea, asi que el envoltorio devolvia `WouldBlock`
sin poder apuntar la marca… y el motor **no vuelve a leer hasta que el `Poller`
le dice que hay algo**. Lo que quedaba en la cola no estaba en ningun
descriptor, asi que **la pantalla se paraba a mitad de una orden** y ahi se
quedaba hasta que el programa de dentro escribiera otra cosa. Ahora el
envoltorio lleva un tubo propio (`std::io::pipe`) metido en el mismo `Poller`
**con la misma clave**: mientras le quede algo por entregar, se despierta solo.

Cuatro mutaciones lo sujetan: sin el aviso la pantalla se para (0 pixeles), sin
teñir no hay placa, sin rellenar las celdas vacias la franja se queda en 1410, y
sin barra no hay pixeles de peligro.

## EL CAJETIN FIJO DE DEBAJO DEL INDICADOR (`src/barra_ia.rs`)

Lo que se le escribe a gemma4 sin abrir nada: esta siempre, en **una fila que
es suya**. `Ctrl+Mayus+I` le pasa el foco y lo devuelve, `Escape` tambien lo
devuelve, y mientras no lo tenga **todas las teclas son de la pty**.

- **La fila se le QUITA A LA REJILLA** (`SizeInfo::reserve_lines`, por donde
  Alacritty reserva las de su busqueda y su barra de mensajes): el programa de
  dentro ve una fila menos, asi que la salida no queda nunca debajo.
- **Con un programa ocupando la pantalla entera** (la pantalla alternativa:
  `vim`, `htop`) **el cajetin se va y le devuelve la fila**, y suelta el foco.
  Eso se mira **en el pintado**, no al atender eventos: la pantalla alternativa
  la enciende el programa de dentro, que no manda ningun evento de ventana.
- **Su fila se marca como dañada en cada fotograma.** Esta fuera de la rejilla,
  asi que ninguna celda la daña, y sin eso **lo que se teclea en el cajetin no
  aparece**: medido quitando esa linea, con el cursor del cajetin como testigo.
- Lo que se manda con Enter se le pregunta al modelo **por el cajetin de las
  respuestas**, que es el que ya sabe enseñarlas y el que guarda la regla:
  aceptar **escribe la orden en el indicador y no la ejecuta**.

## LOS BLOQUES SALEN SOLOS: EL TERMINAL LE DA A BASH SU GUION

Las marcas OSC 133 **no las inventa el terminal**, las emite el interprete, y
sin ellas LunarTerm es un terminal normal: ni bloques, ni codigos de salida, ni
nada que explicarle a gemma4. En la imagen de Eclipse el guion va en
`/etc/profile.d/`, pero **quien se construye el terminal a mano no tiene ese
fichero**, y eso es justo lo que se ve al probarlo: una pantalla sin bloques.

Asi que el terminal se lo da el: escribe
`$XDG_RUNTIME_DIR/lunarterm/marcas.bash` y arranca `bash --rcfile <ese fichero>
-i`. Lo decide `interprete::arranque`, que se prueba sin pty:

- **Lo primero que hace el fichero es leer el `.bashrc` de la persona.**
  `--rcfile` **sustituye** al `.bashrc`, no se añade: sin esa linea, abrir
  LunarTerm se llevaria por delante el indicador, los alias y todo lo demas de
  quien lo abre.
- **No se toca lo que se pidio**: con `-e`, o con un `shell` en los ajustes, el
  terminal no mete nada. Quien lo pide manda.
- **Solo bash**: las marcas se montan sobre `PS0`, `PS1` y `PROMPT_COMMAND`,
  que son suyos. Con zsh o cualquier otro, el terminal funciona igual pero sin
  bloques (meterle a zsh lo que es de bash es romperlo).
- `LUNARTERM_SIN_MARCAS=1` lo apaga, y el guion lleva su propia guarda, asi que
  en la imagen (donde ya esta en `/etc/profile.d/`) no se pone dos veces.
- Si el fichero no se puede escribir, **se sigue sin marcas**: un terminal sin
  bloques es un terminal, y uno que no abre no es nada.

`tests/marcas_de_bash_en_sway.rs` lo comprueba con **bash de verdad**: abre el
terminal sin `-e`, con un `HOME` vacio y sin instalar nada, y mira la foto del
compositor. El indicador de bash ya abre bloque, asi que la cabecera se pinta
antes de teclear; luego teclea `false` y aparece la barra de la orden que fallo,
que es el codigo de salida llegando. La mutacion: no meterle el guion, y
entonces no hay cabecera.

## EL CAJETIN DE GEMMA4: `Ctrl+Shift+E` Y `Ctrl+Shift+P`

`Ctrl+Shift+E` le pide a gemma4 que explique **la ultima orden que fallo**, y
`Ctrl+Shift+P` le pide una orden para lo que se escriba. `Ctrl+Shift` y no
`Ctrl` a secas: `Ctrl+E` y `Ctrl+P` ya significan algo en readline, y
quitarselos a un programa de dentro seria romperlo. Son dos acciones mas de las
de Alacritty (`ExplicarConIa` y `ProponerConIa`), asi que se pueden cambiar
desde el fichero de ajustes como cualquier otro atajo suyo.

**Lo que el modelo contesta se enseña, y lo que se ejecuta solo lo decide el
codigo.** El riesgo que se enseña **lo mira `Riesgo::de_la_orden`**, no el
modelo: medido con gemma4 de verdad, contestaba «borra datos» para un `free -h`,
y un aviso que salta donde no toca enseña a no mirar los avisos. Los bytes
salen de `ia::Propuesta`, que rechaza cualquier byte de control.

### LOS TRES NIVELES DE EJECUCION (`src/permiso.rs`)

Los eligio Moebius asi: **«que ejecute sola lo que unicamente mira, espere tu
Enter si cambia algo y pida otra confirmacion si borra».** Quien decide el nivel
es `permiso::de_la_orden`, con **una lista cerrada** de programas que solo miran
(`ls`, `cat`, `df`, `ps`, `git status`...), y **nunca el modelo**: el nivel no
se le pregunta ni se lee de su respuesta, igual que el riesgo.

| nivel | que pasa |
|---|---|
| `SoloMira` | se ejecuta **sola**, en cuanto contesta el modelo |
| `Cambia` | se queda enseñada y **la ejecuta el Enter** |
| `SinVuelta` | el Enter **pide que se escriba «si»**, y solo entonces |

Tres cosas que no son adorno:

- **Una tuberia, una redireccion, un `$(...)` o un `;` sacan del primer nivel**,
  aunque empiece por `ls`: `ls > /etc/passwd` escribe. Lo mismo con las opciones
  que escriben (`find -delete`, `-exec`, `--output`...). **Y un byte de control
  no se ejecuta siquiera**, que es la misma puerta de `Propuesta::sana`.
- **La tercera confirmacion no es otro Enter**: con Enter se acepta todo lo
  demas, asi que quien viene dandole a Enter lo daria tambien ahi. Hay que
  escribir la palabra.
- **Lo que decide el tercer nivel es `Riesgo::de_la_orden`**, el mismo que pinta
  el aviso, para que no haya dos listas que puedan decir cosas distintas.

- **El modelo va en otro hilo, y eso no es optativo**: una pregunta cuesta
  quince o veinte segundos. Lo que vuelve son noticias por un canal que se
  recogen **sin bloquear** antes de cada fotograma. Y el hilo **despierta al
  bucle de la ventana** al mandar cada noticia: sin eso, lo que conteste el
  modelo no se ve hasta que algo mas mueva la ventana.
- **Mientras se ve, las teclas son suyas y no de la pty**, detras de los
  atajos. Si no, escribir «borra los .tmp» lo escribiria ademas en el indicador
  de bash y el Enter de aceptar lo ejecutaria.
- Se pinta **encima de las ultimas filas**, sin cambiar la medida del terminal:
  reservarle filas obligaria a redimensionar la pty cada vez que se abre, y eso
  recoloca lo que el programa de dentro tenga pintado.
- `src/ia.rs` esta portado tal cual del otro lunarterm (el esquema que se le
  manda a ollama es **la gramatica con la que decodifica**, y el orden de las
  claves importa); `src/cajetin.rs` es el hermano del suyo con la mitad que
  dibuja cambiada, porque aqui no hay FerroUI.

### LA IA TRABAJANDO EN VARIOS PASOS (`src/pasos.rs`): `Ctrl+Shift+A`

Lo pidio Moebius asi: «que la IA trabaje en varios pasos», que lea el resultado
de una orden y **decida la siguiente con lo que vio**. `Ctrl+Shift+A` pide que se
escriba que hay que averiguar, y a partir de ahi el lazo anda solo: el modelo
pide una orden, el terminal la ejecuta por los tres niveles de arriba, lee lo que
saco **de su bloque** y se la da en la pregunta siguiente, hasta que contesta
`ya_lo_se` o se llega al tope.

- **Los tres niveles valen en CADA paso.** Un lazo de pasos no es permiso para
  nada: lo que solo mira se ejecuta solo, lo que cambia algo espera el Enter y lo
  que borra pide la palabra, seis veces si hace falta. Y el nivel lo sigue
  decidiendo `permiso::de_la_orden` **sobre la orden**, nunca el modelo ni el
  relato de lo que saco el paso anterior.
- **Tope de seis pasos y Esc para pararla.** Cada paso cuesta una generacion
  (quince o veinte segundos) **y una orden ejecutada**, asi que un lazo sin tope
  es un lazo que puede no acabar. Al llegar al tope lo dice; Esc la para desde
  cualquier punto, tambien mientras el modelo piensa, y lo que llegue despues ya
  no abre ningun paso.
- **En el primer paso la gramatica no lleva la rama de concluir.** Sin haber
  mirado nada, concluir es la salida barata, y una gramatica que permite la
  barata es una invitacion a tomarla (la leccion del #3394 de Helios, medida ya
  dos veces en esta crate). `ya_lo_se` aparece **a partir del segundo**.
- **La orden del paso es la que se mando, no la del bloque**: bash deja el
  indicador pegado delante («casa# cat x»), y eso en la pregunta siguiente el
  modelo lo lee como parte de la orden.
- **El bloque del paso es el que ya esta abierto**, no el siguiente
  (`Registro::donde_ira_la_orden`): el indicador abre bloque en cuanto bash lo
  pinta, asi que contar «los que hay + 1» apunta al de despues y el paso se queda
  esperando una salida que no llega nunca. Lo cazo el test de ventana.
- **Aceptar un paso del segundo nivel ESCONDE el cajetin, no lo cierra**
  (`soltar`, no `cerrar`): cerrarlo soltaria la investigacion y el lazo se
  quedaria parado en ese paso sin que nadie lo viera.
- **Lo que el lazo mira en cada fotograma, no al atender eventos**: entre un paso
  y el siguiente **nadie toca una tecla**, que es justo lo que no corre por el
  camino de los eventos (lo mismo que la pantalla alternativa, arriba).
- Y la regla de siempre, que aqui pesa mas: **la salida de cada paso es dato**,
  porque ya no se enseña y se acaba, sino que entra en la pregunta de la que sale
  la orden siguiente. Va marcada como dato entre `<<<` y `>>>`, y lo que de
  verdad lo sujeta es que el nivel lo decida el codigo.

El test de ventana (`tests/pasos_en_sway.rs`) no mide una foto: mide **la segunda
pregunta que le llega al modelo**, que tiene que traer dentro lo que saco la orden
del primer paso. El ollama de mentira contesta por turnos y guarda lo que se le
pregunto. Cinco mutaciones lo sujetan: el indice del bloque del paso, cerrar en
vez de soltar, los pasos fuera de la instruccion, dejar concluir en el primero y
quitar el tope.

### El test teclea de verdad y mira la foto

`tests/cajetin_en_sway.rs`: un teclado virtual dentro de sway teclea
`Ctrl+Shift+P`, escribe `ls`, y un ollama de mentira (que trocea como el
servidor en Go de ollama y contesta tambien a `/api/show`) devuelve una
propuesta. Lo que se mira son las dos unicas ventanas que hay a otro proceso:
**la foto del compositor** y **lo que llega a la pty**.

- Que la propuesta se pinto se mide porque **el cajetin crece** (de tres lineas
  a cuatro), no contando pixeles del color del texto: las letras van suavizadas
  y de un rotulo entero salen ochenta pixeles del color exacto, que no distingue
  un rotulo de otro. El fondo si: es el mismo color en miles de pixeles.
- El programa de dentro hace `stty raw` antes de leer. **Una pty nace en modo
  canonico**, o sea que el nucleo se guarda lo que llega hasta que haya un salto
  de linea, y la orden se escribe sin salto a proposito. En el uso de verdad no
  importa: al otro lado esta bash, que ya pone la pty en crudo para readline.
- Mutaciones que lo cazan: sin el atajo no se abre el cajetin; sin quedarse las
  teclas, lo tecleado se va a la pty y el modelo no contesta nunca.

## SI LA CONSTRUCCION SE CAE EN `yeslogic-fontconfig-sys`

El fallo dice **«pkg-config has not been configured to support cross-compilation»**
y las variables que nombra llevan `x86_64-unknown-linux-musl` detras. No es de
fontconfig: es que **el destino que cargo esta usando no es el de la maquina**.

`crossfont` enlaza FreeType y fontconfig, que son C, y la crate que las busca lo
hace con `pkg-config`, que **se niega en seco cuando el destino no es el
anfitrion**. Casi todo Eclipse se construye para `x86_64-unknown-linux-musl`
(binarios estaticos), asi que basta con que eso este puesto en el entorno para
que esta crate no se pueda construir. Es la misma frontera que ya tenia Helios,
que tampoco puede ser estatico: `xtask/src/linux/helios.rs` le pasa el triple
gnu a mano.

Medido, por orden de peso:

- **`CARGO_BUILD_TARGET=x86_64-unknown-linux-musl` en el entorno**: se cae. Una
  variable de entorno pesa mas que cualquier fichero de configuracion, asi que
  la cura es quitarla (`unset CARGO_BUILD_TARGET`) o pasar el destino a mano:
  `cargo build --release --target x86_64-unknown-linux-gnu`. **Ojo**: con
  `--target`, el binario sale en `target/x86_64-unknown-linux-gnu/release/`.
- **Un `[build] target = "...musl"` en un `.cargo/config.toml` de mas arriba**
  (el del arbol, o el de `~`): tambien se cae, y ahi si lo arregla un
  `.cargo/config.toml` en esta crate con el triple gnu (el de dentro gana).
  **No se deja puesto a proposito**: cambiaria la ruta del binario para todo el
  mundo, y sin nada de eso puesto la construccion normal ya sale al triple de la
  maquina.

Sin nada raro en el entorno, lo de abajo funciona tal cual.

## Como se prueba aqui

```
cd tools/lunarterm-gl
cargo test                                  # 178 tests, sin compositor
LUNUI_EXIGE_COMPOSITOR=1 cargo test -- --test-threads=1   # y el de sway
```

En serie, como los de lunui y los del otro lunarterm: los tests que levantan un
compositor tocan variables del proceso.

Para verlo en una maquina con escritorio:

```
cargo build --release
./target/release/lunarterm-gl
```
