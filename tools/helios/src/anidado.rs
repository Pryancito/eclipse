//! Helios as a Wayland SERVER: the nested compositor.
//!
//! The other half of what Moebius asked for on 27-dic -- «me gustaria
//! desarrollarlo como cliente/servidor de Wayland» -- and the half he put
//! second on the card. The first half is done: a scene is composed by the
//! model and painted on the card. This is the one where **another program's
//! window** is painted inside Helios'.
//!
//! **Nested**, which decides everything about how little this needs. Helios
//! runs as a client of labwc, so there is no card to drive, no session to
//! take, no input device to open: no DRM, no libseat, no libinput. That is
//! why smithay fits in `tools/` at all -- those two C libraries were the wall
//! while everything here was a static musl binary, and a nested compositor
//! does not go near them. The one C dependency left is libxkbcommon, which
//! the image already carries for labwc.
//!
//! What this module is: the server state and its handlers. It owns the
//! Wayland objects and, on every commit, copies the client's pixels into a
//! plain buffer. What it is NOT: a window. The window is `heliosc`'s, drawn
//! with the same `wl_shm` client code as the rest of Helios -- so the pixels
//! a client paints end up on screen through labwc, two compositors deep.
//!
//! The copy is done by hand from the client's `wl_shm` pool rather than
//! through a smithay renderer. A renderer here would mean pixman or GLES and
//! a second drawing stack beside the one Helios already has; copying ARGB
//! rows is twenty lines and no dependency. A client that offers only dmabuf
//! is not served -- it is told so -- and that is the honest state of it.

use smithay::input::{SeatHandler, SeatState};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DisplayHandle};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_states, BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
    SurfaceAttributes,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{with_buffer_contents, ShmHandler, ShmState};

/// How big a window Helios offers the programs that connect to it, until it
/// knows its own size.
pub const ANCHO: u32 = 800;
pub const ALTO: u32 = 600;

/// The pixels of one client's window, as ARGB8888 rows.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Cuadro {
    pub ancho: u32,
    pub alto: u32,
    pub pixeles: Vec<u8>,
}

impl Cuadro {
    /// Draw this frame into a window `w` x `h`, centred, without scaling.
    ///
    /// No scaling on purpose: the client is told what size to be, so the only
    /// time the two disagree is while it is catching up with a resize, and a
    /// frame stretched for one hundred milliseconds looks like a bug. Out of
    /// the window it is cropped; inside it, it is centred on the background
    /// already in `destino`.
    pub fn vuelca(&self, destino: &mut [u8], w: u32, h: u32) {
        if self.ancho == 0 || self.alto == 0 {
            return;
        }
        let ox = (w as i64 - self.ancho as i64) / 2;
        let oy = (h as i64 - self.alto as i64) / 2;
        for y in 0..self.alto as i64 {
            let dy = y + oy;
            if dy < 0 || dy >= h as i64 {
                continue;
            }
            for x in 0..self.ancho as i64 {
                let dx = x + ox;
                if dx < 0 || dx >= w as i64 {
                    continue;
                }
                let o = ((y * self.ancho as i64 + x) * 4) as usize;
                let d = ((dy * w as i64 + dx) * 4) as usize;
                if o + 4 <= self.pixeles.len() && d + 4 <= destino.len() {
                    destino[d..d + 4].copy_from_slice(&self.pixeles[o..o + 4]);
                }
            }
        }
    }
}

/// Per-client state. smithay keeps one of these for every program that
/// connects, and drops it with the client.
#[derive(Default)]
pub struct Cliente {
    pub compositor: CompositorClientState,
}

impl smithay::reexports::wayland_server::backend::ClientData for Cliente {}

/// The compositor: everything Helios knows as a Wayland server.
pub struct Anidado {
    pub dh: DisplayHandle,
    compositor: CompositorState,
    shm: ShmState,
    xdg: XdgShellState,
    /// Who is at the keyboard. Nothing is forwarded to the nested client
    /// yet, so this is empty; it is here because the xdg-shell of smithay
    /// does not compile without it (a popup grab is a seat grab), and it is
    /// where the input of the next batch goes.
    seat: SeatState<Anidado>,
    /// The windows that have asked to be on screen, oldest first. Helios
    /// shows the LAST one, which is the one most recently opened: a nested
    /// compositor that showed the first would hide every window after it.
    pub ventanas: Vec<ToplevelSurface>,
    /// The last frame of the window on show.
    pub cuadro: Option<Cuadro>,
    /// Set when something changed that the screen has not got yet.
    pub cambio: bool,
    /// What a client that offers a buffer Helios cannot read is told, once.
    pub queja: Option<String>,
}

impl Anidado {
    pub fn nuevo(dh: &DisplayHandle) -> Anidado {
        Anidado {
            dh: dh.clone(),
            compositor: CompositorState::new::<Anidado>(dh),
            // The formats a client may use. Both are what `wl_shm` has
            // always had to offer, and the two Helios itself draws in.
            shm: ShmState::new::<Anidado>(dh, Vec::new()),
            xdg: XdgShellState::new::<Anidado>(dh),
            seat: SeatState::new(),
            ventanas: Vec::new(),
            cuadro: None,
            cambio: false,
            queja: None,
        }
    }

