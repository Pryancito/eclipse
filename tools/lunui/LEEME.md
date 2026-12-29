# LunUI

La libreria de dibujo de interfaz de Eclipse: la que tienen que pintar todos
los `lunar*` y Helios, para que un boton sea el mismo boton en todo el
escritorio.

**Base: [FerroUI](https://github.com/wieslawsoltes/FerroUI) (MIT)**, con las
formas de **WinUI 3** y nuestra paleta encima. Lo que hay hoy y lo que falta:

| pieza | estado |
|---|---|
| La pila (propiedades, arbol, reparto, entrada, controles, tema WinUI 3) | de FerroUI, puesta |
| El pintor | `ferroui-vello`, rasterizador de CPU, Rust puro |
| Las letras | `src/letras.rs`: DejaVu del disco, sin fontconfig |
| El moldeado de texto | `src/moldeado.rs`: rustybuzz, Rust puro |
| El tema, como tabla de papeles | `src/tema.rs` + `src/tecno.rs` |
| La plataforma Wayland con `wlr-layer-shell` | **falta**, y es lo siguiente |
| El tema «Corona» | **falta** |
| Pasar `lunarbar`, `lunarrun`, `lunarbg` y Helios | **falta**; `lunarbar` el ultimo, que esta siempre en pantalla |

## Las tres cosas que no se pueden tocar sin medir otra vez

1. **Ni Skia ni HarfBuzz.** Son las opciones por defecto de FerroUI y las dos
   son C++. HarfBuzz, ademas, se para cruzando a musl: `failed to find tool
   "x86_64-linux-musl-g++"`. Por eso el pintor es Vello y el moldeador es
   nuestro.
2. **`fontique` va vendorizada** para que no arrastre fontconfig; sin ese
   parche de una linea la crate **no cruza a musl**. Ver
   `vendor/fontique/LEEME-ECLIPSE.md`.
3. **`ferroui-wayland` no sirve para el panel.** Habla xdg-shell, no tiene
   `wlr-layer-shell` y carga libwayland con `dlopen`, que un musl estatico no
   puede. La plataforma del panel es trabajo nuestro, sobre la pila Wayland de
   Rust puro que `lunarbar` ya habla.

## Como se prueba aqui

Aqui no hay escritorio ni tarjeta, asi que el aspecto se comprueba
**pintandolo**: la plataforma sin pantalla de FerroUI abre una ventana de
verdad, Vello la rasteriza y los tests leen los pixeles.

```
cargo test --manifest-path tools/lunui/Cargo.toml -- --test-threads=1
cargo build --manifest-path tools/lunui/Cargo.toml --target x86_64-unknown-linux-musl
```

## Al subir FerroUI de version

Las crates van clavadas a `~0.6` a proposito: upstream avisa de que la
**0.7.0 puede cambiar la API publica**. Subirla es una tanda suya, no un
cambio de paso.
