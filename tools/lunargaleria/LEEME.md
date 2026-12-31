# lunargaleria

La galeria de LunUI: cada control de la libreria con un ejemplo vivo, sus
estados, sus propiedades, lo que hace con el teclado y el raton, y su codigo
al lado para copiarlo. Es la primera pieza del kit para hacer programas con
LunUI.

```
lunargaleria                       # Corona o tecno, segun el escritorio
lunargaleria --tema tecno --idioma en --control tabla
lunargaleria --ejemplos DIR        # otra carpeta de ejemplos
```

## Los controles son datos

El programa no tiene la lista de controles. Cada uno es una carpeta de
`ejemplos/` (en Eclipse, `/usr/share/eclipse/galeria`):

| fichero | que es |
|---|---|
| `ficha` | nombre, grupo, descripcion, propiedades y teclas, en español y en ingles (formato en `src/ficha.rs`) |
| `ejemplo.xaml` | el ejemplo: una pagina de LunUI, la misma que escribiria un programa |
| `ejemplo.claves` | sus datos, si son ajustes: bloques de claves.d |
| `ejemplo.datos` | sus datos, si no: campos y listas (formato en `src/muestra.rs`) |

Añadir un control a la galeria es añadir una carpeta. Un control que LunUI
aun no tiene lleva solo la `ficha`, con `grupo = por-hacer`, y sale en gris.

## El ejemplo es el fichero

Lo que se ve en medio es `ejemplo.xaml` leido por LunUI con sus datos
(`PaginaViva`), no un dibujo. Guardar el fichero lo repinta; si queda roto, se
queda el ultimo bueno y sale la linea del error.

Lo de serie no se edita: «Abrir» copia la carpeta del control a
`~/.local/share/eclipse/galeria/` y abre la copia, que es la que se enseña
desde entonces. Borrar la copia devuelve el ejemplo de serie.

A la derecha, el codigo: el XAML, sus datos y como se escriben esos datos en
Rust (`muestra::en_rust`, sacado del mismo fichero de datos, asi que no puede
contar otra cosa que el ejemplo).

## Pruebas

```
sudo apt-get install -y sway fonts-dejavu-core
LUNUI_EXIGE_COMPOSITOR=1 cargo test --manifest-path tools/lunargaleria/Cargo.toml -- --test-threads=1
```

`cada_ejemplo_de_serie_esta_entero` lee todos los ejemplos (ficha, XAML con el
lector de LunUI, y datos). `galeria_en_sway` la maneja con un raton de verdad
dentro de sway: elegir en la lista, pulsar una fila de la tabla y un boton del
ejemplo, copiar, buscar y guardar el fichero.

Dos trampas que costo encontrar, para quien escriba otra prueba asi:

* **Sway no coloca la ventana hasta que llega su primer fotograma** (o se le
  acaban 200 ms), y al colocarla el raton que ya estaba encima recibe un
  `Sale`. Hay que dejar que se asiente antes de apuntar.
* **Una suelta del boton que se come el apunte siguiente deja el raton
  capturado** por el control pulsado: a partir de ahi ningun otro control se
  entera de que el raton pasa por encima. Despues de cada clic, se reparte la
  cola antes de volver a apuntar.
