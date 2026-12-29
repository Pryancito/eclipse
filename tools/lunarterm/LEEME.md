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
| El binario sin ventana, para verlo funcionando | `src/main.rs`, puesto |
| La ventana, las letras y los colores (LunUI) | **falta**; espera a que LunUI abra ventanas `xdg-shell` |
| Teclado y raton | **falta**, con lo anterior |
| Paneles al lado (imagenes, ficheros, carpetas) | **falta** |
| La IA al lado (`gemma4` por LunarAI) | **falta** |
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
5. **El binario es musl estatico**, como todos los `lunar*`. `openpty` bajo musl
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

`--pantalla` añade la rejilla tal como quedo, y `--guion` escupe el arranque de
bash con las marcas, que es lo que acabara en `/etc/profile.d/`.

## Lo que falta para que sea un terminal

Lo de arriba es la mitad que no necesita pantalla. La otra mitad espera a que
**LunUI abra una ventana normal** (`xdg-shell`): hoy solo sabe hacer paneles
anclados (`wlr-layer-shell`), y la ventana normal se la reparten el hilo de LunUI
y el de Helios. En cuanto este, aqui entran la rejilla pintada con las letras de
LunUI, el teclado, los bloques plegables y los paneles de al lado.
