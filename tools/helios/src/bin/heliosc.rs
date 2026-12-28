//! `heliosc`: Helios as a compositor, inside labwc.
//!
//! It opens an ordinary window —an xdg-shell surface with a `wl_shm` buffer,
//! the same kind the rest of Helios draws into— and at the same time it
//! SERVES a Wayland socket of its own. A program started against that socket
//! gets its window painted inside this one. Two compositors deep: the client
//! talks to Helios, Helios talks to labwc.
//!
//! ```sh
//! heliosc &                       # says which socket it opened
//! WAYLAND_DISPLAY=helios-1 foot   # or any other Wayland program
//! ```
//!
//! The window of the program that connects is shown and kept up to date, its
//! frame callbacks are answered so that it goes on drawing, and **the keyboard
//! and the pointer reach it**: what labwc sends to this window is forwarded
//! on, with the pointer translated into the client's own frame. What is NOT
//! here yet is dmabuf: a client that offers only that is told so.
//!
//! Note that no key closes this window: every key belongs to the client, and
//! a terminal needs Esc. It is closed the way any window is, from labwc.
//!
//! The server half lives in `helios::anidado`; this file is the window and
//! the loop that drives both halves.

use std::os::fd::{AsFd, AsRawFd};
use std::sync::Arc;
use std::time::Instant;

use helios::anidado::{Anidado, Cliente};
use lunarbar::draw::Rgb;
use lunarbar::fill_guard;
use lunarbar::proc::{map_shm_pool, pool_geometry};
use smithay::input::pointer::AxisFrame;
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use wayland_client::{
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client as inhibit;
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// What is behind the client's window, and around it when it is smaller than
/// this one: the same near-black the scenes use, so a nested window does not
/// look like a hole.
const FONDO: Rgb = (0x08, 0x0e, 0x1a);

/// What labwc sent to this window, waiting to be handed to the client.
///
/// A queue rather than a call straight through, because the two halves are two
/// different borrows: the client's events arrive with only `Marco` in hand and
/// the server is the one that needs them. Draining it in the loop keeps that
/// plain instead of threading the server through every handler.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Entrada {
    /// A key: Wayland keycode, pressed, and when.
    Tecla(u32, bool, u32),
    /// Where the pointer is, in this window's own coordinates. Negative is
    /// the pointer having left.
    Donde(f64, f64, u32),
    Boton(u32, bool, u32),
    Rueda(wl_pointer::Axis, f64, u32),
}

const MIN_W: i32 = 160;
const MIN_H: i32 = 120;

/// Start what a key of Helios' own asks for, inside Helios: the child is
/// pointed at the nested socket and not at labwc's, or it would open outside
/// the window that asked for it.
///
/// `Command` and not a shell: nothing here comes from a client.
/// Say whether Helios can take a frame straight from the card.
///
/// Out loud either way, and this is the point of it: a client that cannot
/// hand over a dmabuf falls back to its CPU painter and SAYS SO -- that line
/// is what Moebius photographed. Having Helios answer the same question from
/// its own side turns «no dmabuf» from a mystery into one of two sentences.
fn dice_lo_de_la_tarjeta(r: Result<(), String>) {
    match r {
        Ok(()) => {
            eprintln!("heliosc: sirviendo dmabuf; lo que se pinte en la tarjeta entra tal cual")
        }
        Err(e) => eprintln!("heliosc: sin dmabuf ({e}); lo de dentro se pintara en la CPU"),
    }
}

fn lanza(o: helios::anidado::Orden, socket: &str) {
    let orden = match o {
        // Nothing to start: the key was already answered when it went down.
        // `Siguiente` (Alt+Tab) tampoco llega aqui, porque Helios lo hace el
        // mismo; esta en el match para que añadir una orden nueva no se
        // cuele sin pasar por este sitio.
        helios::anidado::Orden::Soltada
        | helios::anidado::Orden::Siguiente
        | helios::anidado::Orden::Cierra
        | helios::anidado::Orden::Maximiza
        // La sesion la atiende antes de llegar aqui, y dentro de una ventana
        // de labwc no se da.
        | helios::anidado::Orden::Salir => return,
        // The desktop's own wrapper, which is what every other path to a
        // terminal in Eclipse goes through (it finds foot, fixes the locale
        // and keeps a log). `HELIOSC_TERMINAL` for anyone who wants another.
        helios::anidado::Orden::Terminal => std::env::var("HELIOSC_TERMINAL")
            .ok()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "/usr/local/bin/eclipse-terminal".into()),
        // The `helios` next to this binary first: whoever is trying a build
        // by hand wants the one they just built, not the installed one.
        helios::anidado::Orden::Cajetin => std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("helios")))
            .filter(|p| p.exists())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/usr/local/bin/helios".into()),
    };
    match std::process::Command::new(&orden)
        .env("WAYLAND_DISPLAY", socket)
        .spawn()
    {
        Ok(_) => eprintln!("heliosc: lanzado «{orden}» dentro de Helios"),
        Err(e) => eprintln!("heliosc: no se pudo lanzar «{orden}»: {e}"),
    }
}

