# popsicle en Eclipse OS

Fork de [pop-os/popsicle](https://github.com/pop-os/popsicle) **v1.12.0**
(clonado el 19-dic-2026), el grabador de imagenes USB de Pop!\_OS. Licencia MIT
(`LICENSE`); la interfaz grafica de upstream es GPL-2.0 y **no esta aqui**.

Es lo que hay detras de `/usr/local/bin/eclipse-usb-writer` y de la entrada de
menu «Grabar ISO en un USB». Lo instala `xtask/src/linux/usb_writer.rs` en
`/bin/popsicle`, en todas las variantes.

**Y de la ventana.** `lunarburner` (`tools/lunarbar/src/bin/lunarburner.rs`)
enlaza esta biblioteca y graba con `popsicle::process`, el mismo motor que el
CLI: escrituras `O_DIRECT` por trozos de 1 MiB, un hilo por pendrive y la
relectura comparada. Lo que no es de aqui es la ventana, la lista de pendrives
(`lunarbar::usb`, que pregunta a `/sys/block/<disco>/removable`), los textos y
la relectura de la tabla de particiones. El envoltorio abre la ventana cuando
hay `WAYLAND_DISPLAY` y cae al CLI cuando no.

## Que se quito

- **`ui/`**: la ventana de upstream es una aplicacion
  [libcosmic](https://github.com/pop-os/libcosmic) (wgpu) que ademas habla con
  **udisks2** por el bus del sistema. Ni una cosa ni la otra estan en esta
  imagen, asi que el miembro del workspace se saco entero. Con el se fueron
  `resources/`, el empaquetado de Debian y el manifiesto de Flatpak.
- Los `i18n/*/popsicle_ui.ftl`, que son las cadenas de esa ventana. Los
  `popsicle_cli.ftl` se quedan: van **dentro** del binario (`rust-embed`), asi
  que una traduccion es un cambio de fuente para el xtask.
- `rust-toolchain` (fijaba 1.95.0): aqui manda el del arbol.

## Que se cambio (`src/lib.rs`, marcado con `ECLIPSE OS FORK`)

1. **`--all` panicaba en CUALQUIER sistema.** `get_disk_args` llamaba a
   `usb_disk_devices` bajo `futures::executor::block_on`, y esa funcion lee el
   directorio con `tokio::fs` (crate `usb-disk-probe`), cuyo pool de bloqueo
   exige un runtime de tokio: `requires the 'rt' Tokio feature flag`. El CLI no
   depende de tokio ni para empezar. La sonda asincrona sigue ahi para la
   ventana, que si corre sobre tokio; la linea de ordenes recorre el mismo
   directorio con `std::fs` y el mismo filtro
   (`usb_disk_devices_blocking`).
2. **No hay `/dev/disk/by-path`.** Ese arbol lo escribe udev, que aqui no
   existe: los nodos de `/dev` los hace el nucleo. Sin el, la deteccion no
   tiene nada que filtrar, asi que se pregunta a
   `/sys/block/<disco>/removable`, que es lo que el nucleo contesta 1 para un
   disco USB (`removable_disks_from_sysfs`; `lsblk -o RM` lee el mismo
   fichero). Los enlaces mandan donde los haya: nombran el bus, asi que
   distinguen un disco extraible que no es USB.
3. Un `i18n/es/popsicle_cli.ftl` nuevo: upstream traduce la ventana al
   espanol pero no la linea de ordenes.

## Como se actualiza

`git clone --depth 1 https://github.com/pop-os/popsicle`, copiar `src/`,
`cli/`, `i18n/`, `tests/`, `Cargo.*` y `LICENSE`, borrar lo de arriba y volver
a poner los tres cambios (todos en `src/lib.rs`, buscando `ECLIPSE OS FORK`).
Lo que no hay que tocar: `eclipse-usb-writer`, que es de Eclipse y no de
upstream.
