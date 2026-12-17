# Eclipse OS labwc desktop

[Español](README-desktop.md) · **English**

Eclipse OS ships out of the box with a Wayland desktop session based on
**labwc** (wlroots; software pixman renderer, or GLES2/zink with a GPU, see
[README-drm.md](README-drm.en.md)), with **four interchangeable looks** on top of
exactly the same native pieces: `tecno` (the one the image ships with),
Eclipse's original violet look, KDE Plasma's and Windows 11's. The wallpaper is
always **lunarbg**, the panel is always **lunarbar** and the launcher is always
**lunarrun**; what changes is the palette and the layout.

## The looks

They are picked with `eclipse-look` and stored in `/etc/eclipse/look` (`look=`
on the cmdline wins if present). `eclipse-init` applies it at boot, just as it
does with the language and the time zone.

```sh
eclipse-look            # prints the current one
eclipse-look tecno      # "Orbital HUD" instrument panel (default under labwc)
eclipse-look eclipse    # the original violet one
eclipse-look kde        # KDE Breeze Dark
eclipse-look win11      # Windows 11
```

| | `tecno` (default) | `eclipse` | `kde` | `win11` |
|---|---|---|---|---|
| Window theme | `Tecno-Dark` (#0a1423, cyan accent #38e1ff, gold #f2c14e when pressed) | `Eclipse-Dark` (violet) | `Breeze-Dark` (#31363b, accent #3daee9) | `Win11-Dark` (#202020, accent #0078d4) |
| Panel | two 34 px bars, square plates with a fillet; on top the desktops 01–04 and the focused window centred, with segmented `CPU`/`MEM`, `NET` and `TEMP` in gold; gold corner brackets on menus | two 34 px bars (info on top, tasks at the bottom) | one 44 px bottom bar, Plasma-style | one 48 px bottom bar, **centred buttons**, translucent |
| Clock | at the bottom, big and bold (10x20); date on top | one line at the bottom, date on top | two lines, time over date | two lines, time over date |
| Terminal | tecno palette (gold as yellow) | violet palette | Breeze palette (Konsole) | Campbell palette (Windows Terminal) |
| Wallpaper | golden eclipse on black with a greenish halo, thin rings and the caption `ECLIPSE · SYSTEM · KERNEL · ZCORE` | animated cosmos with stars, grid and a text ring | animated cosmos | animated cosmos |
| Files | straight lunarfile, upper-case columns and gold folders | violet palette | Breeze palette | Windows 11 palette |
| Launcher | in the top third, straight, with gold corner brackets | in the top third | in the top third | Start menu above the bar |

`tecno` is the "Orbital HUD" look from the mock-up Moebius picked (see
[img/tecno-orbital-hud.png](img/tecno-orbital-hud.png)): space black,
instrumentation cyan `#38e1ff`, fillet `#1d3550` and the gold `#f2c14e` of
lunarbg's crescent to mark what has focus.

The `abyss` look and the Abyss session are gone: the `desktop/` submodule was
removed and labwc is the only Wayland desktop. A `look=abyss` left in
`/etc/eclipse/look` falls back to `tecno`.

Changing the look rewrites the theme's `<name>` in `rc.xml` (and the title font:
`DejaVu Sans Mono` in `tecno`, `DejaVu Sans` in the rest), copies the matching
foot palette and restarts the panel and the wallpaper (init relaunches them at
once; both read `/etc/eclipse/look` at start-up); `labwc --reconfigure` reloads
the theme without closing the session.

**Shadows**: the `themerc` files ask for a shadow under windows
(`window.active.shadow.size`/`.color`), which labwc really draws since 0.8. An
older version ignores keys it does not know, so nothing breaks where there is no
support. This is a real compositor shadow; what there is not is blur.

**Translucency**: in `win11` the bar is drawn on an 85 % ARGB buffer and the
launcher menu at 92 %, so the wallpaper shows through. It is **flat**
translucency: Windows' acrylic and Mica blur what is behind the surface and
labwc cannot blur, so there is no frosted effect. No Microsoft font, icon or
wallpaper is distributed: everything is drawn with our own colours.

## What CANNOT be brought over from KDE

Plasma cannot run here, and it is worth knowing why before trying:
`plasmashell`, `kded`, `krunner` and the polkit-kde agent are **D-Bus** services
from top to bottom. That is no longer the obstacle — there is now a real session
bus listening on `DBUS_SESSION_BUS_ADDRESS`, see [README-dbus.md](README-dbus.en.md)
— but there is still no Qt or KF6 in the image, nor polkit, nor logind (seatd is
used). What is recreated is the experience: theme, shortcuts, panel and
launcher, with Eclipse's native pieces.

The Qt variables (`QT_QPA_PLATFORM=wayland;xcb`, `QT_AUTO_SCREEN_SCALE_FACTOR`,
and `QT_QUICK_BACKEND=software` in the pixman session) are set, for the day a
Qt app is installed. `QT_QPA_PLATFORMTHEME=kde` and `XDG_CURRENT_DESKTOP=KDE`,
which every "KDE on labwc" recipe recommends, are deliberately **not** set: the
first needs the plasma-integration plugin and the second makes the portals and
GTK look for a KDE session that does not exist. `XDG_CURRENT_DESKTOP` says what
this session really is, `labwc:wlroots`.

All the configuration is generated by `xtask` when building the rootfs
(`xtask/src/linux/desktop.rs`), so it is there from the first boot with no
manual steps.

## Components

