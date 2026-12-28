//! The viewer's end of `eshell --wayland`: a Wayland window on this machine
//! with the other one's screen in it, fitted, under a bar that says whose
//! it is and how it is going. The keyboard and the pointer over the screen
//! go to the other machine; `Ctrl+Alt+Fin` lets the keyboard go (a click
//! takes it back), `F11` is full screen, closing the window ends the
//! session.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::captura::{lee_wayland, vacia};
use super::{aplica, Lector, Mensaje};
use crate::draw::{Canvas, GLYPH_H};
use crate::eshell::{Envia, Recibe, Tipo};
use crate::glass::ink;
use crate::i18n::{Key, Lang};

/// The bar over the screen.
pub const BARRA_H: i32 = 28;
const MIN_W: i32 = 480;
const MIN_H: i32 = 320;
/// evdev codes the viewer keeps for itself.
const KEY_END: u32 = 107;
const KEY_F11: u32 = 87;
const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTALT: u32 = 100;

/// What the network thread hands the window.
enum Llega {
    Mensaje(Mensaje),
    /// What the screen's process wrote on stderr.
    Error(String),
    /// The session ended, with this code.
    Fin(i32),
    Bytes(usize),
}

/// One of the two shm buffers drawn into in turn.
struct Lienzo {
    buf: wl_buffer::WlBuffer,
    map: *mut u8,
    len: usize,
    libre: Arc<std::sync::atomic::AtomicBool>,
    _fd: OwnedFd,
}

impl Drop for Lienzo {
    fn drop(&mut self) {
        self.buf.destroy();
        // SAFETY: this buffer's own mapping.
        unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
    }
}

/// What the window shows and sends.
pub struct Vista {
    pub lang: Lang,
    /// Whose screen: its name and short code.
    pub nombre: String,
    pub codigo: String,
    /// The other screen: its size, name and pixels (BGRA).
    pub ancho: u32,
    pub alto: u32,
    pub salida: String,
    pub cuadro: Vec<u8>,
    /// Frames drawn, and bytes in, over the last second.
    pub fps: u32,
    pub mbps: f32,
    pub aviso: String,
    /// The keyboard goes to the other machine.
    pub capturado: bool,
}

impl Vista {
    /// Where the screen goes in a window of `w × h`: x, y, and its scale.
    pub fn encaje(&self, w: i32, h: i32) -> (i32, i32, f32) {
        if self.ancho == 0 || self.alto == 0 {
            return (0, BARRA_H, 1.0);
        }
        let (aw, ah) = (w.max(1) as f32, (h - BARRA_H).max(1) as f32);
        let s = (aw / self.ancho as f32).min(ah / self.alto as f32);
        let (dw, dh) = (
            (self.ancho as f32 * s) as i32,
            (self.alto as f32 * s) as i32,
        );
        ((w - dw) / 2, BARRA_H + (h - BARRA_H - dh) / 2, s)
    }

    /// A point of the window on the other screen, when it is on it.
    pub fn al_otro(&self, w: i32, h: i32, x: f64, y: f64) -> Option<(u32, u32)> {
        let (ox, oy, s) = self.encaje(w, h);
        let (rx, ry) = ((x - ox as f64) / s as f64, (y - oy as f64) / s as f64);
        (rx >= 0.0 && ry >= 0.0 && rx < self.ancho as f64 && ry < self.alto as f64)
            .then(|| (rx as u32, ry as u32))
    }

