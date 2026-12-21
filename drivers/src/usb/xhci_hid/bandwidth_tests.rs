//! El ancho de banda que se reserva para un endpoint periódico (XHCI-008), y
//! los límites de la ventana de registros (XHCI-007).
//!
//! Lo que tienen en común es que los dos son números que el driver saca de lo
//! que dice el hardware y mete en otro sitio sin comprobar: uno en el
//! Endpoint Context, el otro en una dirección.

use super::xhci_fake::{FakeDev, Hw};
use super::*;

const SLOTS: u8 = 8;
const PORTS: u8 = 4;
const HS: u8 = 3;
const SS: u8 = 4;

// ——— XHCI-008: burst y Max ESIT Payload ———

/// En alta velocidad, los bits 12:11 de `wMaxPacketSize` son las
/// transacciones ADICIONALES por microtrama: uno menos que las que el
/// endpoint hace. Max Burst Size es ese campo tal cual y el Max ESIT Payload
/// es el producto (xHCI 1.2 §6.2.3.4, §4.14.2).
#[test]
fn en_alta_velocidad_las_transacciones_salen_de_wmaxpacketsize() {
    // Un paquete, el caso normal.
    assert_eq!(periodic_burst_and_esit(HS, 1024, None), (0, 1024));
    // Dos: 0x0C00 | 1024.
    assert_eq!(periodic_burst_and_esit(HS, 0x0c00 | 1024, None), (1, 2048));
    // Tres.
    assert_eq!(periodic_burst_and_esit(HS, 0x1000 | 1024, None), (2, 3072));
}

/// En plena y baja velocidad no hay transacciones adicionales: una por
/// intervalo, y el payload es el paquete. Aunque el descriptor traiga los
/// bits puestos —cosa que a esas velocidades no significa nada.
#[test]
fn por_debajo_de_alta_velocidad_siempre_es_un_paquete() {
    assert_eq!(periodic_burst_and_esit(1, 64, None), (0, 64));
    assert_eq!(periodic_burst_and_esit(2, 8, None), (0, 8));
    assert_eq!(
        periodic_burst_and_esit(1, 0x1000 | 64, None),
        (0, 64),
        "unos bits que a plena velocidad no son transacciones se han contado"
    );
}

/// En SuperSpeed el campo no dice nada de esto: lo dice el Companion
/// Descriptor, con `bMaxBurst` y `wBytesPerInterval`.
#[test]
fn en_superspeed_el_burst_lo_dice_el_companion() {
    // bMaxBurst = 0: un paquete por ráfaga, que es lo que declara un teclado.
    assert_eq!(
        periodic_burst_and_esit(SS, 1024, Some(&[6, 0x30, 0, 0, 0x00, 0x04])),
        (0, 1024)
    );
    // bMaxBurst = 3: cuatro paquetes, y el payload lo dice el propio campo.
    assert_eq!(
        periodic_burst_and_esit(SS, 1024, Some(&[6, 0x30, 3, 0, 0x00, 0x10])),
        (3, 4096)
    );
    // Un companion cuyo wBytesPerInterval es cero: el payload sale del
    // producto, no cero.
    assert_eq!(
        periodic_burst_and_esit(SS, 1024, Some(&[6, 0x30, 1, 0, 0, 0])),
        (1, 2048)
    );
}

/// Un SuperSpeed sin companion —un aparato que debía mandarlo y no lo
/// mandó— se trata como un paquete por intervalo, no como cero.
#[test]
fn un_superspeed_sin_companion_es_un_paquete() {
    assert_eq!(periodic_burst_and_esit(SS, 1024, None), (0, 1024));
    // Y uno cortado tampoco se lee a medias.
    assert_eq!(
        periodic_burst_and_esit(SS, 1024, Some(&[4, 0x30, 3, 0])),
        (0, 1024)
    );
}

