//! What can be checked of a compositor with no compositor to run it in.
//!
//! The Wayland half needs a socket, two processes and a window, and that is
//! `heliosc` on his desktop. What is here is the part that is arithmetic: how
//! a client's frame lands in Helios' window.

use super::*;

fn cuadro(w: u32, h: u32, c: u8) -> Cuadro {
    Cuadro {
        ancho: w,
        alto: h,
        pixeles: vec![c; (w * h * 4) as usize],
    }
}

#[test]
fn un_cuadro_del_tamaño_de_la_ventana_la_llena() {
    let c = cuadro(4, 4, 0x77);
    let mut d = vec![0u8; 4 * 4 * 4];
    c.vuelca(&mut d, 4, 4);
    assert!(d.iter().all(|&b| b == 0x77));
}

#[test]
fn un_cuadro_mas_pequeño_va_centrado() {
    let c = cuadro(2, 2, 0x77);
    let mut d = vec![0u8; 4 * 4 * 4];
    c.vuelca(&mut d, 4, 4);
    let px = |x: usize, y: usize| d[(y * 4 + x) * 4];
    // The middle two by two, and nothing else.
    for (x, y) in [(1, 1), (2, 1), (1, 2), (2, 2)] {
        assert_eq!(px(x, y), 0x77, "({x},{y}) is not the client's");
    }
    for (x, y) in [(0, 0), (3, 0), (0, 3), (3, 3), (1, 0), (0, 1)] {
        assert_eq!(px(x, y), 0, "({x},{y}) should still be the background");
    }
}

#[test]
fn un_cuadro_mas_grande_se_recorta_y_no_se_sale() {
    // While a client catches up with a resize its frame is too big, and a
    // compositor that wrote past the end of its own window would be a crash
    // on his desktop, not a glitch.
    let c = cuadro(8, 8, 0x77);
    let mut d = vec![0u8; 4 * 4 * 4];
    c.vuelca(&mut d, 4, 4);
    assert!(d.iter().all(|&b| b == 0x77), "the window is not covered");
    assert_eq!(d.len(), 4 * 4 * 4, "the buffer grew");
}

#[test]
fn un_cuadro_vacio_no_pinta_nada() {
    let mut d = vec![9u8; 4 * 4 * 4];
    Cuadro::default().vuelca(&mut d, 4, 4);
    assert!(d.iter().all(|&b| b == 9));
    cuadro(0, 4, 1).vuelca(&mut d, 4, 4);
    assert!(d.iter().all(|&b| b == 9));
}

#[test]
fn una_ventana_de_cero_no_divide_por_cero() {
    let c = cuadro(2, 2, 0x77);
    let mut d: Vec<u8> = Vec::new();
    c.vuelca(&mut d, 0, 0);
    assert!(d.is_empty());
}

// ---------------------------------------------------------------------------
// Helios serving a real Wayland client, with no compositor and no screen.
//
// This is the part that cannot be checked by reading the code: that a program
// which connects gets a surface, is told how big to be, and that the pixels it
// paints come out the other side. The client here is `wayland-client`, the
// same library the rest of Helios uses, talking over a socket pair -- so what
// is exercised is the protocol, not a mock of it.
// ---------------------------------------------------------------------------

use smithay::reexports::wayland_server::Display;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use wayland_client::protocol as cp;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
    self as c_asa, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
    self as c_gestor, ZwlrForeignToplevelManagerV1,
};

/// The client of the test: binds what it needs and remembers what it was told.
#[derive(Default)]
struct Visita {
    compositor: Option<cp::wl_compositor::WlCompositor>,
    asiento: Option<cp::wl_seat::WlSeat>,
    /// What the seat said it has.
    capacidades: Option<cp::wl_seat::Capability>,
    /// Whether a keymap arrived, which is a client's first requirement.
    keymap: bool,
    /// The surface the keys were handed to.
    foco: bool,
    /// Which surface it was, so a test can tell the box from the window.
    foco_de: Option<wayland_client::backend::ObjectId>,
    /// What the layer surface was told: its size, and that it was configured.
    capa: Option<(u32, u32)>,
    /// Every key as it reached the client: code and whether it is pressed.
    teclas: Vec<(u32, bool)>,
    /// Where the pointer was put, in the client's OWN coordinates.
    puntero: Vec<(f64, f64)>,
    /// El serial del `enter` del puntero: sin el, `set_cursor` se ignora.
    serial_puntero: Option<u32>,
    botones: Vec<(u32, bool)>,
    ruedas: Vec<f64>,
    /// Where the popup was told to be and how big, as Helios configured it.
    popup: Option<(i32, i32, i32, i32)>,
    /// Every global Helios offers, by name.
    globales: Vec<String>,
    /// Lo que la barra (quien lista las ventanas) ha oido: por asa, su
    /// titulo, su app_id y si esta activa, y si le dijeron que se cerro.
    listadas: Vec<Listada>,
    /// Las asas, en el orden en que llegaron: `listadas[n]` es la de
    /// `asas[n]`.
    asas: Vec<ZwlrForeignToplevelHandleV1>,
    /// The registry, and the name of the decoration manager in it, so that a
    /// test can bind it without binding everything.
    reg: Option<cp::wl_registry::WlRegistry>,
    deco_name: Option<u32>,
    /// Y el de la lista de ventanas, para apuntarse a ella mas tarde.
    lista_name: Option<u32>,
    /// What the server said about who draws the decorations.
    decoracion:
        Option<wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::Mode>,
    /// The size the screen said it is.
    modo: Option<(i32, i32)>,
    shm: Option<cp::wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    /// The size Helios asked this window to be.
    dicho: Option<(i32, i32)>,
    /// Whether the toplevel was told it is active.
    activa: bool,
    configurada: bool,
    /// Whether Helios gave the buffer back, which is what lets a client with
    /// only one buffer draw a second frame.
    soltado: bool,
}

impl Dispatch<cp::wl_registry::WlRegistry, ()> for Visita {
    fn event(
        st: &mut Self,
        reg: &cp::wl_registry::WlRegistry,
        ev: cp::wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Visita>,
    ) {
        if let cp::wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            st.globales.push(interface.clone());
            st.reg = Some(reg.clone());
            if interface == "zxdg_decoration_manager_v1" {
                st.deco_name = Some(name);
            }
            if interface == "zwlr_foreign_toplevel_manager_v1" {
                st.lista_name = Some(name);
            }
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_output" => {
                    let _: cp::wl_output::WlOutput = reg.bind(name, version.min(2), qh, ());
                }
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => st.wm = Some(reg.bind(name, version.min(2), qh, ())),
                "wl_seat" => st.asiento = Some(reg.bind(name, version.min(5), qh, ())),
                "zwlr_foreign_toplevel_manager_v1" => {
                    let _: ZwlrForeignToplevelManagerV1 = reg.bind(name, version.min(3), qh, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Visita {
    fn event(
        st: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            st.configurada = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let xdg_toplevel::Event::Configure {
            width,
            height,
            states,
        } = ev
        {
            st.dicho = Some((width, height));
            // The states come as a byte array of little-endian u32s.
            let activa = xdg_toplevel::State::Activated as u32;
            st.activa = states
                .as_chunks::<4>()
                .0
                .iter()
                .any(|c| u32::from_ne_bytes(*c) == activa);
        }
    }
}

impl Dispatch<cp::wl_buffer::WlBuffer, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &cp::wl_buffer::WlBuffer,
        ev: cp::wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let cp::wl_buffer::Event::Release = ev {
            st.soltado = true;
        }
    }
}

impl Dispatch<cp::wl_callback::WlCallback, ()> for Visita {
    fn event(
        _: &mut Self,
        _: &cp::wl_callback::WlCallback,
        _: cp::wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
    }
}

impl
    Dispatch<
        wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        (),
    > for Visita
{
    fn event(
        st: &mut Self,
        _: &wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        ev: wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1 as zd;
        if let zd::Event::Configure {
            mode: wayland_client::WEnum::Value(m),
        } = ev
        {
            st.decoracion = Some(m);
        }
    }
}

wayland_client::delegate_noop!(Visita: ignore wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);

impl Dispatch<cp::wl_output::WlOutput, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &cp::wl_output::WlOutput,
        ev: cp::wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let cp::wl_output::Event::Mode { width, height, .. } = ev {
            st.modo = Some((width, height));
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &xdg_popup::XdgPopup,
        ev: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        } = ev
        {
            st.popup = Some((x, y, width, height));
        }
    }
}

wayland_client::delegate_noop!(Visita: ignore xdg_positioner::XdgPositioner);

impl Dispatch<cp::wl_seat::WlSeat, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &cp::wl_seat::WlSeat,
        ev: cp::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let cp::wl_seat::Event::Capabilities {
            capabilities: wayland_client::WEnum::Value(c),
        } = ev
        {
            st.capacidades = Some(c);
        }
    }
}

