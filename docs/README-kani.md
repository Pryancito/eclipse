# Pruebas formales con Kani

[Kani](https://github.com/model-checking/kani) demuestra propiedades del código
Rust para **todas** las entradas dentro de unos límites, en vez de probar unas
pocas como un test. Un fallo viene con un contraejemplo concreto.

Es la fase 0 y 1 del plan de verificación formal del núcleo: primero las piezas
que deciden el aislamiento entre procesos (tablas de páginas, asignador de
marcos, handles, canales, entrada de syscalls).

## Instalar

```sh
cargo +stable install --locked kani-verifier --version 0.68.0
cargo kani setup
```

Kani 0.68.0 trae su propio nightly (`nightly-2026-08-21`), distinto del del
núcleo. Por eso:

- `x86_64` 0.15.5 está vendorizado en `vendor/x86_64` sin los
  `#[cfg(not(kani))]` de `Step::{forward,backward}_overflowing`: la versión de
  git suponía que Kani traía un nightly anterior a esos métodos y, con el
  nightly actual de Kani, kernel-hal no compilaba.
- `drivers`, `kernel-hal`, `zircon-object`, `linux-object` y
  `vendor/trapframe` permiten `semicolon_in_expressions_from_non_local_macros`
  solo con `cfg(kani)`: el `assert!` de Kani termina en `;`, y
  `const _: () = assert!(..)` lo convierte en ese aviso, que `deny(warnings)`
  hacía error.
- `trapframe` tiene ensamblador global, que Kani no modela: se pasa
  `--ignore-global-asm`. Ninguna prueba de aquí pasa por él.

## Ejecutar

```sh
# Las entradas de tabla de páginas de x86_64, aarch64 y riscv64 (12 pruebas, ~1 min)
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::pte::kani_proofs

# Una sola, con el contraejemplo como test de unidad si falla
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm -Z concrete-playback \
  --concrete-playback=print \
  --harness utils::pte::kani_proofs::x86::leaf_maps_its_frame_with_the_asked_permissions

# El recorrido de tablas de páginas, por arquitectura (x86, aarch64, riscv):
# unos 15 min cada una de 4 niveles, 10 la de 3. Dos ejecuciones por
# arquitectura: el ajuste de CBMC que hace pequeñas las pruebas de índice
# fijo hace demasiado grandes las de índice libre.
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::page_table::kani_proofs::an_address \
  --harness utils::page_table::kani_proofs::x86::every_index
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::page_table::kani_proofs::x86::edges \
  --cbmc-args --max-field-sensitivity-array-size 512

# Las comprobaciones de punteros de usuario en la entrada de syscalls
# (11 pruebas, ~1 min)
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness common::user::kani_proofs

# El bitmap del asignador de marcos (12 pruebas, ~20 min)
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::frame_bitmap_kani

# Las listas de marcos por CPU de zCore (3 pruebas, ~45 min)
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm -Z stubbing \
  --harness utils::pcp_kani_small --harness utils::pcp_kani_full \
  --harness utils::pcp_kani_refill \
  --cbmc-args --max-field-sensitivity-array-size 512

# Lo que el recorrido demostrado con Verus da por bueno de kernel-hal (15 pruebas, ~1 min)
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::page_walk_kani
```

El trabajo `Formal proofs (Kani)` de `.github/workflows/test.yml` corre las
mismas en cada PR.

`zircon-object` también compila con Kani
(`cargo kani -p zircon-object --features libos,aspace-separate,elf --only-codegen -Z unstable-options --ignore-global-asm`),
aunque todavía no tiene pruebas.

Los decodificadores de `vendor/nfs3-rs`, `vendor/btrfs-rs` y
`vendor/eclipsefs-rs` tienen sus propias pruebas (`src/kani_proofs.rs`). Se
corren de una en una porque CBMC usa varios GB.

## Lo que está demostrado

`kernel-hal/src/utils/pte/kani_proofs.rs`, para cada uno de los tres formatos,
con cualquier marco que el formato pueda direccionar, cualquier combinación de
los 9 bits de `MMUFlags`, huge o no, y **cualquier palabra de 64 bits que
hubiera antes en la entrada**:

| Prueba | Qué garantiza |
| --- | --- |
| `empty_and_table_entries` | Una entrada borrada no está en uso, ni presente, ni es hoja, ni da permisos; una entrada de tabla está presente, no es hoja y apunta a su tabla |
| `address_always_aligned_and_in_range` | Ninguna palabra hace que el recorrido siga una dirección desalineada o fuera del espacio físico del formato |
| `leaf_maps_its_frame_with_the_asked_permissions` | Una hoja apunta exactamente a su marco; nunca concede escritura, ejecución ni usuario sin pedirlo (solo puede añadir lectura, que ningún formato sabe quitar); con lectura pedida da exactamente lo pedido; sin acceso no está presente; nada de la palabra anterior se filtra |
| `set_addr_and_set_flags_touch_only_their_half` | `set_addr` no toca permisos, presencia ni la marca SPECIAL; `set_flags` no mueve el marco ni pierde SPECIAL |

`kernel-hal/src/utils/page_table_kani.rs`, para cada arquitectura (`x86`,
`aarch64`, `riscv`), sobre una tabla real como la que usa
`bare/arch/*/vm.rs`: 4 niveles con `X86PTE`, 4 con `AARCH64PTE`, 3 (Sv39)
con `Rv64PTE`; con cualquier marco que el formato pueda direccionar (52, 40 y
56 bits) y cualquier combinación de lectura, escritura, ejecución y usuario.
En riscv no hay `p4`:

| Prueba | Qué garantiza |
| --- | --- |
| `an_address_splits_into_four_indices_exactly` | Toda dirección de 48 bits (la mitad baja de AArch64, que contiene las de x86_64 y Sv39) es exactamente sus 4 índices y su desplazamiento: dos páginas distintas difieren en algún índice |
| `<arch>::every_index::p1..p4::map_maps_that_page_and_no_other` | Con el índice de ese nivel libre (cualquiera de los 512): `map` mapea esa página a ese marco, cada byte de ella, y ninguna otra página de ese nivel queda mapeada; la hoja que leería la MMU (recorriendo las tablas por los bits de la arquitectura, sin el código del recorrido) es esa |
| `<arch>::edges::p1..p4::*_map_over_a_mapping_is_refused` | En la primera y la última entrada de cada nivel: un segundo `map` se rechaza y no cambia nada |
| `<arch>::edges::p1..p4::*_update_and_unmap_change_only_that_page` | En la primera y la última entrada de cada nivel, con un vecino ya mapeado en la misma tabla de ese nivel: `update` cambia marco, permisos o ambos (solo marco conserva los permisos) solo de esa página; `unmap` devuelve el marco y deja la página sin mapear; un `update` después se rechaza y no la resucita; el vecino no cambia en ningún paso |

Comprobado que fallan con el código roto: una entrada de tabla de riscv64
con el bit de lectura (que la convierte en hoja) o una de aarch64 sin el bit
de tabla hacen fallar la prueba de esa arquitectura. La hoja que leería la
MMU se comprueba con los bits que dicta cada manual (`Arch::is_table` por
encima del último nivel, `Arch::is_page` en él), no con `is_present` /
`is_leaf` del formato: una página de aarch64 sin el bit 1 (0b01 en el último
nivel, que la MMU rechaza) también falla.

Las de `edges` tienen el índice fijo: con el índice libre no caben en 16 GB.
Lo que hacen con la entrada no depende del índice, y `every_index` demuestra
que la entrada que encuentran (por el mismo `get_entry_mut` que `query`) es
la correcta para cualquier índice.

Para que CBMC pueda seguir el recorrido, bajo `cfg(kani)` (solo ahí; el
núcleo compila igual que antes):

- las tablas viven en 7 marcos estáticos de `utils/kani_pmem.rs` en vez de en
  el fichero mapeado de `libos`, y el recorrido llega a ellas por un único
  punto, `table_ptr`;
- `PhysFrame::new` toma marcos de ahí, sin pasar por `KHANDLER`;
- `pmem_zero` borra un marco con una sola escritura;
- `trace!` y `debug!` de `kernel-hal` no generan código (el verificador no
  sabe que el nivel de log está apagado y seguía el formateo bit a bit);
- `X86PTE::set_flags` y `set_special` escriben la entrada directamente en vez
  de con un bucle `compare_exchange`: una prueba es un solo hilo, sin la CPU
  marcando A o D, así que el bucle siempre da una vuelta.

`kernel-hal/src/common/user/kani_proofs.rs`, las comprobaciones por las que
pasa todo argumento de syscall que nombra memoria de usuario, antes de que el
núcleo la toque. Cada prueba escribe la regla con aritmética que no puede
desbordar (`u128`), sin llamar al código, y demuestra que el código coincide
para **toda** dirección, longitud y presupuesto:

| Prueba | Qué garantiza |
| --- | --- |
| `range_within_is_exact` | Un rango se acepta exactamente cuando termina en el límite o antes, sin dar la vuelta por arriba del espacio de direcciones |
| `bare_metal_bound_is_the_user_half` | En bare metal, `[addr, addr + bytes)` pasa exactamente cuando cada byte está por debajo de `USER_MAX`: ninguna dirección del núcleo pasa, sea cual sea la longitud (bajo `libos` el límite se levanta a propósito) |
| `user_bytes::of_*` | Para `T` de 1, 4, 8, 13 y 24 bytes y cualquier alineación pedida: `count` elementos dan `count * size_of::<T>()` bytes exactamente cuando el tamaño no desborda y el puntero no es nulo, está alineado y todo el rango está en la mitad de usuario; si el tamaño desborda es `InvalidLength`, si no `InvalidPointer` |
| `arg_budget_take_is_exact` | El presupuesto de `argv`/`envp` acepta una cadena exactamente cuando ella y su puntero caben, descuenta exactamente eso, y un `E2BIG` lo deja como estaba |
| `iovecs::checked_count_is_iov_max` | Más de `IOV_MAX` (1024) entradas es `InvalidLength`, y nada más |
| `iovecs::validate_refuses_exactly_an_overflowing_total` | Con hasta 3 entradas de cualquier longitud: se rechaza exactamente la lista cuyo total desborda, y no se cambia ninguna longitud |
| `iovecs::linux_limits_shorten_from_the_back_to_max_rw_count` | Con hasta 3 entradas: se rechaza exactamente una longitud negativa como `ssize_t`; si no, ninguna longitud crece, queda exactamente `min(total, MAX_RW_COUNT)` y, una vez recortada una entrada, las siguientes quedan vacías |

Comprobado que fallan con el código roto: con `wrapping_add` en
`range_within`, en el coste de `ArgBudget::take` o con un byte de más en el
recorte de `MAX_RW_COUNT`, las pruebas correspondientes fallan. No está aquí
`KHANDLER.check_user_access`/`check_user_range` (si las páginas están
mapeadas y permiten el acceso), que preguntan al espacio de direcciones.

`kernel-hal/src/utils/frame_bitmap_kani.rs`, el bitmap del que zCore saca
cada marco físico (`frame_bitmap::BitAlloc16M`, el mismo crate que usa
`kernel-hal` bajo `libos`). Verus lo demuestra para todo tamaño
(`docs/README-verus.md`); estas pruebas comprueban otra vez el Rust que se
compila, ya sin las pruebas de Verus. Cada prueba parte de **cualquier** estado
(cualquier conjunto de bits libres) y lleva su propia lista de bits libres,
escrita sin el asignador:

| Prueba | Qué garantiza |
| --- | --- |
| `leaf::*`, `cascade::*` `insert_frees_exactly_its_range` / `remove_takes_exactly_its_range` | Liberan o toman exactamente su rango y nada más |
| `leaf::*`, `cascade::*` `alloc_takes_the_lowest_free_bit` | Da el bit libre más bajo, solo toma ese, y `None` solo si no queda ninguno: nunca da un marco ya dado |
| `leaf::*`, `cascade::*` `dealloc_frees_exactly_that_bit` | Devolver un bit dado libera exactamente ese |
| `leaf::*`, `cascade::*` `next_is_the_lowest_free_bit_from_key` | `next(k)` es el bit libre más bajo desde `k` |
| `contiguous::leaf`, `contiguous::cascade_over_one_bit` | `alloc_contiguous(n, a)` da la base alineada más baja con `n` bits libres seguidos, dentro del bitmap, y toma exactamente esos; si dice que no, no hay ninguna y no cambió nada |

`BitAlloc16M` es `BitAllocCascade16` cinco veces sobre la hoja de 16 bits,
y la cascada es un único código genérico. `leaf` es la hoja (16 bits) y
`cascade` un nivel de cascada sobre ella (`BitAlloc256`, 256 bits), con
todos sus 2^256 estados. La búsqueda de `alloc_contiguous` recorre todo el
bitmap y con 256 bits no cabe en 15 GB, así que se demuestra en la hoja y en
una cascada sobre una hoja de 1 bit escrita en la prueba (16 bits; con 2 bits
ya no cabe), y sus dos piezas, `next` y `remove`, en `BitAlloc256`. Todo
bucle de las pruebas es de 16 pasos como mucho: CBMC desenrolla un bucle con
inicio simbólico hasta el límite, así que uno de 256 en cualquier sitio
hacía de 256 también los de la biblioteca.

Comprobado que fallan con el código roto (copiando la crate y apuntando
`kernel-hal` a la copia, porque Cargo no recompila una dependencia git
editada en su sitio): si `alloc` de la cascada deja marcado como no vacío un
hijo vacío, o la búsqueda contigua no realinea tras un bit ocupado, o
`remove` nunca borra el bit resumen de un hijo que vació, fallan. Ese bit
resumen (uno por hijo: "este hijo tiene algún bit libre") no lo leen `test`
ni `is_empty`, así que tras cada operación cada prueba quita todo lo que hay
por debajo de un hijo cualquiera y comprueba que `alloc` da el bit libre más
bajo desde él.
No está demostrado lo que zCore pone encima (las listas por CPU de `pcp.rs`
ni el recuento de marcos usados).

`kernel-hal/src/utils/pcp_kani.rs`, las listas de marcos por CPU de zCore
que hay delante del bitmap. Se compila `zCore/src/memory_x86_64/pcp.rs` tal
cual (`#[path]`), con el bitmap, el cerrojo y el contador de bytes
aparcados puestos por la prueba, y `cpu_id` sustituido (`-Z stubbing`) por
una sola CPU: las listas de CPUs distintas solo comparten el bitmap. Un
marco está siempre en un solo sitio: libre en el bitmap, aparcado en una
lista o en manos de quien lo pidió.

| Prueba | Qué garantiza |
| --- | --- |
| `pcp_kani_small::any_steps_keep_every_frame_in_one_place` | Con 16 marcos, cualquier subconjunto libre y 2 operaciones cualesquiera (`alloc`, `free` de cualquier marco que se tenga, devolviéndolo al bitmap si la lista dice que no, o `drain_all`): `alloc` nunca da un marco que no estaba libre, y tras vaciar las listas cada marco está exactamente una vez en manos de alguien o libre, y el contador de bytes aparcados era exactamente lo que se movió |
| `pcp_kani_full::a_full_list_gives_a_batch_back` | Lo mismo con 256 marcos, partiendo de una lista llena (128) y un `free` más, que devuelve un lote al bitmap antes de aparcarlo, y luego una operación cualquiera |
| `pcp_kani_refill::a_refill_takes_a_whole_batch` | Lo mismo con 48 marcos y las listas vacías: un `alloc` rellena la lista desde un bitmap que puede tener un lote entero (32) o más, entrega uno y aparca el resto |

Con 3 operaciones, o sin `--max-field-sensitivity-array-size`, no cabe en
15 GB. Comprobado que fallan con el código roto: si `alloc` aparca también
el marco que entrega, o si una lista llena olvida devolver al bitmap el
lote que saca, o si un relleno de 32 pierde el último marco del lote,
fallan.

Una trampa de Kani 0.68 al escribir modelos así: un `static` mutable cuyos
bytes iniciales coinciden con una constante de la prueba puede acabar siendo
el mismo objeto que esa constante. Un contador que empezaba en 0 compartía
memoria con el 0 de capacidad de `Vec::new()`, y cada `Vec` nuevo nacía con
capacidad 1 y sin buffer. Pasa o no según el hash del crate, que cambia con
`CI=true` (GitHub siempre la define): para reproducir CI en local, correr con
`CI=true`. Los estáticos de `kani_pmem.rs` empiezan por eso con valores que
no tiene nada más.

`kernel-hal/src/utils/page_walk_kani.rs`, para cada uno de los tres formatos:
los contratos que `verified/page-walk` (demostrado con Verus,
[README-verus.md](README-verus.md)) toma de `kernel-hal` sin comprobarlos.

| Prueba | Qué garantiza |
| --- | --- |
| `unused_entries_are_empty` | Cualquier palabra que `is_unused` dé por libre no es hoja ni está presente |
| `a_linked_entry_names_its_table` | `set_table` deja una entrada presente, que no es hoja y nombra exactamente su tabla, sea cual sea la palabra de antes |
| `map_never_makes_a_table_entry` | La entrada que `map` construye sobre una libre, por encima del nivel 0, es hoja o no está presente: el recorrido nunca baja por ella |
| `update_never_makes_a_table_entry` | Lo mismo con la que `update` construye sobre una hoja, con o sin marco nuevo y con o sin permisos nuevos |
| `a_cleared_entry_is_unused` | `clear` deja la entrada libre |

## Fallos que encontró

- **aarch64**: `flags()` de un descriptor válido con índice de atributo 2..7
  hacía `panic!("Invalid memory attribute index")`. El MAIR que programa rboot
  deja esos índices a 0x00 (Device-nGnRnE), así que ahora se leen como memoria
  de dispositivo.
- **x86_64**: una hoja de 2 MiB o 1 GiB guarda su bit PAT en el bit 12, dentro
  de la máscara de dirección. Una hoja huge write-combining leída con `addr()`
  apuntaba 4 KiB más allá: `split_huge_page` habría mapeado cada hijo 4 KiB
  desplazado (el último, en los 2 MiB siguientes), y `query`/`unmap` habrían
  devuelto la dirección equivocada. Además, al pasar esa hoja a otra política
  de caché se quedaba el bit PAT. Hoy no hay hojas huge en x86_64, así que era
  latente. El recorrido alinea ahora la dirección de una hoja huge a su tamaño
  y `set_flags` quita el bit 12 de una hoja huge.