/// El companion es **el descriptor inmediatamente siguiente** al del
/// endpoint (USB 3.2 §9.6.7). Uno más allá es de otro endpoint, y tomarlo por
/// propio le reservaría a éste el ancho de banda del otro.
#[test]
fn el_companion_es_solo_el_de_justo_detras() {
    //        endpoint 1 IN ...................  companion
    let raw = alloc::vec![
        0x07, 0x05, 0x81, 0x03, 0x00, 0x04, 0x04, // endpoint, en 0
        0x06, 0x30, 0x03, 0x00, 0x00, 0x10, // companion, en 7
        0x07, 0x05, 0x82, 0x03, 0x00, 0x04, 0x04, // otro endpoint, en 13
    ];
    assert_eq!(ss_companion(&raw, 0).map(|c| c[2]), Some(3));
    // El segundo endpoint no tiene companion: detrás no hay nada.
    assert_eq!(ss_companion(&raw, 13), None);
    // Y un descriptor que no es un companion no cuela.
    assert_eq!(
        ss_companion(&[0x07, 0x05, 0x81, 0x03, 0, 4, 4, 0x09, 0x04], 0),
        None
    );
}

/// Y el camino entero: un ratón de alta velocidad que pide tres
/// transacciones sale en el Endpoint Context con Max Burst Size 2 y Max ESIT
/// Payload de los tres paquetes. Los dos campos estaban a cero para todo
/// endpoint, que es «un paquete por intervalo» diga lo que diga el aparato.
#[test]
fn el_contexto_del_endpoint_lleva_el_burst_y_el_payload_que_pide_el_aparato() {
    let hw = Hw::new(SLOTS, PORTS);
    hw.set_auto_advance(1_000);
    let mut x = hw.inner(SLOTS, PORTS, 0);
    x.reset_and_run().expect("el controlador arranca");
    // 0x1008: ocho bytes y dos transacciones adicionales.
    hw.plug(1, HS, FakeDev::mouse().with_endpoint_packet(0x1008));

    x.setup_device(DevTopo::root(1), HS)
        .expect("el ratón enumera");

    let dci = x.hids[0].ep_dci;
    let ctx = hw
        .ep_context(x.hids[0].slot_id, dci)
        .expect("el contexto publicado");
    assert_eq!(
        (ctx[1] >> 16) & 0xffff,
        8,
        "el tamaño de paquete lleva los bits de transacciones: {:#x}",
        ctx[1]
    );
    assert_eq!(
        (ctx[1] >> 8) & 0xff,
        2,
        "Max Burst Size no es el de las tres transacciones: {:#x}",
        ctx[1]
    );
    assert_eq!(
        ctx[4] >> 16,
        24,
        "Max ESIT Payload no cubre los tres paquetes: {:#x}",
        ctx[4]
    );
}

/// Y uno normal, de un paquete, sigue saliendo con burst 0 y el payload de su
/// paquete: la corrección no puede inventarle ancho de banda a nadie.
#[test]
fn un_endpoint_de_un_solo_paquete_sigue_pidiendo_uno() {
    let hw = Hw::new(SLOTS, PORTS);
    hw.set_auto_advance(1_000);
    let mut x = hw.inner(SLOTS, PORTS, 0);
    x.reset_and_run().expect("el controlador arranca");
    hw.plug(1, HS, FakeDev::mouse());

    x.setup_device(DevTopo::root(1), HS)
        .expect("el ratón enumera");

    let ctx = hw
        .ep_context(x.hids[0].slot_id, x.hids[0].ep_dci)
        .expect("el contexto publicado");
    assert_eq!((ctx[1] >> 8) & 0xff, 0, "burst inventado: {:#x}", ctx[1]);
    assert_eq!(ctx[4] >> 16, 8, "payload inventado: {:#x}", ctx[4]);
}

/// Un SuperSpeed con su companion, por el camino entero.
#[test]
fn un_superspeed_con_rafaga_sale_con_su_rafaga_en_el_contexto() {
    let hw = Hw::new(SLOTS, PORTS);
    hw.set_auto_advance(1_000);
    let mut x = hw.inner(SLOTS, PORTS, 0);
    x.reset_and_run().expect("el controlador arranca");
    hw.plug(
        1,
        SS,
        FakeDev::mouse()
            .with_mps0(9)
            .with_endpoint_packet(1024)
            .with_ss_companion(3, 4096),
    );

    x.setup_device(DevTopo::root(1), SS)
        .expect("el ratón SuperSpeed enumera");

    let ctx = hw
        .ep_context(x.hids[0].slot_id, x.hids[0].ep_dci)
        .expect("el contexto publicado");
    assert_eq!(
        (ctx[1] >> 8) & 0xff,
        3,
        "Max Burst Size no sale del companion: {:#x}",
        ctx[1]
    );
    assert_eq!(
        ctx[4] >> 16,
        4096,
        "Max ESIT Payload no sale del companion: {:#x}",
        ctx[4]
    );
}

