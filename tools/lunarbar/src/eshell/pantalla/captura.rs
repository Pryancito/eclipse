//! The screen's end of `eshell --wayland`: `lunarpanel --eshell-pantalla`,
//! run by the eshell server inside this machine's Wayland session, with its
//! stdin and stdout on the channel.
//!
//! It captures the first output with ext-image-copy-capture (wlroots 0.19,
//! labwc 0.9) or, where the compositor has not got it, wlr-screencopy;
//! sends what changed since the last frame ([`super::cambios`]) once the
//! viewer says it drew the last one; and types and points with the
//! viewer's input through virtual-keyboard and wlr-virtual-pointer. When
//! the channel ends, every key and button it holds down is let go.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Instant;

use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1 as fuente, ext_output_image_capture_source_manager_v1 as fuentes,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as marco, ext_image_copy_capture_manager_v1 as copias,
    ext_image_copy_capture_session_v1 as sesion,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as teclados, zwp_virtual_keyboard_v1 as teclado,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as copia, zwlr_screencopy_manager_v1 as copiadora,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1 as punteros, zwlr_virtual_pointer_v1 as puntero,
};

use super::{cambios, zona, Lector, Mensaje, Rect};

/// `lunarpanel --eshell-pantalla`: the exit code.
pub fn corre() -> i32 {
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("eshell: sin pantalla Wayland aquí: {e}");
            return 3;
        }
    };
    match sirve(conn, io::stdin(), io::stdout()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("eshell: pantalla: {e}");
            1
        }
    }
}

/// How the frames are taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Modo {
    Ext,
    Screencopy,
}

/// The shm buffer frames are copied into.
struct Buffer {
    buf: wl_buffer::WlBuffer,
    map: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    stride: u32,
    formato: wl_shm::Format,
    _fd: OwnedFd,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buf.destroy();
        // SAFETY: the mapping made for this buffer, unused from here on.
        unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
    }
}

struct Estado {
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    salida: Option<wl_output::WlOutput>,
    nombre: String,
    fuentes: Option<fuentes::ExtOutputImageCaptureSourceManagerV1>,
    copias: Option<copias::ExtImageCopyCaptureManagerV1>,
    copiadora: Option<(copiadora::ZwlrScreencopyManagerV1, u32)>,
    punteros: Option<(punteros::ZwlrVirtualPointerManagerV1, u32)>,
    teclados: Option<teclados::ZwpVirtualKeyboardManagerV1>,

    modo: Modo,
    sesion: Option<sesion::ExtImageCopyCaptureSessionV1>,
    /// ext: the size and formats the session offers, until `done`.
    oferta: (u32, u32, Vec<wl_shm::Format>),
    lista: bool,
    buffer: Option<Buffer>,
    /// The buffer has not been captured into yet: damage all of it.
    nuevo: bool,
    /// A capture is under way.
    en_curso: bool,
    danos: Vec<Rect>,
    invertida: bool,
    /// A frame is ready in the buffer.
    hecho: bool,
    /// The last frame sent, to compare the next against.
    antes: Vec<u8>,
    /// The viewer has drawn what it was sent.
    puede: bool,
    error: Option<String>,

    puntero: Option<puntero::ZwlrVirtualPointerV1>,
    teclado: Option<teclado::ZwpVirtualKeyboardV1>,
    con_keymap: bool,
    teclas: BTreeSet<u32>,
    botones: BTreeSet<u32>,
    desde: Instant,
}

impl Estado {
    fn ms(&self) -> u32 {
        self.desde.elapsed().as_millis() as u32
    }

    /// A buffer of `w × h` in `formato`, unless the one there is it.
    fn buffer(
        &mut self,
        w: u32,
        h: u32,
        stride: u32,
        formato: wl_shm::Format,
        qh: &QueueHandle<Estado>,
    ) -> Result<(), String> {
        if self
            .buffer
            .as_ref()
            .is_some_and(|b| (b.w, b.h, b.stride, b.formato) == (w, h, stride, formato))
        {
            return Ok(());
        }
        if w == 0 || h == 0 || w > super::MAX_LADO || h > super::MAX_LADO || stride < w * 4 {
            return Err(format!("salida de {w}×{h}"));
        }
        let shm = self.shm.as_ref().ok_or("sin wl_shm")?;
        let len = stride as usize * h as usize;
        let (map, fd) = crate::proc::map_shm_pool(len, "eshell-pantalla")
            .ok_or("sin memoria para el cuadro")?;
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buf = pool.create_buffer(0, w as i32, h as i32, stride as i32, formato, qh, ());
        pool.destroy();
        self.buffer = Some(Buffer {
            buf,
            map,
            len,
            w,
            h,
            stride,
            formato,
            _fd: fd,
        });
        self.nuevo = true;
        self.antes.clear();
        Ok(())
    }

