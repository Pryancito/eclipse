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
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// The client of the test: binds what it needs and remembers what it was told.
#[derive(Default)]
struct Visita {
    compositor: Option<cp::wl_compositor::WlCompositor>,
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
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => st.wm = Some(reg.bind(name, version.min(2), qh, ())),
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
        let servidor = Anidado::nuevo(&dh);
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
    let c = b.servidor.cuadro.clone().expect("no frame arrived");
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
    assert!(b.servidor.cuadro.is_none(), "its last frame stayed");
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
    let c = b.servidor.cuadro.clone().expect("no frame arrived");
    for (i, p) in c.pixeles.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(*p, [0x11, 0x22, 0x33, 0xff], "pixel {i} is not opaque");
    }
}