// ——— XHCI-007: que todo lo que se toca quepa en la BAR ———

/// CAPLENGTH, RTSOFF y DBOFF son **bases de ventana**, y lo que el driver
/// hace con ellas no es leer un registro: lee el interruptor 0 entero hasta
/// el offset 0x3c, lee y escribe PORTSC de cada uno de `max_ports` puertos en
/// `0x400 + n * 0x10` de la ventana operacional, y toca un timbre por slot en
/// `n * 4` del array de timbres. La comprobación de antes era «la base más
/// cuatro bytes», así que una BAR con RTSOFF a cuatro bytes del final pasaba
/// y luego cada escritura de ERDP se iba fuera.
#[test]
fn una_ventana_que_no_cabe_entera_se_rechaza_aunque_su_base_quepa() {
    use super::mmio::windows_fit;
    // Una BAR de 64 KiB, un controlador de 8 slots y 4 puertos, todo holgado.
    assert!(windows_fit(0x20, 0x600, 0x500, 8, 4, 0x10000).is_ok());

    // El interruptor 0 son 0x40 bytes: una base a 0x20 del final cabe para un
    // registro y no para la ventana.
    assert!(windows_fit(0x20, 0x10000 - 0x20, 0x500, 8, 4, 0x10000).is_err());
    assert!(windows_fit(0x20, 0x10000 - 0x40, 0x500, 8, 4, 0x10000).is_ok());

    // El array de timbres son (slots + 1) dwords: el timbre 0 es el del
    // anillo de comandos y no es de ningún slot.
    assert!(windows_fit(0x20, 0x600, 0x10000 - 32, 8, 4, 0x10000).is_err());
    assert!(windows_fit(0x20, 0x600, 0x10000 - 36, 8, 4, 0x10000).is_ok());

    // Y los registros de puerto empiezan en 0x400 de la ventana operacional,
    // que empieza en CAPLENGTH: 255 puertos son 0x400 + 0xff0 bytes.
    assert!(windows_fit(0x20, 0x600, 0x500, 8, 255, 0x1000).is_err());
    assert!(windows_fit(0x20, 0x600, 0x500, 8, 255, 0x10000).is_ok());
}

/// Un CAPLENGTH más corto que los registros de capacidad que el driver lee
/// —HCSPARAMS1, HCCPARAMS1, DBOFF y RTSOFF llegan hasta 0x1c— no es una BAR
/// pequeña, es un controlador que no se puede leer. xHCI 1.2 §5.3 pone 0x20
/// de mínimo de todas formas.
#[test]
fn un_caplength_mas_corto_que_los_registros_de_capacidad_se_rechaza() {
    use super::mmio::windows_fit;
    assert!(windows_fit(0x1c, 0x600, 0x500, 8, 4, 0x10000).is_err());
    assert!(windows_fit(0x20, 0x600, 0x500, 8, 4, 0x10000).is_ok());
    // Y uno enorme que no cabe en la BAR tampoco.
    assert!(windows_fit(0x20000, 0x600, 0x500, 8, 4, 0x10000).is_err());
}

/// Nada de esto puede desbordar en vez de rechazar: las tres sumas son
/// `checked_add`, porque los tres números vienen de registros del aparato.
#[test]
fn las_sumas_de_los_limites_no_dan_la_vuelta() {
    use super::mmio::windows_fit;
    assert!(windows_fit(usize::MAX, 0, 0, 255, 255, 0x10000).is_err());
    assert!(windows_fit(0x20, usize::MAX, 0x500, 8, 4, 0x10000).is_err());
    assert!(windows_fit(0x20, 0x600, usize::MAX, 255, 4, 0x10000).is_err());
}
