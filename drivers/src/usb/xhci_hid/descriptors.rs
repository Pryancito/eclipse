//! Lo que dice un descriptor de configuración de USB: las interfaces, los
//! endpoints, y los dos números que cada uno de ellos significa según la
//! velocidad del aparato.
//!
//! Sale de `xhci_hid.rs` porque es la pieza que no habla con el hardware: son
//! funciones puras sobre los bytes que el aparato mandó, y es donde viven las
//! trampas de la especificación (el `bMaxPacketSize0` que en SuperSpeed es un
//! exponente, los dos bits de transacciones escondidos en `wMaxPacketSize`, y
//! el companion que solo es el descriptor de justo detrás).

use super::*;

/// Una interfaz tal como la declara el descriptor de configuración.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct IfaceRecord {
    pub(super) num: u8,
    pub(super) class: u8,
    pub(super) subclass: u8,
    pub(super) proto: u8,
}

/// Un dispositivo USB enumerado, con driver o sin él.
///
/// Antes de esto el driver solo se acordaba de lo que podía usar: una interfaz
/// HID en [`XhciInner::hids`], un hub en [`XhciInner::hubs`]. Todo lo demás se
/// direccionaba, se configuraba y se olvidaba, así que a la pregunta «¿el
/// sistema ve mi pendrive?» no se podía contestar ni que sí ni que no. Esta
/// lista es lo que la contesta, y es el punto de partida de cualquier driver de
/// clase que venga despues.
pub(super) struct UsbDev {
    pub(super) slot: u8,
    pub(super) topo: DevTopo,
    pub(super) speed: u8,
    pub(super) vid: u16,
    pub(super) pid: u16,
    /// `bDeviceClass` / `bDeviceSubClass` / `bDeviceProtocol`.
    pub(super) class: u8,
    pub(super) subclass: u8,
    pub(super) proto: u8,
    pub(super) ifaces: Vec<IfaceRecord>,
    /// Interfaces que el descriptor declaraba y no caben en `ifaces`.
    pub(super) ifaces_dropped: u8,
}

/// El nombre de una clase USB, para que un volcado se lea sin la tabla delante.
///
/// Son los códigos que `usb.org` asigna y que de verdad aparecen en una
/// máquina; cualquier otro sale como su número en hexadecimal.
pub(super) fn usb_class_name(class: u8) -> &'static str {
    match class {
        0x00 => "por interfaz",
        0x01 => "audio",
        0x02 => "cdc",
        USB_CLASS_HID => "hid",
        0x05 => "fisico",
        0x06 => "imagen",
        0x07 => "impresora",
        0x08 => "almacenamiento",
        USB_CLASS_HUB => "hub",
        0x0a => "datos-cdc",
        0x0b => "tarjeta-chip",
        0x0d => "seguridad",
        0x0e => "video",
        0x0f => "salud",
        0x10 => "audio-video",
        // USB-IF: 0x11 es Billboard Device (el que anuncia los modos
        // alternativos de un USB-C), no una pantalla; 0x12 es USB Type-C
        // Bridge. Linux: `USB_CLASS_BILLBOARD` 0x11 en usb/ch9.h.
        0x11 => "billboard",
        0x12 => "puente-usb-c",
        0xdc => "diagnostico",
        0xe0 => "inalambrico",
        0xef => "varios",
        0xfe => "especifico",
        0xff => "del fabricante",
        _ => "?",
    }
}

/// Recorre un descriptor de configuración entregando cada descriptor suyo como
/// `(bDescriptorType, cuerpo)`, y para en cuanto uno no cabe o miente sobre su
/// longitud. Un `bLength` de 0 o 1 colgaría el recorrido.
pub(super) fn config_descriptors(raw: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut o = 0usize;
    core::iter::from_fn(move || {
        if o + 2 > raw.len() {
            return None;
        }
        let dl = raw[o] as usize;
        if dl < 2 || o + dl > raw.len() {
            return None;
        }
        let d = &raw[o..o + dl];
        o += dl;
        Some((d[1], d))
    })
}