| Piece | Generated file | What it does |
|---|---|---|
| **lunarbg** | `/bin/lunarbg` | Eclipse OS's **animated** wallpaper client (`tools/lunarbg`, static Rust). It recreates the wallpaper of eclipse-old's original smithay compositor: a central golden crescent, a "ECLIPSE-SYSTEM-KERNEL…" text ring orbiting, three tech arcs spinning at different speeds, pulsing rings and technical ticks, over a cosmic base with stars and a 48 px grid. It draws procedurally at native resolution through wlr-layer-shell + wl_shm (no images, no gdk-pixbuf), rendering with *scanline spans* (~2 ms/frame at 1080p) and only redrawing/damaging the logo region each frame. The animation targets 24 fps (`--fps`/`LUNARBG_FPS=1..60`) but **every commit is paced by the compositor's frame callback**: it never renders ahead of what the compositor composites (on slow stacks it degrades by itself, and with the wallpaper covered it drops to 1 Hz). It supports HiDPI (`wl_output.scale` + `set_buffer_scale`), multi-monitor with the physical aspect per output, `--output NAME` to paint specific outputs, pause/resume with `SIGUSR1` and clean exit on `SIGTERM`. `--static`/`LUNARBG_STATIC=1` disables the animation; debugging: `--dump /tmp/out.raw:1920x1080` (+`--dump-ms N`) and `--bench` to time the renderer. `lunarbg --help` lists everything. |
| Static wallpaper | `/usr/share/backgrounds/eclipse/eclipse-night.png` | The same scene, rendered to PNG at build time (our own encoder, no dependencies). No session component uses it today (swaybg is not part of it); it is kept as a fallback image for anyone who wants a static wallpaper. |
| Window themes | `/usr/share/themes/{Tecno-Dark,Win11-Dark,Breeze-Dark,Eclipse-Dark}/openbox-3/themerc` | The four openbox-3 themes labwc applies to window borders, menus and OSD. `eclipse-look` picks which one `rc.xml` names. |
| labwc config | `/root/.config/labwc/rc.xml` | The active look's theme (`Tecno-Dark` out of the box), rounded corners, 4 desktops and the KDE/Windows shortcuts. |
| Desktop menu | `/root/.config/labwc/menu.xml` | Right click on the wallpaper: terminal, editor, monitor, reload and log out. |
| Session environment | `/root/.config/labwc/environment` | Adwaita cursor and `GTK_THEME=Adwaita:dark`. |
| **lunarrun** | `/bin/lunarrun` | A KRunner-style launcher (`tools/lunarbar`, it shares a library with the panel). A centred overlay on wlr-layer-shell: type to filter the installed applications (accent-insensitive), ↑/↓ or Tab to pick, Enter to launch, Esc or click outside to close. A word that resolves in `$PATH` shows up as "run command", so `Alt+Space top` works as in KRunner. `lunarrun --toggle-desktop` is KDE's Super+D: it minimises every window through wlr-foreign-toplevel-management, or restores them if they already were. `--dump PATH:WidthxHeight` draws it to an ARGB8888 file without a compositor. Launched by `eclipse-run` and `eclipse-showdesktop`. |
| **lunarbar** | `/bin/lunarbar` | Eclipse OS's own panel (`tools/lunarbar`, static Rust, wlr-layer-shell + wl_shm, no GTK or GL): one bottom bar per output in `win11`/`kde` (two in `eclipse`) with launcher, task bar, clock, volume, keyboard, the hunter shield and power off, plus popups (application menu, hunter menu: modes, alerts, scan and hardening; see `docs/hunter-security.md`) and tooltips. Translated (`i18n.rs`). |
| Autostart | *(absent on purpose)* | labwc runs `sh ~/.config/labwc/autostart` with a double `fork`, and that `ash` crashed with SIGSEGV on this kernel (musl mallocng). Instead, `eclipse-init` starts the wallpaper and the panel as **services** (`/etc/eclipse/services/{lunarbg,lunarbar}.service`, with `after = labwc` and `wait_socket` on `wayland-0`) through the wrappers `/usr/local/bin/eclipse-lunarbg` and `eclipse-lunarbar`, which in turn wait for the `wayland-*` socket. `~/.config/labwc/autostart.README` explains this on the installed system. |
| GTK 3/4 | `/root/.config/gtk-{3.0,4.0}/settings.ini` | Dark mode by default for GTK applications. |
| Terminal | `/root/.config/foot/foot.ini` (+ `foot.win11.ini`, `foot.kde.ini`, `foot.eclipse.ini`) | A palette matching the active look; `eclipse-look` copies the right one over `foot.ini`. |
| Launcher (shell) | `/usr/local/bin/labwc` | Hardened labwc wrapper. Both interactive shells (`login` clears the environment) and `eclipse-init` use it, so both go through the same renderer selection and environment variables. |

## Runtime packages

The kernel does not include the Wayland binaries; they come from the Ubuntu
26.10 packages the build installs into the desktop variant. They are all
optional — the session degrades gracefully if one is missing:

```sh
apt-get install labwc seatd foot wayland-protocols fonts-dejavu adwaita-icon-theme
apt-get install libsdl2-2.0-0 libsdl3-0 libsdl1.2debian libsdl2-image-2.0-0 libsdl2-ttf-2.0-0 libsdl2-mixer-2.0-0 libsdl2-net-2.0-0 libpng16-16t64 libfluidsynth3 libdecor-0-0   # SDL runtime
```

With `cargo xtask image` these packages are already installed on their own (see
`DESKTOP_UBUNTU` in `xtask/src/linux/apt_rootfs.rs`; with `ECLIPSE_PKG=apk`,
`DEFAULT_PACKAGES` in `xtask/src/linux/xorg.rs`): `labwc` pulls in its runtime
closure (wlroots, wayland libs, libinput, pixman, libxkbcommon), `seatd` provides
`libseat.so` and the `seatd` daemon, and `foot` is the terminal.

- `labwc` — the compositor.
- `seatd` — the seat manager; it runs as a **daemon** (an init service, socket
  `/run/seatd.sock`, which `labwc.service` waits on). The wrapper sets
  `LIBSEAT_BACKEND=seatd` (with `:=`, so it can be overridden).
- `lunarbg` and `lunarbar` — wallpaper and panel, included in the rootfs (they
  are not external packages); neither `swaybg` nor `waybar` is needed.
- `foot` — Wayland terminal.
- `fonts-dejavu` — the typeface used by the theme, panel and menus.
- `adwaita-icon-theme` — cursor and icon theme (without it the pointer is not
  visible with a software cursor).

## Xwayland (X11 applications)

labwc can run **legacy X11** applications inside the Wayland session through
**Xwayland**, a rootless X server. Eclipse starts it *with the compositor*, not
on demand: the `rc.xml` the build generates sets
`<core><xwaylandPersistence>yes</xwaylandPersistence></core>` (labwc >= 0.7.3).
Lazy start was ruled out because its failure was not loud — labwc listens on the
socket and **parks** the client waiting for a server that never finished
starting, so an X11 app hung forever instead of failing. It is enabled out of
the box:

