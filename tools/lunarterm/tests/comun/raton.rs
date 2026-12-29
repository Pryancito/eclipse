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
    /// El ultimo punto pedido, para no pedir dos veces el mismo. Ver
    /// [`RatonVirtual::mover_a`].
    donde: Option<(u32, u32)>,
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
            donde: None,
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
    ///
    /// **Garantiza que el raton se MUEVE de verdad.** Pedir el punto en el que
    /// el raton ya esta no manda nada, y lo caro no es el movimiento perdido:
    /// es que **el clic que va detras tampoco llega**, sin un solo error que
    /// mirar. Es la misma trampa que ya mordio con el `Entra` y con el foco del
    /// teclado, y se cazo otra vez aqui: con el desfase del marco a cero, el
    /// punto calculado coincidia con el de la entrada y el clic se perdia.
    ///
    /// Asi que si el punto es el mismo de la vez anterior, primero se da un
    /// empujon a un lado y luego se va al punto: dos movimientos de verdad.
    pub fn mover_a(&mut self, x: u32, y: u32, ancho: u32, alto: u32) {
        if self.donde == Some((x, y)) {
            let empujon = if x > 8 { x - 4 } else { x + 4 };
            self.mover_crudo(empujon.clamp(1, ancho.saturating_sub(1)), y, ancho, alto);
        }
        self.mover_crudo(x, y, ancho, alto);
        self.donde = Some((x, y));
    }

    /// El movimiento tal cual, sin mirar de donde viene.
    fn mover_crudo(&mut self, x: u32, y: u32, ancho: u32, alto: u32) {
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

/// Pone el raton en un punto **de la ventana**, en las coordenadas en las que
/// viven los controles, y deja ahi el puntero listo para un clic.
///
/// El arnes **no sabe, y no debe suponer, donde esta la ventana**. Tres cosas
/// se interponen entre las coordenadas de PANTALLA en las que se mueve el raton
/// virtual y las de VENTANA, y las tres cambian con el compositor y su
/// configuracion:
///
/// - **El marco.** Si el compositor decora la ventana, la superficie empieza
///   desplazada: 2 px a los lados y 25 arriba en sway. Un clic calculado a
///   pelo cae en la barra del titulo, y lo unico que llega es un `Sale`.
/// - **La colocacion.** Una ventana de 640x480 puede estar estirada a toda la
///   pantalla, centrada o en una esquina.
/// - **Y que las dos cosas cambian DESPUES de abrir.** Medido aqui: el acuerdo
///   de decoracion de `xdg-decoration` termina cuando termina, y la misma
///   ventana que un momento antes empezaba en el origen pasa a empezar en
///   (2, 25.5). Un desfase medido una vez caduca.
///
/// Por eso esto no mide y apunta: **apunta, mira donde dice el compositor que
/// ha caido el raton, corrige y repite** hasta acertar. Las posiciones de
/// `Entra` y `Mueve` vienen relativas a la superficie, asi que el error es una
/// resta, y dos o tres vueltas bastan.
///
/// Trampa de la que hay que acordarse: **`atender` se come la cola**, asi que
/// esto bombea a mano y lee los eventos el mismo. Si alguien llama a `atender`
/// entre medias, aqui no llega nada.
pub fn apuntar_en_la_ventana(
    raton: &mut RatonVirtual,
    ventana: &mut lunui::ventana::Ventana,
    destino: (u32, u32),
    pantalla: (u32, u32),
) {
    let (ancho, alto) = ventana.medida();
    // Por donde empezar a buscar. Los dos primeros son lo probable -- la
    // ventana en el origen, o centrada en la pantalla -- y la rejilla es el
    // respaldo, que cubre cualquier colocacion con 25 movimientos.
    let mut candidatos = vec![
        (destino.0, destino.1),
        (
            pantalla.0 / 2 + destino.0 - ancho / 2,
            pantalla.1 / 2 + destino.1 - alto / 2,
        ),
    ];
    for fila in 1..=5 {
        for columna in 1..=5 {
            candidatos.push((pantalla.0 * columna / 6, pantalla.1 * fila / 6));
        }
    }

    let mut apunte = candidatos.remove(0);
    for intento in 0..12 {
        // **Lo viejo, fuera antes de mover.** Esperar a que HAYA posicion no
        // sirve: la de la vuelta anterior sigue en la cola, se lee esa, el
        // error sale de un sitio en el que el raton ya no esta y el lazo
        // apunta cada vez mas lejos en vez de converger. Hay que esperar a que
        // la posicion CAMBIE, y la forma barata de hacerlo es vaciar la cola
        // justo antes de mover. Lo encontro el hilo de LunarTerm con un lazo
        // que se iba a -3226.
        let _ = ventana.bombear(false);
        let _ = ventana.eventos_del_puntero();

        raton.mover_a(
            apunte.0.clamp(1, pantalla.0 - 1),
            apunte.1.clamp(1, pantalla.1 - 1),
            pantalla.0,
            pantalla.1,
        );
        match donde_cayo(ventana) {
            Some((x, y)) => {
                // El error, en pixeles de ventana, y la correccion del apunte.
                let (ex, ey) = (destino.0 as f64 - x, destino.1 as f64 - y);
                if ex.abs() <= 1.0 && ey.abs() <= 1.0 {
                    // Una ultima pasada por el mismo punto, **sin leer nada**:
                    // los eventos de buscar se los ha comido esta funcion, y
                    // quien llama necesita que le llegue un movimiento a su
                    // ventana para que FerroUI sepa que el raton esta ahi.
                    // `mover_a` ya da el empujon de ida y vuelta por su cuenta,
                    // porque pedir el punto en el que el raton ya esta no
                    // manda nada.
                    raton.mover_a(apunte.0, apunte.1, pantalla.0, pantalla.1);
                    return;
                }
                apunte = (
                    (apunte.0 as f64 + ex).max(1.0) as u32,
                    (apunte.1 as f64 + ey).max(1.0) as u32,
                );
            }
            // Ahi no habia ventana: se prueba el siguiente punto.
            None => {
                apunte = candidatos.pop().unwrap_or_else(|| {
                    panic!("el raton no encontro la ventana (intento {intento})")
                })
            }
        }
    }
    panic!("el raton no llego a {destino:?} dentro de la ventana en doce intentos");
}

/// Donde dice el compositor que esta el raton, en coordenadas de la ventana, o
/// `None` si no dijo nada en lo que se tarda en atender un movimiento.
fn donde_cayo(ventana: &mut lunui::ventana::Ventana) -> Option<(f64, f64)> {
    let empezo = std::time::Instant::now();
    let mut ultimo = None;
    while empezo.elapsed() < std::time::Duration::from_millis(400) {
        let _ = ventana.bombear(false);
        for e in ventana.eventos_del_puntero() {
            match e {
                lunui::plataforma::Puntero::Entra { x, y }
                | lunui::plataforma::Puntero::Mueve { x, y } => ultimo = Some((x, y)),
                // Un `Sale` invalida lo anterior: el raton ya no esta aqui.
                lunui::plataforma::Puntero::Sale => ultimo = None,
                _ => {}
            }
        }
        if ultimo.is_some() {
            return ultimo;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    ultimo
}

impl Drop for RatonVirtual {
    fn drop(&mut self) {
        self.puntero.destroy();
        let _ = self.conexion.flush();
    }
}