    /// The window, `w × h`, into `dst` (ARGB8888 rows of `w * 4`).
    pub fn pinta(&self, dst: &mut [u8], w: i32, h: i32) {
        let (w, h) = (w.max(1) as usize, h.max(1) as usize);
        let suelo = ink().ground;
        for px in dst[..w * h * 4].chunks_exact_mut(4) {
            px.copy_from_slice(&[suelo.2, suelo.1, suelo.0, 0xff]);
        }
        if self.ancho > 0 && self.cuadro.len() == self.ancho as usize * self.alto as usize * 4 {
            let (ox, oy, s) = self.encaje(w as i32, h as i32);
            let (dw, dh) = (
                (self.ancho as f32 * s) as usize,
                (self.alto as f32 * s) as usize,
            );
            let xs: Vec<usize> = (0..dw)
                .map(|x| ((x as f32 / s) as usize).min(self.ancho as usize - 1) * 4)
                .collect();
            let fila = self.ancho as usize * 4;
            for y in 0..dh {
                let ty = oy as usize + y;
                if ty >= h {
                    break;
                }
                let sy = ((y as f32 / s) as usize).min(self.alto as usize - 1);
                let src = &self.cuadro[sy * fila..(sy + 1) * fila];
                let o = ty * w * 4 + ox as usize * 4;
                let row = &mut dst[o..o + dw * 4];
                for (x, px) in row.chunks_exact_mut(4).enumerate() {
                    let sx = xs[x];
                    px[..3].copy_from_slice(&src[sx..sx + 3]);
                    px[3] = 0xff;
                }
            }
        }
        // The bar.
        if let Some(mut cv) = Canvas::try_new(w, BARRA_H as usize) {
            cv.set_square(true);
            let i = ink();
            cv.fill_rect_a(0, 0, w as i32, BARRA_H, i.surface, 1.0);
            cv.hline(0, BARRA_H - 1, w as i32, i.hairline, 1.0);
            let ty = (BARRA_H - GLYPH_H) / 2;
            let mut x = 10;
            let m = BARRA_H / 2;
            cv.fill_rect_a(x, m - 4, 8, 8, i.gold, 1.0);
            x += 16;
            x += cv.text_bold(&self.nombre, x, ty, i.text) + 8;
            x += cv.text(&self.codigo, x, ty, i.gold) + 8;
            let (_, _, s) = self.encaje(w as i32, h as i32);
            let medida = if self.ancho > 0 {
                format!(
                    "· {} {}×{} · {} %",
                    self.salida,
                    self.ancho,
                    self.alto,
                    (s * 100.0).round() as u32
                )
            } else {
                format!("· {}", self.lang.s(Key::esh_waiting))
            };
            x += cv.text(&medida, x, ty, i.muted) + 16;
            let ritmo = self
                .lang
                .decimals(format!("{} fps · {:.1} Mb/s", self.fps, self.mbps));
            x += cv.text(&ritmo, x, ty, if self.fps > 0 { i.ok } else { i.muted }) + 16;
            let derecha = if self.capturado {
                self.lang.s(Key::esh_release_kbd)
            } else {
                self.lang.s(Key::esh_click_capture)
            };
            let dw = Canvas::text_width(derecha);
            if x + dw + 10 < w as i32 {
                cv.text(
                    derecha,
                    w as i32 - dw - 10,
                    ty,
                    if self.capturado { i.muted } else { i.gold },
                );
            }
            cv.blit_argb(&mut dst[..w * BARRA_H as usize * 4]);
        }
    }
}

struct Ventana {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    deco: Option<ZxdgDecorationManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    teclado: Option<wl_keyboard::WlKeyboard>,
    puntero: Option<wl_pointer::WlPointer>,
    surface: Option<wl_surface::WlSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    configurada: bool,
    pedido: (i32, i32),
    w: i32,
    h: i32,
    lienzos: Vec<Lienzo>,
    vista: Vista,
    sucio: bool,
    cerrar: bool,
    completa: bool,
    raton: (f64, f64),
    ctrl: bool,
    alt: bool,
    pulsadas: BTreeSet<u32>,
    /// What goes to the other machine.
    sale: Vec<Mensaje>,
}

impl Ventana {
    fn lienzo(&mut self, qh: &QueueHandle<Ventana>) -> Option<usize> {
        let (w, h) = (self.w, self.h);
        let len = w as usize * h as usize * 4;
        if self.lienzos.first().is_some_and(|l| l.len != len) {
            self.lienzos.clear();
        }
        if let Some(k) = self
            .lienzos
            .iter()
            .position(|l| l.libre.load(std::sync::atomic::Ordering::Acquire))
        {
            return Some(k);
        }
        if self.lienzos.len() >= 2 {
            return None;
        }
        let shm = self.shm.as_ref()?;
        let (map, fd) = crate::proc::map_shm_pool(len, "eshell-visor")?;
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let libre = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, libre.clone());
        pool.destroy();
        self.lienzos.push(Lienzo {
            buf,
            map,
            len,
            libre,
            _fd: fd,
        });
        Some(self.lienzos.len() - 1)
    }

    fn pinta(&mut self, qh: &QueueHandle<Ventana>) {
        if !self.configurada || !self.sucio {
            return;
        }
        let Some(k) = self.lienzo(qh) else { return };
        let Some(surface) = self.surface.clone() else {
            return;
        };
        let l = &self.lienzos[k];
        // SAFETY: the buffer's mapping, not in the compositor's hands (free).
        let dst = unsafe { std::slice::from_raw_parts_mut(l.map, l.len) };
        self.vista.pinta(dst, self.w, self.h);
        l.libre.store(false, std::sync::atomic::Ordering::Release);
        surface.attach(Some(&l.buf), 0, 0);
        surface.damage_buffer(0, 0, self.w, self.h);
        surface.commit();
        self.sucio = false;
    }

    /// Lets go, on the other machine, of every key held down here.
    fn suelta_teclas(&mut self) {
        for c in std::mem::take(&mut self.pulsadas) {
            self.sale.push(Mensaje::Tecla {
                codigo: c,
                pulsada: false,
            });
        }
        self.sale.push(Mensaje::Mods {
            pulsados: 0,
            fijados: 0,
            bloqueados: 0,
            grupo: 0,
        });
    }
}

