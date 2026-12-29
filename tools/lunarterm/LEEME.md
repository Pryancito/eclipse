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
| gemma4: explica un error o PROPONE una orden | `src/ia.rs`, puesto |
| El binario, con y sin ventana | `src/main.rs`, puesto (`--ventana` abre la de verdad) |
| La ventana y las letras (LunUI) | `src/ventana.rs`, puesto y probado dentro de sway |
| El teclado (de la tecla a los bytes de la pty) | `src/teclado.rs`, puesto |
| Los colores de la salida (pintar la rejilla celda a celda) | **falta** |
| Paneles al lado (imagenes, ficheros, carpetas) | **falta** |
| El cajetin de la IA dentro de la ventana | **falta**, con el dibujo |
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

## Lo que falta para que sea un terminal

Lo de arriba es la mitad que no necesita pantalla. La otra mitad espera a que
**LunUI abra una ventana normal** (`xdg-shell`): hoy solo sabe hacer paneles
anclados (`wlr-layer-shell`), y la ventana normal se la reparten el hilo de LunUI
y el de Helios. En cuanto este, aqui entran la rejilla pintada con las letras de
LunUI, el teclado, los bloques plegables y los paneles de al lado.