/// Las interfaces que declara un descriptor de configuración, en orden, y
/// cuántas se quedaron fuera por el tope de [`MAX_IFACES_RECORDED`].
///
/// Solo el ajuste alternativo 0 de cada una: `bAlternateSetting` distinto de
/// cero es otra cara de la MISMA interfaz, y contarlas por separado llena la
/// lista de duplicados y desplaza a las interfaces de verdad.
pub(super) fn config_interfaces(raw: &[u8]) -> (Vec<IfaceRecord>, u8) {
    let mut out: Vec<IfaceRecord> = Vec::new();
    let mut dropped = 0u8;
    for (dt, d) in config_descriptors(raw) {
        if dt != USB_DESC_IFACE || d.len() < 9 || d[3] != 0 {
            continue;
        }
        if out.len() < MAX_IFACES_RECORDED {
            out.push(IfaceRecord {
                num: d[2],
                class: d[5],
                subclass: d[6],
                proto: d[7],
            });
        } else {
            dropped = dropped.saturating_add(1);
        }
    }
    (out, dropped)
}

/// El endpoint de interrupción IN de la primera interfaz de clase `class`:
/// `(bEndpointAddress, wMaxPacketSize, bInterval)`.
///
/// `wMaxPacketSize` viene enmascarado a sus bits 10:0: los 12:11 son el campo
/// de transacciones adicionales de alta velocidad y no pueden colarse en el
/// Max Packet Size del contexto del endpoint.
/// `bDescriptorType` of the SuperSpeed Endpoint Companion Descriptor
/// (USB 3.2 §9.6.7), which follows the endpoint descriptor it belongs to.
pub(super) const USB_DESC_SS_EP_COMPANION: u8 = 0x30;

/// What a periodic endpoint's Endpoint Context needs besides its Max Packet
/// Size: `(Max Burst Size, Max ESIT Payload)`.
///
/// Both used to be zero for every endpoint, which says "one packet per service
/// interval, and reserve bandwidth for one packet". For a high-speed endpoint
/// that asks for two or three transactions per microframe, or a SuperSpeed one
/// with a burst, that is a fraction of the bandwidth it needs: the controller
/// reserves too little, delivers less than the device sends, and a stricter
/// xHC answers the Configure Endpoint with a Parameter Error outright.
///
/// Where each number comes from:
///
/// * **High speed** (speed code 3): `wMaxPacketSize` bits 12:11 are the
///   additional-transaction count (USB 2.0 §9.6.6), one less than the
///   transactions per microframe. Max Burst Size is that field as-is (xHCI 1.2
///   §6.2.3.4) and Max ESIT Payload is the packet size times the transactions.
///   The driver already masked those two bits off the packet size so they
///   would not leak into the MPS field, and then threw them away.
/// * **SuperSpeed and above**: the endpoint's companion descriptor carries
///   `bMaxBurst` (one less than the packets per burst) and
///   `wBytesPerInterval`, which **is** the Max ESIT Payload (xHCI 1.2
///   §4.14.2). No companion -- a device that should have one and did not send
///   it -- means one packet, like full speed.
/// * **Full and low speed**: one transaction per interval, always; the ESIT
///   payload is the packet size.
pub(super) fn periodic_burst_and_esit(
    speed: u8,
    w_max_packet: u16,
    companion: Option<&[u8]>,
) -> (u32, u32) {
    let mps = (w_max_packet & 0x7ff) as u32;
    match speed {
        4..=6 => match companion {
            Some(c) if c.len() >= 6 => {
                let burst = c[2] as u32;
                let per_interval = u16::from_le_bytes([c[4], c[5]]) as u32;
                // A companion that says nothing about the bytes per interval
                // still says how many packets a burst is, and §4.14.2 makes
                // the payload the product when the field is not used.
                let esit = if per_interval == 0 {
                    mps * (burst + 1)
                } else {
                    per_interval
                };
                (burst, esit)
            }
            _ => (0, mps),
        },
        3 => {
            let extra = ((w_max_packet >> 11) & 0x3) as u32;
            (extra, mps * (extra + 1))
        }
        _ => (0, mps),
    }
}