/// The window for a session already open as `MODO_PANTALLA`: runs until the
/// window is closed or the other side ends it; the session's exit code.
pub fn visor(
    s: &TcpStream,
    envia: Arc<Mutex<Envia>>,
    recibe: Recibe,
    nombre: &str,
    codigo: &str,
) -> Result<i32, String> {
    let conn = Connection::connect_to_env().map_err(|_| {
        "eshell --wayland necesita un escritorio Wayland en esta máquina".to_string()
    })?;
    visor_en(conn, s, envia, recibe, nombre, codigo)
}

/// [`visor`] on the display `conn`.
pub fn visor_en(
    conn: Connection,
    s: &TcpStream,
    envia: Arc<Mutex<Envia>>,
    mut recibe: Recibe,
    nombre: &str,
    codigo: &str,
) -> Result<i32, String> {
    let mut cola = conn.new_event_queue();
    let qh = cola.handle();
    conn.display().get_registry(&qh, ());
    let mut v = Ventana {
        compositor: None,
        shm: None,
        wm: None,
        deco: None,
        seat: None,
        teclado: None,
        puntero: None,
        surface: None,
        toplevel: None,
        configurada: false,
        pedido: (0, 0),
        w: 1280,
        h: 800,
        lienzos: Vec::new(),
        vista: Vista {
            lang: Lang::current(),
            nombre: nombre.into(),
            codigo: codigo.into(),
            ancho: 0,
            alto: 0,
            salida: String::new(),
            cuadro: Vec::new(),
            fps: 0,
            mbps: 0.0,
            aviso: String::new(),
            capturado: true,
        },
        sucio: true,
        cerrar: false,
        completa: false,
        raton: (0.0, 0.0),
        ctrl: false,
        alt: false,
        pulsadas: BTreeSet::new(),
        sale: Vec::new(),
    };
    cola.roundtrip(&mut v).map_err(|e| e.to_string())?;
    let (Some(comp), Some(wm)) = (v.compositor.clone(), v.wm.clone()) else {
        return Err("el compositor no tiene wl_compositor o xdg_wm_base".into());
    };
    let surface = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&surface, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    top.set_title(format!("eshell · {nombre}"));
    top.set_app_id("eshell".into());
    top.set_min_size(MIN_W, MIN_H);
    if let Some(d) = &v.deco {
        let td = d.get_toplevel_decoration(&top, &qh, ());
        td.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    }
    surface.commit();
    v.surface = Some(surface);
    v.toplevel = Some(top);

    // The channel, on its own thread.
    let (tx, rx) = mpsc::channel::<Llega>();
    let (mut despierta, mut timbre) = UnixStream::pair().map_err(|e| e.to_string())?;
    timbre.set_nonblocking(true).map_err(|e| e.to_string())?;
    {
        let s = s.try_clone().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut lector = Lector::default();
            let mut s = s;
            loop {
                let r = recibe.recibe(&mut s);
                let mut fin = false;
                match r {
                    Ok((Tipo::Datos, d)) => {
                        let _ = tx.send(Llega::Bytes(d.len()));
                        lector.mete(&d);
                        loop {
                            match lector.saca() {
                                Ok(Some(m)) => {
                                    let _ = tx.send(Llega::Mensaje(m));
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    let _ = tx.send(Llega::Error(e));
                                    let _ = tx.send(Llega::Fin(255));
                                    fin = true;
                                    break;
                                }
                            }
                        }
                    }
                    Ok((Tipo::Error, d)) => {
                        let _ = tx.send(Llega::Error(String::from_utf8_lossy(&d).into_owned()));
                    }
                    Ok((Tipo::Fin, d)) if d.len() == 4 => {
                        let _ = tx.send(Llega::Fin(i32::from_be_bytes([d[0], d[1], d[2], d[3]])));
                        fin = true;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = tx.send(Llega::Fin(255));
                        fin = true;
                    }
                }
                let _ = despierta.write_all(&[1]);
                if fin {
                    return;
                }
            }
        });
    }
    let manda = |sale: &mut Vec<Mensaje>| -> bool {
        if sale.is_empty() {
            return true;
        }
        let b: Vec<u8> = sale.drain(..).flat_map(|m| m.bytes()).collect();
        envia
            .lock()
            .map(|mut e| e.envia(&mut &*s, Tipo::Datos, &b).is_ok())
            .unwrap_or(false)
    };

    let mut codigo_fin = None;
    let mut cuadros = 0u32;
    let mut bytes = 0usize;
    let mut segundo = Instant::now();
    while codigo_fin.is_none() && !v.cerrar {
        cola.dispatch_pending(&mut v).map_err(|e| e.to_string())?;
        if v.pedido != (0, 0) && v.pedido != (v.w, v.h) {
            (v.w, v.h) = v.pedido;
            v.sucio = true;
        }
        v.pinta(&qh);
        if !manda(&mut v.sale) {
            break;
        }
        vacia(&conn)?;
        let Some(guarda) = cola.prepare_read() else {
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: guarda.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: timbre.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two pollfds alive across the call; wake each second for the bar.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, 1000) };
        if r > 0 && fds[0].revents != 0 {
            lee_wayland(guarda)?;
        } else {
            drop(guarda);
        }
        if fds[1].revents != 0 {
            let mut b = [0u8; 256];
            while matches!(timbre.read(&mut b), Ok(n) if n > 0) {}
            while let Ok(l) = rx.try_recv() {
                match l {
                    Llega::Bytes(n) => bytes += n,
                    Llega::Mensaje(Mensaje::Salida {
                        ancho,
                        alto,
                        nombre,
                    }) => {
                        v.vista.ancho = ancho;
                        v.vista.alto = alto;
                        v.vista.salida = nombre;
                        v.vista.cuadro = vec![0; ancho as usize * alto as usize * 4];
                        v.sucio = true;
                    }
                    Llega::Mensaje(Mensaje::Zona { x, y, w, h, lz4 }) => {
                        if let Err(e) = aplica(
                            &mut v.vista.cuadro,
                            v.vista.ancho,
                            v.vista.alto,
                            x,
                            y,
                            w,
                            h,
                            &lz4,
                        ) {
                            eprintln!("✗ eshell: {e}\r");
                            codigo_fin = Some(255);
                        }
                    }
                    Llega::Mensaje(Mensaje::Cuadro) => {
                        cuadros += 1;
                        v.sucio = true;
                        v.sale.push(Mensaje::Listo);
                    }
                    Llega::Mensaje(Mensaje::Aviso(t)) => {
                        eprintln!("  {t}\r");
                        v.vista.aviso = t;
                    }
                    Llega::Mensaje(_) => {}
                    Llega::Error(t) => eprint!("{t}"),
                    Llega::Fin(c) => codigo_fin = Some(c),
                }
            }
        }
        if segundo.elapsed() >= Duration::from_secs(1) {
            let t = segundo.elapsed().as_secs_f32();
            v.vista.fps = (cuadros as f32 / t).round() as u32;
            v.vista.mbps = bytes as f32 * 8.0 / 1e6 / t;
            cuadros = 0;
            bytes = 0;
            segundo = Instant::now();
            v.sucio = true;
        }
    }
    // Closed here: what is held is let go, and the other side told.
    if codigo_fin.is_none() {
        v.suelta_teclas();
        manda(&mut v.sale);
        let _ = envia.lock().map(|mut e| e.envia(&mut &*s, Tipo::Fin, &[]));
        let _ = s.shutdown(Shutdown::Both);
    }
    Ok(codigo_fin.unwrap_or(0))
}