    /// Asks for the next frame.
    fn captura(&mut self, qh: &QueueHandle<Estado>) {
        match self.modo {
            Modo::Ext => {
                let (Some(s), Some(b)) = (&self.sesion, &self.buffer) else {
                    return;
                };
                if !self.lista {
                    return;
                }
                let f = s.create_frame(qh, ());
                f.attach_buffer(&b.buf);
                if self.nuevo {
                    f.damage_buffer(0, 0, b.w as i32, b.h as i32);
                }
                f.capture();
            }
            Modo::Screencopy => {
                let (Some((m, _)), Some(o)) = (&self.copiadora, &self.salida) else {
                    return;
                };
                m.capture_output(1, o, qh, ());
            }
        }
        self.danos.clear();
        self.invertida = false;
        self.en_curso = true;
    }

    /// The frame in the buffer, as BGRA rows of `w * 4` the right way up.
    fn cuadro(&self) -> Option<(Vec<u8>, u32, u32)> {
        let b = self.buffer.as_ref()?;
        // SAFETY: the mapping is `len` bytes and lives as long as `b`.
        let m = unsafe { std::slice::from_raw_parts(b.map, b.len) };
        let fila = b.w as usize * 4;
        let mut out = Vec::with_capacity(fila * b.h as usize);
        for y in 0..b.h as usize {
            let sy = if self.invertida {
                b.h as usize - 1 - y
            } else {
                y
            };
            let o = sy * b.stride as usize;
            out.extend_from_slice(&m[o..o + fila]);
        }
        Some((out, b.w, b.h))
    }

    /// What the viewer sent.
    fn entrada(&mut self, m: Mensaje, qh: &QueueHandle<Estado>) {
        let t = self.ms();
        match m {
            Mensaje::Listo => self.puede = true,
            Mensaje::Puntero { x, y } => {
                if let (Some(p), Some(b)) = (self.puntero.as_ref().or(None), &self.buffer) {
                    p.motion_absolute(t, x.min(b.w - 1), y.min(b.h - 1), b.w, b.h);
                    p.frame();
                }
            }
            Mensaje::Boton { codigo, pulsado } => {
                if let Some(p) = &self.puntero {
                    let st = if pulsado {
                        wl_pointer_state::PRESSED
                    } else {
                        wl_pointer_state::RELEASED
                    };
                    p.button(t, codigo, st);
                    p.frame();
                    if pulsado {
                        self.botones.insert(codigo);
                    } else {
                        self.botones.remove(&codigo);
                    }
                }
            }
            Mensaje::Rueda { eje, valor } => {
                if let Some(p) = &self.puntero {
                    let eje = if eje == 0 {
                        wayland_client::protocol::wl_pointer::Axis::VerticalScroll
                    } else {
                        wayland_client::protocol::wl_pointer::Axis::HorizontalScroll
                    };
                    p.axis_source(wayland_client::protocol::wl_pointer::AxisSource::Wheel);
                    p.axis(t, eje, valor as f64 / 256.0);
                    p.frame();
                }
            }
            Mensaje::Teclado(mapa) => {
                if let (Some(k), Some(fd)) = (&self.teclado, keymap_fd(&mapa)) {
                    k.keymap(1, fd.as_fd(), mapa.len() as u32 + 1);
                    self.con_keymap = true;
                }
            }
            Mensaje::Tecla { codigo, pulsada } => {
                if let (Some(k), true) = (&self.teclado, self.con_keymap) {
                    k.key(t, codigo, pulsada as u32);
                    if pulsada {
                        self.teclas.insert(codigo);
                    } else {
                        self.teclas.remove(&codigo);
                    }
                }
            }
            Mensaje::Mods {
                pulsados,
                fijados,
                bloqueados,
                grupo,
            } => {
                if let (Some(k), true) = (&self.teclado, self.con_keymap) {
                    k.modifiers(pulsados, fijados, bloqueados, grupo);
                }
            }
            // Only the viewer's messages come this way.
            _ => self.error = Some("mensaje de pantalla en la entrada".into()),
        }
        let _ = qh;
    }

    /// Lets go of what is held down.
    fn suelta(&mut self) {
        let t = self.ms();
        if let Some(k) = &self.teclado {
            for c in std::mem::take(&mut self.teclas) {
                k.key(t, c, 0);
            }
            if self.con_keymap {
                k.modifiers(0, 0, 0, 0);
            }
        }
        if let Some(p) = &self.puntero {
            for c in std::mem::take(&mut self.botones) {
                p.button(t, c, wl_pointer_state::RELEASED);
            }
            p.frame();
        }
    }
}