- The `Xwayland` binary is installed with the rest of the stack (the `xwayland`
  package in `DESKTOP_UBUNTU`, `xtask/src/linux/apt_rootfs.rs`) and ships both
  to the installed system and to the live/QEMU initramfs (`usr/bin` is in
  `LIVE_TREES`). The build checks for it and warns **loudly** if it is missing.
- The packaged labwc has the support compiled in; with `xwaylandPersistence` the
  server is already up when the session starts, and labwc exports the real
  display number to its children (which is why a terminal in the session
  inherits `DISPLAY` without anyone setting it by hand).
- `DISPLAY=:0` is set in the session environment (`CHILD_ENV` in
  `tools/eclipse-init/src/main.rs`, mirrored in labwc's `environment`), so an X11
  app launched by hand from a `foot` terminal finds the server. With a single
  compositor and no other X server, that display is always `:0`.

Native Wayland clients (foot, lunarbg, lunarbar) ignore `DISPLAY`, and the
GTK/Qt toolkits still prefer Wayland because `WAYLAND_DISPLAY` is present — so
setting `DISPLAY` does not change their behaviour; it only gives X11-only apps a
server to connect to.

Checking that it works from a terminal in the session:

```sh
echo $DISPLAY          # -> :0
glxgears               # GL gears (via Xwayland + nouveau hardware GL)
xterm                  # a classic X11 terminal inside the Wayland desktop
```

If an X11 app fails with "can't open display" even with `DISPLAY=:0`, look in
the build output for the `Xorg stack: Xwayland present …` line: if it says it is
missing, the build could not download the `xwayland` package (most commonly, no
network while building the image) and you need to rebuild with network access or
run `apt-get install xwayland` once.

## SDL (SDL 1.2 / SDL2 / SDL3)

The session ships the **SDL** runtime (`libsdl2-2.0-0`, `libsdl3-0`,
`libsdl1.2debian`, `libsdl2-image`, `-ttf`, `-mixer`, `-net`, `libpng16`,
`libfluidsynth3`, `libdecor-0-0`; see `DESKTOP_UBUNTU` in
`xtask/src/linux/apt_rootfs.rs`) and an **environment policy** that picks SDL's
video backend and *render driver* to match the compositor's renderer. Without
it, SDL2 always took X11 (it picks X11 as soon as `DISPLAY` is set, and here it
is: `:0`), that is, everything went through Xwayland, and Mesa decided the
renderer blindly.

The policy is asserted in the same four places as the wlroots renderer policy,
so that an SDL app launched from a shell and one launched by init render through
the same stack: the `/usr/local/bin/labwc` wrapper, `/etc/profile`,
`~/.config/labwc/environment` (only the static half) and `eclipse-init`
(`push_sdl_render_env`). An `xtask` test
(`sdl_policy_is_consistent_across_wrapper_profile_and_environment`) checks that
the generated copies do not drift apart.

| Session | `WLR_RENDERER` | `SDL_RENDER_DRIVER` | `SDL_FRAMEBUFFER_ACCELERATION` | What SDL does |
|---|---|---|---|---|
| pixman (default without a GPU) | `pixman` | `software` | `0` | Rasterises on the CPU. **SDL3** presents through `wl_shm`, without touching GL (the same path as foot/lunarbg). **SDL2** has no shm framebuffer on Wayland and presents through EGL, which `LIBGL_ALWAYS_SOFTWARE=1` leaves on llvmpipe. |
| gles2 (`nvidia.wlr_gles2`, or `renderer=gl-sw`/`GL=1` in QEMU) | `gles2` | `opengles2` | `opengles2` | GLES2 renderer on the same GL stack as the compositor: zink+NVK on hardware, llvmpipe in software. |
| vulkan (`nvidia.wlr_vulkan`) | `vulkan` | `opengles2` | `opengles2` | Same as gles2: SDL2 has no Vulkan renderer, and GLES2 ends up on zink+NVK. The compositor (not its clients) uses wlroots' native Vulkan renderer on NVK; see "The native Vulkan renderer" below. |

Independent of the renderer, in every session:

- `SDL_VIDEODRIVER=wayland,x11` (SDL2) and `SDL_VIDEO_DRIVER=wayland,x11`
  (SDL3): native Wayland first, X11 as fallback. The list also serves the
  `desktop=xorg` session (without `WAYLAND_DISPLAY`, SDL falls back to X11 on
  its own). The comma syntax needs SDL >= 2.24 (Ubuntu 26.10 ships 2.30+).
- `SDL_AUDIODRIVER=pulseaudio,alsa` / `SDL_AUDIO_DRIVER=pulseaudio,alsa`: SDL
  talks to PulseAudio directly, and falls back to ALSA (which
  `/etc/asound.conf` also routes through PulseAudio) when no daemon answers
  ([README-audio.md](README-audio.md)). Through the ALSA pulse plugin a game
  (ET: Legacy) re-created its stream on every underrun, ~100 times a second,
  and filled `/tmp/pulseaudio.log` with 33 MB a minute. `PULSE_SERVER` points to
  `unix:/run/pulse/native` for those that speak libpulse.
- Decorations: labwc offers server-side decoration through `xdg-decoration`,
  which SDL prefers; `libdecor` stays as the client-side fallback.

Every variable is set with `:=` in the wrapper, so an override from whoever
launches wins (e.g. `SDL_RENDER_DRIVER=opengles2 my-game` to force the GL path
for one client in the pixman session).

**Checking that it works** from a terminal in the session (or from the desktop
menu, entries "SDL2 test (renderer)" and "SDL3 test (wl_shm)"):

```sh
eclipse-sdl-probe                    # SDL2 + SDL_Renderer: expect 'video driver in use: wayland'
eclipse-sdl-probe --sdl3 --surface   #   and "renderer 'software'" on pixman / 'opengles2' on gles2
```

`eclipse-sdl-probe` (`tools/eclipse-sdl-probe`) opens the installed libSDL with
`dlopen`, prints the version, the compiled-in backends, the backend and renderer
in use, and measures the fps of a simple animation; it exits with
`SDLPROBE: FAIL ...` and code 1 if something fails. A
`video driver in use: x11` with `WAYLAND_DISPLAY` present means something
overrode `SDL_VIDEODRIVER`.

## The native Vulkan renderer (`nvidia.wlr_vulkan`)

The default GPU session is **GLES2 on zink+NVK**: the compositor asks Mesa for
GL, Mesa translates it to Vulkan with zink and NVK runs it on the card. With
`nvidia.wlr_vulkan` the compositor skips zink and uses **wlroots' native Vulkan
renderer**, which talks Vulkan directly to NVK. GL clients stay on zink+NVK in
both cases.

### What wlroots really requires

`vulkan_find_phdev` and `vulkan_device_create` (`render/vulkan/`) ask for four
things, and none of them is a semaphore:

1. A Vulkan 1.1 instance and a physical device with `apiVersion` >= 1.1.
2. A physical device with **`VK_EXT_physical_device_drm`** whose
   `primaryMajor:primaryMinor` **or** `renderMajor:renderMinor` pair **equals
   the `st_rdev` of the DRM fd wlroots opened** — that is, `/dev/dri/card0`'s,
   because that is what `WLR_DRM_DEVICES` says. It is the only requirement the
   GLES2 path does not have, and the one that produces the only error line
   wlroots prints when something in the enumeration fails: `Could not match drm
   and vulkan device`.
3. Five device extensions: `VK_KHR_external_memory_fd`,
   `VK_KHR_image_format_list`, `VK_EXT_external_memory_dma_buf`,
   `VK_EXT_queue_family_foreign` and `VK_EXT_image_drm_format_modifier`.
4. A queue with `VK_QUEUE_GRAPHICS_BIT`.

**The blocker that shelved this hatch no longer exists.** It was shelved because
`vkCreateSemaphore` returned `ERROR_INVALID_EXTERNAL_HANDLE`: wlroots asked for
an **external, exportable** semaphore (`VK_KHR_external_semaphore_fd`, for
interoperability with implicit synchronisation) that NVK did not export over our
syncobj uAPI. wlroots' Vulkan renderer **no longer creates a single semaphore**:
it waits on a plain `VkFence` with `vkWaitForFences`. So that reason expired,
and on top of that this tree's syncobj uAPI has grown since then
(`DRM_CAP_SYNCOBJ` / `DRM_CAP_SYNCOBJ_TIMELINE`, `SYNCOBJ_HANDLE_TO_FD` /
`FD_TO_HANDLE` with `EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE`, `SYNCOBJ_EVENTFD`).
The other two consequences seen back then are also covered: `MAX_CHANNELS` went
from 16 to 64 and `MAX_CTX` from 8 to 32, which is what turned an enumeration
burst into `CHANNEL_ALLOC -> EBUSY`.

### The ladder, and why trying the hatch is now free

wlroots **does not fall back from one renderer to another by itself**: if the
one you ask for does not start, it exits with `unable to create renderer`. The
whole ladder is set up by the `/usr/local/bin/labwc` wrapper, two attempts per
rung:

```
vulkan  ->  gles2 (zink+NVK)  ->  pixman (CPU)
```

The middle rung is what makes the hatch cheap: before, asking for
`nvidia.wlr_vulkan` and having wlroots reject it cost the **entire GPU session**
and left the desktop painted by the CPU. `/run/labwc-renderer-fallback` — which
is how `eclipse-firefox` learns that this session has no GPU path — is written
**only** if pixman is reached.

### The preflight: `/tmp/labwc-vulkan-preflight.log`

Only in this session, and **before** the first attempt, the wrapper records the
inputs to requirements 2 and 3, because wlroots sums them all up in a single
line:

- the ICD the loader is pinned to (`VK_DRIVER_FILES`);
- the `major:minor` of `/dev/dri/card0` and `/dev/dri/renderD128`;
- what `vulkaninfo` says about `primaryMajor/Minor`, `renderMajor/Minor`, the
  device name and the five extensions.

Read it by comparing by eye: if the pair NVK publishes for the card is **not**
`card0`'s `major:minor`, the failure is the matching (requirement 2) and not the
driver. If an extension is missing, it is requirement 3.

Why the loader is pinned to the NVK ICD in this session and **not** in the
default GLES2 one: `mesa-vulkan-drivers` also installs **lavapipe**, the CPU
Vulkan driver, as the floor for Xwayland's glamor. lavapipe has no DRM device, so
it **can never** be requirement 2's match — the Vulkan session cannot sneak off
to the CPU. What an unpinned loader costs is the diagnosis, because lavapipe
shows up in the list looking like a device. It is the same measure
`eclipse-firefox` already takes, for the same reason. The GLES2 session is the
one that works today on Moebius's hardware and its environment is left **byte
for byte** as it was.

## Games (freedoom, supertux2)

**Freedoom comes installed.** Both IWADs (`freedoom1.wad`, `freedoom2.wad`) and
the `chocolate-doom` engine are in the default package set (`freedoom` and
`chocolate-doom` in `xtask/src/linux/apt_rootfs.rs`), because a freshly
installed Eclipse has no mirror at hand right when you feel like seeing whether
the desktop can run a game.

It is launched from the desktop menu ("Freedoom (Phase 1)" / "(Phase 2)"), from
the panel's application menu, or by hand:

```sh
eclipse-freedoom          # Phase 2 (default)
eclipse-freedoom 1        # Phase 1
eclipse-freedoom /path/doom2.wad   # any other IWAD
```

`eclipse-freedoom` (`xtask/src/linux/desktop.rs`) takes care of three things:

- **It always passes `-iwad`.** With several IWADs and without that option,
  gzdoom opens a GTK dialog asking which one to play; it is the first thing the
  user would see.
- **It picks the renderer.** gzdoom needs OpenGL 3.3+ or Vulkan. In the pixman
  session there is no GL driver, so the wrapper forces `LIBGL_ALWAYS_SOFTWARE=1`
  (llvmpipe: it works, but it is slow); in the `nvidia.wlr_gles2` /
  `nvidia.wlr_vulkan` sessions (`WLR_RENDERER` = `gles2`/`vulkan`) it leaves the
  environment alone, so that it uses zink+NVK.
- **It leaves a trail.** Everything goes to `/tmp/freedoom.log`, because a game
  launched from the panel writes to a terminal nobody is looking at.

The wrapper prefers a software engine (`chocolate-doom`, which comes installed,
`crispy-doom` or `prboom-plus`) over gzdoom: on this stack, whose best GL without
a GPU is llvmpipe, that is the one that runs at full speed.

```sh
apt-get install supertux          # binary: supertux2
```

Both games failed on real hardware for different reasons, and both are fixed:

- **supertux2** aborted with `Assertion 'r == 0 || r == 95' failed at
  ../src/pulsecore/mutex-posix.c:57, function pa_mutex_new()`. SuperTux (and
  gzdoom) use OpenAL; openal-soft tries pipewire and pulse first, and loading
  libpulse runs `pa_mutex_new()`, which calls
  `pthread_mutexattr_setprotocol(PTHREAD_PRIO_INHERIT)`. musl probes the kernel
  with `FUTEX_LOCK_PI` and returns the kernel's errno **as is** (there is no
  translation: `if (r) return r;` in `pthread_mutexattr_setprotocol.c`), and
  PulseAudio only accepts 0 or `ENOTSUP`. The kernel now implements
  `FUTEX_LOCK_PI`/`FUTEX_LOCK_PI2`/`FUTEX_TRYLOCK_PI`/`FUTEX_UNLOCK_PI`
  (`linux-syscall/src/misc.rs`, Linux's lock-word protocol: owner TID,
  `FUTEX_WAITERS`, `FUTEX_OWNER_DIED`), so the probe returns 0 and PI mutexes
  really work. The session exports `ALSOFT_DRIVERS=pulse,alsa` and
  `PULSE_SERVER=unix:/run/pulse/native`: openal-soft uses libpulse against the
  system daemon, and if Pulse is not there it falls back to ALSA (which
  `/etc/asound.conf` also routes through Pulse). See
  [README-audio.md](README-audio.md).
