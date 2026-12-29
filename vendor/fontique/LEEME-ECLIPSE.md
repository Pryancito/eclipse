# fontique 0.12.0, vendorizada para Eclipse

Copia de `fontique` 0.12.0 (linebender/parley, Apache-2.0 OR MIT) con **un
solo cambio**, en `Cargo.toml`:

```
-default = ["system"]
+default = ["std"]
```

## Por que

`ferroui-vello` -- el pintor de LunUI, el unico de FerroUI que es Rust puro --
depende de `fontique` con sus features por defecto, y no la declara
`optional`, asi que no hay forma de apagarle `system` desde fuera. Y `system`
arrastra `yeslogic-fontconfig-sys`, que es **fontconfig, una biblioteca de C**:

- Al cruzar a `x86_64-unknown-linux-musl` su `build.rs` **aborta**:
  `pkg-config has not been configured to support cross-compilation`. Medido en
  este arbol; es lo que impide que un lunar* siga siendo un **musl estatico**.
- Su camino alternativo, `RUST_FONTCONFIG_DLOPEN=1`, **no compila** con esta
  version de `fontique`: la 6.0.2 de `yeslogic-fontconfig-sys` no exporta bajo
  `dlopen` la mitad de los simbolos que `fontique` importa
  (`FcConfigDestroy`, `FcFontSort`, `FcPatternCreate`...). Tambien medido.
- Y aunque compilara, `dlopen` en un binario musl **estatico** contesta
  «Dynamic loading not supported», que es exactamente con lo que ya se tropezo
  Helios y por lo que es el unico tool dinamico del arbol.

`system` es **descubrimiento de fuentes del sistema**, y Eclipse no lo quiere:
las letras de los lunar* son las que el binario lleva dentro
(`tools/lunartext`), no las que fontconfig encuentre en el disco. O sea que lo
que se quita aqui no es una funcion que echemos de menos.

## Como se reengancha

`tools/lunui/Cargo.toml` la nombra con `[patch.crates-io]`, igual que el arbol
hace con `rcore-fs` y compania. Cualquier crate que llegue a `fontique` por
debajo de `ferroui-vello` usa esta copia.

## Al subir de version

Bajar la nueva de crates.io, aplicar el mismo cambio de una linea, y volver a
correr `cargo build --target x86_64-unknown-linux-musl` sobre `tools/lunui`:
si el `build.rs` de fontconfig aparece en la salida, el cambio no se aplico.