impl Dispatch<cp::wl_keyboard::WlKeyboard, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &cp::wl_keyboard::WlKeyboard,
        ev: cp::wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        match ev {
            cp::wl_keyboard::Event::Keymap { .. } => st.keymap = true,
            cp::wl_keyboard::Event::Enter { surface, .. } => {
                st.foco = true;
                st.foco_de = Some(surface.id());
            }
            cp::wl_keyboard::Event::Leave { .. } => st.foco = false,
            cp::wl_keyboard::Event::Key { key, state, .. } => st.teclas.push((
                key,
                state == wayland_client::WEnum::Value(cp::wl_keyboard::KeyState::Pressed),
            )),
            _ => {}
        }
    }
}

impl Dispatch<cp::wl_pointer::WlPointer, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &cp::wl_pointer::WlPointer,
        ev: cp::wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        match ev {
            cp::wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                st.serial_puntero = Some(serial);
                st.puntero.push((surface_x, surface_y));
            }
            cp::wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => st.puntero.push((surface_x, surface_y)),
            cp::wl_pointer::Event::Button { button, state, .. } => st.botones.push((
                button,
                state == wayland_client::WEnum::Value(cp::wl_pointer::ButtonState::Pressed),
            )),
            cp::wl_pointer::Event::Axis { value, .. } => st.ruedas.push(value),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(Visita: ignore cp::wl_compositor::WlCompositor);
wayland_client::delegate_noop!(Visita: ignore cp::wl_shm::WlShm);
wayland_client::delegate_noop!(Visita: ignore cp::wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Visita: ignore cp::wl_surface::WlSurface);
wayland_client::delegate_noop!(Visita: ignore xdg_wm_base::XdgWmBase);

/// Whether the client's socket has something waiting, without waiting itself.
fn hay_algo(conn: &Connection) -> bool {
    use std::os::fd::{AsFd, AsRawFd};
    let mut fd = libc::pollfd {
        fd: conn.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one descriptor the connection owns, and no wait at all.
    unsafe { libc::poll(&mut fd, 1, 0) };
    fd.revents & libc::POLLIN != 0
}

/// Both halves, one socket, no threads: the test drives the two by hand.
struct Banco {
    display: Display<Anidado>,
    servidor: Anidado,
    conn: Connection,
    queue: wayland_client::EventQueue<Visita>,
    visita: Visita,
}

impl Banco {
    fn nuevo() -> Banco {
        let display: Display<Anidado> = Display::new().expect("the server could not be created");
        let dh = display.handle();
        let mut servidor = Anidado::nuevo(&dh);
        servidor.abre_el_seat(&dh);
        servidor.abre_la_pantalla(&dh, 800, 600);
        let (del_cliente, del_servidor) = UnixStream::pair().expect("no socket pair");
        display
            .handle()
            .insert_client(del_servidor, Arc::new(Cliente::default()))
            .expect("the client was not accepted");
        let conn = Connection::from_socket(del_cliente).expect("the client could not connect");
        let queue = conn.new_event_queue();
        Banco {
            display,
            servidor,
            conn,
            queue,
            visita: Visita::default(),
        }
    }

    /// One turn each: the client speaks, the server answers, the client reads.
    fn bombea(&mut self) {
        for _ in 0..6 {
            let _ = self.conn.flush();
            self.display
                .dispatch_clients(&mut self.servidor)
                .expect("the server rejected the client");
            let _ = self.display.flush_clients();
            let _ = self.queue.dispatch_pending(&mut self.visita);
            // Read only what is already there. A blocking read would hang the
            // test suite the day a message stops being sent, instead of
            // failing an assert, and a test that hangs says nothing.
            if hay_algo(&self.conn) {
                if let Some(g) = self.queue.prepare_read() {
                    let _ = g.read();
                }
            }
            let _ = self.queue.dispatch_pending(&mut self.visita);
        }
    }
}

/// Un buffer shm de un color, que es lo minimo para que una superficie tenga
/// pixeles y por tanto tamaño.
fn buffer_de(
    qh: &QueueHandle<Visita>,
    shm: &cp::wl_shm::WlShm,
    w: u32,
    h: u32,
    color: [u8; 4],
) -> cp::wl_buffer::WlBuffer {
    let bytes = (w * h * 4) as usize;
    let (mapa, fd) = lunarbar::proc::map_shm_pool(bytes, "cursor").expect("no shm");
    // SAFETY: `bytes` were just mapped for this test.
    let datos = unsafe { std::slice::from_raw_parts_mut(mapa, bytes) };
    for p in datos.as_chunks_mut::<4>().0.iter_mut() {
        p.copy_from_slice(&color);
    }
    let pool = shm.create_pool(fd.as_fd(), bytes as i32, qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        cp::wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();
    buf
}

/// Lo que la barra de prueba sabe de una ventana: titulo, app_id, si esta
/// activa, si le dijeron que se cerro, y si esta maximizada o minimizada.
type Listada = (String, String, bool, bool, (bool, bool));

/// La mitad cliente de wlr-foreign-toplevel, que es lo que hace `lunarbar`.
impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Visita {
    fn event(
        st: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        ev: c_gestor::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Visita>,
    ) {
        let _ = qh;
        if let c_gestor::Event::Toplevel { toplevel } = ev {
            st.listadas
                .push((String::new(), String::new(), false, false, (false, false)));
            st.asas.push(toplevel);
        }
    }

    wayland_client::event_created_child!(Visita, ZwlrForeignToplevelManagerV1, [
        c_gestor::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Visita {
    fn event(
        st: &mut Self,
        asa: &ZwlrForeignToplevelHandleV1,
        ev: c_asa::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        let Some(n) = st.asas.iter().position(|a| a == asa) else {
            return;
        };
        let Some(e) = st.listadas.get_mut(n) else {
            return;
        };
        match ev {
            c_asa::Event::Title { title } => e.0 = title,
            c_asa::Event::AppId { app_id } => e.1 = app_id,
            c_asa::Event::State { state } => {
                // En el protocolo: 0 maximizada, 1 minimizada, 2 activa.
                let tiene = |v: u32| {
                    state
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|c| u32::from_ne_bytes(*c) == v)
                };
                e.2 = tiene(2);
                e.4 = (tiene(0), tiene(1));
            }
            c_asa::Event::Closed => e.3 = true,
            _ => {}
        }
    }
}

#[test]
fn un_cliente_de_verdad_recibe_ventana_y_se_le_pintan_los_pixeles() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();

    // Everything a program needs to open a window is offered.
    let comp = b.visita.compositor.clone().expect("no wl_compositor");
    let shm = b.visita.shm.clone().expect("no wl_shm");
    let wm = b.visita.wm.clone().expect("no xdg_wm_base");

    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();

    // Helios answers the first commit with a size and says the window is
    // active: a client that is never told it is active draws itself greyed.
    assert!(b.visita.configurada, "there was no configure");
    assert_eq!(b.visita.dicho, Some((ANCHO as i32, ALTO as i32)));
    assert!(b.visita.activa, "the window was not told it is active");
    assert_eq!(b.servidor.ventanas.len(), 1, "the window was not taken in");

    // And now the pixels. A tiny opaque buffer, filled with a colour that is
    // not a default of anything.
    let (w, h) = (4u32, 3u32);
    let paso = w * 4;
    let bytes = (paso * h) as usize;
    let (mapa, fd) = lunarbar::proc::map_shm_pool(bytes, "prueba").expect("no shm");
    // SAFETY: `bytes` were just mapped for this test.
    let datos = unsafe { std::slice::from_raw_parts_mut(mapa, bytes) };
    for (i, p) in datos.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        p.copy_from_slice(&[0x11, 0x22, 0x33, (i as u8) | 0x40]);
    }
    let pool = shm.create_pool(fd.as_fd(), bytes as i32, &qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        paso as i32,
        cp::wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    pool.destroy();
    sup.attach(Some(&buf), 0, 0);
    sup.damage_buffer(0, 0, w as i32, h as i32);
    let _frame = sup.frame(&qh, ());
    sup.commit();
    b.bombea();

    assert!(b.servidor.queja.is_none(), "{:?}", b.servidor.queja);
    let c = b.servidor.cuadro().cloned().expect("no frame arrived");
    assert_eq!((c.ancho, c.alto), (w, h));
    assert_eq!(
        c.pixeles.len(),
        bytes,
        "the frame is not the size of the window"
    );
    // Byte for byte what the client wrote, alpha included: the copy neither
    // swaps the channels nor flattens the alpha of an Argb8888 buffer.
    for (i, p) in c.pixeles.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(*p, [0x11, 0x22, 0x33, (i as u8) | 0x40], "pixel {i}");
    }
    // And it was given back, so the client can draw the next frame.
    assert!(b.visita.soltado, "the buffer was not released");

    // The frame callback is answered once the frame has been shown, which is
    // what a client that draws in a loop waits for.
    b.servidor.listo(7);
    b.bombea();

    // When the window goes, so does its frame: nothing of a program that is
    // no longer there stays on screen.
    top.destroy();
    xs.destroy();
    sup.destroy();
    b.bombea();
    assert!(b.servidor.ventanas.is_empty(), "the window did not go");
    assert!(b.servidor.cuadro().is_none(), "its last frame stayed");
}

#[test]
fn una_ventana_se_entera_de_que_cambia_de_tamaño() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    let comp = b.visita.compositor.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();

    // Helios' own window is resized by labwc, and the nested client has to be
    // told, or it goes on painting the old size for ever.
    b.servidor.configura(320, 240);
    b.bombea();
    assert_eq!(b.visita.dicho, Some((320, 240)));
}

#[test]
fn un_buffer_sin_alfa_sale_opaco() {
    // `Xrgb8888` is the other format every `wl_shm` must offer, and it is the
    // one a client uses for an opaque window. The byte where the alpha would
    // be is the one nobody reads, so a client may leave anything in it: if
    // Helios believed it, an opaque window would come out see-through.
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    let comp = b.visita.compositor.clone().unwrap();
    let shm = b.visita.shm.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();

    let (w, h) = (2u32, 2u32);
    let bytes = (w * h * 4) as usize;
    let (mapa, fd) = lunarbar::proc::map_shm_pool(bytes, "prueba").expect("no shm");
    // SAFETY: `bytes` were just mapped for this test.
    let datos = unsafe { std::slice::from_raw_parts_mut(mapa, bytes) };
    // Rubbish in the byte that is not read, zero included.
    for (i, p) in datos.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        p.copy_from_slice(&[0x11, 0x22, 0x33, (i as u8) * 7]);
    }
    let pool = shm.create_pool(fd.as_fd(), bytes as i32, &qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        cp::wl_shm::Format::Xrgb8888,
        &qh,
        (),
    );
    pool.destroy();
    sup.attach(Some(&buf), 0, 0);
    sup.commit();
    b.bombea();

    assert!(b.servidor.queja.is_none(), "{:?}", b.servidor.queja);
    let c = b.servidor.cuadro().cloned().expect("no frame arrived");
    for (i, p) in c.pixeles.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(*p, [0x11, 0x22, 0x33, 0xff], "pixel {i} is not opaque");
    }
}