- **gzdoom** hung right after printing `GZDoom 4.14.2 - - SDL version / Compiled
  on ...`, deaf even to `^C`. **It was not the session bus**: with
  `DBUS_SESSION_BUS_ADDRESS=unix:path=/sin-bus` it hung the same. They were two
  kernel bugs on the path of musl's `__synccall`, which is what `seteuid()`
  runs: the calling thread blocks all signals, sends `SIGSYNCCALL` to each of
  the other threads and waits for all of them to check in. (1) The mapping dump
  gave the permissions of the mapping's **first** page to all of it, and musl
  puts each thread stack's guard page at the **bottom**, so every thread stack
  looked non-writable and the kernel could not place the signal frame there
  (`nowhere to put the SIGRT34 frame`). (2) A `FUTEX_WAIT` with no deadline
  could not be interrupted by anything, so a thread inside `pthread_cond_wait`
  never checked in. Both are fixed
  ([PR #1601](https://github.com/Pryancito/eclipse/pull/1601)) and gzdoom
  starts. The wrapper's D-Bus muzzle stays for hygiene, but it did not fix
  anything; see [README-dbus.md](README-dbus.en.md).

## Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Alt+Space` / `Alt+F2` / `Ctrl+Alt+Del` | Search launcher (`lunarrun`) |
| `Super+Enter` / `Alt+Enter` / `Ctrl+Alt+T` | Open a terminal (`foot`) |
| `Super+E` | File manager (`eclipse-files`) |
| `Super+D` | Show desktop (minimise or restore everything) |
| `Ctrl+F1..F4` | Go to desktop N (the KDE keys) |
| `Alt+Shift+Tab` | Previous window |
| `Super+↓` | Minimise |
| `Super+Space` | Desktop menu |
| `Super+K` | Cycle keyboard layout (`es` / `us`) |
| `Super+I` | Control panel (`lunarpanel`) |
| `Alt+Tab` | Switch window |
| `Alt+F4` | Close window |
| `Super+↑` | Maximise / restore |
| `Super+←` / `Super+→` | Snap to half the screen |
| `Ctrl+Super+←` / `→` / `↑` / `↓` | Computed grid: master (7 of 12 columns, 12·φ), stack, top and bottom half of the stack (`xtask/src/linux/desktop/rejilla.rs`) |
| `Super+1..4` | Go to desktop N |
| `Super+Shift+1..4` | Move window to desktop N |

The layout starts as `es` (console, labwc and Xwayland). It is changed on the fly
with `eclipse-kbd toggle` (or `es`/`us`), the `Super+K` shortcut, the panel's
**ES/US** pill, or `echo us > /proc/kbd` plus `eclipse-kbd us` for the desktop.
It is stored in `/etc/eclipse/keyboard`; at boot `kbd=us` on the cmdline wins.

The UI language is independent of the keyboard. The default is `es`
(`LANG=es_ES.UTF-8`, `LANGUAGE=es:en`). `lang=en` on the cmdline or
`eclipse-locale en` (persisted in `/etc/eclipse/locale`) selects English in
labwc, lunarbar, Firefox/GTK (gettext) and the menu. `LC_ALL` is not exported.

The time zone follows the **country**, not the keyboard: Spain by default
(`TZ=Europe/Madrid`, `/etc/eclipse/timezone`). `country=US` or `eclipse-tz US`
switches to `America/New_York`; `tz=Europe/Paris` sets an arbitrary Olson zone.
`ntpd` (OpenNTPD, or busybox if the applet is there) starts with the system after
DHCP and sets the clock.

## The control panel (`lunarpanel`, Super+I)

The control panel has no hand-written screens: it is **computed** from
data. Each setting is a block in `/usr/share/eclipse/claves.d/*.claves` (in
the tree, `tools/lunarbar/claves.d/`; a machine's own, in
`/etc/eclipse/claves.d/`). The pages (the groups, in the order they first
appear), each row's control (chips when they fit, a `‹ ›` stepper when they
do not, a switch, a segmented meter or a button), every control's width (its
text rounded up to the 4 px grid) and the label column (the page's longest
label) all follow from those blocks. A new setting is a new block; the panel
is not rebuilt. Each row says which file and key it writes. A block that
cannot be used is left out and counted in the footer as a warning; a value
that is not one of its `valores` is never written. The format is documented
in `tools/lunarbar/src/claves.rs`. `formato = palabra` is for a file that
holds the value alone (`/etc/eclipse/desktop`); `montar = /boot/efi` mounts
the ESP as `/etc/fstab` says (`eclipse-fs-mounts`) before touching
`rboot.conf`; `reinicio = si` marks what is read at boot.

