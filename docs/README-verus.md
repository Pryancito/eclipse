# Pruebas formales con Verus

[Verus](https://github.com/verus-lang/verus) demuestra que un código Rust
cumple su especificación para **cualquier** entrada y cualquier tamaño, sin
límites como los de Kani. A cambio, el código se escribe dentro de `verus!`
con su especificación y sus pruebas al lado. Al compilar el núcleo, esas
pruebas se borran: lo que queda es Rust normal y no cuesta nada en tiempo de
ejecución.

Es la fase 3 del plan de verificación formal del núcleo: la primera pieza en
Verus es el recorrido de las tablas de páginas.

## Qué está demostrado

`verified/page-walk` es el recorrido que usa `kernel-hal` en las tres
arquitecturas (`utils/page_table.rs`). Sobre un árbol de tablas
**bien formado** (cada tabla alcanzada está entera, ninguna entrada en el
camino apunta fuera de las tablas, y ninguna tabla se alcanza por dos caminos):

| Función | Qué garantiza |
| --- | --- |
| `table_for` | Devuelve exactamente la tabla del nivel pedido en el camino de la dirección; `AlreadyMapped` solo si una hoja de arriba la cubre, `NotMapped` solo si no hay nada mapeado |
| `leaf_slot` | Devuelve exactamente la entrada que decide qué mapea la dirección (la primera hoja en el camino, o la de 4 KiB) |
| `table_for_or_create` | Crear las tablas intermedias deja el árbol bien formado y **no cambia la traducción de ninguna dirección** |
| `map` | Si va bien, **exactamente** las direcciones de esa página mapean la entrada nueva y todas las demás siguen igual; si falla, ninguna traducción cambia |
| `unmap` | Exactamente las direcciones bajo la entrada borrada dejan de estar mapeadas, y ninguna otra cambia |
| `update` | Exactamente las direcciones bajo la hoja cambian a la entrada nueva, y ninguna otra |

Todas mantienen el árbol bien formado, así que las garantías se encadenan de
una llamada a la siguiente.

## Qué se da por bueno, y quién lo comprueba

Verus razona sobre las tablas a través del trait `Tables`. Su implementación
en `kernel-hal` (`Walk` en `utils/page_table.rs`) es Rust normal, y Verus
acepta sus contratos sin comprobarlos. Cada uno lo comprueba otra cosa:

| Contrato | Quién lo comprueba |
| --- | --- |
| Una entrada sin usar no es hoja ni está presente | Kani, `utils/page_walk_kani.rs`, para toda palabra de 64 bits en los 3 formatos |
| `link` deja una entrada de tabla presente que nombra exactamente su tabla | Kani, ídem |
| `make` (de `map`) y `remake` (de `update`) nunca dan una entrada de tabla por encima del nivel 0 | Kani, ídem |
| `cleared` da una entrada sin usar | Kani, ídem |
| `alloc` da un marco a cero que ninguna tabla usa | El asignador de marcos: Kani en `frame_bitmap_kani.rs` y `pcp_kani.rs` |
| `read` y `write` leen y escriben el marco | `table_ptr`, la única puerta del recorrido a la memoria física |

Tampoco cubre la concurrencia: otro núcleo o el hardware leyendo las tablas a
la vez. Eso es cosa de los cerrojos (loom) y del orden de las escrituras.

`map_pages` sigue escribiendo sus entradas sin pasar por `page_walk::map`
(usa la tabla que da `table_for_or_create`, que sí está demostrada), y
`split_huge_page` y `unmapped_span` no se han reescrito todavía.

## Instalar

Verus se compila desde su código, en la versión cuya `vstd` es la de
crates.io que usa `verified/page-walk` (`0.0.0-2026-11-29-0413`). Sus
versiones «rolling» se borran al salir otras, así que no hay binario que
descargar.

```sh
git init ~/verus && cd ~/verus
git fetch --depth 1 https://github.com/verus-lang/verus f823b28ad5034dfc7cd88674241558cf543682e0
git checkout FETCH_HEAD
rustup toolchain install          # la 1.100.0 que fija Verus
cd source
./tools/get-z3.sh                 # Z3 4.16.0
source ../tools/activate
vargo build --release             # ~10 min: verifica su propia vstd
```

## Ejecutar

```sh
~/verus/source/target-verus/release/verus --crate-type=lib verified/page-walk/src/lib.rs
# verification results:: 27 verified, 0 errors   (unos segundos)
```

El trabajo `Formal proofs (Verus)` de `.github/workflows/test.yml` hace lo
mismo en cada PR, con Verus en caché.

## Al cambiar `verified/page-walk`

- El código fuera de `verus!` no se verifica: todo va dentro.
- Una función nueva que use el trait sin demostrar nada no aporta: pon su
  `ensures` en términos de `mapped` y `wf`, que es lo que dice qué traduce el
  árbol.
- Si cambias un contrato de `Tables`, cambia también la prueba de Kani que lo
  comprueba en `kernel-hal/src/utils/page_walk_kani.rs`.
- Fuera de Verus, `page-walk` es una crate normal: `cargo build` y `cargo
  test` del árbol la compilan con el nightly del núcleo, sin Verus instalado.