#[test]
fn el_punto_de_la_ventana_se_traduce_al_cuadro_del_cliente() {
    // A 4x3 frame in a 10x10 window sits at (3,3), so a click at (5,4) of the
    // window is (2,1) of the client. Getting this wrong puts every click in
    // the client's top-left corner, which looks like it works.
    let c = cuadro(4, 3, 0);
    assert_eq!(c.donde(10, 10, 5.0, 4.0), Some((2.0, 1.0)));
    assert_eq!(c.donde(10, 10, 3.0, 3.0), Some((0.0, 0.0)));
    // The background around it is not the client's.
    assert_eq!(c.donde(10, 10, 2.9, 4.0), None);
    assert_eq!(c.donde(10, 10, 7.0, 4.0), None);
    assert_eq!(c.donde(10, 10, 5.0, 6.0), None);
    // The pointer having left is sent as a point outside everything.
    assert_eq!(c.donde(10, 10, -1.0, -1.0), None);
    // And a window with nothing in it swallows nothing.
    assert_eq!(Cuadro::default().donde(10, 10, 5.0, 5.0), None);
}

#[test]
fn al_cliente_le_llegan_las_teclas_y_el_raton() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    let comp = b.visita.compositor.clone().unwrap();
    let shm = b.visita.shm.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let asiento = b.visita.asiento.clone().expect("no wl_seat");
    b.bombea();

    // A seat with both capabilities, or a client will not even ask for them.
    let caps = b.visita.capacidades.expect("the seat said nothing");
    assert!(caps.contains(cp::wl_seat::Capability::Keyboard), "{caps:?}");
    assert!(caps.contains(cp::wl_seat::Capability::Pointer), "{caps:?}");
    let _kbd = asiento.get_keyboard(&qh, ());
    let _ptr = asiento.get_pointer(&qh, ());

    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();

    // A keymap and the focus: the two things a client needs before a key
    // means anything to it.
    assert!(b.visita.keymap, "no keymap arrived");
    assert!(b.visita.foco, "the keys were not handed to the window");

    // A frame, so that there is something to point at.
    let (w, h) = (4u32, 3u32);
    let bytes = (w * h * 4) as usize;
    let (_mapa, fd) = lunarbar::proc::map_shm_pool(bytes, "prueba").expect("no shm");
    let pool = shm.create_pool(fd.as_fd(), bytes as i32, &qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        cp::wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    pool.destroy();
    sup.attach(Some(&buf), 0, 0);
    sup.commit();
    b.bombea();

    // A key, as labwc would send it: the Wayland keycode, not a character.
    // The client applies its own keymap, as it does with a real compositor.
    b.servidor.tecla(lunarbar::keys::KEY_ENTER_WL, true, 11);
    b.servidor.tecla(lunarbar::keys::KEY_ENTER_WL, false, 12);
    b.bombea();
    assert_eq!(
        b.visita.teclas,
        vec![
            (lunarbar::keys::KEY_ENTER_WL, true),
            (lunarbar::keys::KEY_ENTER_WL, false)
        ],
        "the key did not reach the client as it came"
    );

    // And the pointer, translated into the client's own frame: the window is
    // 10x10, the frame 4x3, so it sits at (3,3).
    b.servidor.raton_en(10, 10, 5.0, 4.0, 13);
    b.bombea();
    assert_eq!(
        b.visita.puntero.last().copied(),
        Some((2.0, 1.0)),
        "the pointer did not land where it was clicked"
    );
    b.servidor.raton_boton(lunarbar::keys::BTN_LEFT, true, 14);
    b.servidor.rueda(
        smithay::input::pointer::AxisFrame::new(15)
            .value(smithay::backend::input::Axis::Vertical, 10.0),
    );
    b.bombea();
    assert_eq!(b.visita.botones, vec![(lunarbar::keys::BTN_LEFT, true)]);
    assert_eq!(b.visita.ruedas, vec![10.0]);

    // A click on the background around the frame is not the client's, and is
    // not sent as a click at its edge.
    let antes = b.visita.botones.len();
    b.servidor.raton_en(10, 10, 0.0, 0.0, 16);
    b.servidor.raton_boton(lunarbar::keys::BTN_LEFT, true, 17);
    b.bombea();
    assert_eq!(b.visita.botones.len(), antes, "a click outside got through");
}

#[test]
fn el_teclado_del_cliente_usa_la_distribucion_de_la_sesion() {
    // labwc is started with `XKB_DEFAULT_LAYOUT=es` in Eclipse, and a nested
    // compositor that handed its clients a US keymap would turn every «ñ» and
    // every accent into another character -- and look like a bug in the
    // client, not here.
    assert_eq!(distribucion_de(Some("es"), None), "es");
    assert_eq!(distribucion_de(Some(" es \n"), Some("us")), "es");
    // Then what `eclipse-kbd` persisted.
    assert_eq!(distribucion_de(None, Some("us\n")), "us");
    assert_eq!(distribucion_de(Some(""), Some("es")), "es");
    // A file with anything but a bare word on its first line is not a layout.
    assert_eq!(
        distribucion_de(None, Some("language=no\nes\n")),
        XkbConfig::default().layout
    );
    assert_eq!(distribucion_de(None, None), XkbConfig::default().layout);
}

/// A frame of `c`, attached and committed to `sup`. The map is leaked with
/// the test, which is what a test wants: the server reads the pool.
fn pinta(
    b: &mut Banco,
    qh: &QueueHandle<Visita>,
    shm: &cp::wl_shm::WlShm,
    sup: &cp::wl_surface::WlSurface,
    w: u32,
    h: u32,
    c: u8,
) {
    let bytes = (w * h * 4) as usize;
    let (mapa, fd) = lunarbar::proc::map_shm_pool(bytes, "prueba").expect("no shm");
    // SAFETY: `bytes` were just mapped for this test.
    unsafe { std::slice::from_raw_parts_mut(mapa, bytes) }.fill(c);
    let pool = shm.create_pool(fd.as_fd(), bytes as i32, qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        cp::wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();
    sup.attach(Some(&buf), 0, 0);
    sup.commit();
    b.bombea();
}

#[test]
fn un_popup_se_dibuja_donde_pide_y_se_lleva_el_puntero() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    let comp = b.visita.compositor.clone().unwrap();
    let shm = b.visita.shm.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let asiento = b.visita.asiento.clone().unwrap();
    let _ptr = asiento.get_pointer(&qh, ());

    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();
    // The window's own frame: 4x3 in a 10x10 window, so it sits at (3,3).
    pinta(&mut b, &qh, &shm, &sup, 4, 3, 0x11);

    // And a menu beside it.
    let pos = wm.create_positioner(&qh, ());
    pos.set_size(2, 2);
    pos.set_anchor_rect(1, 1, 1, 1);
    // Away from the window's own corner, so that «the popup is drawn» and
    // «the popup is drawn in the right place» are two different assertions.
    pos.set_offset(2, 1);
    let psup = comp.create_surface(&qh, ());
    let pxs = wm.get_xdg_surface(&psup, &qh, ());
    let popup = pxs.get_popup(Some(&xs), &pos, &qh, ());
    psup.commit();
    b.bombea();

    let (px, py, pw, ph) = b.visita.popup.expect("the popup was not configured");
    assert_eq!((pw, ph), (2, 2), "the popup was given another size");
    assert_eq!(b.servidor.popups.len(), 1, "the popup was not taken in");
    pinta(&mut b, &qh, &shm, &psup, 2, 2, 0x77);
    assert!(b.servidor.queja.is_none(), "{:?}", b.servidor.queja);

    // Composed: the window's frame at (3,3) and the menu over it, at the
    // place the client's own positioner asked for.
    fn en(d: &[u8], x: i64, y: i64) -> u8 {
        d[((y * 10 + x) * 4) as usize]
    }
    assert_ne!((px, py), (0, 0), "the test is not proving a position");
    let mut d = vec![0u8; 10 * 10 * 4];
    b.servidor.compon(&mut d, 10, 10);
    assert_eq!(
        en(&d, 3, 3),
        0x11,
        "the window's frame is not at its corner"
    );
    assert_eq!(
        en(&d, 3 + px as i64, 3 + py as i64),
        0x77,
        "the popup is not where it asked to be"
    );
    assert_eq!(en(&d, 0, 0), 0, "something was drawn on the background");

    // And the pointer goes to the popup when it is over it, with the point in
    // the POPUP's coordinates, not the window's: a menu whose highlight
    // followed the wrong corner would be unusable.
    b.servidor
        .raton_en(10, 10, 3.0 + px as f64, 3.0 + py as f64, 20);
    b.bombea();
    assert_eq!(
        b.visita.puntero.last().copied(),
        Some((0.0, 0.0)),
        "the pointer did not land on the popup's own corner"
    );

    // When the menu closes, nothing of it is left on screen.
    popup.destroy();
    b.bombea();
    assert!(b.servidor.popups.is_empty(), "the popup did not go");
    let mut d = vec![0u8; 10 * 10 * 4];
    b.servidor.compon(&mut d, 10, 10);
    assert_ne!(
        en(&d, 3 + px as i64, 3 + py as i64),
        0x77,
        "the popup stayed drawn after it closed"
    );
}