The desktop settings that used to be environment variables only
(`LUNARBG_STATIC`, `LUNARBG_FPS`, `LUNARBAR_HEIGHT`, `LUNAR_FX`, `LUNAR_TEXT`)
live in `/etc/eclipse/entorno`, `NAME=value` lines.
`eclipse-entorno NAME VALUE` writes them: it takes those names and plain
words only, removes the line for `auto`, and asks eclipse-init to restart
the wallpaper or the bar. Programs read the file when they start
(`lunartext::entorno`); a variable set in the environment still wins.
`LUNAR_ACCENT` lives there too (`cian`, `verde`, `violeta`, `rojo`: the
accent of the `tecno` look, replacing the cyan of the bar, menus, panel and
lunar tools; the gold brackets do not change), and so does `LUNAR_CLOCK`
(`24` or `12`, the clock of the bar and the lock screen). labwc's borders
and the wallpaper keep their colour for now.

The panel's "Wallpaper" and "Top bar" groups live there too. The `tecno`
wallpaper reads `LUNARBG_RELOJ` and `LUNARBG_FECHA` (`si`/`no`: the clock on
the rings and the date line) and `LUNARBG_LECTURAS` (`derecha`, `izquierda`
or `no`), the "ECLIPSE · LECTURAS" column of live data from `/proc` and
`/sys`: load, CPU, memory, network, disk, temperature, uptime and processes,
each with its own `LUNARBG_LECTURA_*`. Its placement is computed: rows 32 px
apart centred on the face, each tick on the outer ring at `asin(dy/R)` and a
level line to the column, 42 px outside the ring
(`tools/lunarbg/src/scene/lecturas.rs`). A reading the machine cannot measure
is left out and the column is recomputed. The bar reads `LUNARBAR_*`
(`ESCRITORIOS`, `TITULO`, `CPU`, `MEMORIA`, `RED`, `TEMPERATURA`, `BATERIA`,
`DISCO`, `EN_MARCHA`, `CARGA`; `no` removes the module, see
`tools/lunarbar/src/barra.rs`).