impl Dispatch<wl_registry::WlRegistry, ()> for Ventana {
    fn event(
        v: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => v.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => v.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => v.wm = Some(reg.bind(name, version.min(2), qh, ())),
                "zxdg_decoration_manager_v1" => v.deco = Some(reg.bind(name, 1, qh, ())),
                "wl_seat" if v.seat.is_none() => {
                    v.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Ventana {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Ventana {
    fn event(
        v: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            v.configurada = true;
            v.sucio = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Ventana {
    fn event(
        v: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    v.pedido = (width.max(MIN_W), height.max(MIN_H));
                }
            }
            xdg_toplevel::Event::Close => v.cerrar = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Ventana {
    fn event(
        v: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = ev
        {
            if caps.contains(wl_seat::Capability::Keyboard) && v.teclado.is_none() {
                v.teclado = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && v.puntero.is_none() {
                v.puntero = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Ventana {
    fn event(
        v: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                if let Some(t) = lee_keymap(fd, size as usize) {
                    v.sale.push(Mensaje::Teclado(t));
                }
            }
            wl_keyboard::Event::Leave { .. } => v.suelta_teclas(),
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(st),
                ..
            } => {
                let pulsada = st == wl_keyboard::KeyState::Pressed;
                match key {
                    KEY_LEFTCTRL | KEY_RIGHTCTRL => v.ctrl = pulsada,
                    KEY_LEFTALT | KEY_RIGHTALT => v.alt = pulsada,
                    _ => {}
                }
                // The viewer's own keys.
                if pulsada && key == KEY_END && v.ctrl && v.alt {
                    v.vista.capturado = false;
                    v.suelta_teclas();
                    v.sucio = true;
                    return;
                }
                if key == KEY_F11 {
                    if pulsada {
                        v.completa = !v.completa;
                        if let Some(t) = &v.toplevel {
                            if v.completa {
                                t.set_fullscreen(None);
                            } else {
                                t.unset_fullscreen();
                            }
                        }
                    }
                    return;
                }
                if !v.vista.capturado {
                    return;
                }
                if pulsada {
                    v.pulsadas.insert(key);
                } else if !v.pulsadas.remove(&key) {
                    return;
                }
                v.sale.push(Mensaje::Tecla {
                    codigo: key,
                    pulsada,
                });
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } if v.vista.capturado => {
                v.sale.push(Mensaje::Mods {
                    pulsados: mods_depressed,
                    fijados: mods_latched,
                    bloqueados: mods_locked,
                    grupo: group,
                });
            }
            _ => {}
        }
    }
}

/// The keymap the compositor gave, as text; `None` past [`super::MAX_KEYMAP`].
fn lee_keymap(fd: OwnedFd, size: usize) -> Option<String> {
    if size == 0 || size > super::MAX_KEYMAP {
        return None;
    }
    // SAFETY: a read-only private mapping of the fd the compositor sent.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd.as_raw_fd(),
            0,
        )
    };
    if m == libc::MAP_FAILED {
        return None;
    }
    let b = unsafe { std::slice::from_raw_parts(m as *const u8, size) };
    let t = String::from_utf8_lossy(b.split(|&c| c == 0).next().unwrap_or(&[])).into_owned();
    unsafe { libc::munmap(m, size) };
    Some(t)
}

impl Dispatch<wl_pointer::WlPointer, ()> for Ventana {
    fn event(
        v: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                v.raton = (surface_x, surface_y);
                if let Some((x, y)) = v.vista.al_otro(v.w, v.h, surface_x, surface_y) {
                    v.sale.push(Mensaje::Puntero { x, y });
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(st),
                ..
            } => {
                let pulsado = st == wl_pointer::ButtonState::Pressed;
                let dentro = v.vista.al_otro(v.w, v.h, v.raton.0, v.raton.1).is_some();
                if pulsado && dentro && !v.vista.capturado {
                    // A click takes the keyboard back; it is not sent.
                    v.vista.capturado = true;
                    v.sucio = true;
                    return;
                }
                if dentro || !pulsado {
                    v.sale.push(Mensaje::Boton {
                        codigo: button,
                        pulsado,
                    });
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(eje),
                value,
                ..
            } => {
                if v.vista.al_otro(v.w, v.h, v.raton.0, v.raton.1).is_some() {
                    let eje = (eje == wl_pointer::Axis::HorizontalScroll) as u8;
                    v.sale.push(Mensaje::Rueda {
                        eje,
                        valor: (value * 256.0) as i32,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<std::sync::atomic::AtomicBool>> for Ventana {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        ev: wl_buffer::Event,
        libre: &Arc<std::sync::atomic::AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = ev {
            libre.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, ()> for Ventana {
    fn event(
        _: &mut Self,
        _: &ZxdgToplevelDecorationV1,
        _: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(Ventana: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(Ventana: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Ventana: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Ventana: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(Ventana: ignore ZxdgDecorationManagerV1);
