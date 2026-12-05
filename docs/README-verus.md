# Pruebas formales con Verus

[Verus](https://github.com/verus-lang/verus) demuestra que un código Rust
cumple su especificación para **cualquier** entrada y cualquier tamaño, sin
límites como los de Kani. A cambio, el código se escribe dentro de `verus!`
con su especificación y sus pruebas al lado. Al compilar el núcleo, esas
pruebas se borran: lo que queda es Rust normal y no cuesta nada en tiempo de
ejecución.

Son las fases 3, 4 y 5 del plan de verificación formal del núcleo. Hay tres
piezas en Verus: el recorrido de las tablas de páginas, la tabla de handles
de cada proceso y el mapa de bits del asignador de marcos físicos.

## Qué está demostrado: el recorrido de las tablas de páginas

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

## Qué está demostrado: la tabla de handles

`verified/handle-table` es todo cambio que `zircon-object` hace a la tabla
de handles de un proceso (`task/process.rs`, por `task/process/handle_map.rs`)
y las dos comprobaciones de permisos de las llamadas de handles:

| Función | Qué garantiza |
| --- | --- |
| `install` | Pone la entrada en un valor que ningún handle de la tabla tenía, con los dos bits bajos a 1 (nunca 0), y **siempre termina**: con menos de 2^30 handles, de 2^30 ids seguidos alguno está libre |
| `add` | Si cabe, la tabla gana exactamente un handle, en un valor nuevo, con los permisos y el objeto del que entró; si no cabe, no cambia y devuelve el handle |
| `add_all` | Todos o ninguno: cada handle en un valor nuevo y distinto, en orden, y nada más cambia |
| `take_all` | Quita **todos** los valores que existen aunque alguno falle, y dice si todos nombraban un handle una sola vez |
| `duplicate` | Un handle más al mismo objeto con los permisos pedidos; los demás siguen igual |
| `replace` | Quita el viejo y pone uno al mismo objeto con los permisos pedidos en un solo paso; con la tabla en su máximo o por debajo, nunca se queda sin sitio |
| `replacement_rights` | Nunca da más permisos de los que tiene el handle; `SAME_RIGHTS` da exactamente los suyos |
| `has_rights` | Es exactamente «tiene todos los permisos pedidos» |
| `transfer_rights` | Un handle solo viaja en un mensaje de canal con `TRANSFER`, nunca con más permisos de los que tenía, nunca como duplicado sin `DUPLICATE` y nunca dentro de su propio canal; cada error sale en el orden de Zircon |
| `all_or_none` | El mensaje lleva todos los handles, en orden, o ninguno: con un solo handle rechazado, todos se cierran y el error es el primero |

`zx_channel_write`, `zx_channel_write_etc` y `zx_channel_call` deciden con
`transfer_rights` y `all_or_none` (`zircon-syscall/src/channel.rs`, en
`travel` y `TakenHandles::finish`). Al leer, los handles entran con
`add_all`, y si no se pueden entregar, salen con `take_all`.

## Qué está demostrado: el asignador de marcos

`verified/frame-bitmap` es el mapa de bits del que zCore saca cada marco
físico en x86_64 (`zCore/src/memory_x86_64.rs`, `BitAlloc16M`: 64 GiB), el
de `kernel-hal` en libos y el de los ids de `drivers` (`utils/id_allocator.rs`).
Sustituye al crate `bitmap-allocator` con la misma forma (un árbol de nodos de
16 hijos sobre hojas de 16 bits, cada nodo con un resumen de qué hijos tienen
algo libre) y la misma interfaz `BitAlloc`.

La hoja y el nodo genérico se demuestran una vez; el nodo, suponiendo solo el
contrato de su hijo, así que vale para todos los tamaños (`BitAlloc256` …
`BitAlloc256M`; `lemma_sizes` comprueba que caben). Para todo estado:

| Función | Qué garantiza |
| --- | --- |
| `alloc` | Da el bit libre **más bajo** y solo cambia ese bit; si no da nada, no había ninguno libre y nada cambia |
| `dealloc` | Libera exactamente ese bit; un bit fuera del mapa o ya libre se rechaza sin cambiar nada (y `BitAlloc::dealloc` entra en pánico, como antes) |
| `next` | Es el bit libre más bajo a partir de `key`, o ninguno si no lo hay |
| `test`, `is_empty` | Son exactamente «el bit está libre» y «no hay ninguno libre» |
| `set_range` (`insert`, `remove`) | Exactamente los bits del rango pasan a libres o usados, y ningún otro cambia |
| `find_contiguous`, `alloc_contiguous` | Dan el **primer** inicio múltiplo de `2^align_log2` con `size` bits libres seguidos dentro del mapa, y toman exactamente esos; si no dan nada, no existe tal tramo (o `size` es 0, o la alineación es mayor que el mapa) y nada cambia |

Todas mantienen los resúmenes de cada nodo de acuerdo con lo que hay debajo,
así que las garantías se encadenan. Lo único fuera de Verus es el valor
inicial: `Shape::DEFAULT` es todo ceros, y `lemma_zeroed` demuestra que ese
árbol es correcto y no tiene nada libre. Kani vuelve a comprobar las mismas
operaciones sobre el Rust compilado (`kernel-hal/src/utils/frame_bitmap_kani.rs`).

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

En la tabla de handles, Verus razona a través del trait `Slots`, que
`HandleMap` implementa sobre un `HashMap`:

| Contrato | Quién lo comprueba |
| --- | --- |
| `len`, `rights_at`, `try_insert` y `take` se portan como un mapa | `hashbrown`, y los tests de `task/process/handle_map.rs` |
| `arrive`, `take`, `copy` y `copy_of` mantienen el objeto del handle y dan exactamente los permisos del contrato | Los tests de `task/process/handle_map.rs`; `copy_of` recibe siempre los `bits()` de un `Rights`, así que truncar no quita nada |

`replace` pide además que la tabla no pase de `MAX_COUNT` handles. Lo
cumple porque `add` y `add_all` son las únicas entradas y las dos se niegan
antes de pasarlo.

En los canales, `travel` calcula fuera de Verus si el handle es el canal
escrito o uno de sus extremos (por valor y por koid) y si el tipo pedido es
el del objeto: son comparaciones directas que `transfer_rights` recibe ya
hechas.

La tabla vive bajo el cerrojo del proceso, así que cada operación es
atómica para los demás hilos. Lo que la llamada hace con el operando de
permisos (`dup_handle_operating_rights`) sigue fuera: `zx_handle_duplicate`
y `zx_handle_replace` usan `replacement_rights`, y `zx_vmo_replace_as_executable`
añade `EXECUTE` a propósito, tras comprobar el recurso.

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
~/verus/source/target-verus/release/verus --crate-type=lib verified/handle-table/src/lib.rs
# verification results:: 33 verified, 0 errors   (unos segundos)
~/verus/source/target-verus/release/verus --crate-type=lib verified/frame-bitmap/src/lib.rs
# verification results:: 78 verified, 0 errors   (unos segundos)
```

El trabajo `Formal proofs (Verus)` de `.github/workflows/test.yml` hace lo
mismo en cada PR, con Verus en caché.

## Al cambiar `verified/page-walk`, `verified/handle-table` o `verified/frame-bitmap`

- El código fuera de `verus!` no se verifica: todo va dentro.
- Una función nueva que use el trait sin demostrar nada no aporta: pon su
  `ensures` en términos de `mapped` y `wf`, que es lo que dice qué traduce el
  árbol.
- Si cambias un contrato de `Tables`, cambia también la prueba de Kani que lo
  comprueba en `kernel-hal/src/utils/page_walk_kani.rs`.
- Los `use` que solo sirven a las pruebas van con `#[cfg(verus_keep_ghost)]`:
  fuera de Verus se borran junto con ellas.
- Fuera de Verus, `page-walk`, `handle-table` y `frame-bitmap` son crates normales: `cargo
  build` y `cargo test` del árbol las compilan con el nightly del núcleo, sin
  Verus instalado.
