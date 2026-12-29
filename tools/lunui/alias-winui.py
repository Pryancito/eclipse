#!/usr/bin/env python3
"""Genera `src/tema_alias.rs` a partir del tema WinUI de FerroUI.

## Por que hace falta esto

El tema WinUI no nombra los colores comunes desde sus plantillas. Un boton
pinta `{DynamicResource ButtonBackground}`, y `ButtonBackground` esta definido
en `Resources/Button_themeresources.xaml` asi:

    <StaticResource x:Key="ButtonBackground" ResourceKey="ControlFillColorDefaultBrush" />

**`StaticResource` se resuelve al cargar el tema, y dentro del tema.** O sea que
reescribir `ControlFillColorDefaultBrush` en los recursos de la aplicacion --
que es lo que hace `tema::diccionario` -- no llega a `ButtonBackground`: el
boton se queda con el gris de Microsoft. Medido: un boton normal salia `#151a22`
en vez del `#0a1423` de la paleta, y su texto blanco en vez de `#e6f1ff`.
Solo se salvaban los que pasan por el acento, porque el acento tambien se
reescribe.

La unica forma de que llegue es **reescribir tambien la clave de cada control**,
y son mil y pico. Esta lista no se escribe a mano: se saca del propio tema, que
es quien sabe que alias apunta a que color.

## Como se usa

    python3 tools/lunui/alias-winui.py > tools/lunui/src/tema_alias.rs

Hay que correrlo **al subir `ferroui-themes-winui` de version**: si el tema
mueve un alias y la tabla no se regenera, ese control vuelve al gris sin que
nada se queje. El test `cada_alias_apunta_a_un_color_que_tenemos` de `tema.rs`
caza lo contrario -- un alias que apunta a algo que ya no esta en la paleta.
"""

import collections
import glob
import os
import re
import sys

AQUI = os.path.dirname(os.path.abspath(__file__))


def claves_de_la_paleta():
    """Las claves que `tema::colores` reescribe, con su variante `...Brush`."""
    tema = open(os.path.join(AQUI, "src", "tema.rs"), encoding="utf-8").read()
    base = set(re.findall(r'\("([A-Za-z0-9]+)", ', tema))
    if not base:
        sys.exit("no se encontro ninguna clave en src/tema.rs")
    return base | {nombre + "Brush" for nombre in base}


def tema_winui():
    """El directorio de `ferroui-themes-winui` en el registro de cargo."""
    patron = os.path.expanduser("~/.cargo/registry/src/*/ferroui-themes-winui-*")
    for ruta in sorted(glob.glob(patron)):
        if os.path.isdir(os.path.join(ruta, "Resources")):
            return ruta
    sys.exit("no se encontro ferroui-themes-winui; construye la crate primero")


def alias(raiz):
    """Los alias de la variante OSCURA, que en este tema se llama `Default`."""
    encontrados = collections.defaultdict(set)
    for xaml in sorted(glob.glob(os.path.join(raiz, "Resources", "*.xaml"))):
        texto = open(xaml, encoding="utf-8", errors="replace").read()
        for trozo in re.split(r'<ResourceDictionary\s+x:Key="', texto)[1:]:
            if trozo.split('"', 1)[0] != "Default":
                continue
            for clave, destino in re.findall(
                r'<StaticResource\s+x:Key="([A-Za-z0-9]+)"\s+ResourceKey="([A-Za-z0-9]+)"', trozo
            ):
                encontrados[clave].add(destino)
    return encontrados


def main():
    nuestras = claves_de_la_paleta()
    raiz = tema_winui()
    tabla = []
    for clave, destinos in sorted(alias(raiz).items()):
        if clave in nuestras:
            continue
        # Un alias que el tema define dos veces con destinos distintos se deja
        # fuera: elegir uno seria inventarse el aspecto de ese control.
        propios = {d for d in destinos if d in nuestras}
        if len(propios) == 1 and len(destinos) == 1:
            tabla.append((clave, propios.pop()))

    version = os.path.basename(raiz).removeprefix("ferroui-themes-winui-")
    print("//! Los alias del tema WinUI 3, generados: **no editar a mano**.")
    print("//!")
    print(f"//! Sacados de `ferroui-themes-winui {version}` con")
    print("//! `python3 tools/lunui/alias-winui.py`, que explica en su cabecera por que")
    print("//! esta tabla tiene que existir. En corto: las plantillas de WinUI no nombran")
    print("//! los colores comunes, nombran una clave por control, y esa clave se resuelve")
    print("//! **dentro del tema** con `StaticResource`, asi que reescribir solo el color")
    print("//! comun no llega.")
    print("//!")
    print("//! Cada par es (la clave del control, la clave de la paleta de la que saca su")
    print("//! color). Un destino que acaba en `Brush` se pone como brocha y el resto como")
    print("//! color, que es como lo tenia el tema.")
    print()
    print("/// Los alias del tema, de clave de control a clave de la paleta.")
    # Sin esto `cargo fmt` parte cada par en cuatro lineas y la tabla se come el
    # techo de lineas por fichero del xtask.
    print("#[rustfmt::skip]")
    print("pub const ALIAS: &[(&str, &str)] = &[")
    for clave, destino in tabla:
        print(f'    ("{clave}", "{destino}"),')
    print("];")


if __name__ == "__main__":
    main()
