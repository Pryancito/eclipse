//! Un **raton de verdad dentro de sway**, con `zwlr_virtual_pointer_v1`.
//!
//! Sway sin pantalla no tiene raton: `WLR_LIBINPUT_NO_DEVICES=1` le dice que no
//! busque ninguno. Pero sirve el protocolo de puntero virtual, que es con el que
//! `wtype` y los tests de wlroots mueven el raton, asi que un cliente puede
//! crear uno y moverlo. Lo que llega al panel por el otro lado son eventos de
//! `wl_pointer` normales, salidos del compositor: no un simulacro nuestro.
//!
//! Cada fichero de test es un binario aparte y compila este modulo entero, asi
//! que lo que use solo uno de ellos sobra en los demas.
#![allow(dead_code)]

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// El estado del cliente del raton: no escucha nada, solo manda.
struct Estado;

macro_rules! sordo {
    ($interfaz:ty, $datos:ty) => {
        impl Dispatch<$interfaz, $datos> for Estado {
            fn event(
                _: &mut Self,
                _: &$interfaz,
                _: <$interfaz as wayland_client::Proxy>::Event,
                _: &$datos,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    };
}

sordo!(wl_registry::WlRegistry, GlobalListContents);
sordo!(wl_seat::WlSeat, ());
sordo!(ZwlrVirtualPointerManagerV1, ());
sordo!(ZwlrVirtualPointerV1, ());

/// Un raton virtual conectado al compositor que diga el entorno.
pub struct RatonVirtual {
    conexion: Connection,
    cola: wayland_client::EventQueue<Estado>,
    puntero: ZwlrVirtualPointerV1,
    tiempo: u32,
}

impl RatonVirtual {
    /// Crea el raton. `None` si el compositor no sirve el protocolo, que en
    /// sway no pasa.
    pub fn nuevo() -> Option<RatonVirtual> {
        let conexion = Connection::connect_to_env().ok()?;
        let (globals, cola) = registry_queue_init::<Estado>(&conexion).ok()?;
        let qh = cola.handle();
        let asiento: wl_seat::WlSeat = globals.bind(&qh, 1..=9, ()).ok()?;
        let gestor: ZwlrVirtualPointerManagerV1 = globals.bind(&qh, 1..=2, ()).ok()?;
        let puntero = gestor.create_virtual_pointer(Some(&asiento), &qh, ());
        Some(RatonVirtual {
            conexion,
            cola,
            puntero,
            tiempo: 0,
        })
    }

    /// Cada mensaje lleva su marca de tiempo, y tienen que crecer.
    fn ahora(&mut self) -> u32 {
        self.tiempo += 10;
        self.tiempo
    }

    /// Manda lo acumulado y espera a que el compositor lo haya leido.
    fn enviar(&mut self) {
        self.puntero.frame();
        let _ = self.conexion.flush();
        let _ = self.cola.roundtrip(&mut Estado);
    }

    /// Pone el raton en un punto de la pantalla, en pixeles.
    pub fn mover_a(&mut self, x: u32, y: u32, ancho: u32, alto: u32) {
        let tiempo = self.ahora();
        self.puntero.motion_absolute(tiempo, x, y, ancho, alto);
        self.enviar();
    }

    /// Pulsa y suelta el boton izquierdo donde este el raton.
    pub fn clic(&mut self) {
        let tiempo = self.ahora();
        // 0x110 es `BTN_LEFT`, el codigo de `linux/input-event-codes.h`.
        self.puntero.button(tiempo, 0x110, ButtonState::Pressed);
        self.enviar();
        let tiempo = self.ahora();
        self.puntero.button(tiempo, 0x110, ButtonState::Released);
        self.enviar();
    }

    /// Gira la rueda `golpes` veces: positivo hacia abajo, como Wayland.
    /// Llega como una rueda de verdad: 15 pixeles y un paso por golpe.
    pub fn rueda(&mut self, golpes: i32) {
        let tiempo = self.ahora();
        self.puntero.axis_source(AxisSource::Wheel);
        self.puntero
            .axis_discrete(tiempo, Axis::VerticalScroll, 15.0 * golpes as f64, golpes);
        self.enviar();
    }
}

impl Drop for RatonVirtual {
    fn drop(&mut self) {
        self.puntero.destroy();
        let _ = self.conexion.flush();
    }
}