    /// The window on show: the most recent one.
    pub fn arriba(&self) -> Option<&ToplevelSurface> {
        self.ventanas.last()
    }

    /// Whether this surface is the one being shown.
    fn es_la_de_arriba(&self, s: &WlSurface) -> bool {
        self.arriba().is_some_and(|t| t.wl_surface() == s)
    }

    /// Tell every window how big it may be, and that it is active.
    pub fn configura(&self, ancho: u32, alto: u32) {
        for t in &self.ventanas {
            t.with_pending_state(|st| {
                st.size = Some((ancho as i32, alto as i32).into());
            });
            t.send_configure();
        }
    }

    /// Let the clients know the frame they drew has been shown, so that the
    /// ones that wait for a frame callback draw the next one.
    ///
    /// Without this a client like a terminal paints once and then waits for
    /// ever: `wl_surface.frame` is how it asks «was that shown?», and a
    /// compositor that never answers is a window that never moves again.
    pub fn listo(&mut self, tiempo: u32) {
        for t in &self.ventanas {
            with_states(t.wl_surface(), |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                for cb in attrs.current().frame_callbacks.drain(..) {
                    cb.done(tiempo);
                }
            });
        }
    }
}

impl CompositorHandler for Anidado {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<Cliente>().unwrap().compositor
    }

    /// A client has finished a frame.
    ///
    /// This is the whole of the picture path: take the buffer it attached,
    /// copy the rows out of its `wl_shm` pool, and release it. The copy is
    /// what lets the buffer go straight back -- a compositor that held onto
    /// it would stall a client that only has two.
    fn commit(&mut self, surface: &WlSurface) {
        if !self.es_la_de_arriba(surface) {
            return;
        }
        let buffer = with_states(surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            match attrs.current().buffer.take() {
                Some(BufferAssignment::NewBuffer(b)) => Some(b),
                Some(BufferAssignment::Removed) | None => None,
            }
        });
        let Some(buffer) = buffer else { return };
        match copia(&buffer) {
            Ok(c) => {
                self.cuadro = Some(c);
                self.cambio = true;
            }
            Err(e) => {
                if self.queja.is_none() {
                    self.queja = Some(e);
                }
            }
        }
        buffer.release();
    }
}

impl SeatHandler for Anidado {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Anidado> {
        &mut self.seat
    }
}

impl BufferHandler for Anidado {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for Anidado {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl XdgShellHandler for Anidado {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|st| {
            st.size = Some((ANCHO as i32, ALTO as i32).into());
            st.states.set(
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Activated,
            );
        });
        surface.send_configure();
        self.ventanas.push(surface);
        self.cambio = true;
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.ventanas.retain(|t| t != &surface);
        self.cuadro = None;
        self.cambio = true;
    }

    /// Popups are not shown yet, and saying so is better than drawing a menu
    /// that is not where the client thinks it is.
    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}

    fn grab(
        &mut self,
        _: PopupSurface,
        _: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        _: smithay::utils::Serial,
    ) {
    }

    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

/// The client's pixels, copied out of its `wl_shm` pool as ARGB8888.
///
/// `wl_shm`'s two mandatory formats are `Argb8888` and `Xrgb8888`, which are
/// the same bytes with the alpha ignored in the second, so both are copied
/// row by row and the alpha is forced opaque for `Xrgb8888` -- a client that
/// leaves garbage in the byte it was told nobody reads would otherwise come
/// out see-through.
fn copia(buffer: &WlBuffer) -> Result<Cuadro, String> {
    use smithay::reexports::wayland_server::protocol::wl_shm::Format;
    with_buffer_contents(buffer, |ptr, len, data| {
        let (w, h) = (data.width.max(0) as usize, data.height.max(0) as usize);
        let paso = data.stride.max(0) as usize;
        let inicio = data.offset.max(0) as usize;
        if w == 0 || h == 0 || paso < w * 4 {
            return Err(format!("a buffer of {w}x{h} with a stride of {paso}"));
        }
        if inicio + paso * h > len {
            return Err("a buffer that says it is bigger than its own pool".into());
        }
        let opaco = data.format == Format::Xrgb8888;
        if !opaco && data.format != Format::Argb8888 {
            return Err(format!(
                "a buffer in {:?}, which Helios cannot read",
                data.format
            ));
        }
        let mut pixeles = vec![0u8; w * h * 4];
        for y in 0..h {
            // SAFETY: the pool is `len` bytes and the row was checked to be
            // inside it just above; the pointer comes from smithay's own
            // mapping of the client's fd.
            let fila = unsafe { std::slice::from_raw_parts(ptr.add(inicio + y * paso), w * 4) };
            let destino = &mut pixeles[y * w * 4..(y + 1) * w * 4];
            destino.copy_from_slice(fila);
            if opaco {
                for p in destino.as_chunks_mut::<4>().0 {
                    p[3] = 0xff;
                }
            }
        }
        Ok(Cuadro {
            ancho: w as u32,
            alto: h as u32,
            pixeles,
        })
    })
    .map_err(|e| format!("the buffer could not be read: {e}"))?
}

smithay::delegate_compositor!(Anidado);
smithay::delegate_shm!(Anidado);
smithay::delegate_xdg_shell!(Anidado);

#[cfg(test)]
#[path = "anidado_tests.rs"]
mod tests;
