//! Dónde puede estar la memoria que el controlador lee y escribe (XHCI-002).
//!
//! HCCPARAMS1.AC64 dice si el controlador pone en el bus 64 bits de dirección
//! o 32. Con 32, cualquier estructura por encima de 4 GiB es una estructura de
//! la que el controlador escribe la mitad baja de la dirección: un Host System
//! Error, el controlador en HCHalted, o la página de otro machacada. El driver
//! leía ese bit **solo para imprimir un diagnóstico cuando ya se había
//! parado**, y pedía toda su memoria al asignador general.

use super::dma::*;
use super::*;
use crate::utils::host_hooks;

/// 4 GiB menos uno: la última dirección que alcanza un controlador de 32 bits.
const LIMIT32: u64 = 0xffff_ffff;

/// Lo que se comprueba es el **final** del búfer, no su principio. La DCBAA de
/// 256 slots, la tabla del scratchpad y los contextos de dispositivo ocupan
/// varias páginas, y una que empieza debajo de la línea y acaba encima tiene
/// su última página igual de inalcanzable que una que empieza encima.
#[test]
fn lo_que_tiene_que_caber_debajo_del_tope_es_el_final_del_bufer() {
    // Justo dentro: el último byte es el propio tope.
    assert!(dma_fits_below(0xffff_f000, 0x1000, LIMIT32));
    // Un byte más y la última página se sale.
    assert!(!dma_fits_below(0xffff_f001, 0x1000, LIMIT32));
    // A caballo de la línea: el principio cabe y el final no.
    assert!(!dma_fits_below(0xffff_e000, 0x4000, LIMIT32));
    // Entera encima.
    assert!(!dma_fits_below(0x1_0000_0000, 0x1000, LIMIT32));
    // Y con el tope en «donde sea», cualquier dirección vale.
    assert!(dma_fits_below(0x1_0000_0000, 0x1000, u64::MAX));
}

/// Una longitud de cero no tiene último byte, así que no hay nada que no
/// quepa; y una suma que se sale de un u64 no cabe, en vez de dar la vuelta y
/// parecer que sí.
#[test]
fn ni_una_longitud_de_cero_ni_un_desbordamiento_mienten() {
    assert!(dma_fits_below(0x1_0000_0000, 0, LIMIT32));
    assert!(!dma_fits_below(usize::MAX, 2, LIMIT32));
}

/// Quién necesita que toda su memoria esté debajo de 4 GiB: el que dice que
/// no tiene direcciones de 64 bits, y el que dice que sí y miente.
#[test]
fn ac64_y_las_cuatro_asmedia_que_mienten() {
    // AC64 puesto, un Intel cualquiera: alcanza los 64 bits.
    assert!(!xhci_dma32(1, 0x8086_a36d));
    // AC64 a cero: no los alcanza, diga lo que diga el resto de HCCPARAMS1.
    assert!(xhci_dma32(0, 0x8086_a36d));
    assert!(xhci_dma32(0xffff_fffe, 0));
    // Las cuatro ASMedia de la lista de Linux, con AC64 puesto.
    for id in [0x1b21_1142u32, 0x1b21_1242, 0x1b21_2142, 0x1b21_3242] {
        assert!(xhci_dma32(1, id), "{:#x} no está en la lista", id);
    }
    // Otra ASMedia que no está en la lista no hereda el defecto.
    assert!(!xhci_dma32(1, 0x1b21_1042));
    // Y un identificador que el bus no supo decir (0) no es ninguna de ellas.
    assert!(!xhci_dma32(1, 0));
}

/// El tope solo baja. Dos controladores en la misma máquina, uno de 32 bits y
/// otro de 64, y la memoria se queda donde los dos llegan.
#[test]
fn el_tope_no_sube_nunca() {
    xhci_dma_unrestrict();
    assert_eq!(xhci_dma_limit(), u64::MAX);
    xhci_dma_restrict(LIMIT32);
    assert_eq!(xhci_dma_limit(), LIMIT32);
    xhci_dma_restrict(u64::MAX);
    assert_eq!(
        xhci_dma_limit(),
        LIMIT32,
        "un controlador de 64 bits ha subido el tope"
    );
    xhci_dma_unrestrict();
}

/// Sin memoria debajo del tope, la asignación **falla**, no devuelve lo que
/// encontró: eso es lo que pide el hallazgo, «si no existe memoria DMA
/// adecuada, la inicialización debe fallar limpiamente».
#[test]
fn sin_memoria_bajo_el_tope_la_asignacion_falla() {
    host_hooks::alone_with_the_allocator(|| {
        xhci_dma_unrestrict();
        // Un tope que ninguna dirección del montón del anfitrión cumple.
        xhci_dma_restrict(0);
        let got = DmaBuf::new(4096, 64);
        assert!(got.is_err(), "se ha aceptado memoria por encima del tope");
        xhci_dma_unrestrict();
    });
}

/// Y no se rinde en la primera: pide varias veces, apartando lo que sale
/// demasiado alto, porque el asignador contiguo del núcleo no acepta un tope
/// de dirección y lo único que se puede hacer es pedir y mirar.
#[test]
fn se_pide_varias_veces_antes_de_rendirse() {
    host_hooks::alone_with_the_allocator(|| {
        xhci_dma_unrestrict();
        xhci_dma_restrict(0);
        let _ = DmaBuf::new(4096, 64);
        assert_eq!(
            host_hooks::ALLOC_CALLS.load(Ordering::SeqCst),
            XHCI_DMA_BELOW_TRIES,
            "no se ha reintentado el número de veces que dice XHCI_DMA_BELOW_TRIES"
        );
        xhci_dma_unrestrict();
    });
}

/// Lo que se apartó se devuelve. Si no, ocho páginas por asignación fallida se
/// quedan fuera del asignador para siempre, que es peor que el fallo.
#[test]
fn lo_apartado_se_devuelve() {
    host_hooks::alone_with_the_allocator(|| {
        xhci_dma_unrestrict();
        xhci_dma_restrict(0);
        let _ = DmaBuf::new(4096, 64);
        assert_eq!(
            host_hooks::DEALLOC_CALLS.load(Ordering::SeqCst),
            XHCI_DMA_BELOW_TRIES,
            "las páginas apartadas no han vuelto al asignador"
        );
        xhci_dma_unrestrict();
    });
}

/// Con el tope por defecto nada cambia: una asignación, y la de siempre. El
/// bucle no puede volverse el camino normal.
#[test]
fn sin_tope_se_pide_una_sola_vez() {
    host_hooks::alone_with_the_allocator(|| {
        xhci_dma_unrestrict();
        let buf = DmaBuf::new(4096, 64).expect("hay memoria");
        assert_eq!(host_hooks::ALLOC_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(buf.read_u32(0), 0, "la memoria no venía a ceros");
    });
}
