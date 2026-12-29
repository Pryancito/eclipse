//! Donde deja `cargo` los binarios de las herramientas del arbol.
//!
//! Fichero propio porque `mod.rs` esta en su techo de lineas
//! (`cargo test -p xtask tamano`), y lo que prescribe el trinquete es sacar
//! un `#[cfg(test)] mod` de primer nivel a su fichero: no toca produccion.

use super::*;

#[test]
fn a_cross_build_never_writes_over_a_tracked_x86_64_helper() {
    let dir = PROJECT_DIR.join("tools").join("edhcpc");
    assert_eq!(
        tracked_tool_out_for(Arch::X86_64, &dir, "edhcpc"),
        dir.join("edhcpc")
    );
    for arch in [Arch::Riscv64, Arch::Aarch64] {
        let out = tracked_tool_out_for(arch, &dir, "edhcpc");
        assert!(!out.starts_with(PROJECT_DIR.join("tools")), "{out:?}");
        assert_eq!(
            out,
            PROJECT_DIR
                .join("target")
                .join(arch.name())
                .join("tools/edhcpc/edhcpc")
        );
    }
}
