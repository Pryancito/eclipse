//! Las ventanas, contadas a quien las lista: `zwlr_foreign_toplevel_manager_v1`.
//!
//! **Es lo que `lunarbar` pide para tener barra de tareas.** La barra de
//! Eclipse dibuja un botón por ventana abierta y los saca de este protocolo;
//! un compositor que no lo sirve le deja la barra sin ventanas, que es casi
//! toda la barra.
//!
//! smithay **no** lo trae (sólo el `ext-foreign-toplevel-list-v1`, que es
//! otro y sólo enumera), así que aquí está escrito a mano sobre los bindings
//! de `wayland-protocols-wlr`. De lo que el protocolo ofrece, Helios sirve lo
//! que SABE hacer: decir qué ventanas hay, cómo se llaman, cuál está activa,
//! activar una y cerrarla. Minimizar, maximizar y pantalla completa se
//! aceptan y no hacen nada, porque Helios no tiene todavía esos estados y
//! **contestar que sí a algo que no se hace es peor que no ofrecerlo**: la
//! barra dibujaría una ventana minimizada que sigue en pantalla.

use crate::anidado::Anidado;
use smithay::reexports::wayland_server::{
    backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New,
};
use wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::{
    self as asa, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::{
    self as gestor, ZwlrForeignToplevelManagerV1,
};

/// La versión que Helios dice servir.
///
/// La 3 es la que trae `set_rectangle` y `set_fullscreen`; se anuncia porque
/// los clientes al día piden la mayor y se conforman con menos, pero lo que
/// de verdad se hace es lo de arriba.
pub const VERSION: u32 = 3;

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> for Anidado {
    fn bind(
        estado: &mut Self,
        dh: &DisplayHandle,
        _: &Client,
        recurso: New<ZwlrForeignToplevelManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let gestor = init.init(recurso, ());
        // Lo primero que recibe quien se apunta son las ventanas que YA
        // están: una barra que arranca con el escritorio lleno no puede
        // empezar vacía y esperar a que se abra otra.
        estado.cuenta_las_ventanas_a(dh, &gestor);
        estado.gestores.push(gestor);
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Anidado {
    fn request(
        estado: &mut Self,
        _: &Client,
        gestor: &ZwlrForeignToplevelManagerV1,
        peticion: gestor::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let gestor::Request::Stop = peticion {
            gestor.finished();
            estado.gestores.retain(|g| g != gestor);
        }
    }

    fn destroyed(estado: &mut Self, _: ClientId, gestor: &ZwlrForeignToplevelManagerV1, _: &()) {
        estado.gestores.retain(|g| g != gestor);
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Anidado {
    fn request(
        estado: &mut Self,
        _: &Client,
        asa: &ZwlrForeignToplevelHandleV1,
        peticion: asa::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(sup) = estado.ventana_del_asa(asa) else {
            return;
        };
        match peticion {
            // Lo que la barra hace al pulsar un botón: traer esa ventana.
            asa::Request::Activate { .. } => estado.levanta(&sup),
            // Cerrar de verdad se la pide AL CLIENTE, que es quien puede
            // preguntar si se guarda lo que haya sin guardar.
            asa::Request::Close => {
                if let Some(m) = estado
                    .ventanas
                    .iter()
                    .find(|m| m.surface.wl_surface() == &sup)
                {
                    m.surface.send_close();
                }
            }
            asa::Request::Destroy => estado.quita_el_asa(asa),
            // Lo demás se acepta y no se hace: ver la cabecera.
            _ => {}
        }
    }

    fn destroyed(estado: &mut Self, _: ClientId, asa: &ZwlrForeignToplevelHandleV1, _: &()) {
        estado.quita_el_asa(asa);
    }
}

/// Lo que se le cuenta de una ventana, y el orden importa: los datos, y
/// `done` al final.
///
/// **Sin `done` no se ha dicho nada**: el protocolo junta todo lo que llega
/// hasta ese evento en un solo cambio, así que una barra que no lo recibe no
/// dibuja el botón por mucho título que se le haya mandado.
pub fn cuenta(asa: &ZwlrForeignToplevelHandleV1, titulo: &str, app: &str, activa: bool) {
    asa.title(titulo.to_string());
    asa.app_id(app.to_string());
    let mut estados = Vec::new();
    if activa {
        estados.extend_from_slice(&(asa::State::Activated as u32).to_ne_bytes());
    }
    asa.state(estados);
    asa.done();
}