#[test]
fn estan_los_globales_sin_los_que_un_terminal_no_arranca() {
    // Found the hard way, and then the easy way. Moebius pointed foot at
    // Helios and it died on the first one; the rest came out of running foot
    // here against this very server, one refusal at a time:
    //
    //   err: wayland.c: no clipboard available (wl_data_device_manager ...)
    //   err: wayland.c: no monitors available
    //
    // A client asks for these BEFORE it draws anything, so a compositor
    // without them is not a compositor that looks empty -- it is one that
    // nothing will start on.
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    for g in [
        "wl_compositor",
        "wl_shm",
        "wl_seat",
        "wl_output",
        "xdg_wm_base",
        "wl_data_device_manager",
        "zwp_primary_selection_device_manager_v1",
        "zxdg_decoration_manager_v1",
    ] {
        assert!(
            b.visita.globales.iter().any(|x| x == g),
            "Helios does not offer «{g}»; it offers {:?}",
            b.visita.globales
        );
    }
}

#[test]
fn la_pantalla_que_se_ofrece_es_la_propia_ventana() {
    // A nested compositor has no monitor of its own, and a client that is
    // told none refuses to start. The honest answer is the window.
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    assert_eq!(b.visita.modo, Some((800, 600)));
    // And when labwc resizes Helios' window, the «monitor» changes with it.
    b.servidor.configura(640, 480);
    b.bombea();
    assert_eq!(b.visita.modo, Some((640, 480)));
}

#[test]
fn una_ventana_no_dibuja_sus_propios_adornos() {
    // foot with CSDs puts its title bar in a SUBSURFACE, so its window would
    // arrive in two pieces of which Helios composes one, and the frame would
    // come up short by the height of a title bar. Saying «server side» is
    // also the truth: labwc's decorations are already around this window.
    use wayland_protocols::xdg::decoration::zv1::client::{
        zxdg_decoration_manager_v1 as zm, zxdg_toplevel_decoration_v1 as zd,
    };
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    let comp = b.visita.compositor.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let gestor: zm::ZxdgDecorationManagerV1 = b.visita.reg.clone().expect("no registry").bind(
        b.visita.deco_name.expect("no decoration manager"),
        1,
        &qh,
        (),
    );
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    let _deco = gestor.get_toplevel_decoration(&top, &qh, ());
    sup.commit();
    b.bombea();
    assert_eq!(
        b.visita.decoracion,
        Some(zd::Mode::ServerSide),
        "the client was not told to leave its decorations alone"
    );
}

// ---------------------------------------------------------------------------
// wlr-layer-shell: Helios' own box inside Helios.
//
// `helios` draws its box as a layer surface, so without this the first thing
// Moebius tried -- Helios inside Helios -- died with «the compositor has no
// wlr-layer-shell» before anything was drawn.
// ---------------------------------------------------------------------------

use wayland_client::Proxy;
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

wayland_client::delegate_noop!(Visita: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Visita {
    fn event(
        st: &mut Self,
        capa: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Visita>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = ev
        {
            capa.ack_configure(serial);
            st.capa = Some((width, height));
        }
    }
}

/// The cached state a layer surface would have after asking for `anchor`,
/// `size` and `margin`. Built by hand, because the real one comes from a
/// client and this is the arithmetic on its own.
fn pedido(anchor: Anchor, w: u32, h: u32, m: (i32, i32, i32, i32)) -> LayerSurfaceCachedState {
    LayerSurfaceCachedState {
        anchor,
        size: (w as i32, h as i32).into(),
        margin: smithay::wayland::shell::wlr_layer::Margins {
            top: m.0,
            right: m.1,
            bottom: m.2,
            left: m.3,
        },
        ..Default::default()
    }
}

#[test]
fn una_capa_anclada_a_un_lado_se_pega_a_ese_lado() {
    // Anchored to the bottom, 300x100, ten pixels of margin: against the
    // bottom edge, centred across, and its own size.
    let st = pedido(Anchor::BOTTOM, 300, 100, (0, 0, 10, 0));
    assert_eq!(coloca(&st, 800, 600), (250, 490, 300, 100));
    // The same at the top is the mirror image.
    let st = pedido(Anchor::TOP, 300, 100, (10, 0, 0, 0));
    assert_eq!(coloca(&st, 800, 600), (250, 10, 300, 100));
}

#[test]
fn una_capa_anclada_a_los_dos_lados_sin_tamaño_se_estira() {
    // Width zero anchored left AND right means «as wide as there is», less
    // the margins. A box that asked for that and got zero would be invisible.
    let st = pedido(
        Anchor::LEFT | Anchor::RIGHT | Anchor::BOTTOM,
        0,
        100,
        (0, 20, 5, 20),
    );
    assert_eq!(coloca(&st, 800, 600), (20, 495, 760, 100));
}

#[test]
fn una_capa_sin_anclaje_va_centrada() {
    let st = pedido(Anchor::empty(), 400, 200, (0, 0, 0, 0));
    assert_eq!(coloca(&st, 800, 600), (200, 200, 400, 200));
}

#[test]
fn una_capa_nunca_sale_de_la_ventana() {
    // A client that asks for more than there is gets what there is: writing
    // past the window is a crash on his desktop, not a glitch.
    let st = pedido(Anchor::empty(), 4000, 4000, (0, 0, 0, 0));
    let (x, y, w, h) = coloca(&st, 800, 600);
    assert_eq!((x, y, w, h), (0, 0, 800, 600));
}

#[test]
fn la_caja_de_helios_se_pinta_encima_y_se_lleva_las_teclas() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    assert!(
        b.visita.globales.iter().any(|g| g == "zwlr_layer_shell_v1"),
        "no layer shell: {:?}",
        b.visita.globales
    );
    let comp = b.visita.compositor.clone().unwrap();
    let shm = b.visita.shm.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let asiento = b.visita.asiento.clone().unwrap();
    let _kbd = asiento.get_keyboard(&qh, ());

    // An ordinary window first, so that the box has something to be above and
    // something to take the keyboard from.
    let fondo = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&fondo, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    fondo.commit();
    b.bombea();
    pinta(&mut b, &qh, &shm, &fondo, 800, 600, 0x11);
    assert!(b.visita.foco, "the window never got the keyboard");
    let de_la_ventana = b.visita.foco_de.clone();

    // And now the box, as `helios` asks for it: anchored to no side, its own
    // size, and the keyboard.
    let nombre = b
        .visita
        .globales
        .iter()
        .position(|g| g == "zwlr_layer_shell_v1")
        .unwrap();
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
        b.visita
            .reg
            .clone()
            .unwrap()
            .bind(nombre as u32 + 1, 1, &qh, ());
    let caja = comp.create_surface(&qh, ());
    let capa = shell.get_layer_surface(
        &caja,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        "helios".into(),
        &qh,
        (),
    );
    capa.set_size(400, 200);
    capa.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
    caja.commit();
    b.bombea();
    assert_eq!(
        b.visita.capa,
        Some((400, 200)),
        "the box was not told how big to be"
    );
    pinta(&mut b, &qh, &shm, &caja, 400, 200, 0x99);

    // It is drawn where it was put, on top of the window.
    let mut d = vec![0u8; 800 * 600 * 4];
    b.servidor.compon(&mut d, 800, 600);
    let px = |x: usize, y: usize| d[(y * 800 + x) * 4];
    assert_eq!(px(400, 300), 0x99, "the box is not in the middle");
    assert_eq!(px(10, 10), 0x11, "the window is not behind it");

    // And it has the keyboard: a box that cannot be typed into is not a box.
    assert!(b.visita.foco, "the box has no keyboard");
    assert_ne!(
        b.visita.foco_de, de_la_ventana,
        "the keys still go to the window behind"
    );

    // When it goes, the window gets the keyboard back.
    capa.destroy();
    caja.destroy();
    b.bombea();
    assert_eq!(
        b.visita.foco_de, de_la_ventana,
        "the window did not get the keyboard back"
    );
}