/// The SuperSpeed Endpoint Companion Descriptor belonging to the endpoint
/// descriptor that starts at `at` in `raw`, if there is one.
///
/// "Belonging to" is positional and only positional: USB 3.2 §9.6.7 puts it
/// **immediately** after its endpoint descriptor. A companion further along
/// belongs to a later endpoint, so only the very next descriptor counts.
pub(super) fn ss_companion(raw: &[u8], at: usize) -> Option<&[u8]> {
    let dl = *raw.get(at)? as usize;
    if dl < 2 {
        return None;
    }
    let next = at.checked_add(dl)?;
    let nl = *raw.get(next)? as usize;
    if nl < 6 || next + nl > raw.len() || raw.get(next + 1)? != &USB_DESC_SS_EP_COMPANION {
        return None;
    }
    Some(&raw[next..next + nl])
}

/// What a device's `bMaxPacketSize0` means in bytes, for a device at PORTSC
/// speed code `speed`, or `None` when the byte says nothing this speed
/// allows and the size EP0 was opened with has to stand.
///
/// **On SuperSpeed the byte is an exponent, not a count** (USB 3.2 §9.6.1):
/// the only value a SuperSpeed device may report is 9, and it means 2^9 =
/// 512 bytes. Read as a count, that 9 went into an Evaluate Context as a Max
/// Packet Size of nine bytes -- over the 512 the context had been opened
/// with correctly -- and every control transfer after it was being cut into
/// nine-byte packets by a device sending 512. That is the enumeration of a
/// USB 3.0 device failing at the configuration descriptor.
///
/// Below SuperSpeed the byte is a count, and USB 2.0 §9.6.1 allows exactly
/// 8 for low speed, 64 for high speed, and 8, 16, 32 or 64 for full speed.
/// Anything else is a device making something up, and a Max Packet Size the
/// spec does not list is a Parameter Error on a strict controller.
pub(super) fn ep0_max_packet(speed: u8, raw: u8) -> Option<u32> {
    match speed {
        // Low speed: 8 bytes, and nothing else exists.
        2 => (raw == 8).then_some(8),
        // Full speed.
        1 => matches!(raw, 8 | 16 | 32 | 64).then(|| raw as u32),
        // High speed.
        3 => (raw == 64).then_some(64),
        // SuperSpeed and above: an exponent. 9 is the only legal one; a
        // smaller one is still honoured as an exponent (it is what the field
        // means at this speed) as long as it names at least one packet of 8
        // bytes, which is the floor every speed shares.
        4..=6 => (3..=9).contains(&raw).then(|| 1u32 << raw),
        _ => None,
    }
}

/// The class's interrupt IN endpoint: `(bEndpointAddress, wMaxPacketSize,
/// bInterval, the companion descriptor's bytes)`.
///
/// The **raw** `wMaxPacketSize`, not the masked packet size: its bits 12:11
/// are the high-speed transactions per microframe and the caller needs them
/// for the Endpoint Context (see [`periodic_burst_and_esit`]). The companion
/// comes out as an owned copy because the borrow of `raw` does not outlive the
/// control transfer that read it.
pub(super) fn class_int_in_endpoint(
    raw: &[u8],
    class: u8,
) -> Option<(u8, u16, u8, Option<Vec<u8>>)> {
    let mut inside = false;
    let mut o = 0usize;
    while o + 2 <= raw.len() {
        let dl = raw[o] as usize;
        if dl < 2 || o + dl > raw.len() {
            break;
        }
        let d = &raw[o..o + dl];
        let dt = d[1];
        if dt == USB_DESC_IFACE && dl >= 9 {
            inside = d[5] == class;
        }
        if dt == USB_DESC_EP && dl >= 7 && inside {
            let addr = d[2];
            // Interrupción (bmAttributes bits 1:0 = 3) y dirección IN.
            if (addr & 0x80) != 0 && (d[3] & 3) == 3 {
                return Some((
                    addr,
                    u16::from_le_bytes([d[4], d[5]]),
                    d[6],
                    ss_companion(raw, o).map(|c| c.to_vec()),
                ));
            }
        }
        o += dl;
    }
    None
}
