# LunarTerm

El terminal principal de Eclipse: **cada orden en su bloque**, con su salida, su
codigo de salida y lo que tardo. `foot` se queda de secundario y de respaldo.

La idea es la de [Wave](https://github.com/wavetermdev/waveterm), que es de donde
salio el encargo, **sin Electron**: un navegador entero por programa no cabe
aqui, el ultimo que lo intento (claude-desktop) se muere desmontando la tarjeta,
y no pintaria con LunUI, asi que pareceria de otro sistema.

| pieza | estado |
|---|---|
| El motor del terminal (rejilla, secuencias, pty) | `alacritty_terminal` 0.26, Apache-2.0, puesto |
| El lector de marcas OSC 133 | `src/marcas.rs`, puesto |
| La lista de bloques con su codigo de salida | `src/bloques.rs`, puesto |
| El guion de bash que emite las marcas | `src/interprete.rs`, puesto |
| Los bloques plegables (que se pinta y que se resume) | `src/vista.rs`, puesto |
| Plegar un bloque pulsando en su cabecera | `src/ventana.rs`, puesto y probado dentro de sway (raton virtual) |
| gemma4: explica un error o PROPONE una orden | `src/ia.rs`, puesto |
| El binario, con y sin ventana | `src/main.rs`, puesto (`--ventana` abre la de verdad) |
| La ventana y las letras (LunUI) | `src/ventana.rs`, puesto y probado dentro de sway |
| El teclado (de la tecla a los bytes de la pty) | `src/teclado.rs`, puesto |
| Los colores de la salida (celda a celda) | `src/pintura.rs`, puesto y probado dentro de sway |
| La rejilla sigue a la ventana (filas y columnas de verdad) | `src/medida.rs`, puesto y probado dentro de sway |
| Paneles al lado (imagenes, ficheros, carpetas) | **falta** |
| El cajetin de la IA dentro de la ventana | `src/cajetin.rs`, puesto y probado dentro de sway |
| Ponerlo de terminal por defecto | **falta a proposito**: hasta que Moebius lo pruebe en su maquina |

## Lo que hay que saber antes de tocarlo

1. **Las marcas no las inventa el terminal, las emite el interprete.** Sin el
   guion de `src/interprete.rs` puesto en `/etc/profile.d/`, LunarTerm no puede
   saber donde acaba el indicador ni con que codigo acabo una orden: se queda en
   un terminal normal, con **un solo bloque** y todo dentro. Esa es la red, y
   esta probada: una imagen con solo `busybox sh` no tiene `PS0`.
2. **El `PS1` del rootfs tiene que seguir acabando en salto de linea.** Sin eso,
   todo binario dinamico contesta 127 (#2475). Por eso la marca `B` se le pega
   al `PS1` **por detras**, y hay un test que lo exige.
3. **`alacritty_terminal` no entiende OSC 133.** Su `Handler` no tiene gancho
   para el indicador semantico y `vte` lo descarta, asi que el rio de la pty pasa
   **antes** por `src/marcas.rs`. Y pasa cortado por las marcas, porque es al
   llegar una marca cuando se le pregunta a la rejilla por que fila va el cursor:
   ese es el ancla que luego permite plegar un bloque en pantalla.
4. **Una lectura de la pty corta por donde quiere.** Tanto el lector de marcas
   como el filtro de texto llano tienen memoria entre llamadas, y no es
   decoracion: sin ella el `ESC` se perdia con la primera mitad y el `[K` de la
   segunda salia impreso dentro de la orden. Pasaba de verdad, en el eco de
   readline, y hay un test con los bytes de uno en uno.
5. **Lo que contesta el modelo NO se ejecuta.** `Propuesta::teclear` devuelve la
   orden **sin salto de linea**: aceptarla la deja escrita en el indicador y
   quien la ejecuta es el Enter de Moebius. Y una orden con un byte de control
   dentro se rechaza entera, que es la unica defensa que hay que tomarse en
   serio: la salida de una orden la escribe cualquiera, va dentro del prompt, y
   un `\n` ahi seria una orden ejecutada.
6. **El esquema que se le da a ollama es una GRAMATICA, y ordena las claves.**
   Lo que resume a otra clave va detras de ella (`que_hace` detras de `orden`),
   las dos ramas se distinguen en su primera clave, **ninguna clave es
   opcional** (una opcional el modelo no la escribe jamas) y `serde_json` va con
   `preserve_order` o el `BTreeMap` las reordena alfabeticamente a nuestras
   espaldas. Costo tandas enteras en Helios y en LunarAI.
7. **La puerta del «no puedo» va CERRADA en la primera pasada**, y se abre solo
   si lo que propuso huele a relleno. Medido: con ella abierta, gemma4 contesta
   «no se hace con una orden» a «cuanta memoria libre queda», que es `free -h`.
   Rendirse es la salida barata y ofrecerla es invitarle a tomarla.
8. **El riesgo NO lo dice el modelo**: se mira la orden. Tambien medido —
   contestaba `borra_datos` para `free -h` y para `cargo build`, y un aviso que
   salta donde no toca enseña a no mirar los avisos.
9. **El cliente de ollama es el de Helios** (`helios::ollama`), no uno nuevo:
   mismo servidor, mismo `gemma4` cargado una sola vez, y el troceado del
   *chunked* de Go arreglado en un solo sitio.
10. **El binario es musl estatico**, como todos los `lunar*`. `openpty` bajo musl
   estatico es justo lo que compila en gnu y se para aqui, asi que la linea del
   `--target` de la CI vale tanto como los tests.

## Como se prueba aqui

En este contenedor no hay escritorio ni tarjeta, pero **si hay pty**, asi que se
prueba entero menos el dibujo:

```
cargo test --manifest-path tools/lunarterm/Cargo.toml
cargo clippy --manifest-path tools/lunarterm/Cargo.toml --all-targets -- -D warnings
cargo build --manifest-path tools/lunarterm/Cargo.toml --target x86_64-unknown-linux-musl
```

`tests/sesion_real.rs` levanta **bash de verdad en una pty**, teclea ordenes y
lee los codigos; sin `/bin/bash` se salta, salvo con `LUNARTERM_EXIGE_BASH=1`,
que es como lo corre la CI.

Y para verlo funcionando, que es lo que se puede enseñar hoy:

```
$ cargo run --manifest-path tools/lunarterm/Cargo.toml -- --orden 'echo hola; ls /noexiste'
--- bloques (2) ---
[0] FALLO 2 · 0 ms · filas 0-3
    $ echo hola; ls /noexiste
    | hola
    | ls: cannot access '/noexiste': No such file or directory
```

`--pantalla` añade la rejilla tal como quedo, `--plegar` la enseña con lo que
fue bien plegado en una linea, y `--guion` escupe el arranque de bash con las
marcas, que es lo que acabara en `/etc/profile.d/`.

Y la IA, que habla con el ollama de siempre (`HELIOS_OLLAMA`, `HELIOS_MODELO`):

```
lunarterm --explica --orden 'cargo buil'      # por que fallo, y que lo arregla
lunarterm --propon 'borra los .tmp de aqui'   # una orden propuesta, sin ejecutar
lunarterm --instruccion 'borra los .tmp'      # lo que se le manda, sin preguntarle
```

## Como se mide la IA con el modelo de verdad, sin GPU

El ollama de mentira de los tests **no enseña ninguno de los fallos de arriba**:
los seis salieron de correr `gemma4` de verdad en el contenedor. Dos avisos que
ahorran una hora:

1. **Un ollama montado a mano con un GGUF pelado IGNORA `format`** (medido con
   0.40.26: ni el esquema ni `format: "json"` llegan al muestreador). Asi que la
   gramatica **no se puede medir a traves de ese ollama**: se mide hablando con
   `llama-server` directamente.
2. Y hay que arrancarlo **con `--jinja`**, o no se aplica la plantilla de
   conversacion del modelo y lo que sale es un modelo base **repitiendo la
   instruccion** en vez de contestarla. Ademas, en la peticion, apagar el razonar
   (`chat_template_kwargs: {"enable_thinking": false}`), o se gasta la respuesta
   entera pensando y vuelve vacia.

`cargo run --example prompt_explicar` escupe la instruccion de explicar con un
bloque de verdad dentro, que es lo que se le pasa al modelo para medirla.

## Los colores de la salida

`src/pintura.rs` es la mitad **pura**: de la celda de la rejilla (caracter,
color de frente, de fondo y banderas) a un trozo con su color, y las celdas
seguidas que comparten aspecto juntadas en uno solo. Todo eso se prueba sin
compositor. Los dieciseis colores de ANSI se eligen **dentro** de la paleta de
Eclipse (`lunacolor`), no son una paleta nueva: el terminal tiene que ser el
mismo escritorio que la barra y el fondo.

Lo que no es evidente, cada cosa con su test: `INVERSE` intercambia frente y
fondo **con los dos colores ya resueltos** (si no, lo seleccionado se queda sin
fondo y no se ve), `HIDDEN` se pinta del color del fondo (una contraseña),
`DIM` se mezcla con el fondo, `BOLD` **aclara** los ocho colores bajos como
xterm (si no, el azul de `ls -l` no se lee), la celda de relleno que sigue a una
ancha no se pinta, y los espacios del final de la fila se tiran **solo si no
pintan nada**: con fondo son la barra de estado de `vim`.

`src/ventana.rs` cuelga de eso una pila de filas, y cada fila una pila de
trozos. Una fila vacia lleva **un espacio dentro**, o mediria cero de alto y las
lineas en blanco de en medio desaparecerian.

## El cajetin de la IA

`Ctrl+Shift+E` le pide a gemma4 que explique el ultimo bloque que fallo;
`Ctrl+Shift+P` le pide una orden para lo que se escriba. Son `Ctrl+Shift` y no
`Ctrl` a secas porque `Ctrl+E` y `Ctrl+P` ya significan algo dentro del
terminal (readline), y quitarselos a un programa que corre dentro seria
romperlo.

**Lo que vuelve se enseña, no se ejecuta.** Aceptar una propuesta con Enter
**escribe la orden en el indicador**, sin salto de linea, y cierra el cajetin;
la ejecuta el Enter de Moebius cuando la ha leido. Una orden con cualquier byte
de control no se escribe de ninguna manera y el cajetin lo dice: la salida de
una orden la escribe cualquiera y va dentro del prompt.

Y **el modelo va en otro hilo**: una pregunta cuesta quince o veinte segundos y
el bucle de la ventana da una vuelta cada 8 ms, asi que preguntar desde ahi
dejaria el terminal congelado. Lo que vuelve son noticias por un canal
(`Noticia::{Avance, Contesto, Fallo}`) que el bucle recoge sin bloquear, y por
eso el cajetin puede decir «40 de 120 fichas» en vez de quedarse mudo. Si el
hilo muere sin contestar, eso es un **fallo** y se dice: si no, el cajetin se
quedaria «pensando» para siempre.

Mientras se ve, **las teclas son suyas y no de bash**. Sin eso, escribir «borra
los .tmp» lo escribiria ademas en el indicador y el Enter de aceptar lo
ejecutaria.

## Plegar un bloque con el raton

Cada bloque lleva **su orden sobre la placa del tema**: esa es su cabecera, y
pulsando en ella el bloque se pliega en una linea de resumen («la orden, ok, 3
lineas, 0,1 s»). Pulsando en el resumen se vuelve a abrir.

El clic lo reparte FerroUI, como cualquier control. Dos cosas que hay que saber:

- **El fondo es lo que hace pulsable la cabecera.** Un control sin brocha de
  fondo no entra en la prueba de impacto, y el clic se cuela hasta la ventana
  sin que se entere nadie. Quitandosela, el clic solo acierta donde hay letras:
  en la linea de resumen, que es mas corta, ya falla.
- **El manejador no puede tocar el terminal**: corre mientras se reparte la
  entrada. Apunta el bloque en una lista y lo pliega la vuelta del bucle, un
  paso despues.

Y dos trampas que solo enseña un compositor, las dos del test:

- **Apuntar dentro de la ventana es un lazo, no una resta.** `motion_absolute`
  va en coordenadas de la pantalla y las cajas de los controles en las de la
  ventana, y en medio estan el marco del servidor (2 px y 25 arriba en sway), la
  colocacion, y que **las dos cambian despues de abrir**: el acuerdo de
  `xdg-decoration` termina cuando termina. Asi que el test apunta, mira donde
  dice el compositor que cayo el raton, corrige y repite, con
  `comun::raton::apuntar_en_la_ventana`, que es **el arnes de LunUI** y no una
  copia nuestra. Sin eso, el clic en la primera fila cae en la barra del titulo,
  lo unico que llega es un `Sale`, y **parece que FerroUI no reparte los
  clics**: una tarde se fue en creerlo, hasta que el hilo de LunUI enseño su
  test del mismo boton pasando (en su sway no habia marco, y por eso su cuenta
  sin corregir acertaba).
- **El bucle de la plataforma no se llama desde la vuelta.** Meter
  `lunui::sistema::bucle().atender()` en el bucle del terminal (probando a ver
  si asi llegaban los clics) dejaba el fotograma **vacio**, y lo cazo el test de
  color: el rectangulo de lo invertido no pintaba ni un pixel. Quien decide
  cuando se pinta es el reloj de dibujo de LunUI.

## Lo que falta para que sea un terminal

La ventana, el teclado, los colores, el cajetin y plegar con el raton ya estan
(`--ventana`). Quedan los paneles de al lado.

## La rejilla sigue a la ventana (`src/medida.rs`)

Un terminal tiene que decirle al programa de dentro cuantas filas y cuantas
columnas hay, porque es con eso con lo que `vim`, `htop` o `less` deciden donde
va cada cosa. Hasta esta tanda la rejilla era la que se pedia al arrancar
(24x80) **pasara lo que pasara con la ventana**, asi que lo que se veia era un
dibujo hecho para otra pantalla.

- **La letra se MIDE, no se sabe**: el alto de una linea lleva el interlineado
  del tema y la familia la elige LunUI. La medida sale de una pieza de texto
  **ya puesta** (`get_transformed_bounds`), dividiendo su caja entre sus letras,
  y se queda con la mas larga: el ancho de una caja se redondea una vez, asi que
  ese error repartido entre veinte letras pesa veinte veces menos que repartido
  entre una. Para **pedir** el tamaño de la ventana al abrirla sigue valiendo el
  9x18 de antes, porque eso es una peticion y el compositor hace lo que quiere.
- **Solo texto de un solo ancho**: un emoji ocupa dos celdas, y dividir su caja
  entre sus letras daria una celda del doble de ancha y la mitad de columnas.
- **Va despues de que FerroUI haya trabajado**, que es cuando las cajas estan
  medidas; antes del primer fotograma no hay ni una.
- **Y no hay realimentacion que temer**: lo que mide la ventana lo manda el
  compositor (`xdg_toplevel.configure`), no el contenido, asi que cambiar la
  rejilla no cambia la ventana. Si lo mandara el contenido, esto seria un bucle
  de crecer y encoger.
- El test (`tests/rejilla_sigue_a_la_ventana.rs`, sway numero 34) **cambia la
  medida de la salida por el IPC de sway**, porque aqui no hay nadie que
  arrastre un borde y sway es de mosaico, asi que la ventana la sigue. Y lo que
  de verdad cierra el camino es el ultimo paso: **`echo $COLUMNS` en bash**. Que
  la rejilla de dentro diga 158 columnas no sirve de nada si el programa que
  dibuja sigue creyendo que tiene 80, que es justo lo que pasaba.