#[test]
fn las_dos_teclas_de_helios_no_llegan_al_cliente() {
    // evdev codes: left Super, Enter, space, and the letter next to them.
    const SUPER: u32 = 125;
    const ENTRADA: u32 = 28;
    const ESPACIO: u32 = 57;
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    let comp = b.visita.compositor.clone().unwrap();
    let shm = b.visita.shm.clone().unwrap();
    let wm = b.visita.wm.clone().unwrap();
    let asiento = b.visita.asiento.clone().unwrap();
    let _kbd = asiento.get_keyboard(&qh, ());
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();
    pinta(&mut b, &qh, &shm, &sup, 800, 600, 0x11);
    assert!(b.visita.foco, "the window has no keyboard");

    // Plain Enter is the client's, and nothing of Helios'.
    assert_eq!(b.servidor.tecla(ENTRADA, true, 1), None);
    b.servidor.tecla(ENTRADA, false, 2);
    b.bombea();
    assert!(
        b.visita.teclas.contains(&(ENTRADA, true)),
        "a plain Enter did not reach the client: {:?}",
        b.visita.teclas
    );
    b.visita.teclas.clear();

    // With Super down, the two keys are Helios' own.
    assert_eq!(b.servidor.tecla(SUPER, true, 3), None);
    assert_eq!(
        b.servidor.tecla(ENTRADA, true, 4),
        Some(Orden::Terminal),
        "Super+Enter is not the terminal"
    );
    b.servidor.tecla(ENTRADA, false, 5);
    assert_eq!(
        b.servidor.tecla(ESPACIO, true, 6),
        Some(Orden::Cajetin),
        "Super+space is not the box"
    );
    b.servidor.tecla(ESPACIO, false, 7);
    b.servidor.tecla(SUPER, false, 8);
    b.bombea();
    // What Helios kept NEVER reaches the client: a terminal inside that saw
    // the Enter would run the line twice.
    assert!(
        !b.visita.teclas.iter().any(|(c, _)| *c == ENTRADA),
        "Super+Enter reached the client too: {:?}",
        b.visita.teclas
    );
    assert!(
        !b.visita.teclas.iter().any(|(c, _)| *c == ESPACIO),
        "Super+space reached the client too: {:?}",
        b.visita.teclas
    );
    // And the Super itself is the client's: it is a modifier, not a shortcut.
    assert!(
        b.visita.teclas.contains(&(SUPER, true)),
        "the Super key was swallowed: {:?}",
        b.visita.teclas
    );
}

/// Sin renderizador, el dmabuf NO se anuncia.
///
/// Es la mitad segura de la promesa: anunciar un formato que luego no se
/// puede leer es un cliente dibujando en un buffer que Helios rechaza, o sea
/// una ventana negra y nada dicho. Aqui no hay `/dev/dri`, asi que
/// `abre_la_tarjeta` no se llama y el global no puede estar.
#[test]
fn sin_renderizador_no_se_anuncia_el_dmabuf() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    assert!(
        !b.visita.globales.iter().any(|g| g == "zwp_linux_dmabuf_v1"),
        "sin tarjeta que lo lea, el dmabuf no se ofrece; ofrece {:?}",
        b.visita.globales
    );
    // Y lo que sí tiene que seguir estando es el shm, que es por donde pinta
    // el que no tiene tarjeta.
    assert!(b.visita.globales.iter().any(|g| g == "wl_shm"));
}

/// Un renderizador que no puede leer lo que dijo que podia es PEOR que no
/// tener renderizador: el cliente pinta en la tarjeta, entrega el cuadro y
/// Helios lo tira, asi que la ventana se queda congelada en el ultimo cuadro
/// bueno. Su foto del 27-dic: «Failed to bind Framebuffer», una linea POR
/// CUADRO, sin parar.
#[test]
fn si_la_lectura_falla_se_dice_una_vez_y_se_retira_el_dmabuf() {
    let mut b = Banco::nuevo();
    // Como si `abre_la_tarjeta` hubiera funcionado y luego la lectura no.
    let m = b.servidor.retira_el_dmabuf("la razon de la tarjeta");
    assert!(
        m.contains("la razon de la tarjeta"),
        "la razon, dentro: {m}"
    );
    assert!(m.contains("CPU"), "y con que se sigue: {m}");
    assert!(
        m.contains("relanzarlo"),
        "y lo unico que arregla al que ya corria: {m}"
    );
    assert!(
        b.servidor.importador.is_none(),
        "no se vuelve a intentar leer con el que no sabe"
    );
    // Retirarlo dos veces no puede explotar: llega un cuadro en vuelo del
    // cliente que ya estaba dibujando.
    let _ = b.servidor.retira_el_dmabuf("otra vez");
}

/// Un cliente que esconde el puntero (un video, un juego) tiene que poder
/// esconderlo: como sesion no hay nadie detras que dibuje el raton, asi que
/// el unico que puede hacerle caso es Helios.
#[test]
fn el_cliente_puede_esconder_el_puntero_y_volver_a_pedirlo() {
    use smithay::input::pointer::CursorImageStatus;
    let mut b = Banco::nuevo();
    let dh = b.display.handle();
    let seat: Seat<Anidado> = b.servidor.seat.new_wl_seat(&dh, "prueba");
    assert!(!b.servidor.cursor_oculto, "de salida se ve");
    SeatHandler::cursor_image(&mut b.servidor, &seat, CursorImageStatus::Hidden);
    assert!(b.servidor.cursor_oculto, "lo pidio escondido");
    SeatHandler::cursor_image(&mut b.servidor, &seat, CursorImageStatus::default_named());
    assert!(!b.servidor.cursor_oculto, "y vuelve a verse");
}

/// Pinta una ventana de un color en el banco, y devuelve sus objetos para
/// que el test los pueda cerrar.
fn ventana_de_color(b: &mut Banco, color: [u8; 4], w: u32, h: u32) {
    let qh = b.queue.handle();
    let comp = b.visita.compositor.clone().expect("no wl_compositor");
    let shm = b.visita.shm.clone().expect("no wl_shm");
    let wm = b.visita.wm.clone().expect("no xdg_wm_base");
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();
    let paso = w * 4;
    let bytes = (paso * h) as usize;
    let (mapa, fd) = lunarbar::proc::map_shm_pool(bytes, "prueba").expect("no shm");
    // SAFETY: `bytes` acaban de mapearse para esta prueba.
    let datos = unsafe { std::slice::from_raw_parts_mut(mapa, bytes) };
    for p in datos.as_chunks_mut::<4>().0.iter_mut() {
        p.copy_from_slice(&color);
    }
    let pool = shm.create_pool(fd.as_fd(), bytes as i32, &qh, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        paso as i32,
        cp::wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    pool.destroy();
    sup.attach(Some(&buf), 0, 0);
    sup.damage_buffer(0, 0, w as i32, h as i32);
    sup.commit();
    b.bombea();
    std::mem::forget(sup);
    std::mem::forget(xs);
    std::mem::forget(_top);
}

/// Dos ventanas a la vez, que es lo que le falta a la sesion: antes Helios
/// guardaba UN cuadro, el de la de arriba, y el `commit` de cualquier otra se
/// tiraba.
#[test]
fn dos_ventanas_se_ven_las_dos_y_cada_una_en_su_sitio() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    // Como sesion: Helios coloca, en cascada.
    b.servidor.escritorio = true;

    let roja = [0x11, 0x22, 0x33, 0xff];
    let verde = [0x44, 0x55, 0x66, 0xff];
    ventana_de_color(&mut b, roja, 4, 4);
    let (ax, ay) = {
        let m = b.servidor.ventanas.last().expect("sin la primera");
        (m.x, m.y)
    };
    ventana_de_color(&mut b, verde, 4, 4);
    assert_eq!(b.servidor.ventanas.len(), 2, "no entraron las dos");
    assert!(
        b.servidor.ventanas[0].cuadro.is_some(),
        "la de abajo perdio su cuadro: eso es una ventana en negro"
    );
    let (bx, by) = {
        let m = b.servidor.ventanas.last().expect("sin la segunda");
        (m.x, m.y)
    };
    assert_ne!(
        (ax, ay),
        (bx, by),
        "una ventana nueva justo encima de la anterior no se ve como nueva"
    );

    let (w, h) = (200u32, 200u32);
    let mut lienzo = vec![0u8; (w * h * 4) as usize];
    b.servidor.compon(&mut lienzo, w, h);
    let en = |x: i32, y: i32| {
        let p = ((y as u32 * w + x as u32) * 4) as usize;
        [lienzo[p], lienzo[p + 1], lienzo[p + 2], lienzo[p + 3]]
    };
    assert_eq!(en(ax, ay), roja, "la de abajo no se ve");
    assert_eq!(en(bx, by), verde, "la de arriba no se ve");
}