/// wl_pointer button states, as wlr-virtual-pointer takes them.
mod wl_pointer_state {
    use wayland_client::protocol::wl_pointer::ButtonState;
    pub const PRESSED: ButtonState = ButtonState::Pressed;
    pub const RELEASED: ButtonState = ButtonState::Released;
}

/// The keymap text in a sealed memfd, as virtual-keyboard takes it.
fn keymap_fd(mapa: &str) -> Option<OwnedFd> {
    let nombre = c"eshell-keymap";
    // SAFETY: memfd_create with a C string; the fd is owned from here.
    let raw = unsafe { libc::memfd_create(nombre.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut f = std::fs::File::from(fd.try_clone().ok()?);
    f.write_all(mapa.as_bytes()).ok()?;
    f.write_all(&[0]).ok()?;
    Some(fd)
}

/// Runs the screen over `entrada`/`salida` (the channel) until the viewer
/// goes. `Err` for a compositor that cannot capture or a broken stream.
pub fn sirve(
    conn: Connection,
    entrada: impl Read + Send + 'static,
    mut salida: impl Write,
) -> Result<(), String> {
    let mut cola: EventQueue<Estado> = conn.new_event_queue();
    let qh = cola.handle();
    conn.display().get_registry(&qh, ());
    let mut st = Estado {
        shm: None,
        seat: None,
        salida: None,
        nombre: String::new(),
        fuentes: None,
        copias: None,
        copiadora: None,
        punteros: None,
        teclados: None,
        modo: Modo::Ext,
        sesion: None,
        oferta: (0, 0, Vec::new()),
        lista: false,
        buffer: None,
        nuevo: true,
        en_curso: false,
        danos: Vec::new(),
        invertida: false,
        hecho: false,
        antes: Vec::new(),
        puede: true,
        error: None,
        puntero: None,
        teclado: None,
        con_keymap: false,
        teclas: BTreeSet::new(),
        botones: BTreeSet::new(),
        desde: Instant::now(),
    };
    cola.roundtrip(&mut st).map_err(|e| e.to_string())?;
    // The output's name.
    cola.roundtrip(&mut st).map_err(|e| e.to_string())?;
    let salida_wl = st.salida.clone().ok_or("el compositor no tiene salidas")?;
    if st.shm.is_none() {
        return Err("el compositor no tiene wl_shm".into());
    }
    let aviso = match (&st.fuentes, &st.copias, &st.copiadora) {
        (Some(f), Some(c), _) => {
            let src = f.create_source(&salida_wl, &qh, ());
            st.sesion = Some(c.create_session(&src, copias::Options::PaintCursors, &qh, ()));
            st.modo = Modo::Ext;
            "captura: ext-image-copy-capture"
        }
        (_, _, Some(_)) => {
            st.modo = Modo::Screencopy;
            "captura: wlr-screencopy"
        }
        _ => return Err("el compositor no deja capturar la pantalla (ni ext-image-copy-capture ni wlr-screencopy)".into()),
    };
    if let (Some((m, v)), Some(seat)) = (&st.punteros, &st.seat) {
        st.puntero = Some(if *v >= 2 {
            m.create_virtual_pointer_with_output(Some(seat), Some(&salida_wl), &qh, ())
        } else {
            m.create_virtual_pointer(Some(seat), &qh, ())
        });
    }
    if let (Some(m), Some(seat)) = (&st.teclados, &st.seat) {
        st.teclado = Some(m.create_virtual_keyboard(seat, &qh, ()));
    }
    let sin_entrada = match (st.puntero.is_some(), st.teclado.is_some()) {
        (true, true) => "",
        (false, false) => " · sin teclado ni ratón (el compositor no los ofrece)",
        (false, true) => " · sin ratón",
        (true, false) => " · sin teclado",
    };
    let envia = |salida: &mut dyn Write, m: &Mensaje| {
        salida
            .write_all(&m.bytes())
            .map_err(|e| format!("canal: {e}"))
    };
    envia(
        &mut salida,
        &Mensaje::Aviso(format!("{aviso}{sin_entrada}")),
    )?;
    salida.flush().map_err(|e| e.to_string())?;

    // What the viewer says comes from its own thread, woken through a pipe.
    let (tx, rx) = mpsc::channel::<Result<Mensaje, String>>();
    let (despierta, mut timbre) = UnixStream::pair().map_err(|e| e.to_string())?;
    timbre.set_nonblocking(true).map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let mut entrada = entrada;
        let mut lector = Lector::default();
        let mut b = vec![0u8; 64 * 1024];
        let mut despierta = despierta;
        loop {
            let n = match entrada.read(&mut b) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Err(String::new()));
                    let _ = despierta.write_all(&[1]);
                    return;
                }
                Ok(n) => n,
            };
            lector.mete(&b[..n]);
            loop {
                match lector.saca() {
                    Ok(Some(m)) => {
                        if tx.send(Ok(m)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        let _ = despierta.write_all(&[1]);
                        return;
                    }
                }
            }
            let _ = despierta.write_all(&[1]);
        }
    });

    let mut salida_enviada: Option<(u32, u32)> = None;
    let fin = loop {
        cola.dispatch_pending(&mut st).map_err(|e| e.to_string())?;
        if let Some(e) = st.error.take() {
            break Err(e);
        }
        // A frame ready: what changed goes out.
        if st.hecho {
            st.hecho = false;
            st.en_curso = false;
            if let Some((cuadro, w, h)) = st.cuadro() {
                if salida_enviada != Some((w, h)) {
                    envia(
                        &mut salida,
                        &Mensaje::Salida {
                            ancho: w,
                            alto: h,
                            nombre: st.nombre.clone(),
                        },
                    )?;
                    salida_enviada = Some((w, h));
                    st.antes.clear();
                }
                let zonas = if st.antes.len() == cuadro.len() {
                    cambios(&st.antes, &cuadro, w, h, &st.danos)
                } else {
                    vec![Rect { x: 0, y: 0, w, h }]
                };
                for z in zonas {
                    envia(&mut salida, &zona(&cuadro, w, z))?;
                }
                envia(&mut salida, &Mensaje::Cuadro)?;
                salida.flush().map_err(|e| e.to_string())?;
                st.antes = cuadro;
                st.nuevo = false;
                st.puede = false;
            }
        }
        // The next frame, once the viewer has drawn the last.
        if st.puede && !st.en_curso {
            st.captura(&qh);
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
        // SAFETY: two pollfds that live across the call.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break Err(e.to_string());
        }
        if fds[0].revents != 0 {
            lee_wayland(guarda)?;
        } else {
            drop(guarda);
        }
        if fds[1].revents != 0 {
            let mut b = [0u8; 256];
            while matches!(timbre.read(&mut b), Ok(n) if n > 0) {}
            let mut acaba = None;
            while let Ok(m) = rx.try_recv() {
                match m {
                    Ok(m) => st.entrada(m, &qh),
                    Err(e) if e.is_empty() => acaba = Some(Ok(())),
                    Err(e) => acaba = Some(Err(e)),
                }
            }
            if let Some(a) = acaba {
                break a;
            }
        }
    };
    st.suelta();
    let _ = conn.flush();
    fin
}