`arranque = KEY` edits one option inside the kernel command line that `clave`
holds (`rboot.conf`'s `cmdline=`, whose last line is the one rboot reads): it
writes `KEY=value` where the key first appears and drops later spellings,
since the kernel reads the first. `arranque = bandera` makes one of `valores`
the bare token present (`nvidia.wlr_vulkan`). `auto` removes the option. The
"Advanced boot" group uses this for `LOG`, `smp`, `renderer`, the NVIDIA flags
and `measure`.

The "Devices" page (a `tipo = dispositivos` block) shows each PCI function in
`/sys/bus/pci/devices` with `lspci`'s names (`pci.ids`, the `hwdata-pci`
package), who drives it and in what state: in use by the kernel, in use by
its userspace driver, handed over but stopped, with a driver not enabled,
with no driver, or needing none. Who drives what is data, `[driver:ID]`
blocks in `80-dispositivos.claves` (`ids`, `fabricante`, `clase`, `nucleo`,
`udriver`, `necesita`), and the state comes from `/proc/udrivers` and
eclipse-init's services. TO USERSPACE / TO THE KERNEL adds or removes the
device (`nvme@0`) in `rboot.conf`'s `udriver=` for the next boot; COPY IDS
puts it on the clipboard and REPORT writes `~/dispositivos.txt`. The format is
in `tools/lunarbar/src/dispositivos.rs`.

A userspace driver ships as a `.drv` file with the device's ids in its name
(`mt7922-14c3-0616.drv`). Opening one in lunarfile, or INSTALL DRIVER… on a
device with no driver, opens the install dialog: it finds the `.drv` files
in `~`, `~/Descargas` and `~/Downloads` and says what it will do before it
does it. `eclipse-udriver instalar VVVV DDDD FILE` copies it to
`/usr/lib/eclipse/udrivers/udrv-VVVV-DDDD`, writes its eclipse-init service
(`udriver = pci-VVVV-DDDD@0`) and the `[driver:udrv-VVVV-DDDD]` block
(`instalado = si`, which goes before the shipped ones) in
`/etc/eclipse/claves.d`; the panel adds `pci-VVVV-DDDD@0` to `rboot.conf`'s
`udriver=`, and after a restart the kernel leaves it the device. REMOVE
DRIVER undoes it. How to write one: [README-drivers.en.md](README-drivers.en.md).

The "Services" page (a `tipo = servicios` block) shows eclipse-init's
services: the files in `/etc/eclipse/services` joined with what init says of
them (`/run/eclipse-init/services`), with their state, how long they have
run and whether they start at boot. It filters by desktop, drivers or
stopped. "At boot: off" renames `NAME.service` to `NAME.service.off`, and
eclipse-init, which only loads `*.service`, no longer sees it; init does not
change. The block's `esenciales` (the session, seatd, dbus, the mounts, the
network) cannot be turned off here. START, STOP and RESTART ask init through
its control directory, as lunarmon does, and VIEW LOG opens its log. Format
in `tools/lunarbar/src/servicios.rs`.

The "File types" page (a `tipo = aperturas` block) says which program
lunarfile opens each kind of file with: the built-in table
(`open::BUILTIN`) as `/etc/eclipse/openers` changes it. It only offers the
block's `valores` that the image has; a kind another program opens (`.drv`,
the driver installer) shows as fixed. Going back to the built-in program, or
BUILT-IN, takes its line out of the file, and the rest of the file, comments
included, stays as it was. Format in `tools/lunarbar/src/aperturas.rs`.

The "Identity" page (a `tipo = identidad` block) is the machine's own,
and the machine has three keys in `~/.e-keys/` (folder 0700, each seed in
mode 0600, written to a new file then renamed;
`tools/lunarbar/src/llaves.rs`):

- The **root**, ML-DSA-87 (FIPS 204, the signature CNSA 2.0 asks for): its
  32-byte seed is in `raiz.ml-dsa-87`, together with the MAC of the first
  network card, and its public key in `raiz.ml-dsa-87.pub`. It is the
  identity: it only vouches for the other two and never goes on the
  network. The key of before, `ml-dsa-87`, becomes the root on update:
  same ID, same QR.
- The **signing** key, ML-DSA-87 (`firma.ml-dsa-87`): answers the beacon's
  challenges.
