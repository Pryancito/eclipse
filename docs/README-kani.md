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

# El recorrido de tablas de páginas de x86_64 (unos 15 min en total).
# Dos ejecuciones: el ajuste de CBMC que hace pequeñas las pruebas de índice
# fijo hace demasiado grandes las de índice libre.
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::page_table::kani_proofs::an_address \
  --harness utils::page_table::kani_proofs::every_index
cargo kani -p kernel-hal --features libos \
  -Z unstable-options --ignore-global-asm \
  --harness utils::page_table::kani_proofs::edges \
  --cbmc-args --max-field-sensitivity-array-size 512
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

`kernel-hal/src/utils/page_table_kani.rs`, sobre una tabla de 4 niveles real
con entradas `X86PTE` reales, cualquier marco que x86_64 pueda direccionar y
cualquier combinación de lectura, escritura, ejecución y usuario:

| Prueba | Qué garantiza |
| --- | --- |
| `an_address_splits_into_four_indices_exactly` | Toda dirección de usuario es exactamente sus 4 índices y su desplazamiento: dos páginas distintas difieren en algún índice |
| `every_index::p1..p4::map_maps_that_page_and_no_other` | Con el índice de ese nivel libre (cualquiera de los 512): `map` mapea esa página a ese marco, cada byte de ella, y ninguna otra página de ese nivel queda mapeada; la hoja que leería la MMU (recorriendo las tablas por los bits de la arquitectura, sin el código del recorrido) es esa |
| `edges::p1..p4::*_map_over_a_mapping_is_refused` | En la primera y la última entrada de cada nivel: un segundo `map` se rechaza y no cambia nada |
| `edges::p1..p4::*_update_and_unmap_change_only_that_page` | En la primera y la última entrada de cada nivel, con un vecino ya mapeado en la misma tabla de ese nivel: `update` cambia marco, permisos o ambos (solo marco conserva los permisos) solo de esa página; `unmap` devuelve el marco y deja la página sin mapear; un `update` después se rechaza y no la resucita; el vecino no cambia en ningún paso |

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

Una trampa de Kani 0.68 al escribir modelos así: un `static` mutable cuyos
bytes iniciales coinciden con una constante de la prueba puede acabar siendo
el mismo objeto que esa constante. Un contador que empezaba en 0 compartía
memoria con el 0 de capacidad de `Vec::new()`, y cada `Vec` nuevo nacía con
capacidad 1 y sin buffer. Pasa o no según el hash del crate, que cambia con
`CI=true` (GitHub siempre la define): para reproducir CI en local, correr con
`CI=true`. Los estáticos de `kani_pmem.rs` empiezan por eso con valores que
no tiene nada más.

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