impl Dispatch<wl_registry::WlRegistry, ()> for Estado {
    fn event(
        st: &mut Self,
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
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                "wl_output" if st.salida.is_none() => {
                    st.salida = Some(reg.bind(name, version.min(4), qh, ()))
                }
                "ext_output_image_capture_source_manager_v1" => {
                    st.fuentes = Some(reg.bind(name, 1, qh, ()))
                }
                "ext_image_copy_capture_manager_v1" => st.copias = Some(reg.bind(name, 1, qh, ())),
                "zwlr_screencopy_manager_v1" => {
                    st.copiadora = Some((reg.bind(name, version.min(3), qh, ()), version.min(3)))
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    st.punteros = Some((reg.bind(name, version.min(2), qh, ()), version.min(2)))
                }
                "zwp_virtual_keyboard_manager_v1" => st.teclados = Some(reg.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Estado {
    fn event(
        st: &mut Self,
        _: &wl_output::WlOutput,
        ev: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = ev {
            st.nombre = name
                .chars()
                .filter(|c| c.is_ascii_graphic())
                .take(32)
                .collect();
        }
    }
}

impl Dispatch<sesion::ExtImageCopyCaptureSessionV1, ()> for Estado {
    fn event(
        st: &mut Self,
        _: &sesion::ExtImageCopyCaptureSessionV1,
        ev: sesion::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match ev {
            sesion::Event::BufferSize { width, height } => {
                st.oferta.0 = width;
                st.oferta.1 = height;
            }
            sesion::Event::ShmFormat {
                format: WEnum::Value(f),
            } => st.oferta.2.push(f),
            sesion::Event::Done => {
                let (w, h, formatos) = std::mem::take(&mut st.oferta);
                let f = [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888]
                    .into_iter()
                    .find(|f| formatos.contains(f));
                match f {
                    Some(f) => match st.buffer(w, h, w * 4, f, qh) {
                        Ok(()) => st.lista = true,
                        Err(e) => st.error = Some(e),
                    },
                    None => st.error = Some("el compositor no ofrece XRGB8888 ni ARGB8888".into()),
                }
            }
            sesion::Event::Stopped => {
                st.error = Some("la captura se paró (¿salida desconectada?)".into())
            }
            _ => {}
        }
    }
}

impl Dispatch<marco::ExtImageCopyCaptureFrameV1, ()> for Estado {
    fn event(
        st: &mut Self,
        f: &marco::ExtImageCopyCaptureFrameV1,
        ev: marco::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            marco::Event::Damage {
                x,
                y,
                width,
                height,
            } if x >= 0 && y >= 0 && width > 0 && height > 0 => {
                st.danos.push(Rect {
                    x: x as u32,
                    y: y as u32,
                    w: width as u32,
                    h: height as u32,
                });
            }
            marco::Event::Ready => {
                f.destroy();
                st.hecho = true;
            }
            marco::Event::Failed { reason } => {
                f.destroy();
                st.en_curso = false;
                match reason {
                    // New constraints: the session says them, then `done`.
                    WEnum::Value(marco::FailureReason::BufferConstraints) => st.lista = false,
                    WEnum::Value(marco::FailureReason::Stopped) => {
                        st.error = Some("la captura se paró".into())
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<copia::ZwlrScreencopyFrameV1, ()> for Estado {
    fn event(
        st: &mut Self,
        f: &copia::ZwlrScreencopyFrameV1,
        ev: copia::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let version = st.copiadora.as_ref().map_or(1, |(_, v)| *v);
        match ev {
            copia::Event::Buffer {
                format: WEnum::Value(formato),
                width,
                height,
                stride,
            } => {
                if !matches!(formato, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888) {
                    // Another offer may follow; with none, `buffer_done` says so.
                    return;
                }
                if let Err(e) = st.buffer(width, height, stride, formato, qh) {
                    st.error = Some(e);
                    return;
                }
                if version < 3 {
                    copia_en(st, f);
                }
            }
            copia::Event::BufferDone => {
                if st.buffer.is_none() {
                    st.error = Some("el compositor no ofrece XRGB8888 ni ARGB8888".into());
                    return;
                }
                copia_en(st, f);
            }
            copia::Event::Flags {
                flags: WEnum::Value(fl),
            } => st.invertida = fl.contains(copia::Flags::YInvert),
            copia::Event::Damage {
                x,
                y,
                width,
                height,
            } if width > 0 && height > 0 => {
                st.danos.push(Rect {
                    x,
                    y,
                    w: width,
                    h: height,
                });
            }
            copia::Event::Ready { .. } => {
                f.destroy();
                st.hecho = true;
            }
            copia::Event::Failed => {
                f.destroy();
                st.error = Some("la copia de la pantalla falló".into());
            }
            _ => {}
        }
    }
}

/// Copies into the buffer: only what changed after the first frame.
fn copia_en(st: &Estado, f: &copia::ZwlrScreencopyFrameV1) {
    let Some(b) = &st.buffer else { return };
    let version = st.copiadora.as_ref().map_or(1, |(_, v)| *v);
    if version >= 2 && !st.nuevo {
        f.copy_with_damage(&b.buf);
    } else {
        f.copy(&b.buf);
    }
}

wayland_client::delegate_noop!(Estado: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Estado: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Estado: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(Estado: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(Estado: ignore fuentes::ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(Estado: ignore fuente::ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(Estado: ignore copias::ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(Estado: ignore copiadora::ZwlrScreencopyManagerV1);
wayland_client::delegate_noop!(Estado: ignore punteros::ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(Estado: ignore puntero::ZwlrVirtualPointerV1);
wayland_client::delegate_noop!(Estado: ignore teclados::ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(Estado: ignore teclado::ZwpVirtualKeyboardV1);

/// Reads what the compositor sent; nothing there yet is not an error.
pub(super) fn lee_wayland(g: wayland_client::backend::ReadEventsGuard) -> Result<(), String> {
    match g.read() {
        Ok(_) => Ok(()),
        Err(wayland_client::backend::WaylandError::Io(e))
            if e.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Sends what is queued for the compositor; a full socket is sent later.
pub(super) fn vacia(c: &Connection) -> Result<(), String> {
    match c.flush() {
        Ok(()) => Ok(()),
        Err(wayland_client::backend::WaylandError::Io(e))
            if e.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}