- The **encryption** key, ML-KEM-1024 (FIPS 203, a 64-byte seed in
  `cifrado.ml-kem-1024`): made and vouched for now, for a chat or file
  transfer that does not exist yet.

The root vouches for each with an **aval** (`firma.aval`, `cifrado.aval`):
its ML-DSA-87 signature over `eclipse-aval-1`, the use, the serial, from,
until (90 days) and the public key. RENEW and ROTATE, pressed twice, make
the key with the next serial; who has seen serial 4 of a machine does not
take serial 3 again, so renewing revokes the one before, and the ID and QR
stay the same. A machine that never saw serial 4 would take serial 3 until
it runs out: that is why keys run out. While the root is on the machine,
the panel and the beacon renew by themselves those with less than 14 days
left. With the clock not set (before 2026) nothing is turned down for its
dates, only for its serial.

Everything shown is computed from the SHA-384 of the root's public key
(2592 bytes), which is what names the machine: the `ECLIPSE2:` code carries
that SHA-384 and two check bytes in base32 (89 characters, a version 4 QR
of 33×33 at correction level M, drawn with the same cell and gap as the
window buttons and the four modules of quiet zone the standard asks for); a
mistyped letter is refused. The fingerprint is its first ten bytes
(`XXXX-XXXX-XXXX-XXXX-XXXX`, 80 bits) and the signature 48 bars, one per
byte, `4 + 4·round(b/255·7)` px tall. EXPORT, pressed twice, shows the
root's seed as a 55-letter code with a check; IMPORT lets it be typed
(Enter twice) and brings the same identity back, after a reinstall for
example. PUT AWAY, only after EXPORT and pressed twice, erases the root's
seed from the machine: the `.pub` and the avals stay, the beacon keeps
answering with the signing key until it runs out, and renewing it needs the
root IMPORTed again (the page says so when less than 14 days are left). If
the MAC kept is not this machine's (a cloned disk), the page says so.
Format in `tools/lunarbar/src/identidad.rs`.

Eclipse machines find each other on the local network through the beacon
(`lunarpanel --faro`, the `faro.service` service, `tools/lunarbar/src/faro.rs`).
ML-DSA-87 keys and their signatures (4627 bytes) do not fit in an mDNS
packet, so finding and proving are two steps:

1. A visible machine announces itself over mDNS on 224.0.0.251:5353
   (`_eclipse._udp.local`) every 30 s and whenever it is asked, with its
   root's SHA-384, its name and the challenge's TCP port (5380). The
   announcement is not signed: it only says whom to ask.
2. A listener opens a TCP connection to that address and sends 32 random
   bytes, saying whether it holds the root and which serial of the signing
   key it holds. The machine answers with its name, the root's public key
   and its signing key's aval when they are missing, the serial, and the
   signing key's ML-DSA-87 signature over the challenge, the name, both
   addresses and the serial. It is taken only when the SHA-384 of the root
   is the one announced, the root vouches for the signing key, its dates
   hold and the signature holds. A fresh challenge every time makes a
   copied answer worthless. The first answer is about 14 KB; after it,
   4.6 KB. A serial lower than the highest seen of that machine
   (`~/.e-keys/series`) is listed as revoked.

A machine still heard is challenged again every 60 s; a goodbye (TTL 0)
only makes it be challenged at once, and one that does not answer leaves
the list, as does one not proven for 150 s. Limits: packets only from this
machine's networks, 5 a second per address, 4 announcements per packet,
one challenge at a time per address and 8 in all, 2 s per challenge, 64
machines; a visible machine answers at most 4 challenges per address every
10 s, and only inside its network. What is proven goes to
`/run/eclipse/faro`. "Visible on the network" (`visible = si` in
`/etc/eclipse/faro`) starts off, stays in the network it was turned on in
(`red = 192.168.1.0/24`) and does not turn on without one. In "Machines
nearby", Enter marks a machine as known (`/etc/eclipse/conocidas`); another
key under a known machine's name is flagged as an impostor. IPv4 only for
now.

A change stays gold until `Enter` or APPLY; `Esc` or UNDO drops it. Typing
searches every setting, in both languages. `lunarpanel --dump PATH:WxH
[group]` draws it without a compositor.

## SSH (OpenSSH)

OpenSSH ships in the image (`openssh-client`, `openssh-server`) for talking to
machines that are not Eclipse. `xtask/src/linux/ssh.rs` sets it up:

- **Post-quantum session**: key exchange is only `mlkem768x25519-sha256`
  (ML-KEM-768 + X25519) or `sntrup761x25519-sha512`, on the server and the
  client. A server that speaks neither does not connect.
- **AES-256-GCM and no other cipher**, the one OpenSSH and CNSA 2.0 share.
- **Ed25519 keys only, never a password**: `PasswordAuthentication no`,
  `KbdInteractiveAuthentication no`.
- **Server off by default**: `sshd.service.off`; the panel's Services page
  turns it on. `eclipse-sshd` makes the Ed25519 host key the first time and
  runs `sshd -f /etc/ssh/sshd_config.eclipse`, a whole configuration that
  nothing else loosens.
- **Client**: `/etc/ssh/ssh_config.d/eclipse.conf`, included first from
  `/etc/ssh/ssh_config`.
- **hunter**: `/etc/hunter/ports` expects sshd on 22 and the beacon on UDP
  5353 and TCP 5380, and `/etc/hunter/firewall` lets them listen.

- **No `sshd` is a failure**: `eclipse-sshd` exits with an error when the
  image has none, and the Services page shows it as given up; the reason is in
  `/var/log/sshd.log`.
- **Sandbox**: until it knows who is calling, `sshd` runs as the user `sshd`
  inside a seccomp filter. Since OpenSSH 10.4 it serves nobody when the kernel
  will not install it; `seccomp-probe` says whether this one does.

OpenSSH cannot meet CNSA 2.0 (it has no ML-KEM-1024, and its post-quantum
signature, since 10.6, is ML-DSA-44 with Ed25519, not ML-DSA-87): between
Eclipse machines the channel is eshell.

## eshell (between Eclipse machines, CNSA 2.0)