/// Ctrl+Alt+Retroceso termina la sesion, y SOLO la sesion: dentro de una
/// ventana de labwc la tecla es del programa.
#[test]
fn ctrl_alt_retroceso_sale_solo_de_la_sesion() {
    const CTRL: u32 = 29;
    const ALT: u32 = 56;
    const RETROCESO: u32 = 14;
    for (escritorio, sale) in [(true, Some(Orden::Salir)), (false, None)] {
        let mut b = Banco::nuevo();
        b.servidor.escritorio = escritorio;
        assert_eq!(b.servidor.tecla(RETROCESO, true, 1), None, "a secas");
        b.servidor.tecla(RETROCESO, false, 2);
        b.servidor.tecla(CTRL, true, 3);
        b.servidor.tecla(ALT, true, 4);
        assert_eq!(b.servidor.tecla(RETROCESO, true, 5), sale);
    }
}

/// Pulsar dentro y soltar fuera: el soltar tiene que llegar, o el programa se
/// queda con el boton apretado y todo lo que pase por encima lo selecciona.
#[test]
fn el_soltar_llega_aunque_el_raton_haya_salido() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    let _raton = b.visita.asiento.clone().unwrap().get_pointer(&qh, ());
    ventana_de_color(&mut b, [1, 2, 3, 0xff], 40, 30);
    let (x, y) = {
        let m = b.servidor.ventanas.last().expect("sin ventana");
        (m.x as f64, m.y as f64)
    };
    b.servidor.raton_en(400, 400, x + 5.0, y + 5.0, 1);
    b.servidor.raton_boton(0x110, true, 2);
    b.servidor.raton_en(400, 400, 399.0, 399.0, 3);
    assert!(b.servidor.donde.is_none(), "el raton sigue dentro");
    b.servidor.raton_boton(0x110, false, 4);
    b.bombea();
    assert_eq!(b.visita.botones, vec![(0x110, true), (0x110, false)]);
    // Y una pulsacion que empezo fuera no le llega entera ni a medias.
    b.servidor.raton_boton(0x110, true, 5);
    b.servidor.raton_boton(0x110, false, 6);
    b.bombea();
    assert_eq!(b.visita.botones.len(), 2);
}

/// Pulsar en una ventana la levanta: sin esto, con dos abiertas solo se puede
/// escribir en la ultima que se abrio, para siempre.
#[test]
fn el_clic_levanta_la_ventana_de_debajo() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;

    let roja = [0x11, 0x22, 0x33, 0xff];
    let verde = [0x44, 0x55, 0x66, 0xff];
    ventana_de_color(&mut b, roja, 4, 4);
    let (ax, ay) = {
        let m = b.servidor.ventanas.last().expect("sin la primera");
        (m.x as f64, m.y as f64)
    };
    ventana_de_color(&mut b, verde, 4, 4);
    assert_eq!(
        b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec()),
        Some(verde.to_vec()),
        "arriba esta la ultima que se abrio"
    );

    b.servidor.raton_en(200, 200, ax + 1.0, ay + 1.0, 1);
    b.servidor.raton_boton(0x110, true, 2);
    b.bombea();
    assert_eq!(
        b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec()),
        Some(roja.to_vec()),
        "el clic no levanto la de debajo"
    );
    // Y soltar no la vuelve a levantar ni levanta otra.
    b.servidor.raton_boton(0x110, false, 3);
    assert_eq!(
        b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec()),
        Some(roja.to_vec()),
        "soltar cambio el orden"
    );
}

/// La barra: `lunarbar` dibuja un boton por ventana y los saca de
/// wlr-foreign-toplevel. Sin este protocolo la barra sale sin ventanas, que
/// es casi toda la barra.
#[test]
fn las_ventanas_se_le_cuentan_a_quien_las_lista() {
    let mut b = Banco::nuevo();
    let dh = b.display.handle();
    b.servidor.abre_la_lista_de_ventanas(&dh);
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    assert!(
        b.visita
            .globales
            .iter()
            .any(|g| g == "zwlr_foreign_toplevel_manager_v1"),
        "no se ofrece la lista de ventanas: {:?}",
        b.visita.globales
    );

    // Una ventana, con nombre.
    let comp = b.visita.compositor.clone().expect("no wl_compositor");
    let wm = b.visita.wm.clone().expect("no xdg_wm_base");
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    top.set_title("un terminal".into());
    top.set_app_id("foot".into());
    sup.commit();
    b.bombea();
    b.servidor.repasa_las_ventanas();
    b.bombea();

    assert_eq!(b.visita.listadas.len(), 1, "no llego la ventana");
    let (t, a, activa, cerrada, _) = b.visita.listadas[0].clone();
    assert_eq!(t, "un terminal", "sin titulo no hay boton que dibujar");
    assert_eq!(a, "foot");
    assert!(activa, "la unica ventana es la activa");
    assert!(!cerrada);

    // Y al cerrarla se dice, o su boton se queda en la barra para siempre.
    top.destroy();
    xs.destroy();
    sup.destroy();
    b.bombea();
    assert!(b.visita.listadas[0].3, "no se dijo que la ventana se fue");
}

/// Pulsar el boton de una ventana en la barra la trae, y una barra que se
/// lanza con el escritorio ya lleno tiene que recibir las que YA estan.
#[test]
fn la_barra_recibe_lo_que_ya_habia_y_puede_traer_una_ventana() {
    let mut b = Banco::nuevo();
    let dh = b.display.handle();
    b.servidor.abre_la_lista_de_ventanas(&dh);
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;

    // Dos ventanas ANTES de que nadie pida la lista: es lo que pasa cuando la
    // barra arranca despues que las aplicaciones.
    let roja = [0x11, 0x22, 0x33, 0xff];
    let verde = [0x44, 0x55, 0x66, 0xff];
    b.visita.listadas.clear();
    b.visita.asas.clear();
    ventana_de_color(&mut b, roja, 4, 4);
    ventana_de_color(&mut b, verde, 4, 4);
    let habia = b.visita.listadas.len();

    // Y ahora se apunta otro: tiene que recibir las dos.
    let reg = b.visita.reg.clone().expect("sin registro");
    let nombre = b.visita.lista_name.expect("no se ofrece la lista");
    let _g: ZwlrForeignToplevelManagerV1 = reg.bind(nombre, 3, &qh, ());
    b.bombea();
    assert!(
        b.visita.listadas.len() >= habia + 2,
        "quien se apunta tarde no recibio las ventanas que ya habia: {:?}",
        b.visita.listadas
    );

    // La roja es la primera de las dos ultimas: traerla con el boton.
    let asa = b.visita.asas[b.visita.asas.len() - 2].clone();
    let asiento = b.visita.asiento.clone().expect("sin asiento");
    asa.activate(&asiento);
    b.bombea();
    assert_eq!(
        b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec()),
        Some(roja.to_vec()),
        "el boton de la barra no trajo su ventana"
    );
}

/// Arrastrar una ventana con Super: con decoraciones del servidor no hay
/// barra de titulo que coger, asi que la tecla hace de barra.
#[test]
fn con_super_pulsado_el_raton_mueve_la_ventana() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    ventana_de_color(&mut b, [1, 2, 3, 0xff], 40, 30);
    let (x0, y0) = {
        let m = b.servidor.ventanas.last().expect("sin ventana");
        (m.x, m.y)
    };

    // Sin Super, pulsar solo levanta: el clic es del programa.
    b.servidor
        .raton_en(400, 400, x0 as f64 + 5.0, y0 as f64 + 5.0, 1);
    b.servidor.raton_boton(0x110, true, 2);
    assert!(
        b.servidor.arrastre.is_none(),
        "un clic normal no puede llevarse la ventana"
    );
    b.servidor.raton_boton(0x110, false, 3);

    // Con Super, se coge y se mueve con el raton.
    b.servidor.logo = true;
    b.servidor
        .raton_en(400, 400, x0 as f64 + 5.0, y0 as f64 + 5.0, 4);
    b.servidor.raton_boton(0x110, true, 5);
    assert!(b.servidor.arrastre.is_some(), "no se cogio la ventana");
    b.servidor
        .raton_en(400, 400, x0 as f64 + 35.0, y0 as f64 + 25.0, 6);
    let m = b.servidor.ventanas.last().expect("sin ventana");
    assert_eq!(
        (m.x, m.y),
        (x0 + 30, y0 + 20),
        "la ventana no siguio al raton"
    );

    // Y al soltar se queda donde esta, sin seguir moviendose.
    b.servidor.raton_boton(0x110, false, 7);
    assert!(b.servidor.arrastre.is_none(), "siguio cogida");
    b.servidor.raton_en(400, 400, 10.0, 10.0, 8);
    let m = b.servidor.ventanas.last().expect("sin ventana");
    assert_eq!((m.x, m.y), (x0 + 30, y0 + 20), "se movio despues de soltar");
}

