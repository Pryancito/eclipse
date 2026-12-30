//! Un **teclado de verdad dentro de sway**, con `zwp_virtual_keyboard_v1`.
//!
//! Igual que el raton virtual: el teclado se crea en el compositor, se le da un
//! mapa, y lo que llega al panel por el otro lado son eventos de `wl_keyboard`
//! normales, con su mapa por un descriptor de fichero. O sea que lo que se
//! prueba es el camino entero, incluido leer el mapa que manda el compositor.
//!
//! El mapa que se sube es el **español**, construido con kbvm a partir de los
//! nombres de XKB, que es lo que haria un compositor.
#![allow(dead_code)]

use std::io::{Seek, Write};
use std::os::fd::AsFd;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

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
sordo!(ZwpVirtualKeyboardManagerV1, ());
sordo!(ZwpVirtualKeyboardV1, ());

/// Un teclado virtual conectado al compositor que diga el entorno.
pub struct TecladoVirtual {
    conexion: Connection,
    cola: wayland_client::EventQueue<Estado>,
    teclado: ZwpVirtualKeyboardV1,
    tiempo: u32,
}

impl TecladoVirtual {
    /// Crea el teclado y le sube el mapa de `disposicion` (`es`, `us`...).
    ///
    /// `None` si el compositor no sirve el protocolo, que en sway no pasa.
    pub fn nuevo_en(
        disposicion: &str,
        directorio: &std::path::Path,
        pantalla: &str,
    ) -> Option<TecladoVirtual> {
        // Al socket **por su ruta** y no por el entorno: aqui el compositor no
        // es el del proceso (el terminal es otro proceso, con su entorno), y
        // cambiar una variable de entorno en edicion 2024 es `unsafe`, porque
        // es del proceso entero y hay hilos corriendo.
        let socket = std::os::unix::net::UnixStream::connect(directorio.join(pantalla)).ok()?;
        let conexion = Connection::from_socket(socket).ok()?;
        let (globals, cola) = registry_queue_init::<Estado>(&conexion).ok()?;
        let qh = cola.handle();
        let asiento: wl_seat::WlSeat = globals.bind(&qh, 1..=9, ()).ok()?;
        let gestor: ZwpVirtualKeyboardManagerV1 = globals.bind(&qh, 1..=1, ()).ok()?;
        let teclado = gestor.create_virtual_keyboard(&asiento, &qh, ());

        // El mapa va por un descriptor de fichero, como manda el protocolo. Un
        // fichero temporal normal vale: el compositor lo mapea y lo cierra.
        let mapa = mapa_de_nombres(disposicion);
        let mut fichero = tempfile()?;
        fichero.write_all(mapa.as_bytes()).ok()?;
        fichero.write_all(&[0]).ok()?;
        fichero.flush().ok()?;
        fichero.rewind().ok()?;
        teclado.keymap(
            wl_keyboard::KeymapFormat::XkbV1 as u32,
            fichero.as_fd(),
            mapa.len() as u32 + 1,
        );

        let mut yo = TecladoVirtual { conexion, cola, teclado, tiempo: 0 };
        yo.enviar();
        Some(yo)
    }

    fn ahora(&mut self) -> u32 {
        self.tiempo += 10;
        self.tiempo
    }

    fn enviar(&mut self) {
        let _ = self.conexion.flush();
        let _ = self.cola.roundtrip(&mut Estado);
    }

    /// Pulsa y suelta una tecla, por su codigo de evdev (el mismo que
    /// `wl_keyboard.key`).
    pub fn teclear(&mut self, codigo: u32) {
        let tiempo = self.ahora();
        self.teclado.key(tiempo, codigo, 1);
        self.enviar();
        let tiempo = self.ahora();
        self.teclado.key(tiempo, codigo, 0);
        self.enviar();
    }

    /// Deja un modificador pulsado o lo suelta; la mascara es la de XKB (1 es
    /// mayusculas).
    pub fn modificadores(&mut self, pulsados: u32) {
        self.teclado.modifiers(pulsados, 0, 0, 0);
        self.enviar();
    }
}

impl Drop for TecladoVirtual {
    fn drop(&mut self) {
        self.teclado.destroy();
        let _ = self.conexion.flush();
    }
}

/// Un fichero temporal que se borra solo.
/// El mapa de XKB de una disposicion, en texto, como lo manda un compositor.
///
/// Son las cuatro lineas de `lunui::teclas::mapa_de_nombres`, copiadas con su
/// `kbvm` y sin traerse LunUI entero: este fork no depende de LunUI, y un arnes
/// de tests no es sitio para abrir esa puerta.
fn mapa_de_nombres(disposicion: &str) -> String {
    use kbvm::xkb::Context;
    use kbvm::xkb::diagnostic::Diagnostic;
    use kbvm::xkb::rmlvo::Group;

    let contexto = Context::default();
    let mut avisos: Vec<Diagnostic> = Vec::new();
    let grupos: Vec<Group<'_>> = Group::from_layouts_and_variants(disposicion, "").collect();
    let mapa = contexto.keymap_from_names(&mut avisos, None, None, Some(&grupos), None);
    mapa.format().to_string()
}

fn tempfile() -> Option<std::fs::File> {
    let ruta = std::env::temp_dir().join(format!("lunarterm-mapa-{}", std::process::id()));
    let fichero = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&ruta)
        .ok()?;
    // Borrado del directorio y vivo mientras quede el descriptor, que es como
    // se hace un fichero temporal en unix sin traerse una crate.
    let _ = std::fs::remove_file(&ruta);
    Some(fichero)
}