fn main() {
    let (mut ancho, mut alto) = (helios::anidado::ANCHO, helios::anidado::ALTO);
    let mut sesion = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--tam" => {
                if let Some((w, h)) = args.next().and_then(|v| partir_tam(&v)) {
                    ancho = w;
                    alto = h;
                }
            }
            // Helios as Eclipse's OWN session, on the hardware: no window
            // and nobody underneath. `eclipse-helios-sesion` passes it.
            "--sesion" | "--session" => sesion = true,
            "--ayuda" | "--help" | "-h" => {
                eprintln!(
                    "heliosc: Helios como compositor anidado.\n\
                     \n\
                     Uso: heliosc [--tam ANCHOxALTO] [--sesion]\n\
                     \n\
                     Abre una ventana y sirve un socket de Wayland propio. Lo que\n\
                     se lance contra ese socket se pinta dentro de la ventana:\n\
                     \n\
                     \x20   heliosc &\n\
                     \x20   WAYLAND_DISPLAY=helios-1 foot\n\
                     \n\
                     Con --sesion no abre ventana: toma la pantalla, el teclado y\n\
                     el raton de la maquina. Es lo que arranca «desktop=helios»."
                );
                return;
            }
            otro => eprintln!("heliosc: «{otro}» no es una opcion; prueba --ayuda"),
        }
    }

    if sesion {
        std::process::exit(en_la_maquina(ancho, alto));
    }

    // The server first: if the socket cannot be opened there is no point in
    // drawing a window to show nothing in.
    let mut display: Display<Anidado> = match Display::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("heliosc: no se pudo crear el servidor Wayland: {e}");
            std::process::exit(1);
        }
    };
    let mut dh = display.handle();
    let mut servidor = Anidado::nuevo(&dh);
    servidor.abre_el_seat(&dh);
    servidor.abre_la_pantalla(&dh, ancho, alto);
    servidor.abre_la_lista_de_ventanas(&dh);
    dice_lo_de_la_tarjeta(servidor.abre_la_tarjeta(&dh));
    let socket = match ListeningSocket::bind_auto("helios", 1..32) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("heliosc: no se pudo abrir el socket: {e}");
            std::process::exit(1);
        }
    };
    let nombre = socket
        .socket_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    eprintln!("heliosc: sirviendo en «{nombre}»; lanza algo con WAYLAND_DISPLAY={nombre}");

    // And now the window, as a client of labwc.
    let Ok(conn) = lunarbar::wl::connect() else {
        eprintln!("heliosc: no hay compositor Wayland donde abrir la ventana");
        std::process::exit(1);
    };
    let mut st = Marco {
        compositor: None,
        shm: None,
        wm: None,
        seat: None,
        teclado: None,
        raton: None,
        superficie: None,
        xdg: None,
        toplevel: None,
        buffer: None,
        map: std::ptr::null_mut(),
        len: 0,
        pendiente: (0, 0),
        w: 0,
        h: 0,
        hecho: false,
        pinta: true,
        entrada: Vec::new(),
        pulsadas: Vec::new(),
        inhibidor: None,
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }
    let (Some(comp), Some(wm)) = (st.compositor.clone(), st.wm.clone()) else {
        eprintln!("heliosc: el compositor no trae xdg-shell");
        std::process::exit(1);
    };
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    top.set_title(format!("Helios ({nombre})"));
    top.set_app_id("heliosc".into());
    top.set_min_size(MIN_W, MIN_H);
    // Ask the outer compositor to stop answering its own shortcuts while this
    // window has the keyboard. Super+Enter is already labwc's terminal and
    // Super+space its menu, so without this the two keys Helios keeps never
    // arrive. A compositor that does not offer it keeps its shortcuts, and
    // that is said once rather than left as a key that silently does nothing.
    match (st.inhibidor.as_ref(), st.seat.as_ref()) {
        (Some(m), Some(seat)) => {
            m.inhibit_shortcuts(&sup, seat, &qh, ());
        }
        _ => eprintln!(
            "heliosc: el compositor de fuera no deja inhibir sus atajos, asi que\n\
             Super+Enter y Super+espacio se los queda el y no llegan aqui"
        ),
    }
    sup.commit();
    st.superficie = Some(sup);
    st.xdg = Some(xs);
    st.toplevel = Some(top);
    st.pendiente = (ancho as i32, alto as i32);
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }

    let arranque = Instant::now();
    while !st.hecho {
        let _ = conn.flush();
        let _ = display.flush_clients();
        // Three things can wake this up: labwc, a program that wants to
        // connect, and a program that is already connected.
        let mut fds = [
            libc::pollfd {
                fd: conn.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: socket.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: display.backend().poll_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: three descriptors this process owns, with a timeout.
        unsafe { libc::poll(fds.as_mut_ptr(), 3, 32) };

        if fds[1].revents & libc::POLLIN != 0 {
            match socket.accept() {
                Ok(Some(flujo)) => {
                    if let Err(e) = dh.insert_client(flujo, Arc::new(Cliente::default())) {
                        eprintln!("heliosc: no se pudo aceptar el cliente: {e}");
                    } else {
                        eprintln!("heliosc: un cliente se ha conectado");
                        servidor.configura(st.w.max(1), st.h.max(1));
                    }
                }
                Ok(None) => {}
                Err(e) => eprintln!("heliosc: el socket fallo: {e}"),
            }
        }
        if display.dispatch_clients(&mut servidor).is_err() {
            eprintln!("heliosc: el servidor Wayland se ha caido");
            break;
        }
        if queue.dispatch_pending(&mut st).is_err() {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            if let Some(g) = queue.prepare_read() {
                let _ = g.read();
            }
            if queue.dispatch_pending(&mut st).is_err() {
                break;
            }
        }
        // What labwc sent to this window goes to the client, in order.
        for e in st.entrada.drain(..) {
            match e {
                Entrada::Tecla(code, pulsada, t) => {
                    if let Some(o) = servidor.tecla(code, pulsada, t) {
                        lanza(o, &nombre);
                    }
                }
                Entrada::Donde(x, y, t) => servidor.raton_en(st.w, st.h, x, y, t),
                Entrada::Boton(b, pulsado, t) => servidor.raton_boton(b, pulsado, t),
                Entrada::Rueda(eje, v, t) => {
                    let eje = match eje {
                        wl_pointer::Axis::VerticalScroll => smithay::backend::input::Axis::Vertical,
                        _ => smithay::backend::input::Axis::Horizontal,
                    };
                    servidor.rueda(AxisFrame::new(t).value(eje, v));
                }
            }
        }
        if let Some(q) = servidor.queja.take() {
            eprintln!("heliosc: {q}");
        }
        if servidor.cambio || st.pinta {
            servidor.cambio = false;
            st.pinta = false;
            st.pintar(|d, w, h| servidor.compon(d, w, h));
            // Only once the frame is on its way to labwc: that is what the
            // client is waiting to hear before it draws the next one.
            servidor.listo(arranque.elapsed().as_millis() as u32);
        }
    }
    if let Some(t) = st.toplevel.take() {
        t.destroy();
    }
    if let Some(x) = st.xdg.take() {
        x.destroy();
    }
    if let Some(s) = st.superficie.take() {
        s.destroy();
    }
    let _ = conn.flush();
}

/// `800x600` as a pair, or `None`.
fn partir_tam(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once(['x', 'X'])?;
    let (a, b) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
    (a >= MIN_W as u32 && b >= MIN_H as u32).then_some((a, b))
}

/// Helios' own window: the frame the nested client is drawn inside.
struct Marco {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    teclado: Option<wl_keyboard::WlKeyboard>,
    raton: Option<wl_pointer::WlPointer>,
    superficie: Option<wl_surface::WlSurface>,
    xdg: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    buffer: Option<wl_buffer::WlBuffer>,
    map: *mut u8,
    len: usize,
    pendiente: (i32, i32),
    w: u32,
    h: u32,
    hecho: bool,
    pinta: bool,
    entrada: Vec<Entrada>,
    /// Las teclas pulsadas ahora, para soltarlas al perder el foco.
    pulsadas: Vec<u32>,
    /// The outer compositor's shortcut inhibitor, if it has one. Without it
    /// labwc answers Super+Enter and Super+space itself and the keys never
    /// reach this window, so Helios' own two keys would do nothing inside.
    inhibidor: Option<
        inhibit::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    >,
}

impl Marco {
    /// Paint the frame: the background, and the client's window on top of it.
    fn pintar<F: FnOnce(&mut [u8], u32, u32)>(&mut self, pinta: F) {
        let (Some(sup), Some(buf)) = (self.superficie.clone(), self.buffer.clone()) else {
            return;
        };
        if self.map.is_null() {
            return;
        }
        // SAFETY: `map` is the `len` bytes mapped for this surface's buffer.
        let datos = unsafe { std::slice::from_raw_parts_mut(self.map, self.len) };
        let (b, g, r) = (FONDO.2, FONDO.1, FONDO.0);
        for p in datos.as_chunks_mut::<4>().0 {
            p[0] = b;
            p[1] = g;
            p[2] = r;
            p[3] = 0xff;
        }
        pinta(datos, self.w, self.h);
        sup.attach(Some(&buf), 0, 0);
        sup.damage_buffer(0, 0, self.w as i32, self.h as i32);
        sup.commit();
    }

    fn configurar(&mut self, qh: &QueueHandle<Marco>) {
        let Some(shm) = self.shm.clone() else { return };
        let (pw, ph) = self.pendiente;
        let w = if pw > 0 { pw as u32 } else { MIN_W as u32 };
        let h = if ph > 0 { ph as u32 } else { MIN_H as u32 };
        if fill_guard::check_buffer(w as usize, h as usize).is_err() {
            return;
        }
        if self.w != w || self.h != h || self.buffer.is_none() {
            let Some(geom) = pool_geometry(w, h) else {
                return;
            };
            let Some((map, fd)) = map_shm_pool(geom.frame_size, "heliosc") else {
                return;
            };
            if let Some(b) = self.buffer.take() {
                b.destroy();
            }
            if !self.map.is_null() {
                unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
            }
            let pool = shm.create_pool(fd.as_fd(), geom.frame_size as i32, qh, ());
            self.buffer = Some(pool.create_buffer(
                0,
                w as i32,
                h as i32,
                geom.stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                (),
            ));
            pool.destroy();
            self.map = map;
            self.len = geom.frame_size;
            self.w = w;
            self.h = h;
        }
        self.pinta = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Marco {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Marco>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => st.wm = Some(reg.bind(name, version.min(2), qh, ())),
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    st.inhibidor = Some(reg.bind(name, 1, qh, ()))
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Marco {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Marco>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Marco {
    fn event(
        st: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Marco>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            st.configurar(qh);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Marco {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Marco>,
    ) {
        match ev {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    st.pendiente = (width, height);
                }
            }
            xdg_toplevel::Event::Close => st.hecho = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Marco {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Marco>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = ev
        {
            if caps.contains(wl_seat::Capability::Keyboard) && st.teclado.is_none() {
                st.teclado = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && st.raton.is_none() {
                st.raton = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Marco {
    fn event(
        st: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Marco>,
    ) {
        // **Al irse el foco se sueltan las que hubiera pulsadas**: su soltar le
        // llega a la otra ventana, y el Super o el Alt con el que se cambio de
        // ventana se quedaba puesto aqui dentro para siempre.
        if let wl_keyboard::Event::Leave { .. } = ev {
            for key in st.pulsadas.drain(..) {
                st.entrada.push(Entrada::Tecla(key, false, 0));
            }
            return;
        }
        // Every key belongs to the nested client, this window keeps none for
        // itself, and the modifiers are not forwarded: smithay keeps the xkb
        // state from the keys themselves, so sending labwc's modifier state
        // on top would count every Shift twice.
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(estado),
            time,
            ..
        } = ev
        {
            let pulsada = estado == wl_keyboard::KeyState::Pressed;
            st.pulsadas.retain(|&k| k != key);
            if pulsada {
                st.pulsadas.push(key);
            }
            st.entrada.push(Entrada::Tecla(key, pulsada, time));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Marco {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Marco>,
    ) {
        match ev {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => st.entrada.push(Entrada::Donde(surface_x, surface_y, 0)),
            wl_pointer::Event::Motion {
                time,
                surface_x,
                surface_y,
            } => st.entrada.push(Entrada::Donde(surface_x, surface_y, time)),
            // The pointer leaving is sent as a move to nowhere, which is what
            // makes a client's hover stop when it should.
            wl_pointer::Event::Leave { .. } => st.entrada.push(Entrada::Donde(-1.0, -1.0, 0)),
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(estado),
                time,
                ..
            } => st.entrada.push(Entrada::Boton(
                button,
                estado == wl_pointer::ButtonState::Pressed,
                time,
            )),
            wl_pointer::Event::Axis {
                time,
                axis: WEnum::Value(eje),
                value,
            } => st.entrada.push(Entrada::Rueda(eje, value, time)),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(Marco: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(Marco: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Marco: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Marco: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(Marco: ignore wl_buffer::WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_tamaño_se_lee_o_se_rechaza() {
        assert_eq!(partir_tam("800x600"), Some((800, 600)));
        assert_eq!(partir_tam("1024X768"), Some((1024, 768)));
        assert_eq!(partir_tam("800"), None);
        assert_eq!(partir_tam("axb"), None);
        // Too small to hold anything: refused rather than clamped, so the
        // window is the size that was asked for or the default.
        assert_eq!(partir_tam("10x10"), None);
    }
}

wayland_client::delegate_noop!(Marco: ignore inhibit::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1);
wayland_client::delegate_noop!(Marco: ignore inhibit::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1);

// -- Helios as Eclipse's own session ----------------------------------------

/// Helios on the hardware: no window, nobody underneath.
///
/// The same `Anidado` that serves clients inside labwc, with the machine's
/// own screen, keyboard and mouse under it instead of a `wl_surface`. The
/// loop is the nested one with two descriptors swapped: libinput in place of
/// labwc's connection, and the frame copied into the card's scanout buffer
/// in place of a `wl_buffer`.
///
/// **It writes `/run/helios-vivo` after its first frame**, and that is not a
/// detail: `eclipse-helios-sesion` waits for exactly that and falls back to
/// labwc without it. A Helios that comes up and never draws must not be
/// allowed to keep the screen.
#[cfg(feature = "sesion")]
fn en_la_maquina(_ancho: u32, _alto: u32) -> i32 {
    use helios::pantalla::{Hecho, Pantalla, Teclas};
    use smithay::backend::session::libseat::LibSeatSession;

    let (mut sesion, _aviso) = match LibSeatSession::new() {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "heliosc: no hay asiento que tomar ({e}).\n\
                 Hace falta seatd corriendo y un sitio en el; es lo mismo que\n\
                 espera labwc, y el servicio lo pide con «requires = seatd»."
            );
            std::process::exit(1);
        }
    };
    let ruta = helios::pantalla::ruta_de_la_tarjeta();
    let mut pantalla = match Pantalla::abre(&mut sesion, &ruta) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("heliosc: no se pudo tomar la pantalla: {e}");
            std::process::exit(1);
        }
    };
    let (ancho, alto) = (pantalla.ancho, pantalla.alto);
    eprintln!(
        "heliosc: pantalla {ancho}x{alto} en {} (conector {:?})",
        ruta.display(),
        pantalla.conector
    );
    // Not fatal: a screen with no keyboard is still better than no session,
    // and this says so instead of dying at the one moment nobody can read a
    // log.
    let (mut teclas, queja) = Teclas::abre(&sesion);
    if let Some(q) = queja {
        eprintln!("heliosc: sin teclado ni raton ({q}); la sesion sigue");
    }

    let mut display: Display<Anidado> = match Display::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("heliosc: no se pudo crear el display de Wayland: {e}");
            std::process::exit(1);
        }
    };
    let mut dh = display.handle();
    let mut servidor = Anidado::nuevo(&dh);
    // Aqui no hay labwc delante: Helios coloca sus ventanas y las apila, en
    // vez de enseñar una sola a pantalla completa.
    servidor.escritorio = true;
    servidor.abre_el_seat(&dh);
    servidor.abre_la_pantalla(&dh, ancho, alto);
    servidor.abre_la_lista_de_ventanas(&dh);
    dice_lo_de_la_tarjeta(servidor.abre_la_tarjeta(&dh));
    let socket = match ListeningSocket::bind_auto("helios", 1..32) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("heliosc: no se pudo abrir el socket: {e}");
            std::process::exit(1);
        }
    };
    let nombre = socket
        .socket_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    eprintln!("heliosc: sirviendo en «{nombre}»");
    // The session's own clients find it the way every Wayland client does.
    std::env::set_var("WAYLAND_DISPLAY", &nombre);

    let t0 = std::time::Instant::now();
    let mut cuadro = vec![0u8; (ancho as usize) * (alto as usize) * 4];
    let mut donde = (ancho as f64 / 2.0, alto as f64 / 2.0);
    let mut vivo = false;
    loop {
        let _ = display.flush_clients();
        let mut fds = [
            libc::pollfd {
                fd: socket.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: display.backend().poll_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: teclas.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Sixteen milliseconds, not forever: Moebius does not want Helios
        // paced by the monitor, and a scene that moves has to be repainted
        // even when nobody touches anything.
        unsafe { libc::poll(fds.as_mut_ptr(), 3, 16) };
        if fds[0].revents & libc::POLLIN != 0 {
            if let Ok(Some(f)) = socket.accept() {
                let _ = dh.insert_client(f, Arc::new(Cliente::default()));
            }
        }
        if display.dispatch_clients(&mut servidor).is_err() {
            eprintln!("heliosc: el display de Wayland se cayo");
            return 1;
        }
        let t = t0.elapsed().as_millis() as u32;
        for h in teclas.lee() {
            match h {
                Hecho::Tecla(code, pulsada) => match servidor.tecla(code, pulsada, t) {
                    Some(helios::anidado::Orden::Salir) => {
                        eprintln!("heliosc: Ctrl+Alt+Retroceso, la sesion vuelve a labwc");
                        return 0;
                    }
                    Some(o) => lanza(o, &nombre),
                    None => {}
                },
                Hecho::Mueve(dx, dy) => {
                    donde = helios::pantalla::mueve_el_puntero(donde, (dx, dy), ancho, alto);
                    servidor.raton_en(ancho, alto, donde.0, donde.1, t);
                }
                Hecho::Boton(b, pulsado) => servidor.raton_boton(b, pulsado, t),
                Hecho::Rueda(vertical, v) => {
                    let eje = if vertical {
                        smithay::backend::input::Axis::Vertical
                    } else {
                        smithay::backend::input::Axis::Horizontal
                    };
                    servidor.rueda(AxisFrame::new(t).value(eje, v));
                }
            }
        }
        if let Some(q) = servidor.queja.take() {
            eprintln!("heliosc: {q}");
        }
        cuadro.fill(0);
        servidor.compon(&mut cuadro, ancho, alto);
        // El puntero, lo ultimo y por encima de todo: aqui no hay un labwc
        // detras que lo pinte, y un raton invisible mueve el foco y pulsa
        // botones sin que se vea donde.
        servidor.pinta_el_cursor(&mut cuadro, ancho, alto, donde.0, donde.1);
        match pantalla.presenta(&cuadro) {
            Ok(Some(q)) => eprintln!("heliosc: {q}"),
            Ok(None) => {}
            Err(e) => {
                eprintln!("heliosc: no se pudo pintar: {e}");
                return 1;
            }
        }
        servidor.listo(t);
        if !vivo {
            // Said once, after the FIRST frame is on the screen: the wrapper
            // is waiting for this and gives the session back to labwc
            // without it.
            vivo = true;
            let marca = helios::pantalla::marca_de_vivo();
            match std::fs::write(&marca, b"helios\n") {
                Ok(()) => eprintln!("heliosc: primer cuadro pintado"),
                Err(e) => eprintln!(
                    "heliosc: pintado, pero no se pudo escribir «{}» ({e}); \
                     el envoltorio va a devolverle la sesion a labwc",
                    marca.display()
                ),
            }
        }
    }
}

/// Without the `sesion` feature there is no back end to take the machine
/// with, and saying so is better than an option that quietly does nothing.
#[cfg(not(feature = "sesion"))]
fn en_la_maquina(_ancho: u32, _alto: u32) -> i32 {
    eprintln!(
        "heliosc: este binario no trae la sesion de Helios.\n\
         Se construye con «--features sesion» (DRM, libinput y libseat)."
    );
    1
}