`eshell taller-rtx` opens a terminal on another Eclipse machine on the
network; `eshell taller-rtx -- df -h /` runs a command and returns its
output and exit code. All of it is CNSA 2.0: ML-KEM-1024 (three
encapsulations, one ephemeral), ML-DSA-87 signatures over the transcript,
HKDF-SHA-384 and AES-256-GCM with a new key every 1 GiB or 1 h. Protocol and
threat model: [eshell.en.md](eshell.en.md).

- **Who comes in**: only a **known** machine marked **ENTERS** in the
  panel, Identity › Nearby machines (`E` or a click on the cell). Taking
  the mark off cuts its open sessions at once.
- **Where it goes**: the client only calls known machines the beacon has
  proven, and goes on only if the other one is the fingerprint asked for.
- **Server off by default**: `eshell.service.off`; the panel's Services
  page turns it on. It listens on TCP 5381 (`/etc/hunter/ports` expects it).
- **Limits**: 10 s for the handshake, 2 handshakes at once per address, 8
  sessions, 2 per machine, 30 min without traffic. `~.` after Enter cuts
  the session from this end.
- **Record**: `/var/log/eshell.log`; `lunarmon` shows it in the ACCESS tab
  (`lunarmon --accesos`) with the open sessions.
- **Screen**: `eshell --wayland taller-rtx` brings the other machine's
  desktop into a window, with keyboard and mouse (click to lend the
  keyboard, Ctrl+Alt+End to take it back, F11 full screen). Same "may
  come in" permission; a minimal Eclipse answers it offers no screen.
  Details: [eshell.en.md](eshell.en.md#the-screen-eshell---wayland).

## The panel and system stability

The panel is `lunarbar`, a native Wayland client (wl_shm, no GTK, no GL), so it
does not go through the GL/GBM path that can hang the system on this hardware
(see the note in the `/usr/local/bin/labwc` wrapper). It is supervised by
`eclipse-init`: if it dies it is relaunched with exponential backoff and the
console's `respawn:` line says how it ended (`exit N` / `signal N`).

## Diagnosis

- `labwc` writes to `/tmp/labwc.log` (the destination of `labwc.service` and of
  the wrapper).
- Every service that dies shows up on the console (`[eclipse-init] respawn:
  ... exited after ...`), and a missing client is announced by its wrapper in the
  log and on `/dev/console` (`not installed`) before waiting 60 s.
- `lunarbg --dump /tmp/out.raw:1920x1080` and `lunarbg --bench` let you check
  the renderer without a compositor.

If the system hangs when the session starts and you need to get in without a
desktop: switch to another virtual console (`Ctrl+Alt+F2`) and stop the
compositor (`pkill labwc`; init will relaunch it, so to keep it stopped delete
`/etc/eclipse/services/labwc.service` or boot with `desktop=xorg`).

## Customisation

- **Wallpaper**: `lunarbg` is procedural; `LUNARBG_STATIC=1`/`--static`
  disables the animation and `LUNARBG_FPS`/`--fps` changes the cadence (edit the
  `/usr/local/bin/eclipse-lunarbg` wrapper or the scene in
  `tools/lunarbg/src/scene.rs`). The PNG at
  `/usr/share/backgrounds/eclipse/eclipse-night.png` is regenerated outside a
  full build with `cargo test -p xtask dump_wallpaper -- --ignored`.
- **Whole look**: `eclipse-look tecno|eclipse|kde|win11` (see above).
- **Tweaks without rebuilding**: labwc reads `~/.config/labwc/themerc-override`
  **on top of** the theme, so you can change colours, borders or shadows there
  without touching the theme or the build; `xtask` neither creates nor overwrites
  that file. Reload with `labwc --reconfigure`.
- **Third-party themes**: any Openbox 3.6 theme (those from box-look.org,
  Kaunas, Fluent...) works as is: copy its folder to
  `/usr/share/themes/<Name>/openbox-3/` and put that name in `rc.xml`'s
  `<name>`. Bear in mind that `eclipse-look` rewrites that line, so changing the
  look overwrites it.
- **Theme colours**: edit the active look's `themerc`
  (`/usr/share/themes/{Tecno-Dark,Win11-Dark,Breeze-Dark,Eclipse-Dark}/openbox-3/themerc`)
  and run the menu's "Reload labwc" action (or `labwc --reconfigure`).
- **Panel**: `lunarbar` has no configuration file; its palette and layout come
  from `/etc/eclipse/look` (`ECLIPSE_LOOK=` overrides it for a single run) and
  any other change goes in `tools/lunarbar/src/` (`draw.rs` for the look,
  `apps.rs` for the menu); `pkill lunarbar` relaunches it through init with the
  new binary.

Bear in mind that the files under `/root/.config` and `/usr/share` are written
by `xtask` when building the rootfs: persistent changes must be made in
`xtask/src/linux/desktop.rs`.

## Choosing the session: labwc or Xorg

Eclipse ships two desktop sessions and `eclipse-init` (PID 1) starts only one,
in this order (the first one found wins):

1. **Boot argument** `desktop=<labwc|xorg>` on the kernel cmdline
   (`/proc/cmdline`). It is what `make qemu` uses, setting `desktop=labwc` by
   default (`desktop=none` with `VARIANT=minimal`). For the Xorg session
   (framebuffer/`fbdev` on `/dev/fb0`): `make qemu DESKTOP=xorg`.
2. **File** `/etc/eclipse/desktop` (first token): a persistent per-installation
   override you can edit. It is installed with the value `labwc`.
3. Default: **labwc**.

Since real hardware boots with the installed cmdline (no `desktop=`), it falls
back to the `/etc/eclipse/desktop` file and uses **labwc**; `make qemu` does too,
unless given `DESKTOP=`. Each session's services carry a `desktop =` tag in their
`*.service` (`/etc/eclipse/services/`): `seatd`/`labwc` are `desktop = labwc`,
`xorg` is `desktop = xorg`, and untagged services (e.g. `network`) always start.

`make vbox` boots the **same** live session as `make qemu` (`desktop=labwc`, an
initramfs with Mesa/labwc). The ISO (`make iso` / `./scripts/vbox-eclipse.sh --iso`)
is the installer: cmdline `desktop=none` and an SFS without a desktop, so
`eclipse-init` leaves the console and does not launch the compositor. After
`install-eclipse`, `./scripts/vbox-eclipse.sh --disk-only` boots labwc from the
installed VDI.

