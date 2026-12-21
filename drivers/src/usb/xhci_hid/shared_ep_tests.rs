//! Dos interfaces HID que nombran el MISMO endpoint, y los alternate settings
//! que se hacían pasar por interfaces de más.
//!
//! El controlador tiene **un** contexto por endpoint. Configurar dos interfaces
//! que nombran la misma dirección escribía ese contexto dos veces: el
//! controlador corría el anillo de la **segunda** mientras la primera se
//! quedaba con sus propios búferes, y cada evento de transferencia buscaba la
//! interfaz por `(slot, dci)`, encontraba la **primera**, no reconocía el búfer
//! que traía y lo tiraba sin volver a encolarlo. A los ocho el endpoint se
//! quedaba sin nada encolado: **mudo para siempre, sin un solo error en el
//! log**, enumerado entero y con sus dos nodos servidos.
//!
//! Hay dos caminos hasta ahí y aquí se cierran los dos. El segundo es más
//! sutil: una interfaz con dos alternate settings salía como dos interfaces con
//! el mismo número y el mismo endpoint, y este driver no manda `SET_INTERFACE`
//! nunca, así que el único setting vivo es el 0.
//!
//! Es el mismo fallo que el #3307 arregló en el driver de userspace, que es el
//! que lleva el xHCI por defecto; esto es el gemelo del núcleo.

use super::xhci_fake::{FakeDev, Hw};
use super::*;

const SLOTS: u8 = 8;
const PORTS: u8 = 4;
/// Velocidad de PORTSC: 3 = High Speed.
const HS: u8 = 3;

/// Una configuración con dos interfaces HID, cada una con su endpoint de
/// interrupción IN: `(número de interfaz, alternate setting, dirección)` por
/// interfaz, en orden.
fn config_de_dos(ifaces: &[(u8, u8, u8)]) -> alloc::vec::Vec<u8> {
    let mut config: alloc::vec::Vec<u8> = alloc::vec![
        0x09,
        0x02,
        0x00,
        0x00,
        ifaces.len() as u8,
        0x01,
        0x00,
        0xa0,
        0x32,
    ];
    for (num, alt, addr) in ifaces {
        // Interface: HID (3), subclase boot (1), protocolo teclado (1).
        config.extend_from_slice(&[0x09, 0x04, *num, *alt, 0x01, 0x03, 0x01, 0x01, 0x00]);
        // HID: un descriptor de informe, con su longitud.
        config.extend_from_slice(&[0x09, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0x00, 0x00]);
        // Endpoint IN, interrupción, 8 bytes cada 10 ms.
        config.extend_from_slice(&[0x07, 0x05, *addr, 0x03, 0x08, 0x00, 0x0a]);
    }
    let total = config.len() as u16;
    config[2..4].copy_from_slice(&total.to_le_bytes());
    config
}

/// Enumera un teclado con esa configuración y devuelve las interfaces HID que
/// el driver se quedó, cada una con su `(interfaz, dci)`.
fn conducidas(ifaces: &[(u8, u8, u8)]) -> alloc::vec::Vec<(u8, u8)> {
    let hw = Hw::new(SLOTS, PORTS);
    let mut x = hw.inner(SLOTS, PORTS, 0);
    x.reset_and_run().expect("el controlador arranca");
    hw.plug(
        1,
        HS,
        FakeDev::keyboard().with_config(config_de_dos(ifaces)),
    );
    x.setup_device(DevTopo::root(1), HS).expect("enumera");
    x.hids.iter().map(|h| (h.iface, h.ep_dci)).collect()
}

/// El fallo del teclado DaKai de Moebius, en el driver del núcleo: dos
/// interfaces HID, la misma dirección de endpoint. Solo la primera se conduce.
#[test]
fn dos_interfaces_que_nombran_el_mismo_endpoint_solo_dan_una_conducida() {
    let out = conducidas(&[(0, 0, 0x81), (1, 0, 0x81)]);
    assert_eq!(
        out,
        alloc::vec![(0, 3)],
        "ha configurado dos veces el unico contexto del endpoint"
    );
}

/// Dos interfaces de verdad, cada una con su endpoint: las dos se conducen. Lo
/// que se descarta es el endpoint repetido, no la segunda interfaz.
#[test]
fn dos_interfaces_con_endpoints_distintos_se_conducen_las_dos() {
    let out = conducidas(&[(0, 0, 0x81), (1, 0, 0x82)]);
    assert_eq!(
        out,
        alloc::vec![(0, 3), (1, 5)],
        "ha descartado una interfaz que tenia endpoint propio"
    );
}

/// Una interfaz con dos alternate settings es UNA interfaz. El setting 1 trae
/// el mismo endpoint, y tomarlo por una interfaz aparte es el otro camino al
/// mismo contexto escrito dos veces.
#[test]
fn un_alternate_setting_no_es_una_interfaz_mas() {
    let out = conducidas(&[(0, 0, 0x81), (0, 1, 0x81)]);
    assert_eq!(
        out,
        alloc::vec![(0, 3)],
        "ha tomado el alternate setting por una interfaz"
    );
}

/// Y un alternate setting con un endpoint DISTINTO tampoco se conduce: este
/// driver no manda `SET_INTERFACE` nunca, así que ese endpoint no está vivo.
#[test]
fn un_alternate_setting_con_otro_endpoint_tampoco_se_conduce() {
    let out = conducidas(&[(0, 0, 0x81), (0, 1, 0x82)]);
    assert_eq!(
        out,
        alloc::vec![(0, 3)],
        "ha armado el endpoint de un setting que el aparato no tiene puesto"
    );
}

/// El orden manda: la que se queda es la PRIMERA que nombra el endpoint, que
/// es la que el aparato declara como la buena.
#[test]
fn la_que_se_queda_es_la_primera_que_nombra_el_endpoint() {
    let out = conducidas(&[(0, 0, 0x81), (1, 0, 0x81), (2, 0, 0x82)]);
    assert_eq!(
        out,
        alloc::vec![(0, 3), (2, 5)],
        "no se ha quedado con la primera de cada endpoint"
    );
}