/// Estirar por la izquierda mueve la esquina, y ninguna ventana puede
/// quedarse tan pequeña que no se pueda volver a coger.
#[test]
fn estirar_respeta_el_minimo_y_mueve_la_esquina_que_toca() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    ventana_de_color(&mut b, [1, 2, 3, 0xff], 200, 150);
    let sup = b
        .servidor
        .ventanas
        .last()
        .expect("sin ventana")
        .surface
        .wl_surface()
        .clone();
    let (x0, _y0) = {
        let m = b.servidor.ventanas.last().unwrap();
        (m.x, m.y)
    };

    b.servidor.raton_en(800, 600, 300.0, 300.0, 1);
    b.servidor.coge(
        &sup,
        Que::Estira(Bordes {
            izq: true,
            ..Bordes::default()
        }),
    );
    // Hacia la derecha por el borde IZQUIERDO: la ventana encoge y su esquina
    // avanza lo mismo.
    b.servidor.raton_en(800, 600, 340.0, 300.0, 2);
    let m = b.servidor.ventanas.last().unwrap();
    assert_eq!(m.x, x0 + 40, "la esquina izquierda no acompaño al borde");

    // Y pasado el minimo, el borde se planta: ni ventana invisible ni esquina
    // que se escapa.
    b.servidor.raton_en(800, 600, 900.0, 300.0, 3);
    let m = b.servidor.ventanas.last().unwrap();
    assert_eq!(
        m.x,
        x0 + (200 - MINIMO),
        "la esquina se paso del minimo de la ventana"
    );
}

/// Alt+Tab trae la siguiente ventana, y con dos es ir y volver.
#[test]
fn alt_tab_cambia_de_ventana() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    let roja = [0x11, 0x22, 0x33, 0xff];
    let verde = [0x44, 0x55, 0x66, 0xff];
    ventana_de_color(&mut b, roja, 4, 4);
    ventana_de_color(&mut b, verde, 4, 4);
    let de_arriba = |b: &Banco| b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec());
    assert_eq!(de_arriba(&b), Some(verde.to_vec()));
    b.servidor.rota();
    assert_eq!(de_arriba(&b), Some(roja.to_vec()), "no cambio de ventana");
    b.servidor.rota();
    assert_eq!(de_arriba(&b), Some(verde.to_vec()), "no volvio");
    // Con una sola ventana no hay a donde ir, y no puede explotar.
    while b.servidor.ventanas.len() > 1 {
        b.servidor.ventanas.remove(0);
    }
    b.servidor.rota();
    assert_eq!(b.servidor.ventanas.len(), 1);
}

/// Maximizar y volver: la ventana tiene que ir a la pantalla entera y
/// regresar a donde estaba, que es lo que significa restaurar.
#[test]
fn maximizar_y_restaurar_devuelve_la_ventana_a_su_sitio() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    ventana_de_color(&mut b, [1, 2, 3, 0xff], 120, 90);
    let sup = b
        .servidor
        .ventanas
        .last()
        .unwrap()
        .surface
        .wl_surface()
        .clone();
    let (x0, y0) = {
        let m = b.servidor.ventanas.last().unwrap();
        (m.x, m.y)
    };
    assert!(!b.servidor.esta_maximizada(&sup));

    b.servidor.maximiza(&sup);
    b.bombea();
    let m = b.servidor.ventanas.last().unwrap();
    assert_eq!((m.x, m.y), (0, 0), "maximizada va a la esquina");
    assert!(b.servidor.esta_maximizada(&sup));
    assert_eq!(
        b.visita.dicho,
        Some((800, 600)),
        "no se le dijo que ocupa la pantalla"
    );

    // Maximizar dos veces no puede perder lo que ocupaba antes.
    b.servidor.maximiza(&sup);
    b.servidor.restaura(&sup);
    b.bombea();
    let m = b.servidor.ventanas.last().unwrap();
    assert_eq!((m.x, m.y), (x0, y0), "no volvio a su sitio");
    assert_eq!(b.visita.dicho, Some((120, 90)), "no volvio a su tamaño");
    assert!(!b.servidor.esta_maximizada(&sup));
}

/// Minimizar saca la ventana de la pantalla sin cerrarla, y su botón en la
/// barra la trae de vuelta tal cual estaba.
#[test]
fn minimizar_la_quita_de_la_pantalla_y_la_barra_la_devuelve() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    let roja = [0x11, 0x22, 0x33, 0xff];
    let verde = [0x44, 0x55, 0x66, 0xff];
    ventana_de_color(&mut b, roja, 4, 4);
    ventana_de_color(&mut b, verde, 4, 4);
    let verde_sup = b
        .servidor
        .ventanas
        .last()
        .unwrap()
        .surface
        .wl_surface()
        .clone();

    b.servidor.esconde(&verde_sup);
    // Sigue viva, pero ni se ve ni es la activa.
    assert_eq!(b.servidor.ventanas.len(), 2, "minimizar no cierra");
    assert_eq!(
        b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec()),
        Some(roja.to_vec()),
        "la minimizada sigue tapando"
    );
    let (w, h) = (200u32, 200u32);
    let mut lienzo = vec![0u8; (w * h * 4) as usize];
    b.servidor.compon(&mut lienzo, w, h);
    assert!(
        !lienzo.as_chunks::<4>().0.contains(&verde),
        "la ventana minimizada se sigue pintando"
    );

    // Y vuelve entera, encima y con el teclado.
    b.servidor.saca(&verde_sup);
    assert_eq!(
        b.servidor.cuadro().map(|c| c.pixeles[..4].to_vec()),
        Some(verde.to_vec()),
        "no volvio arriba"
    );
}

/// Y la barra se entera de como esta cada ventana, que es lo que dibuja en su
/// boton; y sus botones de maximizar y minimizar hacen lo que dicen.
#[test]
fn la_barra_ve_y_cambia_el_estado_de_una_ventana() {
    let mut b = Banco::nuevo();
    let dh = b.display.handle();
    b.servidor.abre_la_lista_de_ventanas(&dh);
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();
    b.servidor.escritorio = true;
    b.visita.listadas.clear();
    b.visita.asas.clear();
    ventana_de_color(&mut b, [1, 2, 3, 0xff], 50, 40);
    assert_eq!(b.visita.listadas.len(), 1, "no llego la ventana");
    assert_eq!(b.visita.listadas[0].4, (false, false), "ni max ni min");

    // Lo que hace el boton de maximizar de la barra.
    let asa = b.visita.asas[0].clone();
    asa.set_maximized();
    b.bombea();
    assert_eq!(
        b.visita.listadas[0].4,
        (true, false),
        "no se dijo que quedo maximizada"
    );
    assert_eq!(b.servidor.ventanas[0].x, 0);

    asa.unset_maximized();
    b.bombea();
    assert_eq!(b.visita.listadas[0].4, (false, false), "no se restauro");

    // Y el de minimizar, con su vuelta.
    asa.set_minimized();
    b.bombea();
    assert_eq!(
        b.visita.listadas[0].4,
        (false, true),
        "no se dijo que quedo minimizada"
    );
    assert!(b.servidor.ventanas[0].escondida);
    assert!(
        !b.visita.listadas[0].2,
        "una ventana que no se ve no es la activa"
    );

    let asiento = b.visita.asiento.clone().expect("sin asiento");
    asa.activate(&asiento);
    b.bombea();
    assert!(!b.servidor.ventanas[0].escondida, "el boton no la devolvio");
    assert_eq!(b.visita.listadas[0].4, (false, false));
}

/// Una ventana maximizada no puede taparse con las barras: lunarbar pone una
/// arriba y otra abajo con zona exclusiva, y sin esto el terminal pierde sus
/// dos primeras lineas y su barra de estado debajo de las de Eclipse.
#[test]
fn el_hueco_de_la_pantalla_respeta_las_barras() {
    use super::hueco;
    let arriba = (Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, 34, 800, 34);
    let abajo = (Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT, 34, 800, 34);
    assert_eq!(hueco(&[arriba, abajo], 800, 600), (0, 34, 800, 532));

    // Una capa SIN zona exclusiva no le quita sitio a nadie: un fondo de
    // pantalla o un aviso flotante no son una barra.
    let fondo = (Anchor::TOP | Anchor::BOTTOM, 0, 800, 600);
    assert_eq!(hueco(&[fondo], 800, 600), (0, 0, 800, 600));

    // Una barra lateral quita ancho, no alto.
    let lado = (Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, 48, 48, 600);
    assert_eq!(hueco(&[lado], 800, 600), (48, 0, 752, 600));

    // Y unas barras imposibles dejan una ventana pequeña, nunca una de
    // tamaño negativo.
    let gorda = (Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, 900, 800, 900);
    let (_, _, _, alto) = hueco(&[gorda], 800, 600);
    assert!(alto >= MINIMO, "{alto} no es un alto que se pueda usar");
}

