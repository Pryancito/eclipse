# AVISOS: el notificador de lunarbar

**Español** · [English](README-avisos.en.md)

> **Estado**: completo. El motor, la pila de tarjetas que lo consulta, el
> historial, `avisosctl` y el transporte (la urgencia de verdad, la
> categoría, el `desktop-entry`, el icono y el progreso) están en el árbol.

AVISOS es el notificador del escritorio de Eclipse: lo que sale cuando un
programa llama a `org.freedesktop.Notifications.Notify` (es decir
`notify-send`, libnotify, `GNotification`, Firefox, Qt…) o cuando hunter
levanta una alerta. Hasta ahora era una tarjeta fija: un tamaño, un color, un
tiempo en pantalla y tres botones, sin nada que el usuario pudiera tocar.
Desde esta tanda tiene **la gramática de [mako](https://github.com/emersion/mako)**:
un fichero de configuración con `clave=valor` y **secciones de criterios** que
dicen qué aviso se ve de qué manera, cuánto dura, con cuál se agrupa, qué hace
un clic y cuáles no se ven en absoluto.

La gramática es la de `mako(5)` opción por opción, así que **un
`~/.config/mako/config` escrito para mako vale aquí tal cual**.

## Dónde vive la configuración

Se lee el primero que exista:

1. `$XDG_CONFIG_HOME/lunar/avisos` (o `~/.config/lunar/avisos`)
2. `~/.config/lunar/avisos.conf`
3. `~/.config/mako/config`
4. `/etc/lunar/avisos`

Con `LUNAR_AVISOS_CONFIG=/ruta` se lee solo esa. Sin ninguna configuración el
escritorio funciona igual que antes: los valores de serie **son** la tarjeta
que la barra ya dibujaba.

Una línea mala no deja el escritorio sin avisos: se salta, se guarda con su
fichero y su número de línea, y el resto de la configuración se aplica.

## Un ejemplo

```ini
# Lo global vale para todos los avisos.
max-visible=5
default-timeout=8000
sort=-time
on-button-right=dismiss
group-by=app-name

# Y un criterio solo para los suyos.
[urgency=critical]
border-color=#ff5555
default-timeout=0

[app-name=firefox actionable]
on-button-left=invoke-action default

[summary~=^Copia de seguridad]
history=0

# «No molestar»: avisosctl mode -a no-molestar
[mode=no-molestar]
invisible=1
[mode=no-molestar urgency=critical]
invisible=0
```

Los criterios se prueban **en el orden en que están escritos** y **gana el
último** que toque una opción, opción por opción: un criterio que solo pone
`border-color` deja todo lo demás como estaba.

## Opciones

### De toda la configuración (solo fuera de un criterio)

| Opción | Qué hace | De serie |
|---|---|---|
| `max-history=N` | Avisos cerrados que se recuerdan; `0` apaga el historial | `100` |
| `sort=±time\|±priority` | Por hora o por urgencia, `-` de más a menos | `-time` |
| `include=ruta` | Lee otra configuración ahí mismo (absoluta o `~/…`) | — |

### De estilo

`font`, `background-color`, `text-color`, `border-color`,
`progress-color=[over\|source] #RRGGBBAA`, `width`, `height`, `outer-margin`,
`margin`, `padding`, `border-size`, `border-radius`, `icons`,
`max-icon-size`, `icon-path`, `icon-location`, `icon-border-radius`,
`markup`, `actions`, `history`, `format`, `text-alignment`,
`default-timeout`, `ignore-timeout`, `group-by`, `max-visible`, `output`,
`layer`, `anchor`, e `invisible` (solo dentro de un criterio).

Los colores son `#RRGGBB` o `#RRGGBBAA`. Las medidas de los cuatro bordes
(`margin`, `padding`, `border-radius`, `outer-margin`) admiten **una** medida
para los cuatro lados, **dos** (vertical, horizontal), **tres** (arriba,
lados, abajo) o **cuatro** (arriba, derecha, abajo, izquierda), separadas por
comas: `margin = 10,20,5`.

### De los clics

`on-button-left` (de serie `invoke-default-action`), `on-button-middle`
(`none`), `on-button-right` (`dismiss`), `on-touch` (`dismiss`) y `on-notify`
(`none`, se ejecuta al llegar el aviso: ahí va el sonido).

Las acciones son `none`, `dismiss [--no-history]`, `dismiss-all`,
`dismiss-group`, `invoke-action <acción>`, `invoke-default-action` y
`exec <orden>`.

## Criterios

```
[campo=valor campo2="valor con espacios" !actionable]
```

De la primera pasada (del aviso en sí): `app-name`, `app-icon`, `summary`,
`summary~` (expresión regular), `body`, `body~`, `urgency`
(`low`/`normal`/`critical`), `category`, `desktop-entry`, `actionable`,
`expiring` y `mode`.

De la segunda pasada (de dónde acabó el aviso): `grouped`, `group-index`,
`hidden`, `output` y `anchor`. Un criterio de la segunda pasada **no puede
mover el aviso**: si intenta cambiar `anchor`, `output` o `group-by` se
descarta esa línea con su aviso, porque la colocación ya estaba decidida.

Los campos de sí o no se pueden escribir `[actionable]`, `[actionable=1]`,
`[actionable=true]` y al revés `[!actionable]` o `[actionable=0]`. Un valor
con espacios va entre comillas o con la barra invertida: `[app-name="Google
Chrome"]`, `[app-name=Google\ Chrome]`.

Al frente de la lista van siempre tres criterios implícitos, como en mako: el
vacío (los valores de serie más lo global), `[grouped]` (que da el formato
`(%g) %s` y esconde a los miembros de un grupo) y `[group-index=0]` (que
vuelve a enseñar al primero de cada grupo).

## Formato

`format=` admite `%a` (programa), `%s` (título), `%b` (cuerpo), `%g` (cuántos
hay en el grupo), `%i` (el id), y en la tarjeta del resto `%h` (cuántos
quedan escondidos) y `%t` (cuántos hay en total). `%%` es un tanto por ciento
y `\n` un salto de línea. De serie es `%s\n%b`.

## En qué se aparta de mako

- **Los colores son de la paleta, no una constante.** Un color sin poner es el
  del aspecto del escritorio (`eclipse`, `kde`, `win11`, `tecno`), así que
  AVISOS sigue al escritorio en vez de salir azul. Un color puesto manda, como
  en mako.
- **`default-timeout` sin poner no es «para siempre».** En mako el valor de
  serie es 0, que significa sin tiempo; aquí, sin ponerlo, manda el de la
  urgencia (6 s una baja, 12 s una normal, y una crítica espera a que la
  cierren), que es lo que la barra hacía antes. `default-timeout=0` sigue
  siendo «hasta que la cierren».
- **No hay Pango.** `font` es una cara del dibujante de la propia barra, y
  `markup` **quita** las etiquetas en vez de pintarlas: lunarbar no enlaza
  ninguna Pango (ver `tools/lunarbar/src/vtext.rs`).
- **`max-visible` es 3 de serie**, que es lo que la pila de tarjetas ya
  enseñaba, no el 5 de mako.
- **Las expresiones regulares son las de `regex-lite`** y no ERE de POSIX: lo
  mismo para todo lo que hace un criterio (clases, anclas, alternativas,
  repeticiones), sin referencias hacia atrás ni *look-around*.

## Lo que trae el transporte

`eclipse-notifyd` (el dueño de `org.freedesktop.Notifications`) escribe un
fichero `clave=valor` en el spool `/run/hunter/notify` y la barra lo lee. Las
claves que llevan lo que los criterios y el dibujo necesitan:

| clave | de dónde sale | para qué |
|---|---|---|
| `urgency=low\|normal\|critical` | la pista `urgency` | el reloj de la tarjeta y el criterio `urgency=` |
| `category=` | la pista `category` | el criterio `category=` |
| `desktop-entry=` | la pista `desktop-entry` | el criterio, y encontrar el icono |
| `icon=` | el argumento `app_icon`, o la pista `image-path` (y `image_path`) | el icono que se pinta |
| `value=` | la pista `value`, 0..=100 | la barra de progreso |

`severity=` se sigue escribiendo (es la escala de hunter y es lo que pinta la
tarjeta), así que **una barra vieja que no sepa de `urgency=` sigue
coloreando bien**. Un productor que no mande urgencia —hunter y todo lo que
escriba por `hunterctl notify`— la saca de la severidad, como antes
(`info`→`low`, `warn`→`normal`, `crit`→`critical`).

### El icono

Con `icons=1` (de serie) la tarjeta busca un PNG probando tres nombres, del
más cercano al más lejano: el que mandó el programa (`icon=`), el de su
fichero `.desktop` (`desktop-entry=`) y el nombre del propio programa
(`app=`) —la misma escalera que sube un botón de la barra de tareas, y la
razón de que un programa que no manda icono tenga uno igual—. Si hay
`icon-path`, sus directorios se miran antes que el tema, buscando
`NOMBRE.png` tal cual y en minúsculas. Se escala a `max-icon-size` (48 de
serie) y se coloca donde diga `icon-location`.

**No se decodifican SVG ni `image-data`** (los píxeles crudos dentro del
mensaje): sólo PNG, que es lo que `tools/lunarbar/src/icons.rs` sabe leer sin
enlazar librsvg ni gdk-pixbuf. Por eso `GetCapabilities` anuncia
`icon-static` y no `body-images`. `icon-border-radius` se lee y no se usa:
redondear un PNG pide una máscara y no parecía pagar lo que cuesta.

### El progreso

`value=` se pinta como una banda desde el borde izquierdo hasta su
porcentaje. Sin `progress-color`, es el color de la severidad al 25 %, para
que el texto se siga leyendo encima; con color puesto, `over` lo mezcla con
el fondo (es lo que hace mako) y `source` lo pinta opaco.

## `avisosctl`

Lo que `makoctl(1)` es a mako:

```
avisosctl dismiss [-a|--all] [-g|--group] [-h|--no-history] [-n <id>]
avisosctl restore
avisosctl invoke [-n <id>] [acción]
avisosctl list [-j]
avisosctl history [-j]
avisosctl mode [-s <modo>...] [-a <modo>]... [-r <modo>]... [-t <modo>]...
avisosctl reload
```

Sin `-n`, la orden va a **la primera** notificación, que es la que está
pegada a la barra. Los números de `-n` son los de `avisosctl list`, y **no se
reutilizan**: una orden que nombre uno viejo no puede caer sobre la tarjeta
que ocupó su sitio.

El «no molestar» de toda la vida son dos líneas de configuración y una tecla:

```ini
[mode=no-molestar]
invisible=1
```
```
avisosctl mode -t no-molestar
```

Sale 0 cuando la orden se dejó o la pregunta se contestó, 1 cuando la orden
no se entiende y **2 cuando lunarbar no está escuchando**, para que un guion
pueda distinguirlo.

### Cómo habla con la barra

Por ficheros bajo `$XDG_RUNTIME_DIR/lunar`, no por un bus: una orden es un
fichero en `avisos.cmd/` que la barra lee en su tic siguiente, y `list`,
`history` y `mode` se leen directamente de la foto que la barra deja en
`avisos.state`. La razón es la de siempre en lunarbar: no hay bucle de
eventos más que Wayland y un tic por segundo, y un bus de sesión es una cosa
más que tendría que estar levantada para poder quitar un aviso.

## Dónde está el código

| Pieza | Fichero |
|---|---|
| Tipos, estilos y valores de serie | `tools/lunarbar/src/avisos/mod.rs` |
| El fichero de configuración | `tools/lunarbar/src/avisos/config.rs` |
| Los criterios y las dos pasadas | `tools/lunarbar/src/avisos/criteria.rs` |
| Los especificadores de formato | `tools/lunarbar/src/avisos/format.rs` |
| Agrupar, ordenar y recortar | `tools/lunarbar/src/avisos/place.rs` |
| La pila de tarjetas en pantalla | `tools/lunarbar/src/hunter_toast.rs` |
| Qué es una alerta, y el spool | `tools/lunarbar/src/hunter_notify.rs` |
| El historial (Super+N) | `tools/lunarbar/src/bin/lunarnotes.rs` |
| Las órdenes y el fichero de estado | `tools/lunarbar/src/avisos/ctl.rs` |
| El cliente de control | `tools/lunarbar/src/bin/avisosctl.rs` |
| El servidor del bus | `tools/eclipse-dbusd/src/notify.rs` |
