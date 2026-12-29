# Escritorio labwc de Eclipse OS

**Español** · [English](README-desktop.en.md)

Eclipse OS incluye de serie una sesión de escritorio Wayland basada en
**labwc** (wlroots; renderizador pixman por software o GLES2/zink con GPU, ver
[README-drm.md](README-drm.md)), con **cuatro apariencias** intercambiables
sobre exactamente las mismas piezas nativas: `tecno` (la que trae la imagen),
la violeta original de Eclipse, la de KDE Plasma y la de Windows 11. El fondo siempre es
**lunarbg**, el panel siempre es **lunarbar** y el lanzador siempre es
**lunarrun**; lo que cambia es la paleta y la disposición.

## Las apariencias

Se eligen con `eclipse-look` y se guardan en `/etc/eclipse/look` (manda
`look=` de la cmdline si está). `eclipse-init` la aplica en el arranque,
igual que hace con el idioma y la zona horaria.

```sh
eclipse-look            # imprime la actual
eclipse-look tecno      # panel de instrumentos «Orbital HUD» (por defecto en labwc)
eclipse-look eclipse    # la violeta original
eclipse-look kde        # KDE Breeze Dark
eclipse-look win11      # Windows 11
```

| | `tecno` (por defecto) | `eclipse` | `kde` | `win11` |
|---|---|---|---|---|
| Tema de ventanas | `Tecno-Dark` (#0a1423, acento cian #38e1ff, oro #f2c14e al pulsar) | `Eclipse-Dark` (violeta) | `Breeze-Dark` (#31363b, acento #3daee9) | `Win11-Dark` (#202020, acento #0078d4) |
| Panel | dos barras de 34 px, placas cuadradas con filete; arriba los escritorios 01–04 y la ventana con foco centrada y `CPU`/`MEM` por segmentos, `NET` y `TEMP` en oro; escuadras doradas en los menús | dos barras de 34 px (info arriba, tareas abajo) | una barra inferior de 44 px, estilo Plasma | una barra inferior de 48 px, **botones centrados**, translúcida |
| Reloj | abajo, grande y en negrita (10x20); fecha arriba | una línea abajo, fecha arriba | dos líneas, hora sobre fecha | dos líneas, hora sobre fecha |
| Terminal | paleta tecno (oro como amarillo) | paleta violeta | paleta Breeze (Konsole) | paleta Campbell (Windows Terminal) |
| Fondo | eclipse dorado sobre negro con halo verdoso, anillos finos y la leyenda `ECLIPSE · SYSTEM · KERNEL · ZCORE` | cosmos animado con estrellas, rejilla y anillo de texto | cosmos animado | cosmos animado |
| Archivos | lunarfile recto, columnas en mayúsculas y carpetas en oro | paleta violeta | paleta Breeze | paleta Windows 11 |
| Lanzador | en el tercio superior, recto y con escuadras doradas | en el tercio superior | en el tercio superior | menú Inicio sobre la barra |

`tecno` es el aspecto «Orbital HUD» de la maqueta que eligió Moebius (ver
[img/tecno-orbital-hud.png](img/tecno-orbital-hud.png)): negro espacial,
cian de instrumentación `#38e1ff`, filete `#1d3550` y el oro `#f2c14e` de la
media luna de lunarbg para marcar lo que tiene el foco.

El aspecto `abyss` y la sesión Abyss ya no existen: se borró el submódulo
`desktop/` y labwc es el único escritorio Wayland. Un `look=abyss` que quede
en `/etc/eclipse/look` cae a `tecno`.

Un cambio de apariencia reescribe el `<name>` del tema en `rc.xml` (y la
fuente de los títulos: `DejaVu Sans Mono` en `tecno`, `DejaVu Sans` en el
resto), copia la paleta de foot correspondiente y reinicia el panel y el
fondo (init los relanza al instante; los dos leen `/etc/eclipse/look` al
arrancar); `labwc --reconfigure` recarga el tema sin cerrar la sesión.

**Sombras**: los tres `themerc` piden sombra bajo las ventanas
(`window.active.shadow.size`/`.color`), que labwc dibuja de verdad desde
0.8. Una versión anterior ignora las claves que no conoce, así que no
rompe nada donde no haya soporte. Esto sí es una sombra del compositor; lo
que no hay es desenfoque.

**Translucidez**: en `win11` la barra se dibuja sobre un búfer ARGB al 85 % y
el menú del lanzador al 92 %, así que el fondo se transparenta. Es
translucidez **plana**: el acrílico y el Mica de Windows desenfocan lo que
hay detrás de la superficie y labwc no sabe desenfocar, así que no hay
efecto esmerilado. No se distribuye ninguna fuente, icono ni fondo de
Microsoft: todo está dibujado con colores propios.

## Lo que NO se puede traer de KDE

Plasma no puede correr aquí, y conviene saber por qué antes de intentarlo:
`plasmashell`, `kded`, `krunner` y el agente de polkit-kde son servicios de
**D-Bus** de arriba abajo. Eso ya no es el impedimento — ahora hay un bus de
sesión de verdad escuchando en `DBUS_SESSION_BUS_ADDRESS`, ver
[README-dbus.md](README-dbus.md) — pero sigue sin haber Qt ni KF6 en la
imagen, ni polkit, ni logind (se usa seatd). Lo que sí se recrea es la
experiencia: tema, atajos, panel y lanzador, con las piezas nativas de
Eclipse.

Las variables de Qt (`QT_QPA_PLATFORM=wayland;xcb`,
`QT_AUTO_SCREEN_SCALE_FACTOR`, y `QT_QUICK_BACKEND=software` en la sesión
pixman) sí están puestas, para el día que se instale una app Qt.
Deliberadamente **no** se fijan `QT_QPA_PLATFORMTHEME=kde` ni
`XDG_CURRENT_DESKTOP=KDE`, que es lo que recomienda cualquier receta de «KDE
sobre labwc»: el primero necesita el plugin de plasma-integration y el
segundo hace que los portales y GTK busquen una sesión KDE que no existe.
`XDG_CURRENT_DESKTOP` dice lo que esta sesión es de verdad, `labwc:wlroots`.

Toda la configuración la genera `xtask` al construir el rootfs
(`xtask/src/linux/desktop.rs`), así que está presente desde el primer
arranque sin pasos manuales.

## Componentes

| Pieza | Archivo generado | Qué hace |
|---|---|---|
| **lunarbg** | `/bin/lunarbg` | Cliente de fondo **animado** de Eclipse OS (`tools/lunarbg`, Rust estático). Recrea el fondo del compositor smithay original de eclipse-old: media luna dorada central, anillo de texto «ECLIPSE-SYSTEM-KERNEL…» orbitando, tres arcos tech girando a velocidades distintas, anillos pulsantes y ticks técnicos, sobre base cósmica con estrellas y rejilla de 48 px. Dibuja proceduralmente a resolución nativa vía wlr-layer-shell + wl_shm (sin imágenes ni gdk-pixbuf), con render por *scanline spans* (~2 ms/frame a 1080p) y solo redibuja/daña la región del logo por frame. La animación apunta a 24 fps (`--fps`/`LUNARBG_FPS=1..60`) pero **cada commit se regula con el frame callback del compositor**: nunca renderiza por delante de lo que éste composita (en stacks lentos degrada sola, y con el fondo tapado cae a 1 Hz). Soporta HiDPI (`wl_output.scale` + `set_buffer_scale`), multi-monitor con aspecto físico por salida, `--output NAME` para pintar salidas concretas, pausa/reanuda con `SIGUSR1` y salida limpia con `SIGTERM`. `--static`/`LUNARBG_STATIC=1` desactiva la animación; debug: `--dump /tmp/out.raw:1920x1080` (+`--dump-ms N`) y `--bench` para cronometrar el renderizador. `lunarbg --help` lista todo. |
| Wallpaper estático | `/usr/share/backgrounds/eclipse/eclipse-night.png` | La misma escena, renderizada en build a PNG (encoder propio, sin dependencias). Hoy ningún componente de la sesión la usa (swaybg no forma parte de ella); queda como imagen de respaldo para quien quiera un fondo estático. |
| Temas de ventanas | `/usr/share/themes/{Tecno-Dark,Win11-Dark,Breeze-Dark,Eclipse-Dark}/openbox-3/themerc` | Los cuatro temas openbox-3 que labwc aplica a bordes de ventana, menús y OSD. `eclipse-look` elige cuál nombra `rc.xml`. |
| Config labwc | `/root/.config/labwc/rc.xml` | Tema de la apariencia activa (`Tecno-Dark` de fábrica), esquinas redondeadas, 4 escritorios y los atajos de KDE/Windows. |
| Menú de escritorio | `/root/.config/labwc/menu.xml` | Clic derecho en el fondo: terminal, editor, monitor, recargar y salir. |
| Entorno de sesión | `/root/.config/labwc/environment` | Cursor Adwaita y `GTK_THEME=Adwaita:dark`. |
| **lunarrun** | `/bin/lunarrun` | Lanzador tipo KRunner (`tools/lunarbar`, comparte biblioteca con el panel). Overlay centrado sobre wlr-layer-shell: se escribe para filtrar las aplicaciones instaladas (sin distinguir acentos), ↑/↓ o Tab para elegir, Intro para lanzar, Esc o clic fuera para cerrar. Una palabra que resuelva en `$PATH` sale como «ejecutar orden», así que `Alt+Espacio top` funciona como en KRunner. `lunarrun --toggle-desktop` es el Super+D de KDE: minimiza todas las ventanas por wlr-foreign-toplevel-management, o las restaura si ya lo estaban. `--dump RUTA:AnchoxAlto` lo dibuja a un fichero ARGB8888 sin compositor. Lo lanzan `eclipse-run` y `eclipse-showdesktop`. |
| **lunarbar** | `/bin/lunarbar` | Panel propio de Eclipse OS (`tools/lunarbar`, Rust estático, wlr-layer-shell + wl_shm, sin GTK ni GL): una barra inferior por salida en `win11`/`kde` (dos en `eclipse`) con lanzador, barra de tareas, reloj, volumen, teclado, el escudo de hunter y apagado, más popups (menú de aplicaciones, menú de hunter: modos, alertas, escaneo y blindaje; ver `docs/hunter-security.md`) y tooltips. Traducido (`i18n.rs`). |
| Autoarranque | *(ausente a propósito)* | labwc lanza `sh ~/.config/labwc/autostart` con doble `fork`, y esa `ash` cae con SIGSEGV en este kernel (musl mallocng). En su lugar `eclipse-init` arranca el fondo y el panel como **servicios** (`/etc/eclipse/services/{lunarbg,lunarbar}.service`, con `after = labwc` y `wait_socket` sobre `wayland-0`) a través de los wrappers `/usr/local/bin/eclipse-lunarbg` y `eclipse-lunarbar`, que a su vez esperan al socket `wayland-*`. `~/.config/labwc/autostart.README` lo explica en el sistema instalado. |
| GTK 3/4 | `/root/.config/gtk-{3.0,4.0}/settings.ini` | Modo oscuro por defecto para aplicaciones GTK. |
| Terminal | `/root/.config/foot/foot.ini` (+ `foot.win11.ini`, `foot.kde.ini`, `foot.eclipse.ini`) | Paleta a juego con la apariencia activa; `eclipse-look` copia la que toque sobre `foot.ini`. |
| Lanzador (shell) | `/usr/local/bin/labwc` | Wrapper endurecido de labwc. Lo usan tanto los shells interactivos (`login` limpia env) como `eclipse-init`, para que ambos pasen por la misma selección de renderer y variables de entorno. |

## Paquetes de runtime

El núcleo no incluye los binarios Wayland; salen de los paquetes de Ubuntu
26.10 que el build instala en la variante de escritorio. Todos son opcionales — la sesión degrada con elegancia si falta
alguno:

```sh
apt-get install labwc seatd foot wayland-protocols fonts-dejavu adwaita-icon-theme
apt-get install libsdl2-2.0-0 libsdl3-0 libsdl1.2debian libsdl2-image-2.0-0 libsdl2-ttf-2.0-0 libsdl2-mixer-2.0-0 libsdl2-net-2.0-0 libpng16-16t64 libfluidsynth3 libdecor-0-0   # runtime SDL
```

Desde `cargo xtask image` estos paquetes ya se instalan solos (ver
`DESKTOP_UBUNTU` en `xtask/src/linux/apt_rootfs.rs`; con `ECLIPSE_PKG=apk`,
`DEFAULT_PACKAGES` en `xtask/src/linux/xorg.rs`): `labwc` arrastra su cierre
de runtime (wlroots, wayland-libs, libinput, pixman, libxkbcommon), `seatd`
aporta `libseat.so` y el demonio `seatd`, y `foot` es el terminal.

- `labwc` — el compositor.
- `seatd` — gestor de asientos; corre como **demonio** (servicio de init,
  socket `/run/seatd.sock`, sobre el que `labwc.service` espera). El wrapper
  fija `LIBSEAT_BACKEND=seatd` (con `:=`, así que se puede pisar).
- `lunarbg` y `lunarbar` — fondo y panel, incluidos en el rootfs (no son
  paquetes externos); no hace falta `swaybg` ni `waybar`.
- `foot` — terminal Wayland.
- `fonts-dejavu` — tipografía usada por tema, panel y menús.
- `adwaita-icon-theme` — tema de cursor e iconos (sin él no se ve el puntero
  con cursor software).

## Xwayland (aplicaciones X11)

labwc puede correr aplicaciones **X11 heredadas** dentro de la sesión Wayland
mediante **Xwayland**, un servidor X rootless. Eclipse lo arranca *con el
compositor*, no bajo demanda: el `rc.xml` que genera el build fija
`<core><xwaylandPersistence>yes</xwaylandPersistence></core>` (labwc >= 0.7.3).
El arranque perezoso quedó descartado porque su fallo no era ruidoso — labwc
escucha en el socket y **aparca** al cliente esperando un servidor que nunca
terminaba de arrancar, así que una app X11 se colgaba para siempre en vez de
fallar. Está habilitado de serie:

- El binario `Xwayland` se instala con el resto del stack (paquete `xwayland`
  en `DESKTOP_UBUNTU`, `xtask/src/linux/apt_rootfs.rs`) y viaja tanto al sistema
  instalado como al initramfs live/QEMU (`usr/bin` está en `LIVE_TREES`). El
  build lo verifica y avisa **en voz alta** si faltara.
- El labwc empaquetado trae el soporte compilado; con `xwaylandPersistence` el
  servidor ya está en pie cuando arranca la sesión, y labwc exporta el número
  de display real a sus hijos (por eso una terminal de la sesión hereda
  `DISPLAY` sin que nadie lo fije a mano).
- `DISPLAY=:0` se fija en el entorno de sesión (`CHILD_ENV` en
  `tools/eclipse-init/src/main.rs`, y espejado en el `environment` de labwc),
  de modo que una app X11 lanzada a mano desde un terminal `foot` encuentra el
  servidor. Con un solo compositor y sin otro servidor X, ese display siempre
  es `:0`.

Los clientes Wayland nativos (foot, lunarbg, lunarbar) ignoran `DISPLAY`, y los
toolkits GTK/Qt siguen prefiriendo Wayland porque `WAYLAND_DISPLAY` está
presente — así que fijar `DISPLAY` no cambia su comportamiento; solo da a las
apps X11-only un servidor al que conectarse.

Comprobar que funciona desde una terminal de la sesión:

```sh
echo $DISPLAY          # -> :0
glxgears               # engranajes GL (vía Xwayland + el GL por hardware nouveau)
xterm                  # una terminal X11 clásica dentro del escritorio Wayland
```

Si una app X11 falla con «can't open display» aun con `DISPLAY=:0`, revisa en
la salida del build la línea `Xorg stack: Xwayland present …`: si dice que
falta, el build no pudo descargar el paquete `xwayland` (lo más común, sin red
al construir la imagen) y hay que reconstruir con red o `apt-get install xwayland` una vez.

## SDL (SDL 1.2 / SDL2 / SDL3)

La sesión trae el runtime de **SDL** (`libsdl2-2.0-0`, `libsdl3-0`,
`libsdl1.2debian`, `libsdl2-image`, `-ttf`, `-mixer`, `-net`, `libpng16`,
`libfluidsynth3`, `libdecor-0-0`; ver `DESKTOP_UBUNTU` en
`xtask/src/linux/apt_rootfs.rs`) y una **política de entorno** que elige el backend
de vídeo y el *render driver* de SDL a juego con el renderer del compositor.
Sin ella, SDL2 tomaba X11 siempre (elige X11 en cuanto `DISPLAY` está fijado, y
aquí lo está: `:0`), es decir, todo pasaba por Xwayland, y el renderer lo
decidía Mesa a ciegas.

La política se asierta en los mismos cuatro sitios que la del renderer de
wlroots, para que una app SDL lanzada desde una shell y otra lanzada por init
rendericen por la misma pila: el wrapper `/usr/local/bin/labwc`,
`/etc/profile`, `~/.config/labwc/environment` (solo la mitad estática) y
`eclipse-init` (`push_sdl_render_env`). Un test de `xtask`
(`sdl_policy_is_consistent_across_wrapper_profile_and_environment`) comprueba
que las copias generadas no se desalinean.

| Sesión | `WLR_RENDERER` | `SDL_RENDER_DRIVER` | `SDL_FRAMEBUFFER_ACCELERATION` | Qué hace SDL |
|---|---|---|---|---|
| pixman (por defecto) | `pixman` | `software` | `0` | Rasteriza en CPU. **SDL3** presenta por `wl_shm`, sin tocar GL (la misma ruta que foot/lunarbg). **SDL2** no tiene framebuffer shm en Wayland y presenta por EGL, que `LIBGL_ALWAYS_SOFTWARE=1` deja en llvmpipe. |
| gles2 (`nvidia.wlr_gles2`, o `renderer=gl-sw`/`GL=1` en QEMU) | `gles2` | `opengles2` | `opengles2` | Renderer GLES2 sobre la misma pila GL que el compositor: zink+NVK en hardware, llvmpipe en software. |
| vulkan (`nvidia.wlr_vulkan`) | `vulkan` | `opengles2` | `opengles2` | Igual que gles2: SDL2 no tiene renderer Vulkan, y GLES2 acaba en zink+NVK. El compositor (no sus clientes) va por el renderizador Vulkan nativo de wlroots sobre NVK; ver «El renderizador Vulkan nativo» mas abajo. |

Independientes del renderer, en todas las sesiones:

- `SDL_VIDEODRIVER=wayland,x11` (SDL2) y `SDL_VIDEO_DRIVER=wayland,x11`
  (SDL3): Wayland nativo primero, X11 como respaldo. La lista sirve también a
  la sesión `desktop=xorg` (sin `WAYLAND_DISPLAY`, SDL cae a X11 solo). La
  sintaxis con comas exige SDL >= 2.24 (Ubuntu 26.10 trae 2.30+).
- `SDL_AUDIODRIVER=pulseaudio,alsa` / `SDL_AUDIO_DRIVER=pulseaudio,alsa`: SDL
  habla con PulseAudio directamente y cae a ALSA (que `/etc/asound.conf`
  también enruta por PulseAudio) si no responde ningún demonio
  ([README-audio.md](README-audio.es.md)). Por el plugin pulse de ALSA un
  juego (ET: Legacy) recreaba su stream en cada underrun, ~100 veces por
  segundo, y llenaba `/tmp/pulseaudio.log` con 33 MB por minuto. `PULSE_SERVER`
  apunta a `unix:/run/pulse/native` para los que hablan libpulse.
- Decoraciones: labwc ofrece decoración de servidor por `xdg-decoration`, que
  SDL prefiere; `libdecor` queda como respaldo del lado cliente.

Todas las variables se fijan con `:=` en el wrapper, así que un override del
que lanza gana (p. ej. `SDL_RENDER_DRIVER=opengles2 mi-juego` para forzar la
ruta GL de un cliente concreto en la sesión pixman).

**Comprobar que funciona** desde un terminal de la sesión (o desde el menú de
escritorio, entradas «Prueba SDL2 (renderer)» y «Prueba SDL3 (wl_shm)»):

```sh
eclipse-sdl-probe                    # SDL2 + SDL_Renderer: espera 'video driver in use: wayland'
eclipse-sdl-probe --sdl3 --surface   #   y "renderer 'software'" en pixman / 'opengles2' en gles2
```

`eclipse-sdl-probe` (`tools/eclipse-sdl-probe`) abre la libSDL instalada con
`dlopen`, imprime versión, backends compilados, backend y renderer en uso, y
mide los fps de una animación sencilla; sale con `SDLPROBE: FAIL ...` y código
1 si algo falla. Un `video driver in use: x11` con `WAYLAND_DISPLAY` presente
significa que algo pisó `SDL_VIDEODRIVER`.

## El renderizador Vulkan nativo (`nvidia.wlr_vulkan`)

La sesion por defecto es **GLES2 sobre zink+NVK**: el compositor pide GL a Mesa,
Mesa lo traduce a Vulkan con zink y NVK lo ejecuta en la tarjeta. Con
`nvidia.wlr_vulkan` el compositor se salta zink y usa el **renderizador Vulkan
nativo de wlroots**, que habla Vulkan directamente con NVK. Los clientes GL
siguen en zink+NVK en los dos casos.

### Lo que wlroots exige de verdad

`vulkan_find_phdev` y `vulkan_device_create` (`render/vulkan/`) piden cuatro
cosas, y ninguna es un semaforo:

1. Una instancia Vulkan 1.1 y un dispositivo fisico con `apiVersion` >= 1.1.
2. Un dispositivo fisico con **`VK_EXT_physical_device_drm`** cuyo par
   `primaryMajor:primaryMinor` **o** `renderMajor:renderMinor` sea **igual al
   `st_rdev` del fd DRM que wlroots abrio** — o sea el de `/dev/dri/card0`,
   porque es lo que dice `WLR_DRM_DEVICES`. Es el unico requisito que no tiene
   el camino GLES2, y el que produce la unica linea de error que wlroots
   imprime cuando algo de la enumeracion falla: `Could not match drm and vulkan
   device`.
3. Cinco extensiones de dispositivo: `VK_KHR_external_memory_fd`,
   `VK_KHR_image_format_list`, `VK_EXT_external_memory_dma_buf`,
   `VK_EXT_queue_family_foreign` y `VK_EXT_image_drm_format_modifier`.
4. Una cola con `VK_QUEUE_GRAPHICS_BIT`.

**El bloqueo que archivo esta escotilla ya no existe.** Se archivo porque
`vkCreateSemaphore` devolvia `ERROR_INVALID_EXTERNAL_HANDLE`: wlroots pedia un
semaforo **externo y exportable** (`VK_KHR_external_semaphore_fd`, para la
interoperabilidad con sincronizacion implicita) que NVK no exportaba sobre
nuestra uAPI de syncobj. El renderizador Vulkan de wlroots **ya no crea ni un
semaforo**: espera en un `VkFence` corriente con `vkWaitForFences`. Asi que ese
motivo caduco, y de paso la uAPI de syncobj de este arbol crecio desde entonces
(`DRM_CAP_SYNCOBJ` / `DRM_CAP_SYNCOBJ_TIMELINE`, `SYNCOBJ_HANDLE_TO_FD` /
`FD_TO_HANDLE` con `EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE`, `SYNCOBJ_EVENTFD`).
Las otras dos consecuencias que se vieron entonces tambien estan tapadas:
`MAX_CHANNELS` paso de 16 a 64 y `MAX_CTX` de 8 a 32, que es lo que convertia
una rafaga de enumeracion en `CHANNEL_ALLOC -> EBUSY`.

### La escalera, y por que probar la escotilla ahora sale gratis

wlroots **no cae de un renderizador a otro por su cuenta**: si el que le pides
no arranca, sale con `unable to create renderer`. Toda la escalera la pone el
envoltorio `/usr/local/bin/labwc`, dos intentos por peldaño:

```
vulkan  ->  gles2 (zink+NVK)  ->  pixman (CPU)
```

El peldaño de en medio es lo que hace que la escotilla sea barata: antes,
pedir `nvidia.wlr_vulkan` y que wlroots lo rechazara costaba la **sesion de GPU
entera** y dejaba el escritorio pintado por la CPU. `/run/labwc-renderer-fallback`
— que es como `eclipse-firefox` se entera de que esta sesion no tiene camino de
GPU — se escribe **solo** si se llega a pixman.

### El pre-vuelo: `/tmp/labwc-vulkan-preflight.log`

Solo en esta sesion, y **antes** del primer intento, el envoltorio apunta las
entradas del requisito 2 y 3, porque wlroots las resume todas en una sola linea:

- el ICD al que esta fijado el cargador (`VK_DRIVER_FILES`);
- el `major:minor` de `/dev/dri/card0` y de `/dev/dri/renderD128`;
- lo que `vulkaninfo` dice de `primaryMajor/Minor`, `renderMajor/Minor`, el
  nombre del dispositivo y las cinco extensiones.

Se lee comparando a ojo: si el par que NVK publica para la tarjeta **no** es el
`major:minor` de `card0`, el fallo es el emparejamiento (requisito 2) y no el
driver. Si falta una extension, es la 3.

Por que el cargador se fija al ICD de NVK en esta sesion y **no** en la
GLES2 por defecto: `mesa-vulkan-drivers` instala tambien **lavapipe**, el
driver Vulkan de CPU, como suelo del glamor de Xwayland. lavapipe no tiene
dispositivo DRM, asi que **no puede** ser nunca el emparejamiento del requisito
2 — la sesion Vulkan no se puede ir a la CPU a escondidas. Lo que cuesta un
cargador sin fijar es el diagnostico, porque lavapipe aparece en la lista con
pinta de dispositivo. Es la misma medida que `eclipse-firefox` ya toma, por la
misma razon. La sesion GLES2 es la que funciona hoy en el hardware de Moebius y
su entorno se deja **byte por byte** como estaba.

## Juegos (freedoom, supertux2)

**Freedoom viene instalado.** Los dos IWAD (`freedoom1.wad`, `freedoom2.wad`) y
el motor `chocolate-doom` están en el conjunto de paquetes por defecto
(`freedoom` y `chocolate-doom` en `xtask/src/linux/apt_rootfs.rs`), porque un Eclipse recién instalado no tiene mirror
a mano justo cuando a uno le apetece ver si el escritorio mueve un juego.

Se lanza desde el menú del escritorio («Freedoom (Fase 1)» / «(Fase 2)»), desde
el menú de aplicaciones del panel, o a mano:

```sh
eclipse-freedoom          # Fase 2 (por defecto)
eclipse-freedoom 1        # Fase 1
eclipse-freedoom /ruta/doom2.wad   # cualquier otro IWAD
```

`eclipse-freedoom` (`xtask/src/linux/desktop.rs`) resuelve tres cosas:

- **Pasa siempre `-iwad`.** Con varios IWAD y sin esa opción, gzdoom abre un
  diálogo GTK para preguntar a cuál jugar; es lo primero que vería el usuario.
- **Elige renderizador.** gzdoom necesita OpenGL 3.3+ o Vulkan. En la sesión
  pixman no hay driver GL, así que el wrapper fuerza `LIBGL_ALWAYS_SOFTWARE=1`
  (llvmpipe: sirve, pero es lento); en las sesiones `nvidia.wlr_gles2` /
  `nvidia.wlr_vulkan` (`WLR_RENDERER` = `gles2`/`vulkan`) no toca el entorno,
  para que use zink+NVK.
- **Deja rastro.** Todo va a `/tmp/freedoom.log`, porque un juego lanzado desde
  el panel escribe en un terminal que no mira nadie.

El wrapper prefiere un motor por software (`chocolate-doom`, que viene
instalado, `crispy-doom` o `prboom-plus`) a gzdoom: en este stack, cuyo mejor GL es
llvmpipe, es el que va a velocidad completa.

```sh
apt-get install supertux          # binario: supertux2
```

Los dos juegos fallaban en hardware real por causas distintas, y ambas están
resueltas:

- **supertux2** abortaba con `Assertion 'r == 0 || r == 95' failed at
  ../src/pulsecore/mutex-posix.c:57, function pa_mutex_new()`. SuperTux (y
  gzdoom) usan OpenAL; openal-soft prueba primero pipewire y pulse, y cargar
  libpulse ejecuta `pa_mutex_new()`, que llama a
  `pthread_mutexattr_setprotocol(PTHREAD_PRIO_INHERIT)`. musl sondea el kernel
  con `FUTEX_LOCK_PI` y devuelve **tal cual** el errno del kernel (no hay
  traducción: `if (r) return r;` en `pthread_mutexattr_setprotocol.c`), y
  PulseAudio solo acepta 0 o `ENOTSUP`. El kernel implementa ahora
  `FUTEX_LOCK_PI`/`FUTEX_LOCK_PI2`/`FUTEX_TRYLOCK_PI`/`FUTEX_UNLOCK_PI`
  (`linux-syscall/src/misc.rs`, protocolo de palabra de bloqueo de Linux:
  TID del dueño, `FUTEX_WAITERS`, `FUTEX_OWNER_DIED`), así que la sonda
  devuelve 0 y los mutex PI funcionan de verdad. La sesión exporta
  `ALSOFT_DRIVERS=pulse,alsa` y `PULSE_SERVER=unix:/run/pulse/native`:
  openal-soft usa libpulse contra el demonio de sistema, y si Pulse no
  está cae a ALSA (que `/etc/asound.conf` también enruta por Pulse).
  Ver [README-audio.md](README-audio.es.md).
- **gzdoom** se quedaba colgado justo tras imprimir `GZDoom 4.14.2 - - SDL
  version / Compiled on ...`, sordo incluso a `^C`. **No era el bus de sesión**:
  con `DBUS_SESSION_BUS_ADDRESS=unix:path=/sin-bus` se colgaba igual. Eran dos
  fallos del kernel en el camino de `__synccall` de musl, que es lo que corre
  `seteuid()`: el hilo que llama bloquea todas las señales, manda
  `SIGSYNCCALL` a cada uno de los demás hilos y espera a que todos fichen.
  (1) El volcado de mapeos daba los permisos de la **primera** página del
  mapeo a todo él, y musl pone la página de guarda de cada pila de hilo
  **abajo**, así que toda pila de hilo parecía no escribible y el kernel no
  podía dejar ahí el marco de la señal (`nowhere to put the SIGRT34 frame`).
  (2) Un `FUTEX_WAIT` sin plazo no era interrumpible por nada, así que un hilo
  dentro de `pthread_cond_wait` no fichaba nunca. Los dos están arreglados
  ([PR #1601](https://github.com/Pryancito/eclipse/pull/1601)) y gzdoom
  arranca. El bozal de D-Bus del wrapper se queda por higiene, pero no
  arreglaba nada; ver [README-dbus.md](README-dbus.md).

## Atajos de teclado

| Atajo | Acción |
|---|---|
| `Alt+Espacio` / `Alt+F2` / `Ctrl+Alt+Supr` | Lanzador de búsqueda (`lunarrun`) |
| `Super+Enter` / `Alt+Enter` / `Ctrl+Alt+T` | Abrir terminal (`foot`) |
| `Super+E` | Gestor de archivos (`eclipse-files`) |
| `Super+D` | Mostrar escritorio (minimiza o restaura todo) |
| `Ctrl+F1..F4` | Ir al escritorio N (las teclas de KDE) |
| `Alt+Shift+Tab` | Ventana anterior |
| `Super+↓` | Minimizar |
| `Super+Espacio` | Menú de escritorio |
| `Super+K` | Ciclar layout de teclado (`es` / `us`) |
| `Super+I` | Panel de control (`lunarpanel`) |
| `Super+H` | Helios: escribes una palabra y un modelo de esta misma máquina compone la ventana que la muestra (`helios`) |
| `Alt+Tab` | Cambiar de ventana |
| `Alt+F4` | Cerrar ventana |
| `Super+↑` | Maximizar / restaurar |
| `Super+←` / `Super+→` | Anclar a media pantalla |
| `Ctrl+Super+←` / `→` / `↑` / `↓` | Rejilla calculada: maestro (7 de 12 columnas, 12·φ), pila, mitad de arriba y de abajo de la pila (`xtask/src/linux/desktop/rejilla.rs`) |
| `Super+1..4` | Ir al escritorio N |
| `Super+Shift+1..4` | Mover ventana al escritorio N |

### Helios y la gráfica

`helios` es el **único binario de `tools/` que no es musl estático**, y no es
un capricho de empaquetado: wgpu llega a Vulkan con
`dlopen("libvulkan.so.1")`, y un musl estático no tiene `dlopen`. Por eso el
cliente se construye para el triple **gnu**, dinámico, contra la glibc que la
imagen ya lleva, y `heliosd`, que no pinta nada, sigue siendo musl estático.

- `helios --gpu` dice qué adaptadores ve wgpu en esta máquina y con cuál
  pintaría. Si no hay ninguna tarjeta —por ejemplo porque falta
  `nvidia.nouveau_uapi` en la cmdline y Vulkan cae en lavapipe—, Helios pinta
  por CPU con tiny-skia, que es lo que hacía antes.
- `HELIOS_TARJETA` elige tarjeta: el **número** que `helios --gpu` imprime al
  lado, o un trozo del nombre. Con dos tarjetas iguales el número es lo único
  que distingue. Si la que se pide no está, Helios **no coge otra**: pinta por
  CPU y lo dice.
- `HELIOS_GPU=0` vuelve al pintor de CPU sin recompilar nada.
- A mano, desde `tools/helios`:
  `cargo build --release --bin helios --features gpu` (el cliente, **sin**
  `--target`) y `cargo build --release --target x86_64-unknown-linux-musl
  --bin heliosd` (el servidor).

Helios vive en `tools/helios`, crate propia, y usa `lunarbar` como biblioteca
para el pintor, las fuentes y el cliente Wayland.

**Una escena se puede usar, no solo mirar.** Un `campo` es la **pantalla**:
una caja que enseña lo que guarda el campo que lleva por `nombre`, tan grande
como quepa y pegado a su borde derecho, y su `texto` es con lo que empieza (un `texto` con `nombre` vale también, que es como se hacía antes). Un `boton` es una tecla, **con su rótulo dentro**, y lleva una `accion`
—`escribe`, `borra`, `retrocede` o `calcula`— sobre el campo que nombra en
`destino`; cualquier otra forma puede llevarla también. El nombre de un campo
es además un hueco: `{pantalla}` en cualquier texto es lo que ese campo
guarda ahora. Así la
calculadora que compone el modelo **calcula**: cada tecla es un `escribe` con
su carácter en `valor`, el «=» es un `calcula`, y la cuenta la resuelve
`lunarbar::calc`, el mismo evaluador que contesta lunarrun mientras escribes.
Se pulsa con el ratón y también con el teclado, que **acciona las teclas que
la escena dibujó** y ninguna más: el teclado numérico escribe lo que lleva
impreso, Intro es el «=» y Retroceso borra una. La lista de acciones es
cerrada, como la de formas: el modelo no escribe código, y nada de lo que
escribe puede tocar ficheros, procesos ni red.

**Qué modelo compone.** Por defecto **`gemma4`**, que es lo que pidió Moebius
el 27-dic; antes era `qwen3-coder`, y se vuelve a él —o a cualquier otro— con
`HELIOS_MODELO`, sin recompilar nada. Si el modelo no está bajado, el cajetín
lo dice y da la orden: `ollama pull <modelo>`.

**La ventana de contexto se le dice a ollama.** Sin decírsela, ollama usa su
defecto de 4096 fichas, y ahí no cabe una escena: la instrucción sola ocupa
unas 1700, y a un modelo que razona antes de contestar se le acaba la ventana
a mitad, con lo que llega una respuesta **vacía**. Se vio con `gemma4` el
27-dic: 1662 fichas de instrucción más 2434 generadas eran 4096 clavadas. Así
que Helios pide `num_ctx` (8192 por defecto, `HELIOS_CTX` lo cambia) y el tope
de generación va **dentro** de esa ventana, descontando lo que ocupa la
instrucción; pedir más fichas de las que caben es pedir que se corte. Además,
a un modelo que sabe razonar se le dice que **no** lo haga (`think: false`),
porque ese razonamiento no es la escena y se come el sitio; se le pregunta
antes a `/api/show` si sabe, porque mandárselo a uno que no razona es un error
400 y ninguna escena. Y si aun así la respuesta llega vacía, el mensaje
distingue «se quedó sin sitio, N fichas de instrucción y M de respuesta» de
«el modelo no contestó nada»: la cura de la primera es subir `HELIOS_CTX` y la
de la segunda cambiar de modelo.

**El tamaño de la ventana lo mide la escena.** `ancho` y `alto` son los dos
últimos campos que el modelo escribe, **después de los elementos**: el esquema
que se le da a ollama es la gramática de decodificación y ordena las claves,
así que con el tamaño delante tenía que decir cuánto mide la ventana antes de
haber escrito lo que va dentro, y era un número adivinado. Debajo hay una red:
Helios calcula el rectángulo que ocupa todo lo que la escena dibuja —el ancho
real de cada texto, y por dónde pasa lo que gira o va y viene— y deja el lienzo
de ese tamaño, conservando como margen el aire que el modelo dejó arriba y a la
izquierda. Así una escena grande abre una ventana grande en vez de salirse, y
una escena pequeña no abre una ventana medio vacía. Y la ventana **nunca pasa
del tamaño de la pantalla**: si no cabe se encoge guardando la proporción, que
es la misma cuenta que hace el escalado.

**Una escena se afina sin empezar de cero.** Con la ventana en el foco,
`Super` y `+` abren otra vez el cajetín, que esta vez pregunta qué cambiar: lo
que se escriba se le manda al modelo **con la escena que hay en pantalla**, y
lo que conteste es esa misma escena cambiada, midiéndola otra vez. La ventana
no se cierra ni se vuelve a abrir, se repinta. `Super` y `-` deshacen el
último paso. Una palabra compuesta así es en realidad la cadena de sus pasos
(«calculadora | con teclas grandes»), que es la clave de la caché, así que cada
paso deja su propia entrada y **volver atrás es una lectura, no una
composición**. Los dos atajos van también con el `+` y el `-` del teclado
numérico, que son los mismos en todas las distribuciones. **Y la ventana se lleva
consigo las imágenes de las que nació**, que vuelven a viajar al afinarla:
afinar una escena que salió de una foto sin la foto delante es afinar a ciegas
—el modelo ve la escena y la frase, pero ya no aquello de lo que la compuso—, y
lo más fácil para él entonces es devolver casi lo mismo.

**Se le pueden mandar imágenes.** `Ctrl+V` en el cajetín adjunta la última
imagen que se copió, y `helios --imagen FICHERO` hace lo mismo desde la línea
de órdenes; el cajetín dice cuántas lleva. Lo que viaja por el socket son las
**rutas**, no los píxeles: una captura de pantalla en base64 son megabytes y no
cabrían en una línea del protocolo, así que quien lee el fichero es `heliosd`,
que es quien habla con el modelo. Antes de mandarla comprueba por la **firma**
que es un PNG o un JPEG (la extensión la pone quien guarda el fichero), y un
PNG de más de 896 píxeles de lado se **encoge a 896**, que es el tamaño con el
que trabajan estos modelos: más píxeles no le dicen más y sí gastan ventana de
contexto y memoria de la tarjeta donde está cargado el modelo. La caché guarda
la huella de lo que se miró junto a la palabra, así que la misma palabra con
dos imágenes distintas son dos entradas. Y si el modelo **no mira imágenes**,
el cajetín lo dice en vez de componer: `/api/generate` acepta el campo
`images` sea cual sea el modelo y no se queja, así que una imagen mandada a un
modelo que no ve se pierde sin que lo parezca.

El portapapeles de Wayland no guarda nada —la selección la sirve el programa
que copió, y se va con él—, así que quien se acuerda es `lunarclip`, que
escribe cada imagen copiada en su carpeta; `Ctrl+V` lee ese historial. Se coge
la imagen más reciente que se copió, no «lo que hay en el portapapeles ahora»:
haber copiado un trozo de texto por medio no debería perder la captura.

**Una escena no se corta a mitad.** El esquema que se le da a ollama es la
gramática de decodificación, así que el tope de elementos (`maxItems`) no es un
consejo: al llegar a él el modelo no puede escribir otra forma y tiene que
cerrar la lista y poner `ancho` y `alto`. Ese tope es **el que cabe en la
ventana** —lo que queda de ella después de la instrucción, a unas 60 fichas por
elemento—, no el que admite el formato, y la instrucción se lo dice para que
reparta lo que dibuja. Si aun así llega cortada, Helios **rescata lo que hay
hasta el último elemento entero**, cierra el JSON y lo dibuja diciendo que está
recortada, pero no lo guarda en la caché: no es la escena que el modelo
compuso. Y cuando no hay ni un elemento entero, el cajetín dice que *se quedó
sin sitio*, con las fichas que gastó, en vez del error de lectura del JSON, que
no dice nada que se pueda hacer.

De paso, un `boton` **ya pinta su rótulo dentro**: un `texto` encima de uno con
la misma palabra son dos elementos para una tecla, y Helios lo quita (solo
cuando el texto coincide y cae dentro del botón; un rótulo que dice otra cosa
se queda).

**Un diseño complejo se compone por zonas.** El techo no es el tiempo, es que
la escena entera tenía que salir de **una** generación: en 8192 fichas caben
unos noventa y cinco elementos, y lo que pasa de ahí no sale peor, no sale. Así
que Helios pide primero un **plano** —de qué partes consta la ventana y dónde
va cada una, unos cientos de fichas— y después compone **una zona cada vez,
con la ventana entera para ella**. Ocho zonas de noventa y cinco elementos son
setecientos sesenta.

Una zona se dibuja **en coordenadas suyas, desde (0,0)**, y Helios la traslada
a su esquina al juntarlas: acordarse en cada número de que su esquina está en
(520, 360) es cuenta mental que se le quita al dibujo.

**Pero solo se reparte lo que no cabe de una vez.** Repartir tiene un precio:
cada zona se dibuja sin ver las demás, así que no se alinean ni comparten
colores, y una calculadora partida en «pantalla» y «teclado» sale peor que
entera. Por eso el plano dice también cuántas formas lleva cada zona, y hacen
falta cuatro zonas o más, y que entre todas se acerquen a lo que cabe. Si una
escena compuesta de una vez llega al tope o sale cortada, entonces sí se
compone por zonas con el plano que ya había.

Afinar con `Super` y `+` no vuelve a planear: ahí ya hay una escena y lo que se
pide es cambiarla. Si una zona falla, deja su hueco y se dice —media escena es
mejor que ninguna—, y lo que salió incompleto no se guarda en la caché.
`HELIOS_ZONAS=0` lo apaga.

**El sitio de cada cosa lo calcula Helios.** Lo que se usa (teclas, pantallas,
listas, textos) el modelo lo escribe metido en cajas —`columna`, `fila` y
`rejilla`, unas dentro de otras— **y sin un solo número de sitio**: dice «una
columna con la pantalla y una rejilla de cuatro columnas con estas teclas», y
[taffy](https://crates.io/crates/taffy), que hace las cuentas de *flexbox* y
*grid* de una página web, saca dónde va cada una y cuánto mide la ventana. Una
caja con `color` es una tarjeta, y `ocupa` hace que una tecla valga por dos. Lo
que de verdad es un dibujo (un medidor, un tablero, un cielo) sigue llevando
sus coordenadas, solo o en una caja `dibujo` entre las demás.

**Y se vuelve a calcular cuando la ventana cambia de tamaño.** Al maximizar, las
teclas crecen y la letra, los márgenes y las esquinas se quedan como estaban.
Un dibujo con coordenadas se escala, como siempre. Por debajo de lo que su
contenido necesita, la ventana entera se encoge antes que montar una cosa
encima de otra.

**Los controles tienen un aspecto propio, el mismo en todas las ventanas.** El
modelo dice «aquí va un interruptor» y Helios lo pinta, lo enciende al pasar el
ratón, lo hunde al pulsarlo y lo hace funcionar. Las formas y medidas son las de
WinUI 3 (esquinas de 4, tarjetas de 8, interruptor de 40x20, casilla de 20); los
colores, el filo que se enciende y la letra son los del aspecto `tecno`. Hay:

- `boton`: con `color` es una tecla de ese color; sin él, una de cristal.
- `entrada`: una caja donde se escribe con el teclado que tengas puesto, con su
  «ñ», sus acentos y sus mayúsculas. `texto` es la pista gris de cuando está
  vacía. Si hay una, la ventana se abre lista para escribir; `Tab` pasa a la
  siguiente e `Intro` pulsa el botón que la usa.
- `interruptor` y `casilla`: guardan «si» o «no».
- `deslizador`: un número entre `minimo` y `maximo`, arrastrando.
- `lista` sin `de`: se llena en la ventana. `anade` le pone lo que hay en una
  `entrada`, un clic en una línea la marca, `quita` se lleva las marcadas y
  `borra` la vacía. La rueda la recorre, y lo que tiene vuelve al reabrirla.
- `pestanas`: varias partes en el mismo sitio, cada una en su `pestana`.

**Los hace LunUI** (`tools/lunui`), la librería de interfaz de Eclipse, así que
son los mismos que los del resto del escritorio. Viven dentro de la ventana de
Helios: LunUI los pinta en memoria, y Helios les pasa el ratón y las teclas y
pone el resultado encima de su dibujo. De ella vienen el cursor que se mueve por
el texto, elegir, copiar, pegar y deshacer (`Ctrl` con `A`, `C`, `X`, `V`, `Z` e
`Y`), y llegar a todo con `Tab`. Lo que se copia se queda en la ventana: aún no
va al portapapeles del escritorio. Un dibujo no puede taparlos, porque van
siempre encima. `HELIOS_LUNUI=0` vuelve, sin recompilar, a los que Helios pinta
él solo. Lo que hay entre los dos está en `tools/helios/src/mandos.rs`.

Para mirarlos sin escritorio, `--dump` acepta gestos antes de pintar:
`--teclea TEXTO`, `--clic X,Y` y `--raton X,Y`.

**Lo que se dibuja con matemáticas se escribe con matemáticas.** Una onda son
doscientos puntos que un modelo coloca mal y una fórmula que se sabe de memoria.
Así que la escena lleva la fórmula, y Helios calcula cada punto en cada cuadro:

- `formula`: una función de `x`, como `sin(x + t)`, de `desde` a `hasta` y de
  `abajo` a `arriba`. Entre los controles de una ventana lleva cuadrícula, ejes
  y números; en un dibujo es solo la línea. Con `;` van hasta cuatro juntas.
- `curva`: un punto que recorre (`formula_x`, `formula_y`) mientras `u` da
  `vueltas`: un corazón, una espiral, una órbita. Llena su caja sin deformarse.
- `trazo`: un contorno con curvas, escrito como el `d` de un `<path>` de SVG.
  En estas dos, `grosor` 0 la rellena.

`t` es el tiempo en segundos, y una fórmula que lo lleva se mueve. También puede
llevar el nombre de un campo o de una medida (`cpu`, `mem`…): un `deslizador`
llamado `a` mueve `a*sin(x)`, y `{f}` dibuja lo que haya escrito en la `entrada`
`f`. Se escribe como en papel (`2x`, `x²`, `sen(x)`, `|x|`, `0,5`), y si no se
entiende, la gráfica dice qué le pasa en vez de quedarse en blanco. Una fórmula
solo da un número: no puede leer, guardar ni ejecutar nada. Las evalúa `exmex` y
los trazos los lee `kurbo`.

**A una calculadora no le faltan piezas.** Si el modelo escribe las teclas y se
olvida de la pantalla, del `=` o del `+`, Helios los pone, porque las teclas ya
dicen cómo se llama la pantalla. Y si lo que manda es solo el principio de una
ventana, se lo pide otra vez diciéndole qué falta.

**La ventana es una más de labwc**: con su barra de título, se mueve, se
minimiza, se maximiza y se cierra como cualquier otra, porque Helios le pide al
compositor que le ponga el marco (`xdg-decoration`). Un widget anclado se queda
sin él.

**Un teclado con coordenadas lo cuadra Helios.** En las escenas compuestas antes
de las cajas, que siguen valiendo, el modelo elegía qué teclas hay, de qué color
y más o menos dónde, pero las cuentas de una rejilla no se le dan bien: filas de
80 de alto cada 70 píxeles, o una columna corrida. Cuando los botones forman
una rejilla, Helios pone las filas y las columnas rectas, separa las que se
pisan y deja la pantalla de encima tan ancha como las teclas. Una tecla
repetida sobra, salvo que sea un signo de una calculadora a la que le falta
otro: entonces es el que falta. Y un botón que casi no se distingue del fondo
se aclara o se oscurece, en su mismo tono, hasta que se ve.

**Y el modelo mira su propio dibujo.** Compone a ciegas: escribe números y
colores sin ver un píxel, y hay cosas que saltan a la vista y no se deducen del
JSON —dos rótulos uno encima de otro, un texto que no se lee sobre lo que tiene
detrás—. Cuando el modelo mira imágenes, Helios **pinta la escena, le manda el
PNG** y le pide que arregle solo lo que la imagen enseñe que está mal,
diciéndole que si se ve bien conteste con la misma escena. Si lo que vuelve no
se lee, o llega cortado, **se queda la de antes**: una revisión que no se
entiende no puede costar el diseño. Y lo mismo si ha quitado una tecla: puede
moverla, pintarla o rotularla de otra forma, pero no hacer que falte. Sin fuentes en la máquina no se revisa nada
y se dice por qué, porque un dibujo sin letras le haría «arreglar» unos rótulos
que están bien. `HELIOS_REVISA=0` lo apaga.

Con todo esto la composición son varias pasadas, y el porcentaje sigue siendo
**uno solo**: cada pasada ocupa su parte de la cuenta, solo la última dice que
se acabó, y **la cifra nunca baja** —mientras no hay plano no se sabe cuántas
zonas habrá, así que lo que cuenta es una estimación, y una barra que retrocede
se entiende como que algo se ha deshecho—.

**Y la IA puede decir que no sabe.** Hasta ahora no podía, aunque quisiera: el
esquema que se le manda es la gramática de decodificación, y esa gramática sólo
permitía escribir escenas. Un modelo sin idea de qué es lo que le piden no se
calla, **rellena**, porque es lo único que puede escribir; lo que salía era un
rectángulo con la palabra encima. Ahora la gramática admite dos respuestas: la
escena, o una negativa, y el cajetín la enseña en el idioma de la sesión. No es
un fallo, así que no se reintenta: pedírselo otra vez da la misma respuesta más
tarde.

**Y dice por qué**, que es lo que de verdad hace falta, porque cada motivo se
arregla de otra manera. Son cuatro, de una lista cerrada —el esquema es la
gramática, así que tiene que elegir uno— y van con una frase suya diciendo qué
no sabe y otra diciendo qué le haría falta:

- **No entiende la palabra.** Sabría en cuanto se lo expliques con una frase o
  le pegues una imagen.
- **Es demasiado grande para una vez.** Sabría haciéndolo por partes, que es lo
  que Helios ya intenta con las zonas.
- **A Helios le falta una pieza.** Pide algo que una ventana dibujada no puede
  hacer —sonar, ir a la red, leer un fichero—, y eso no lo haría ningún modelo:
  sabría cuando esa pieza exista.
- **El modelo no da más de sí.** Sólo lo haría uno más capaz.

Un motivo que este Helios no conozca no se inventa: se calla y deja hablar al
modelo, para que un cliente viejo contra un servidor nuevo no enseñe una
etiqueta en blanco.

**Y debajo, una red que no depende de que el modelo colabore.** Abrirle la
puerta no basta: un modelo con una gramática que le permite dibujar, dibuja,
aunque no haya entendido nada, porque componer es lo que lleva haciendo todo el
rato. Se vio con una palabra inventada: salió una calculadora cuyas teclas eran
**trozos de esa misma palabra**, con el título de la ventana que estaba
enfocada. Así que Helios mira lo que compuso y, si está hecho con los dos únicos
materiales que tenía a mano cuando no entendió nada —las letras de la petición,
o la ventana que ya estaba delante—, lo convierte en un «no sé» de los de «no
entiende la palabra». Las dos señales son estrechas a propósito, porque esto
convierte una ventana en una negativa y un falso positivo sería peor que el
fallo que arregla: hace falta que la mayoría de los rótulos sean trozos que
cortan la palabra por la mitad (una palabra entera de la petición no cuenta: un
botón «red» en un panel de control de red es lo que tiene que salir), o que el
título sea exactamente el del foco sin que lo pedido tenga nada que ver con él.
Afinar con `Super` y `+` no se mira, porque ahí la escena de partida es suya y
su título es el de la ventana de delante con toda la razón.

Decírselo con cuidado es la mitad del trabajo, porque **rendirse es la salida
más barata que hay** —cuatro palabras contra cien elementos—, así que la
instrucción le pide que la use sólo cuando no sabe *qué es* la cosa, no cuando
le parece difícil de dibujar: cualquier cosa que pueda imaginarse, la dibuja, y
una versión aproximada vale más que una negativa. También puede rendirse **en el
plano**, que es donde más barato sale, antes de gastar una generación por zona.
Una zona, en cambio, no tiene esa puerta: lo que se reparte ya lo decidió el
plano, y una parte que se raja dejaría un hueco sin decir por qué.

### Una ventana que cuenta, que marca y que se acuerda

Lo primero de lo que pidió Moebius el 28-dic, y lo que abre casi todo lo demás:
**memoria y tiempo**. Una escena ya podía escribir, borrar, retroceder y sumar
una cuenta, que es lo que hace falta para una calculadora y para nada más.

- **`suma`** lee el campo como *número* y le añade el de `valor`, que puede ser
  negativo. Con sólo `escribe`, un «+1» sobre una cuenta de 9 dejaba «91»:
  añadir no es contar. Un campo que no es un número se queda como está, por lo
  mismo que `calcula` deja en paz lo que no es una suma —borrar lo que alguien
  escribió es peor que no hacer nada.
- **`alterna`** pone y quita `valor` en el campo, que es lo que hace una
  casilla: una línea por tarea y una tecla al lado. Apagado es lo que la escena
  le dio, y si la escena abrió esa línea **ya marcada**, apagado es vacío; si
  no, los dos estados serían el mismo y la tecla de al lado estaría muerta.
- **`reloj`** es un cronómetro: una caja como un `campo`, salvo que lo que
  enseña es *tiempo*, escrito por Helios, así que no lleva `texto` y empieza en
  cero. Una tecla `cuenta` lo arranca y lo para, y una `borra` lo devuelve a
  cero **y lo para**: un cronómetro puesto a cero mientras corre no se puede
  leer. En un reloj no se escribe: un carácter metido ahí lo borraría el cuadro
  siguiente al escribir la hora, y una tecla que parece rota es peor que una que
  claramente no hace nada.

Es una forma nueva y no un `campo` con una bandera por la razón de siempre: el
esquema es la gramática, y con una forma propia **`nombre` es obligatorio**, así
que no puede salir un reloj que nada pueda arrancar.

El cronómetro es también la primera escena que cambia **sin que nadie pulse**.
Una escena quieta se pinta una vez y luego sólo cuando la ventana cambia, y una
animada va tan rápido como puede ir, que es como lo quiere Moebius. Un reloj
andando es el tercer caso: veinte cuadros por segundo, y de ésos sólo se repinta
aquel en el que la décima cambió de verdad. Y los segundos los cuenta **un reloj
propio de la ventana**, no el de las medidas, que únicamente avanza cuando se
pinta un cuadro: una ventana que repinta porque pasó el tiempo, y cuyo tiempo
pasa porque repintó, es una ventana cuyo cronómetro no arranca nunca.

**Y lo que los campos guardan sigue ahí al reabrir la ventana**
(`src/memoria.rs`). Una cuenta que volvía a cero cada vez, o una lista cuyas
marcas se perdían de un día para otro, no es algo que nadie siga usando. Se
guarda junto a la caché y **con la misma clave: la cadena entera de pasos**, así
que una ventana afinada se acuerda de lo suyo y no de lo de antes del cambio. Al
volver, los campos se emparejan **por su nombre, uno a uno**: los que la escena
sigue teniendo vuelven, los que ya no están se quedan fuera sin ruido, y los
nuevos empiezan donde la escena diga. Un `reloj` vuelve con sus segundos y
**parado**, porque con la ventana cerrada no se contó ni uno y un cronómetro que
hubiera seguido andando estaría mintiendo a propósito. Se escribe en cada
pulsación que cambia algo —unos cientos de bytes— y al cerrar la ventana, que es
cuando se guardan los segundos del reloj; lo que no se hace es escribir por
cuadro. `HELIOS_MEMORIA=0` lo apaga, y entonces cada ventana abre como la escena
la describa, que es lo que Helios hacía hasta hoy.

### El cajetín para otro programa (`helios --para PROGRAMA`)

El mismo cajetín sirve para hablarle a otro programa; es por donde se le habla a
LunarAI. Helios lanza `PROGRAMA --cajetin`, le escribe por la entrada una línea
con lo tecleado y enseña lo que conteste, línea a línea:

- `% 42`: por dónde va.
- `? texto`: una pregunta. `Intro` contesta `si` y `Esc` contesta `no`, en otra
  línea de su entrada.
- Cualquier otra cosa se lee tal cual.

Si sale con cero, la respuesta se deja leer un rato y el cajetín se quita solo;
si no, se queda en pantalla como un fallo. Cerrarlo a medias es un «no» a lo que
pregunte, y al programa se le deja acabar en vez de matarlo a mitad de un cambio.
Está en `tools/helios/src/encargo.rs`.

### Guardar una ventana como programa del menú (`Super`+`S`)

Lo segundo de la lista. Una escena que salió bien se volvía a abrir escribiendo
la misma palabra, lo cual es rápido —está en la caché— pero no está en el menú
con los demás programas ni se puede lanzar desde la barra. `Super`+`S` sobre la
ventana escribe un `.desktop` en la carpeta de aplicaciones del usuario
(`$XDG_DATA_HOME/applications`, `HELIOS_PROGRAMAS` la cambia) y **con eso ya
está**: el menú de labwc y el lanzador de lunarbar leen la especificación de
freedesktop.org, así que una fila nueva sale sola.

Lo que se guarda es `helios --palabra 'la cadena entera de pasos'`, o sea
exactamente lo que abre esa ventana, y esa escena está en la caché bajo esa
misma cadena: **abrirlo desde el menú no vuelve a usar el modelo**, es leer un
fichero y pintar. La cadena va entre **comillas simples** porque el `Exec` de un
`.desktop` acaba en `/bin/sh -c` y el separador de los pasos es un `|`, que sin
comillas es una tubería.

El nombre de la fila es **el título que la escena ya lleva en su barra**, que es
con lo que una persona nombra una ventana; preguntarlo sería otro cajetín. Ese
título lo escribe el modelo, así que se sanea a una línea y a 120 caracteres: un
salto de línea ahí partiría el fichero en dos y la segunda mitad sería una clave
inventada. El nombre del fichero es la huella de la cadena, como en la caché y
por lo mismo: una palabra es lo que la persona escribió, y eso puede ser una
ruta que se sale de la carpeta.

Guardar dos veces la misma ventana es la misma fila, no una segunda: el binario
puede haber cambiado de sitio y el `Exec` de antes ya no abriría nada. Y como la
ventana no tiene dónde escribir un mensaje —es la escena y nada más—, lo que
pasó se dice **por el buzón de avisos** (`lunarbar::hunter_notify`, un fichero
por aviso que lee la barra): un atajo que no contesta nada es un atajo del que
nadie sabe si funcionó.

### Archivos: una ventana que enseña lo que hay en el disco

Lo tercero de la lista. Una ventana que muestra la lista de la compra que está
en un fichero, o los nombres de una carpeta, necesita leer el disco, y **la ruta
la escribe el modelo**.

**Lo decidió Moebius el 28-dic: «puede tocar lo que quiera del sistema
operativo».** Antes se le había propuesto una sola carpeta y ese límite ya no
está: una ruta absoluta vale tal cual, y una relativa cuelga de la carpeta de
Helios (`$HOME/Helios`, `HELIOS_ARCHIVOS` la cambia), que es donde está lo suyo.
Lo que sigue en pie es que **sobrescribir o borrar pregunta primero**, que no le
quita alcance a nada.

La forma nueva es **`lista`**: una caja que lleva `nombre` y `de`, y enseña una
línea por línea —los nombres de una carpeta, ordenados y con barra en lo que es
carpeta, o las líneas de un fichero. **El modelo no ve lo que hay dentro**: dice
dónde mirar y lee Helios. Una tecla con acción **`relee`** la vuelve a leer, que
es lo que hace falta para un fichero que cambia; mirar el disco con un
temporizador sería una ventana sondeando para siempre.

Lo que hay aquí no es un cerco, entonces, sino lo que hace falta para que leer
un fichero no cueste la ventana: 200 líneas, 200 caracteres por línea y 256 KiB
como máximo, un `\t` que se vuelve espacio y los demás controles fuera, y lo que
no es UTF-8 con su rombo —un binario es, si no, **una sola línea larguísima de
bytes cualesquiera**. Lo que no cabe en la caja no se pinta: media línea cortada
por el borde de abajo se lee como un fallo de dibujo. Y **un fichero que no está
no es una ventana rota**: la caja enseña por qué, que es algo que se arregla
creando el fichero.

**Y una tecla puede guardar.** Un `boton` con acción `guarda` escribe lo que el
campo `destino` tiene en el fichero `de`: un bloc de notas es un `campo` donde
escribir y un botón que lo guarda, y una lista de la compra es eso más una
`lista` enseñando el mismo fichero. Se escribe al lado y se renombra, como todo
lo que Helios escribe: un fichero tuyo cortado por la mitad es peor que uno que
no se escribió.

**Crear un fichero nuevo va derecho; pisar uno que ya está pregunta primero**, y
la pregunta sale **por el buzón de avisos, con sus dos botones**, mientras la
ventana sigue dibujando: una espera ahí la dejaría congelada justo cuando está
pidiendo permiso. La respuesta se recoge en el bucle, como el proceso de afinar.
**El silencio no es un sí**: pasado el plazo, el fichero se queda como estaba y
se dice. Y si no hay buzón donde preguntar, no se escribe —pisar un fichero sin
avisar sería justo lo contrario de lo que se prometió. Escribir en el disco
tampoco es cosa del estado, que es puro y se prueba sin tocar nada: escribe la
ventana, que es quien puede preguntar.

Leer el disco **no es cosa de `Estado::nueva`**: hacer un estado no toca
ficheros. Lee la ventana, al abrirse y cuando se pulsa un `relee`, así que un
test, un `--dump` y el pintor trabajan siempre sobre lo que ya se leyó.

### Verla crecer, zona a zona

Lo cuarto de la lista. Un diseño complejo se compone **por partes** (ver las
zonas, más arriba) y cada parte cuesta una generación entera, así que la
pantalla no enseñaba nada hasta la última: sólo un porcentaje subiendo. Ahora
**cada zona que entra se ve en cuanto está**.

- El servidor manda, tras cada zona menos la última, una línea no final
  `Creciendo` con **la escena juntada con lo que hay hasta ahora** y «3 de 8».
  No va en la última porque ésa viaja entera como respuesta, y mandar la misma
  escena dos veces seguidas es un repintado que no cambia nada. Una escena a
  medias que no se puede leer no se manda: lo que viene detrás la arregla.
- El cajetín **abre la ventana con la primera zona** y escribe las siguientes en
  ese mismo fichero; la ventana nace con `--creciendo` y lo mira por su `mtime`
  en el bucle, sin esperar por él, así que sigue dibujando y respondiendo
  mientras el modelo compone el resto. **La ventana es la misma todo el rato**:
  lo que cambia es lo que está leyendo.
- Al terminar, la escena entera va a ese fichero y aparece una **marca `.fin`**
  al lado: es lo que le dice a la ventana que ya no hay más, y sin ella se
  quedaría mirando para siempre un fichero que no va a cambiar. La marca va
  después, no antes, o la ventana dejaría de mirar justo antes de la última.
- **El tamaño no se toca al crecer**: la escena final mide lo suyo, y una
  ventana que da un salto por cada zona que entra es un escritorio bailando.
- Afinar con `Super`+`+` no crece: ahí la escena va a la ventana que pidió el
  cambio, y de todas formas afinar no vuelve a planear por zonas.

### Arreglar señalando

Lo quinto de la lista. Antes, cambiar una tecla de sitio se pedía con palabras
—«el botón del siete más grande»— y el modelo **recomponía la escena entera**:
lo que se quería mover se movía, y de paso se movían otras diez cosas.

- **`Ctrl` + clic señala** el elemento que haya debajo, y se le dibuja un marco
  alrededor. Señalar donde no hay nada quita la señal. Es el `Ctrl` y no el
  `Super` porque dentro de Helios como compositor **el `Super` con el ratón es
  suyo** (mueve y estira ventanas), así que un `Super`+clic no llegaría nunca a
  la ventana. Con `Ctrl` pulsado el clic **no pulsa**: pulsar y señalar a la vez
  es accionar una tecla que sólo se quería enseñar.
- Con algo señalado, `Super`+`+` cambia **sólo ese elemento**. Y lo que lo
  impide de verdad no es pedírselo: **la gramática que se le da es la de UN
  elemento**, no la de una escena, así que los demás no pueden moverse aunque
  quiera. La escena la junta Helios, como ya hace con las zonas de un plano.
- Se le enseña la escena entera igual, porque «más grande» lo es respecto de
  las de al lado, y se le dice cuál es por su número **y copiado aparte**: un
  número suelto dentro de un JSON de cien elementos es fácil de contar mal.
- De paso es lo más barato que hay: un elemento son unas 45 fichas, contra las
  dos mil de una escena entera.
- El marco **se añade sólo al pintar**, detrás de todo y por fuera de lo que
  rodea, así que no entra en la escena que se guarda, ni en la que se le manda
  al modelo, ni en la que se mira al pulsar.

### Widgets: una escena anclada al escritorio

Lo sexto de la lista. Un widget es **la misma escena de siempre** —el mismo
JSON, el mismo pintor, el mismo estado— puesta en una capa del escritorio en
vez de en una ventana. Cualquier cosa que Helios sepa componer se puede anclar,
y un reloj anclado sigue contando igual.

- **`Super`+`A` ancla** la ventana de ahora y la cierra: lo que se quería era
  tenerla en el escritorio, no tenerla dos veces. Va por la cadena de palabras,
  como guardarla en el menú, así que el widget lee la escena de la caché y **no
  vuelve a usar la IA**.
- `helios --palabra «…» --widget abajo-derecha` hace lo mismo desde la línea de
  órdenes. Los rincones son nueve: las cuatro esquinas, los cuatro lados y el
  centro, con 16 px de margen en el lado al que se pega.
- **Capa `bottom`, no `overlay`**: un widget vive en el escritorio, por encima
  del fondo y **por debajo de las ventanas**. Y con zona exclusiva 0, que es «no
  reservo sitio para mí pero respeto el de los demás»: se coloca dentro de lo
  que dejan las barras, no debajo de ellas.
- **Los clics lo atraviesan salvo donde la escena puso un control.** Un widget
  ocupa un rincón para siempre, así que si parase los clics ese trozo de
  pantalla quedaría muerto; pero un medidor con un botón tiene que poder
  pulsarse. La región de entrada son las cajas de los elementos con acción, y
  nada más: un reloj pelado no tiene ninguna.
- **No tiene teclado**: lo que se escribe es para la ventana con el foco, no
  para el reloj del rincón. Por eso tampoco hay donde poner un «ciérrame», y
  cada widget apunta su pid en `$XDG_RUNTIME_DIR/helios-widgets`:
  `helios --widgets` los lista y **`helios --quitar-widgets` los quita** (con
  `SIGTERM`, que les deja borrar su marca al salir).

Probado aquí contra un compositor de verdad, sin pantalla: la capa sale en
(16, 16) anclada arriba a la izquierda y en (584, 504) abajo a la derecha, de
200x80 en una pantalla de 800x600, y pintada.

### Cuándo puede decir que no sabe

**La puerta del «no sé» está cerrada en la primera pasada.** Con ella abierta
de entrada, «calculadora» a secas acababa en «no sé cómo diseñar una calculadora
sin más detalles»: rendirse son cuatro palabras y componer son cien elementos,
así que un modelo al que se le ofrece la salida barata la toma. Y quien la
ofrece es **la gramática**, no la instrucción: con la alternativa del «no sé» en
el `format`, la puerta está abierta por mucho que el texto pida que no se use.

Se abre después, y sólo cuando hay algo que preguntar: si lo que compuso
**parece relleno** (un dibujo hecho con las letras de la palabra, o con la
ventana que había delante), se le pregunta otra vez con la puerta abierta y la
escena sospechosa delante. Entonces dice que no sabe y por qué, con sus propias
palabras. Cuesta una generación y **sólo se paga en el caso malo**.

### El lienzo crece, pero no se le quita el margen

`ajusta_el_lienzo` mide lo dibujado y pone la ventana de ese tamaño. **Crecer,
siempre**: una escena que no cabe se ve cortada. **Encoger, sólo cuando sobra
más de la mitad**, porque un lienzo un poco mayor que el dibujo es el margen
que eligió quien compuso, y quitárselo rompía dos cosas a la vez: un «hazla un
poco más grande» que el modelo obedecía y Helios deshacía, y una zona de un
plano que no se pudo componer, tras la cual la escena se encogía a lo que
quedaba y la revisión recomponía dentro de esa ventana diminuta.

### Lo que cuesta mirar una imagen

Una imagen no ocupa caracteres: ocupa **fichas de visión**, que no salen en la
cuenta del prompt. Una captura de una interfaz densa se trocea en un cuadro
global más cuatro trozos, así que **se reservan 2560 fichas por imagen** (eran
1024, y por eso una zona se cortaba con 3547 de instrucción y 4765 de respuesta
en una ventana que parecía de sobra). Y cuando una respuesta se corta, el
mensaje dice **la ventana que se pidió de verdad**, con cuánto de ella era para
mirar: un número que no cuadra cuesta un viaje para entenderlo.

### Las imágenes van por `/api/chat`

Una petición con imágenes **no se manda por `/api/generate`**, que es por donde
va todo lo demás: ahí la imagen no llega al modelo, y lo que contesta es «no
puedo ver la imagen adjunta» aunque el modelo vea de sobra. Por `/api/chat`, que
es por donde habla `ollama run`, llega. Así que cuando hay imágenes el prompt
pasa a ser el mensaje de un usuario y las imágenes van **dentro de ese
mensaje**. Lo demás del cuerpo (`format`, `options`, `think`, `stream`) es igual
en las dos rutas, y sin imágenes no se toca nada.

**`heliosc`: Helios como compositor, dentro de labwc.** La otra mitad de
cliente/servidor. `heliosc` abre una ventana normal y, a la vez, **sirve un
socket de Wayland propio**: lo que se lance contra ese socket se pinta dentro
de esa ventana. Dos compositores en fila —el programa habla con Helios, y
Helios con labwc—. Se lanza a mano:

```sh
cd tools/helios && cargo build --release --bin heliosc --features compositor
./target/release/heliosc &          # dice en qué socket sirve
WAYLAND_DISPLAY=helios-1 foot       # o cualquier otro programa de Wayland
```

`--tam ANCHOxALTO` fija el tamaño. **Para compilarlo hacen falta
`libxkbcommon-dev`, `libgbm-dev` y `libdrm-dev`**
(`sudo apt install -y libxkbcommon-dev libgbm-dev libdrm-dev`): lo primero es
el teclado de smithay y los otros dos, desde que `heliosc` sirve dmabuf, su
`backend_gbm`, que pasa por `pkg-config` al compilar. **EGL y GL se cargan en
ejecución**, así que no añaden ningún `-dev`, y las bibliotecas en sí ya
viajan en la imagen porque labwc y Mesa las necesitan: para **ejecutarlo** no
hay nada que añadir.

### La tarjeta dentro de Helios (`zwp_linux_dmabuf_v1`)

Un programa que pinta con la gráfica **no entrega píxeles**: entrega un
*dmabuf*, un descriptor que nombra memoria de la tarjeta. Por eso un `helios`
lanzado dentro de `heliosc` decía «this compositor offers no
zwp_linux_dmabuf_v1» y se caía a su pintor de CPU (foto de Moebius, 27-dic).

`heliosc` abre ahora un **nodo de render** (`/dev/dri/renderD128`, o lo que
diga `HELIOSC_RENDER`), monta GBM, EGL y el renderizador GLES de smithay
encima, y **anuncia el dmabuf con los formatos que ese renderizador puede
importar y ni uno más**: ofrecer uno que luego no se pueda leer sería un
cliente dibujando en un buffer que Helios rechaza, o sea una ventana negra y
nada dicho. En el `commit`, un buffer dmabuf se importa como textura y se lee
de vuelta a ARGB8888; de ahí en adelante, capas, popups, composición y
sesión, nada sabe de qué clase era el buffer.

Al arrancar dice una de dos: `sirviendo dmabuf` o `sin dmabuf (la razón)`. Sin
renderizador **el global no se anuncia** y todo pinta por CPU, exactamente
como antes.

**La copia de vuelta es a propósito y no es gratis**: el cuadro viaja tarjeta
→ memoria una vez por cuadro. Dejarlo en la tarjeta hasta labwc es la cadena
entera por GPU, y ésa es otra tanda.

**El cuadro importado se dibuja antes en un destino propio, y se lee de ése.**
Leer la textura importada directamente la colgaba de un framebuffer con
`glFramebufferTexture2D(..., GL_TEXTURE_2D, ...)`, y un dmabuf entra como
textura **externa** (`GL_TEXTURE_EXTERNAL_OES`), que no se puede enganchar
así: la máquina de Moebius lo dijo una vez por cuadro, «the card's frame could
not be read back (Failed to bind Framebuffer)». Una textura externa se puede
**muestrear**, nunca dibujar dentro, así que el cuadro se muestrea primero
sobre un buffer ARGB8888 normal y la lectura de vuelta sale de ahí.

**Y si aun así la lectura falla, Helios retira el dmabuf**, lo dice **una sola
vez** y sigue: lo que se lance a partir de entonces pinta por `wl_shm`, que es
el camino que siempre ha funcionado. Un renderizador que no puede leer lo que
dijo que podía es peor que ninguno, porque el cliente entrega su cuadro y la
ventana se queda congelada en el último bueno; y una queja por cuadro es un
log de gigas, que ya pasó una vez.

Qué hace: acepta clientes, les dice de qué tamaño es su ventana y que está
activa, copia sus píxeles cuadro a cuadro (`wl_shm`, `Argb8888` y `Xrgb8888`),
les devuelve el buffer y les contesta al `frame`, que es lo que un programa
espera para dibujar el siguiente. Y **les reenvía el teclado y el ratón**: lo
que labwc manda a esa ventana sale hacia el cliente, con el puntero traducido
al sistema de coordenadas de su cuadro y el teclado con **la distribución de
la sesión** (`XKB_DEFAULT_LAYOUT`, o `/etc/eclipse/keyboard`), que si no cada
«ñ» saldría cambiada. Del teclado, `heliosc` **sólo se queda dos
combinaciones**, que pidió Moebius el 27-dic: **`Super+Enter` abre un terminal
dentro de Helios** (por `/usr/local/bin/eclipse-terminal`, o lo que diga
`HELIOSC_TERMINAL`) y **`Super+espacio` abre el cajetín de Helios**, los dos
con `WAYLAND_DISPLAY` apuntando al socket anidado, para que salgan dentro y no
fuera. Todo lo demás es del cliente, porque un terminal necesita hasta el
`Esc`, y lo que Helios se queda **no le llega al cliente ni pulsado ni
soltado** (media pulsación deja una tecla hundida para siempre). La ventana se
cierra como cualquier otra, desde labwc.

Esas dos teclas **ya son de labwc**: `W-Return` es su terminal y `W-space` su
menú, y labwc las contesta antes de que lleguen. Por eso `heliosc` le pide
`keyboard-shortcuts-inhibit` mientras su ventana tiene el foco; si el
compositor de fuera no lo trae, lo dice al arrancar en vez de dejar dos teclas
que no hacen nada.

**El puntero y las ventanas, cuando Helios es la sesión.** Dentro de labwc
nada de esto hace falta: labwc pinta el ratón sobre la ventana de Helios y la
coloca él. **Como sesión no hay nadie detrás**, así que `heliosc --sesion`
dibuja **su propia flecha** (`src/cursor.rs`, a mano, sin tema de cursores que
instalar; con contorno, porque un cursor blanco sobre una escena clara no se
ve, y el color de la escena lo elige el modelo), y un cliente que pide
esconder el puntero —un vídeo, un juego— es obedecido.

**Pero el cursor lo elige el programa, no Helios.** Sobre el texto de un
terminal el puntero es la **I de texto**, no una flecha, y un programa que
quiera otro dibujo lo manda él (`wl_pointer.set_cursor`): su cursor es una
superficie más, con su propio punto caliente, y llega por el mismo camino de
imagen que cualquier ventana. Se pinta **mezclado**, porque un cursor es casi
todo transparente y volcado tal cual sería un cuadrado negro con la flecha
dentro; y el punto caliente es el que cae donde está el ratón, que en una I es
el centro y no la esquina. Al salir de la ventana —o si el programa se va— el
cursor vuelve a ser la flecha de Helios: el de un programa sobre el escritorio
de otro sería el cursor equivocado, y una superficie muerta ya no se repinta.

Y **las ventanas son varias**: cada una guarda **su** último cuadro (antes
había uno solo, el de la de arriba, y el `commit` de cualquier otra se tiraba,
así que al volver a ella salía en negro), salen al tamaño que piden y Helios
las coloca **en cascada**, bajando y hacia la derecha. **Pulsar en una la
levanta y le da el teclado**, y sólo la de arriba se dibuja como activa.
Anidado sigue como estaba: una ventana llenando la de Helios, porque ahí la
ventana **es** la ventana de Helios.

**Mover, estirar y cambiar de ventana.** Con decoraciones del servidor la
ventana no trae barra de título que arrastrar, así que **la tecla Super hace
de barra**: `Super` + botón izquierdo mueve la ventana, `Super` + botón
derecho la estira por la esquina de abajo a la derecha, y mientras dura el
arrastre el ratón es de Helios (si no, un terminal se pondría a seleccionar
texto mientras se mueve su propia ventana). Un cliente que pide él mismo que
le muevan o le estiren la ventana (`xdg_toplevel.move` / `.resize`, que es lo
que hace su propia barra de título o su menú de ventana) entra por el mismo
sitio, con los bordes que diga. Ninguna ventana baja de 80 píxeles de lado:
una ventana de dos píxeles no se puede volver a coger por ningún borde. Y
**`Alt+Tab` trae la siguiente**, que con dos es ir y volver.

**Maximizar, minimizar y cerrar.** `Super+flecha arriba` maximiza la ventana
de arriba y vuelve a dejarla donde estaba (se apunta dónde y cuánto ocupaba
antes, que es lo que significa restaurar), y `Super+Q` **le pide a ella** que
se cierre, que es quien puede preguntar si se guarda lo que haya sin guardar.
Lo mismo cuando lo pide el programa por protocolo o la barra por su botón.
**Una ventana maximizada no tapa las barras**: ocupa lo que queda de pantalla
descontando las capas que piden zona exclusiva, que es justo lo que `lunarbar`
hace arriba y abajo; sin eso el terminal pierde sus dos primeras líneas y su
barra de estado. **Minimizar no cierra nada**: la ventana sale de la pantalla
y de los clics, sigue viva y vuelve entera desde su botón en la barra.

**La barra ya tiene sus ventanas** (`zwlr_foreign_toplevel_manager_v1`, en
`src/exteriores.rs`). `lunarbar` dibuja un botón por ventana abierta y los
saca de ese protocolo; smithay no lo trae (sólo el `ext-foreign-toplevel-list`,
que es otro), así que está escrito a mano sobre `wayland-protocols-wlr`. Helios
cuenta qué ventanas hay, cómo se llaman y cuál está activa, y atiende las dos
peticiones que sabe cumplir: **traer una ventana** (el botón de la barra) y
**pedirle que se cierre** (a ella, que es quien puede preguntar si se guarda lo
que haya sin guardar). Minimizar, maximizar y pantalla completa se aceptan y
no hacen nada, porque Helios no tiene todavía esos estados y **decir que sí a
algo que no se hace es peor que no ofrecerlo**: la barra dibujaría minimizada
una ventana que sigue en pantalla.

**Comprobado en este contenedor, con `lunarbar` de verdad**: contra un Helios
sin pantalla, la barra arranca, pone sus dos capas y, al abrir `foot` dentro,
dibuja su botón con el nombre («foot · mi t.»).

**Helios dentro de Helios.** `heliosc` sirve también
`zwlr_layer_shell_v1`, que es como el propio `helios` dibuja su cajetín: sin
eso moría con «the compositor has no wlr-layer-shell». Las capas se colocan
con las reglas del protocolo (anclada a un lado, pegada a él por su margen;
anclada a los dos lados y sin tamaño, estirada; a ninguno, centrada), nunca
salen de la ventana, se pintan por su orden (fondo y `bottom` debajo de las
ventanas, `top` y `overlay` encima) y **la que pide teclado se lo lleva**, que
es lo que hace que se pueda escribir en el cajetín. Comprobado de punta a
punta en este contenedor: tecleada una palabra en el cajetín de dentro, la
ventana con su escena sale dentro también.

Lo que **no** se puede ahí dentro es pintar con la tarjeta: una tarjeta
entrega su cuadro por **dmabuf**, `heliosc` todavía no lo sirve, y `helios`
mira si el compositor anuncia `zwp_linux_dmabuf_v1`; si no está, **cae solo al
pintor de CPU y lo dice** con esa razón, en vez de dejar una ventana en
blanco.

Los **popups** (menús, tooltips) se dibujan **donde los pide el positioner del
propio cliente**, sobre su ventana, y el puntero va al de más arriba que esté
bajo él, con las coordenadas de ese popup. Helios **no los mueve** para que
quepan: aquí no hay borde de pantalla del que apartarlos, y un menú movido de
debajo del puntero es peor que uno recortado por la ventana. El teclado sigue
yendo a la ventana, no al popup (una capa que lo pida sí). Lo que **no** hace
todavía: servir dmabuf (se dice en el log en vez de pintar basura).

Un cliente pide varias cosas **antes de dibujar nada**, así que sin ellas no
es que la ventana salga vacía: es que el programa no arranca. `heliosc` ofrece
el portapapeles (`wl_data_device_manager`), la selección primaria (el pegado
con el botón central, que en un terminal no es un adorno), una **pantalla**
(`wl_output`, que es la propia ventana y cambia de tamaño con ella) y el
gestor de adornos, por el que dice que **los dibuja el servidor**: si no, foot
pone su barra de título en una subsuperficie y el cuadro llegaría partido, y
además labwc ya pone su marco alrededor.

Como es **anidado** no toca DRM, ni sesión, ni dispositivos de entrada: por
eso smithay entra aquí sin libseat ni libinput.

**El cajetín dice el porcentaje mientras compone.** Lo pidió Moebius el
27-dic. No hay ningún total honesto en lo que manda ollama —un modelo no sabe
de antemano cuánto va a escribir, y `/api/generate` no informa de progreso
(eso es `/api/pull`)—, así que lo único que se mueve son las **fichas**: la
petición va ahora en *streaming*, se cuentan las que llegan, y el porcentaje
es **esas fichas sobre lo que costó la última composición de esta máquina**
(guardado junto a la caché). La primera vez de todas se parte de una
estimación, y a partir de la segunda es una medida. Nunca dice 100 % hasta que
de verdad acaba, y mientras no hay con qué medir no dice porcentaje ninguno:
el modelo puede estar todavía cargándose.

El layout empieza en `es` (consola, labwc y Xwayland). Se cambia en caliente
con `eclipse-kbd toggle` (o `es`/`us`), el atajo `Super+K`, la píldora **ES/US**
del panel, o `echo us > /proc/kbd` más `eclipse-kbd us` para el escritorio.
Queda en `/etc/eclipse/keyboard`; en el arranque manda `kbd=us` en la cmdline.

El idioma de la UI es independiente del teclado. Por defecto `es`
(`LANG=es_ES.UTF-8`, `LANGUAGE=es:en`). `lang=en` en la cmdline o
`eclipse-locale en` (persistido en `/etc/eclipse/locale`) selecciona inglés
en labwc, lunarbar, Firefox/GTK (gettext) y el menú. No se exporta `LC_ALL`.

La zona horaria sigue el **país**, no el teclado: por defecto España
(`TZ=Europe/Madrid`, `/etc/eclipse/timezone`). `country=US` o
`eclipse-tz US` pasa a `America/New_York`; `tz=Europe/Paris` fija un Olson
arbitrario. `ntpd` (OpenNTPD, o busybox si está el applet) arranca con el
sistema tras DHCP y pone el reloj.

## El panel de control (`lunarpanel`, Super+I)

El panel de control no tiene pantallas escritas a mano: se **calcula** a
partir de datos. Cada ajuste es un bloque en
`/usr/share/eclipse/claves.d/*.claves` (en el árbol,
`tools/lunarbar/claves.d/`; los de la máquina, en `/etc/eclipse/claves.d/`):

```ini
[aspecto]
grupo   = apariencia
fichero = /etc/eclipse/look
clave   = look
tipo    = elegir            # elegir | si-no | numero | abrir
valores = tecno eclipse kde win11 gnome
aplicar = /usr/local/bin/eclipse-look {}
es      = Aspecto del escritorio
en      = Desktop look
```

De ahí salen las páginas (los grupos, en el orden en que aparecen), el
control de cada fila (fichas si caben, un selector `‹ ›` si no, interruptor,
medidor por segmentos o botón), el ancho de cada control (su texto
redondeado a la rejilla de 4 px) y la columna de etiquetas (la más larga de
la página). Un ajuste nuevo es un bloque nuevo; el panel no se recompila.
Cada fila dice qué fichero y qué clave escribe. Un bloque que no se puede
usar se deja fuera y se cuenta en el pie como aviso; un valor que no está en
`valores` no se escribe nunca. El formato completo está en
`tools/lunarbar/src/claves.rs`. `formato = palabra` sirve para un fichero que
lleva el valor solo (`/etc/eclipse/desktop`); `montar = /boot/efi` monta la
ESP como dice `/etc/fstab` (`eclipse-fs-mounts`) antes de tocar
`rboot.conf`; `reinicio = si` marca lo que se lee al arrancar.

Los ajustes del escritorio que antes solo eran variables de entorno
(`LUNARBG_STATIC`, `LUNARBG_FPS`, `LUNARBAR_HEIGHT`, `LUNAR_FX`, `LUNAR_TEXT`)
viven en `/etc/eclipse/entorno`, líneas `NOMBRE=valor`.
Los escribe `eclipse-entorno NOMBRE VALOR`, que solo admite esos nombres y
palabras sencillas, borra la línea con `auto` y pide a eclipse-init que
reinicie el fondo o la barra. Los programas lo leen al arrancar
(`lunartext::entorno`); una variable puesta en el entorno sigue mandando.
Ahí viven también `LUNAR_ACCENT` (`cian`, `verde`, `violeta`, `rojo`: el
acento del aspecto `tecno`, que cambia el cian de la barra, los menús, el
panel y las herramientas lunar; los corchetes dorados no cambian) y
`LUNAR_CLOCK` (`24` o `12`, el reloj de la barra y de la pantalla de bloqueo).
Los bordes de labwc y el fondo conservan su color por ahora.

Los grupos «Fondo de escritorio» y «Barra superior» del panel también van
ahí. El fondo `tecno` lee `LUNARBG_RELOJ` y `LUNARBG_FECHA` (`si`/`no`: el
reloj de los anillos y la línea de la fecha) y `LUNARBG_LECTURAS`
(`derecha`, `izquierda` o `no`), la columna «ECLIPSE · LECTURAS» con datos de
`/proc` y `/sys`: carga, CPU, memoria, red, disco, temperatura, tiempo en
marcha y procesos, cada una con su `LUNARBG_LECTURA_*`. Su sitio se calcula:
filas cada 32 px centradas en la esfera, cada marca en el anillo exterior a
`asin(dy/R)` y una guía horizontal hasta la columna, a 42 px del anillo
(`tools/lunarbg/src/scene/lecturas.rs`). Una lectura que la máquina no puede
medir no sale y la columna se recalcula. La barra lee `LUNARBAR_*`
(`ESCRITORIOS`, `TITULO`, `CPU`, `MEMORIA`, `RED`, `TEMPERATURA`, `BATERIA`,
`DISCO`, `EN_MARCHA`, `CARGA`; `no` quita el módulo, ver
`tools/lunarbar/src/barra.rs`).

`arranque = CLAVE` edita una opción dentro de la línea de órdenes del núcleo
que guarda `clave` (el `cmdline=` de `rboot.conf`, cuya última línea es la que
lee rboot): escribe `CLAVE=valor` en el sitio de la primera vez que aparece y
quita las demás, porque el núcleo lee la primera. `arranque = bandera` deja
presente uno de los `valores` como palabra suelta (`nvidia.wlr_vulkan`).
`auto` quita la opción. El grupo «Arranque avanzado» usa esto para `LOG`,
`smp`, `renderer`, las banderas de NVIDIA y `measure`.

La página «Dispositivos» (bloque `tipo = dispositivos`) enseña cada función
PCI de `/sys/bus/pci/devices` con los nombres de `lspci` (`pci.ids`, paquete
`hwdata-pci`), quién la conduce y en qué estado: en uso por el núcleo, en uso
por su driver de usuario, cedida pero parada, con driver sin activar, sin
driver o sin necesidad de uno. Quién conduce qué son datos, bloques
`[driver:ID]` en `80-dispositivos.claves` (`ids`, `fabricante`, `clase`,
`nucleo`, `udriver`, `necesita`), y el estado sale de `/proc/udrivers` y de
los servicios de eclipse-init. AL USUARIO / AL NÚCLEO añade o quita el
dispositivo (`nvme@0`) en el `udriver=` de `rboot.conf` para el siguiente
arranque; COPIAR IDS lo pasa al portapapeles y INFORME escribe
`~/dispositivos.txt`. Formato en `tools/lunarbar/src/dispositivos.rs`.

Un driver de usuario se reparte como un fichero `.drv`, con los ids del
dispositivo en el nombre (`mt7922-14c3-0616.drv`). Abrirlo en lunarfile, o
INSTALAR DRIVER… sobre un dispositivo sin driver, abre el diálogo de
instalación: busca los `.drv` de `~`, `~/Descargas` y `~/Downloads` y dice
lo que va a hacer antes de hacerlo. `eclipse-udriver instalar VVVV DDDD
FICHERO` lo copia a `/usr/lib/eclipse/udrivers/udrv-VVVV-DDDD`, crea su
servicio de eclipse-init (`udriver = pci-VVVV-DDDD@0`) y el bloque
`[driver:udrv-VVVV-DDDD]` (`instalado = si`, que va antes que los de serie)
en `/etc/eclipse/claves.d`; el panel añade `pci-VVVV-DDDD@0` al `udriver=`
de `rboot.conf`, y al reiniciar el núcleo le deja el dispositivo. QUITAR
DRIVER lo deshace. Cómo escribir uno: [README-drivers.md](README-drivers.md).

La página «Servicios» (bloque `tipo = servicios`) enseña los servicios de
eclipse-init: los ficheros de `/etc/eclipse/services` unidos a lo que init
dice de ellos (`/run/eclipse-init/services`), con su estado, desde cuándo y
si arrancan al iniciar. Filtra por escritorio, drivers o parados. «Al
arrancar: no» renombra `NOMBRE.service` a `NOMBRE.service.off`, y eclipse-init,
que solo carga los `*.service`, deja de verlo; init no cambia. Los
`esenciales` del bloque (la sesión, seatd, dbus, los montajes, la red) no se
apagan desde aquí. INICIAR, PARAR y REINICIAR se lo piden a init por su
directorio de control, como lunarmon, y VER REGISTRO abre su registro.
Formato en `tools/lunarbar/src/servicios.rs`.

La página «Aperturas» (bloque `tipo = aperturas`) dice con qué programa abre
lunarfile cada tipo de fichero: lo de serie (`open::BUILTIN`) cambiado por
`/etc/eclipse/openers`. Ofrece solo los programas de los `valores` del bloque
que la imagen trae; un tipo que abre otro programa (`.drv`, el instalador de
drivers) sale como fijo. Volver al programa de serie, o DE SERIE, quita su
línea del fichero, y el resto del fichero, comentarios incluidos, se queda
como estaba. Formato en `tools/lunarbar/src/aperturas.rs`.

La página «Identidad» (bloque `tipo = identidad`) es la de la propia
máquina, que tiene tres llaves en `~/.e-keys/` (carpeta 0700, cada semilla
en modo 0600, escrita en un fichero nuevo que luego se renombra;
`tools/lunarbar/src/llaves.rs`):

- La **raíz**, ML-DSA-87 (FIPS 204, la firma que pide CNSA 2.0): su semilla
  de 32 bytes va en `raiz.ml-dsa-87`, junto con la MAC de la primera
  tarjeta de red, y su clave pública en `raiz.ml-dsa-87.pub`. Es la
  identidad: solo avala a las otras dos y nunca sale a la red. La clave de
  antes, `ml-dsa-87`, pasa a ser la raíz al actualizar: mismo ID y mismo QR.
- La de **firma**, ML-DSA-87 (`firma.ml-dsa-87`): responde a los retos del
  faro.
- La de **cifrado**, ML-KEM-1024 (FIPS 203, semilla de 64 bytes en
  `cifrado.ml-kem-1024`): se crea y se avala ya, para un chat o envío de
  ficheros que aún no existe.

La raíz avala cada una con un **aval** (`firma.aval`, `cifrado.aval`): su
firma ML-DSA-87 sobre `eclipse-aval-1`, el uso, la serie, desde, hasta (90
días) y la clave pública. RENOVAR y ROTAR, pulsados dos veces, hacen la
llave con la serie siguiente; quien ya vio la serie 4 de una máquina no
vuelve a aceptar la 3, así que renovar revoca la anterior, y el ID y el QR
no cambian. Una máquina que nunca vio la 4 aceptaría la 3 hasta que caduque:
por eso caducan. Mientras la raíz está en el equipo, el panel y el faro
renuevan solas las que les quedan menos de 14 días. Con el reloj sin poner
(antes de 2026) no se rechaza nada por fecha, solo por serie.

Todo lo que se ve se calcula del SHA-384 de la clave pública de la raíz
(2592 bytes), que es lo que identifica a la máquina: el código `ECLIPSE2:`
lleva ese SHA-384 y dos bytes de comprobación en base32 (89 caracteres, QR
versión 4 de 33×33 con corrección M, dibujado con la misma celda y hueco
que los botones de las ventanas y los cuatro módulos de margen que pide la
norma); una letra mal copiada se rechaza. La huella son sus diez primeros
bytes (`XXXX-XXXX-XXXX-XXXX-XXXX`, 80 bits) y la firma, 48 barras, una por
byte, de `4 + 4·round(b/255·7)` px. EXPORTAR, pulsado dos veces, muestra la
semilla de la raíz como un código de 55 letras con comprobación; IMPORTAR
deja escribirlo (Intro dos veces) y devuelve la misma identidad, por ejemplo
después de reinstalar. APARTAR, solo después de EXPORTAR y pulsado dos
veces, borra la semilla de la raíz del equipo: la `.pub` y los avales se
quedan, el faro sigue respondiendo con la llave de firma hasta que caduque,
y para renovarla hay que volver a IMPORTAR la raíz (la página lo avisa
cuando faltan menos de 14 días). Si la MAC guardada no es la de esta
máquina (un disco clonado), la página lo avisa. Formato en
`tools/lunarbar/src/identidad.rs`.

Las máquinas Eclipse se encuentran en la red local con el faro
(`lunarpanel --faro`, servicio `faro.service`, `tools/lunarbar/src/faro.rs`).
Las claves ML-DSA-87 y sus firmas (4627 bytes) no caben en un paquete mDNS,
así que encontrar y probar son dos pasos:

1. Una máquina visible se anuncia por mDNS en 224.0.0.251:5353
   (`_eclipse._udp.local`) cada 30 s y cuando se lo preguntan, con el
   SHA-384 de su raíz, su nombre y el puerto TCP del reto (5380). El
   anuncio no va firmado: solo dice a quién preguntar.
2. Quien lo oye abre una conexión TCP a esa dirección y manda un reto de
   32 bytes al azar, y dice si ya tiene la raíz y qué serie de la llave de
   firma tiene. La máquina responde con su nombre, la clave pública de la
   raíz y el aval de su llave de firma si faltan, la serie, y la firma
   ML-DSA-87 de la llave de firma sobre el reto, el nombre, las direcciones
   de las dos y la serie. Solo se acepta si el SHA-384 de la raíz es el
   anunciado, la raíz avala la llave de firma, sus fechas valen y la firma
   vale. Como cada reto es nuevo, una respuesta copiada no sirve. La
   primera respuesta ocupa unos 14 KB; después, 4,6 KB. Una serie menor que
   la más alta vista de esa máquina (`~/.e-keys/series`) sale como revocada.

Cada 60 s se vuelve a retar a quien se sigue oyendo; una despedida (TTL 0)
solo hace retar en el acto, y quien no responde sale de la lista, como quien
no se prueba en 150 s. Límites: solo paquetes de las redes de esta máquina,
5 por segundo y dirección, 4 anuncios por paquete, un reto a la vez por
dirección y 8 en total, 2 s por reto, 64 máquinas; una máquina visible
responde como mucho 4 retos por dirección cada 10 s y solo dentro de su red.
Lo probado va a `/run/eclipse/faro`. «Visible en la red» (`visible = si` en
`/etc/eclipse/faro`) empieza apagado, se queda en la red donde se encendió
(`red = 192.168.1.0/24`) y sin red no se enciende. En «Máquinas cerca»,
Intro marca una máquina como conocida (`/etc/eclipse/conocidas`); otra
clave con el nombre de una conocida sale como impostora. Solo IPv4 por
ahora.

Un cambio queda en dorado hasta `Intro` o APLICAR; `Esc` o DESHACER lo
quita. Escribir busca entre todas las claves, en los dos idiomas.
`lunarpanel --dump RUTA:AnchoxAlto [grupo]` lo dibuja sin compositor.

## SSH (OpenSSH)

OpenSSH viene en la imagen (`openssh-client`, `openssh-server`) para hablar con
máquinas que no son Eclipse. `xtask/src/linux/ssh.rs` lo deja preparado:

- **Sesión postcuántica**: el intercambio de claves es solo
  `mlkem768x25519-sha256` (ML-KEM-768 + X25519) o `sntrup761x25519-sha512`,
  en el servidor y en el cliente. Un servidor que no los habla no conecta.
- **Cifrado AES-256-GCM** y ningún otro, el que OpenSSH y CNSA 2.0 comparten.
- **Solo llaves Ed25519, nunca contraseña**: `PasswordAuthentication no`,
  `KbdInteractiveAuthentication no`.
- **Servidor apagado por defecto**: `sshd.service.off`; se enciende en el
  panel, página Servicios. `eclipse-sshd` crea la llave de host Ed25519 la
  primera vez y arranca `sshd -f /etc/ssh/sshd_config.eclipse`, una
  configuración completa que nada más relaja.
- **Cliente**: `/etc/ssh/ssh_config.d/eclipse.conf`, incluido el primero
  desde `/etc/ssh/ssh_config`.
- **hunter**: `/etc/hunter/ports` espera sshd en el 22 y el faro en UDP 5353
  y TCP 5380, y `/etc/hunter/firewall` los deja escuchar.

- **Sin `sshd` falla**: `eclipse-sshd` sale con error si la imagen no lo
  trae, y la página Servicios lo da por abandonado; el motivo, en
  `/var/log/sshd.log`.
- **Sandbox**: antes de saber quién llama, `sshd` corre como el usuario
  `sshd` y con un filtro seccomp. Desde OpenSSH 10.4 no atiende a nadie si el
  núcleo no se lo pone; `seccomp-probe` dice si este lo hace.

OpenSSH no puede cumplir CNSA 2.0 (no tiene ML-KEM-1024, y su firma
postcuántica, desde la 10.6, es ML-DSA-44 con Ed25519, no ML-DSA-87): entre
máquinas Eclipse el canal es eshell.

## eshell (entre máquinas Eclipse, CNSA 2.0)

`eshell taller-rtx` abre una terminal en otra máquina Eclipse de la red;
`eshell taller-rtx -- df -h /` ejecuta una orden y devuelve su salida y su
código. Todo es CNSA 2.0: ML-KEM-1024 (tres encapsulados, uno efímero),
firmas ML-DSA-87 sobre la transcripción, HKDF-SHA-384 y AES-256-GCM con
clave nueva cada 1 GiB o 1 h. Protocolo y modelo de amenazas:
[eshell.md](eshell.md).

- **Quién entra**: solo una máquina **conocida** y marcada **ENTRA** en el
  panel, página Identidad › Máquinas cerca (`E` o clic en la casilla).
  Quitar la marca corta al momento sus sesiones abiertas.
- **A dónde se va**: el cliente solo llama a máquinas conocidas que el faro
  ha probado, y sigue solo si la otra es la huella que se pidió.
- **Servidor apagado por defecto**: `eshell.service.off`; se enciende en el
  panel, página Servicios. Escucha en TCP 5381 (`/etc/hunter/ports` lo
  espera).
- **Límites**: 10 s para el saludo, 2 saludos a la vez por dirección, 8
  sesiones, 2 por máquina, 30 min sin tráfico. `~.` tras Intro corta la
  sesión desde aquí.
- **Registro**: `/var/log/eshell.log`; `lunarmon` lo enseña en la pestaña
  ACCESOS (`lunarmon --accesos`) con las sesiones abiertas.
- **Pantalla**: `eshell --wayland taller-rtx` trae el escritorio de la otra
  en una ventana, con teclado y ratón (clic para prestar el teclado,
  Ctrl+Alt+Fin para devolverlo, F11 pantalla completa). Mismo permiso
  «puede entrar»; una Eclipse minimal contesta que no ofrece pantalla.
  Detalles: [eshell.md](eshell.md#la-pantalla-eshell---wayland).

## El panel y la estabilidad del sistema

El panel es `lunarbar`, un cliente Wayland nativo (wl_shm, sin GTK, sin GL),
así que no pasa por la ruta GL/GBM que en este hardware puede colgar el
sistema (ver la nota del wrapper `/usr/local/bin/labwc`). Lo supervisa
`eclipse-init`: si muere se relanza con *backoff* exponencial y la línea
`respawn:` de la consola dice cómo terminó (`exit N` / `signal N`).

## Diagnóstico

- `labwc` escribe en `/tmp/labwc.log` (destino de `labwc.service` y del
  wrapper).
- Cada servicio que muere aparece en la consola (`[eclipse-init] respawn:
  ... exited after ...`), y un cliente ausente lo anuncia su wrapper en el
  log y en `/dev/console` (`not installed`) antes de esperar 60 s.
- `lunarbg --dump /tmp/out.raw:1920x1080` y `lunarbg --bench` permiten
  comprobar el renderizador sin compositor.

Si el sistema se cuelga al arrancar la sesión y necesitas entrar sin
escritorio: cambia a otra consola virtual (`Ctrl+Alt+F2`) y detén el
compositor (`pkill labwc`; init lo relanzará, así que para dejarlo parado
borra `/etc/eclipse/services/labwc.service` o arranca con `desktop=xorg`).

## Personalización

- **Wallpaper**: `lunarbg` es procedural; `LUNARBG_STATIC=1`/`--static`
  desactiva la animación y `LUNARBG_FPS`/`--fps` cambia la cadencia (edita
  el wrapper `/usr/local/bin/eclipse-lunarbg` o la escena en
  `tools/lunarbg/src/scene.rs`). El PNG de
  `/usr/share/backgrounds/eclipse/eclipse-night.png` se regenera fuera de
  un build completo con `cargo test -p xtask dump_wallpaper -- --ignored`.
- **Apariencia completa**: `eclipse-look tecno|eclipse|kde|win11` (ver arriba).
- **Retoques sin reconstruir**: labwc lee
  `~/.config/labwc/themerc-override` **encima** del tema, así que ahí puedes
  cambiar colores, bordes o sombras sin tocar el tema ni el build; `xtask` no
  crea ni pisa ese fichero. Recarga con `labwc --reconfigure`.
- **Temas de terceros**: cualquier tema de Openbox 3.6 (los de box-look.org,
  Kaunas, Fluent...) vale tal cual: copia su carpeta a
  `/usr/share/themes/<Nombre>/openbox-3/` y pon ese nombre en el `<name>` de
  `rc.xml`. Ten en cuenta que `eclipse-look` reescribe esa línea, así que un
  cambio de apariencia te lo sobreescribe.
- **Colores del tema**: edita el `themerc` de la apariencia activa
  (`/usr/share/themes/{Tecno-Dark,Win11-Dark,Breeze-Dark,Eclipse-Dark}/openbox-3/themerc`)
  y ejecuta la acción «Recargar labwc» del menú (o `labwc --reconfigure`).
- **Panel**: `lunarbar` no tiene fichero de configuración; su paleta y su
  disposición salen de `/etc/eclipse/look` (`ECLIPSE_LOOK=` lo pisa para una
  ejecución suelta) y el resto de los cambios van en
  `tools/lunarbar/src/` (`draw.rs` para el aspecto, `apps.rs` para el menú)
  y `pkill lunarbar` lo relanza vía init con el nuevo binario.

Ten en cuenta que los archivos bajo `/root/.config` y `/usr/share` los
escribe `xtask` al construir el rootfs: los cambios persistentes deben
hacerse en `xtask/src/linux/desktop.rs`.

## Elegir la sesión: labwc, Xorg o Helios

Eclipse trae tres sesiones de escritorio y `eclipse-init` (PID 1) arranca solo
una, según este orden (gana el primero que aparezca):

1. **Argumento de arranque** `desktop=<labwc|xorg>` en la cmdline del kernel
   (`/proc/cmdline`). Es lo que usa `make qemu`, que fija `desktop=labwc` por
   defecto (`desktop=none` con `VARIANT=minimal`). Para la sesión Xorg
   (framebuffer/`fbdev` sobre `/dev/fb0`): `make qemu DESKTOP=xorg`.
2. **Fichero** `/etc/eclipse/desktop` (primer token): override persistente por
   instalación que puedes editar. Se instala con el valor `labwc`.
3. Por defecto: **labwc**.

Como el hardware real arranca con la cmdline instalada (sin `desktop=`), cae al
fichero `/etc/eclipse/desktop` y usa **labwc**; `make qemu` también, salvo que
se le pase `DESKTOP=`. Los
servicios de cada sesión llevan una etiqueta `desktop =` en su
`*.service` (`/etc/eclipse/services/`): `seatd`/`labwc` son `desktop = labwc`,
`xorg` es `desktop = xorg`, y los servicios sin etiqueta (p. ej. `network`)
arrancan siempre.

### La sesión de Helios (`desktop=helios`), y la red que la sujeta

**Helios es la tercera sesión**, a elegir junto a labwc y X11; lo pidió
Moebius el 27-dic. **labwc sigue siendo la de por defecto.** Se prueba con
`desktop=helios` en la cmdline, que **se deshace reiniciando** sin tocar el
disco; `/etc/eclipse/desktop` la haría persistente.

Un compositor que no arranca deja la máquina **sin pantalla**, así que la
sesión no lanza Helios a secas: `/usr/local/bin/eclipse-helios-sesion` arranca
`heliosc --sesion` y **espera a que Helios diga que ha PINTADO** (el fichero
`/run/helios-vivo`, que escribe él mismo tras su primer cuadro). Si en diez
segundos no está —Helios murió, se colgó, o arrancó y nunca dibujó—, lo mata y
**`exec`uta labwc en su lugar**, dejando dicho por qué en
`/tmp/helios-sesion.log`. Morir es el caso fácil; **colgarse es el que
costaría un reinicio a oscuras**, y los cuatro casos se prueban en el xtask
corriendo el envoltorio de verdad contra un `heliosc` de mentira.

Un servicio puede ser **de varias sesiones**: `desktop = labwc,helios` (coma o
espacio). Así `heliosd` contesta a Super+H en las dos sin duplicar el fichero.
Bajo Helios **todavía no** arrancan `lunarbg` ni `lunarbar`: les falta
`wlr-foreign-toplevel`.

#### Qué hace `heliosc --sesion`

El mismo servidor Wayland del compositor anidado, con la pantalla, el teclado
y el ratón de la máquina debajo en vez de una ventana:

- **El asiento, por libseat** (`seatd`, el mismo que usa labwc; por eso el
  servicio lleva `requires = seatd` y espera a `/run/seatd.sock`). Es libseat
  quien le da la tarjeta, así que no hace falta ser root para el DRM.
- **La pantalla, por DRM/KMS**: `/dev/dri/card0` (`HELIOSC_TARJETA_DRM` la
  cambia), el primer conector **con algo enchufado**, el modo que el monitor
  prefiere y, si no declara ninguno, el mayor por área y refresco. El cuadro
  se vuelca a un *dumb buffer* fila a fila **al `pitch` de la tarjeta**, que
  no es el ancho por cuatro.
- **Teclado y ratón, por libinput**. Si libinput no abre, lo dice y **la
  sesión sigue**: una pantalla sin teclado se arregla por ssh; una máquina sin
  pantalla, no. El puntero lo mueve Helios y nunca se sale del modo.
- **Las dos teclas suyas valen igual**: Super+Enter abre un terminal y
  Super+espacio el cajetín, aquí sin necesidad de pedirle nada a nadie, porque
  debajo no hay otro compositor que las conteste antes.
- **Cada cuadro pide un pase de página** (`page_flip`), y si la tarjeta lo
  rechaza, un modeset por cuadro, diciéndolo una vez. No es un adorno:
  **escribir el buffer mapeado no pinta nada**, porque el KMS de Eclipse
  presenta en `SETCRTC` y en `PAGE_FLIP` y copia el framebuffer entonces.
  Medido en QEMU: sin esto la pantalla se quedaba en el primer cuadro (negro)
  mientras Helios decía que pintaba.
- **Tras el primer cuadro escribe `/run/helios-vivo`** (`HELIOS_VIVO` lo
  mueve). Es lo único que distingue «Helios pinta» de «Helios arrancó», y es
  lo que mira el envoltorio.
- No va al ritmo del monitor (decisión suya): el bucle espera como mucho 16 ms
  y repinta, pase algo o no.

**Probado en QEMU, sobre el KMS emulado** (27-dic): `heliosc --sesion` abre
`/dev/dri/card0`, elige el conector y el modo (1920x1080), hace el modeset y
dice «primer cuadro pintado»; el kernel registra su scanout; **`lunarbg` se
conecta a Helios como compositor de la sesión** (layer-shell, un output) y
**su fondo sale en la pantalla del invitado**. Lo que ahí no se puede probar
es la vuelta a labwc, porque labwc no viaja en la imagen `minimal`; eso lo
prueba el xtask ejecutando el envoltorio de verdad. En este contenedor, sin
QEMU, no hay `/dev/dri` ninguno, así que los tests cubren cada decisión (qué
conector, qué modo, dónde cae una fila de píxeles, el nombre de la marca).

`heliosc` se instala en la imagen construido con `--features sesion`, para el
mismo triple gnu que `helios`: con `sesion` enlaza DRM, libinput, libseat y
udev, que son C, así que tampoco puede ser el musl estático. Si su compilación
falla, el xtask avisa e instala el resto: `desktop=helios` cae entonces a labwc
en la primera cuenta atrás.

`make vbox` arranca la **misma** sesión live que `make qemu` (`desktop=labwc`,
initramfs con Mesa/labwc). El ISO (`make iso` / `./scripts/vbox-eclipse.sh --iso`)
es el instalador: cmdline `desktop=none` y SFS sin escritorio, así que
`eclipse-init` deja la consola y no lanza el compositor. Tras `install-eclipse`,
`./scripts/vbox-eclipse.sh --disk-only` arranca labwc desde el VDI instalado.


### Juegos: la escena nombra uno y las reglas las trae Helios

Lo pidió Moebius el 28-dic, en su lista: «juegos sencillos (tres en raya,
buscaminas)». La forma es `juego`, y lleva un campo `juego` que dice **cuál**,
de una lista cerrada (`tres-en-raya`, `buscaminas`) que en el esquema es un
`enum`: el modelo elige uno y no puede inventarse «ajedrez».

**El modelo no escribe las reglas.** De quién es el turno, qué es tres en
línea, cuántas minas toca una casilla y qué pasa al destapar una vacía no son
un dibujo, y un modelo que lo escribiera lo escribiría mal una de cada tres
veces. Es la misma decisión que con las medidas (`fps`, `cpu`, `mem`): la
escena **nombra** y Helios **sabe**. El modelo decide dónde va el tablero, de
qué tamaño, de qué color y qué dice alrededor, que es lo que sabe hacer.

- Las reglas viven en `src/juego.rs`, sin un pixel ni una línea de Wayland, y
  por eso se prueban enteras sin pantalla.
- **La primera casilla de un buscaminas nunca es una mina**, ni toca ninguna:
  las minas se siembran en la primera pulsación, no al abrir la ventana.
  Perder en el primer clic no es un juego, es una moneda.
- **Un tablero es lo único de una escena en lo que importa dónde se pulsa**, y
  no sólo qué se pulsa: una tecla hace lo mismo se le dé en una esquina o en el
  centro, y una casilla no. Por eso la pulsación de un juego no es una `accion`
  más — ninguna de la lista cerrada podría decir «juega en la casilla de abajo
  a la derecha».
- El tablero queda **cuadrado dentro de su caja**: en una que no lo sea se
  centra en vez de estirarse. La cuenta de la rejilla (`juego::rejilla`) es
  **una sola**, compartida por el que pinta y el que decide la casilla: con una
  copia en cada sitio, el juego se pintaría en un sitio y se jugaría en otro.
- **El nombre del tablero es un hueco**: `{tablero}` en cualquier texto es el
  marcador — de quién es el turno, cuántas casillas faltan, quién ganó. Un
  marcador es texto, así que su sitio es un texto de al lado y no otra forma.
- **Un `borra` apuntado al tablero empieza otra partida**, que es lo que esa
  palabra quiere decir de un juego y el único botón que un juego acabado
  necesita.
- En buscaminas el marcador dice **lo que falta por destapar**, no «las minas
  que quedan»: ese contador de toda la vida baja al poner una bandera, y aquí
  no hay banderas, así que marcaría diez durante casi toda la partida.
- Las piezas son discos y aspas, no letras: una «X» de la fuente a tamaño de
  casilla sale con el hueco de la línea base encima y debajo, y centrarla sería
  medir la fuente.
- Una partida **empieza de cero al reabrir la ventana**: lo que la memoria
  guarda son los campos, y un tablero a medias no es un campo.
- Un juego cuyo nombre este cliente no conozca deja su hueco marcado y nada
  más, como una lista que no se pudo leer: es un `helios` viejo contra un
  `heliosd` más nuevo.

Pong queda fuera de esta tanda: necesita movimiento continuo, que es el cuarto
caso de la ventana (ni quieta, ni animada por `t`, ni un reloj).

### Ventanas que se hablan: los canales

Lo octavo de la lista de Moebius (28-dic). Hasta aquí cada ventana de Helios
era un mundo cerrado: su escena, sus campos y nada más. **Un canal es un
nombre y un texto.** Una ventana dice «lo que guarda este campo sale por el
canal *cuenta*» y otra dice «esto escucha el canal *cuenta*». Ni una conoce a
la otra, ni hay que arrancarlas en un orden: las dos conocen un nombre, que es
lo único que el modelo tiene que acertar.

- Un `campo` con `canal` **habla en los dos sentidos**: lo que guarda sale, y
  lo que llega entra. El mismo canal en dos ventanas las mantiene diciendo lo
  mismo. **Lo que llega no se vuelve a publicar**, o las dos se estarían
  rebotando el mismo texto para siempre.
- Forma nueva **`traza`**: dibuja los números que llegan por su `canal`, como
  una `grafica` dibuja una medida de Helios. Son **dos formas y no una bandera
  en `grafica`** justo para que el esquema siga siendo total: una gráfica no
  puede salir sin su serie ni una traza sin su canal, y la gramática es lo que
  hace imposible olvidar cualquiera de las dos.
- **Un canal es un fichero en `$XDG_RUNTIME_DIR/helios-canales/`**, que es
  tmpfs (esto no toca el disco) y se vacía al cerrar la sesión. Un socket
  exigiría que una ventana fuese el servidor y la otra la encontrase, y un
  demonio que repartiera sería un tercer proceso que puede estar caído justo
  cuando abres la ventana. Con un fichero, el orden da igual, lo último dicho
  sigue ahí para quien abra después, y no hay nada que arrancar.
  `HELIOS_CANALES` lo cambia de sitio.
- **Se escribe por `rename`**, que es atómico: sin eso, el que escucha puede
  leer justo a la mitad de una escritura y enseñar medio texto.
- **El nombre de un canal nunca es una ruta.** Lo escribe el modelo, y un canal
  llamado `../../etc/passwd` escribiría donde no debe. Letras, números, `-` y
  `_`, y en minúsculas, así que «La Cuenta» y «la-cuenta» son el mismo canal:
  dos ventanas tienen que acertar el mismo nombre.
- **Una ventana recién abierta no dice nada** hasta que alguien la usa: si
  anunciara su valor inicial, pisaría lo que otra hubiera dicho antes. Lo que
  ya hay en el canal le llega en la primera vuelta del bucle.
- **Publicar lo hace la ventana, no el estado**, como escribir un fichero: el
  estado es puro, y lo que puede fallar se dice en el log sin romper nada.
  Escuchar sí es del estado, como ya lo era un `relee`.
- Es un `stat` por canal y por vuelta: en una vuelta en la que nadie dijo nada,
  no se lee ni un byte. Una escena sin canales no se despierta nunca por esto.