/// El cursor lo elige el PROGRAMA, no Helios: un terminal pide la I de texto y
/// un enlace la mano. Pintar siempre la flecha hace que seleccionar texto
/// parezca que no se puede.
///
/// Esto recorre el camino entero con un cliente de verdad: `set_cursor` con su
/// superficie y su punto caliente, el commit que trae los pixeles, y donde
/// acaban esos pixeles en la pantalla.
#[test]
fn el_cursor_que_pide_el_cliente_se_pinta_donde_el_dice() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();

    let comp = b.visita.compositor.clone().expect("no wl_compositor");
    let shm = b.visita.shm.clone().expect("no wl_shm");
    let wm = b.visita.wm.clone().expect("no xdg_wm_base");
    let asiento = b.visita.asiento.clone().expect("no wl_seat");
    let puntero = asiento.get_pointer(&qh, ());

    // Una ventana con pixeles, para que haya algo bajo el raton.
    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();
    let buf = buffer_de(&qh, &shm, 40, 40, [0x10, 0x20, 0x30, 0xff]);
    sup.attach(Some(&buf), 0, 0);
    sup.commit();
    b.bombea();

    // La ventana del cliente va centrada en la de Helios, asi que (40,40) cae
    // dentro de ella y (5,5) fuera.
    b.servidor.raton_en(80, 80, 40.0, 40.0, 1);
    b.bombea();
    let serial = b.visita.serial_puntero.expect("el puntero no entro");

    // El cliente pide SU cursor: cuatro por cuatro, con el punto caliente en
    // el centro.
    let cursor = comp.create_surface(&qh, ());
    let cbuf = buffer_de(&qh, &shm, 4, 4, [0x77, 0x88, 0x99, 0xff]);
    cursor.attach(Some(&cbuf), 0, 0);
    cursor.damage_buffer(0, 0, 4, 4);
    cursor.commit();
    puntero.set_cursor(serial, Some(&cursor), 2, 2);
    b.bombea();

    let c = b
        .servidor
        .cursor_cuadro
        .as_ref()
        .expect("no llego su cursor");
    assert_eq!((c.ancho, c.alto), (4, 4));
    assert_eq!(
        b.servidor.cursor_punto,
        (2, 2),
        "el punto caliente se perdio"
    );

    // Y en la pantalla: el punto caliente cae EN el raton, no en la esquina.
    let (w, h) = (40u32, 40u32);
    let mut pantalla = vec![0u8; (w * h * 4) as usize];
    b.servidor.pinta_el_cursor(&mut pantalla, w, h, 10.0, 10.0);
    let px = |d: &[u8], x: u32, y: u32| {
        let i = ((y * w + x) * 4) as usize;
        [d[i], d[i + 1], d[i + 2], d[i + 3]]
    };
    assert_eq!(px(&pantalla, 10, 10), [0x77, 0x88, 0x99, 0xff], "el raton");
    assert_eq!(px(&pantalla, 8, 8), [0x77, 0x88, 0x99, 0xff], "la esquina");
    assert_eq!(px(&pantalla, 7, 7), [0, 0, 0, 0], "pinto de mas");
    assert_eq!(px(&pantalla, 12, 12), [0, 0, 0, 0], "pinto de mas");

    // Y si pide que no se vea, no se pinta NADA: ni el suyo ni la flecha.
    puntero.set_cursor(serial, None, 0, 0);
    b.bombea();
    assert!(b.servidor.cursor_oculto);
    let mut pantalla = vec![0u8; (w * h * 4) as usize];
    b.servidor.pinta_el_cursor(&mut pantalla, w, h, 10.0, 10.0);
    assert!(
        pantalla.iter().all(|&v| v == 0),
        "se pinto un cursor oculto"
    );
}

/// Y si el programa se va con el raton encima, su cursor se va con el: una
/// superficie muerta no vuelve a hacer commit, asi que ese dibujo se quedaria
/// en la pantalla para siempre.
#[test]
fn un_cliente_que_se_va_se_lleva_su_cursor() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();

    let comp = b.visita.compositor.clone().expect("no wl_compositor");
    let shm = b.visita.shm.clone().expect("no wl_shm");
    let wm = b.visita.wm.clone().expect("no xdg_wm_base");
    let asiento = b.visita.asiento.clone().expect("no wl_seat");
    let puntero = asiento.get_pointer(&qh, ());

    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();
    sup.attach(Some(&buffer_de(&qh, &shm, 40, 40, [1, 2, 3, 0xff])), 0, 0);
    sup.commit();
    b.bombea();

    b.servidor.raton_en(80, 80, 40.0, 40.0, 1);
    b.bombea();
    let serial = b.visita.serial_puntero.expect("el puntero no entro");
    let cursor = comp.create_surface(&qh, ());
    puntero.set_cursor(serial, Some(&cursor), 1, 1);
    b.bombea();
    cursor.attach(
        Some(&buffer_de(&qh, &shm, 4, 4, [0x77, 0x88, 0x99, 0xff])),
        0,
        0,
    );
    cursor.commit();
    b.bombea();
    assert!(b.servidor.cursor_cuadro.is_some(), "no llego su cursor");

    cursor.destroy();
    b.bombea();
    assert!(
        b.servidor.cursor_cuadro.is_none(),
        "el cursor de un programa que ya no esta se quedo en la pantalla"
    );
}

/// Al salir de la ventana el cursor vuelve a ser el de Helios: el de un
/// programa sobre el escritorio de otro seria el cursor equivocado, y el
/// escritorio no tiene a quien pedirselo.
#[test]
fn al_salir_de_la_ventana_vuelve_la_flecha_de_helios() {
    let mut b = Banco::nuevo();
    let qh = b.queue.handle();
    let _reg = b.conn.display().get_registry(&qh, ());
    b.bombea();

    let comp = b.visita.compositor.clone().expect("no wl_compositor");
    let shm = b.visita.shm.clone().expect("no wl_shm");
    let wm = b.visita.wm.clone().expect("no xdg_wm_base");
    let asiento = b.visita.asiento.clone().expect("no wl_seat");
    let puntero = asiento.get_pointer(&qh, ());

    let sup = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&sup, &qh, ());
    let _top = xs.get_toplevel(&qh, ());
    sup.commit();
    b.bombea();
    let buf = buffer_de(&qh, &shm, 40, 40, [0x10, 0x20, 0x30, 0xff]);
    sup.attach(Some(&buf), 0, 0);
    sup.commit();
    b.bombea();

    b.servidor.raton_en(80, 80, 40.0, 40.0, 1);
    b.bombea();
    let serial = b.visita.serial_puntero.expect("el puntero no entro");
    let cursor = comp.create_surface(&qh, ());
    let cbuf = buffer_de(&qh, &shm, 4, 4, [0x77, 0x88, 0x99, 0xff]);
    cursor.attach(Some(&cbuf), 0, 0);
    cursor.commit();
    puntero.set_cursor(serial, Some(&cursor), 2, 2);
    b.bombea();
    assert!(b.servidor.cursor_cuadro.is_some(), "no llego su cursor");

    // Y ahora fuera de la ventana, que esta centrada: la esquina no la cubre.
    b.servidor.raton_en(80, 80, 5.0, 5.0, 2);
    b.bombea();

    assert!(
        b.servidor.cursor_cuadro.is_none(),
        "el cursor del programa se quedo fuera de su ventana"
    );
    let (w, h) = (40u32, 40u32);
    let mut pantalla = vec![0u8; (w * h * 4) as usize];
    b.servidor.pinta_el_cursor(&mut pantalla, w, h, 10.0, 10.0);
    assert!(
        pantalla.iter().any(|&v| v != 0),
        "al salir no se pinto ningun cursor"
    );
}

/// Un cursor es casi todo transparente: la flecha ocupa una esquina de su
/// cuadro y el resto deja ver lo de debajo. Volcado tal cual, lo que se pinta
/// es un CUADRADO NEGRO con la flecha dentro.
#[test]
fn el_cursor_deja_ver_lo_que_hay_debajo() {
    // Cuatro por cuatro, con un solo pixel opaco en (1,1).
    let mut c = cuadro(4, 4, 0);
    let i = (4 + 1) * 4;
    c.pixeles[i..i + 4].copy_from_slice(&[0x40, 0x50, 0x60, 0xff]);

    let (w, h) = (8u32, 8u32);
    let mut d = vec![0x22u8; (w * h * 4) as usize];
    c.vuelca_mezclando(&mut d, w, h, 2, 2);
    let px = |x: u32, y: u32| {
        let o = ((y * w + x) * 4) as usize;
        [d[o], d[o + 1], d[o + 2], d[o + 3]]
    };
    assert_eq!(px(3, 3), [0x40, 0x50, 0x60, 0xff], "el pixel del cursor");
    assert_eq!(px(2, 2), [0x22; 4], "se pinto el hueco transparente");
    assert_eq!(px(5, 5), [0x22; 4], "se pinto el hueco transparente");

    // Y a medias: el color de Wayland viene premultiplicado, asi que la mitad
    // de lo de debajo se suma a lo que el cursor ya trae puesto.
    let mut c = cuadro(1, 1, 0);
    c.pixeles.copy_from_slice(&[0x40, 0x40, 0x40, 0x80]);
    let mut d = vec![0x20u8; 4];
    c.vuelca_mezclando(&mut d, 1, 1, 0, 0);
    assert_eq!(d[0] as u32, 0x40 + 0x20 * (255 - 0x80) / 255);
}
