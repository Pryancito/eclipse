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

use smithay::backend::input::ButtonState;
use smithay::input::keyboard::{KeyboardHandle, Keycode, XkbConfig};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent, PointerHandle,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DisplayHandle};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_states, BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
    SurfaceAttributes,
};
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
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
        let Some((ox, oy)) = self.origen(w, h) else {
            return;
        };
        self.vuelca_en(destino, w, h, ox as i64, oy as i64);
    }

    /// Draw this frame with its top-left corner at `(ox, oy)` of a window
    /// `w` x `h`. A popup is drawn this way, beside its parent rather than in
    /// the middle of the window.
    pub fn vuelca_en(&self, destino: &mut [u8], w: u32, h: u32, ox: i64, oy: i64) {
        if self.ancho == 0 || self.alto == 0 {
            return;
        }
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

impl Cuadro {
    /// Where a point of Helios' window falls inside the client's frame, or
    /// `None` if it falls on the background around it.
    ///
    /// The frame is centred and not scaled, so this is the offset of
    /// `vuelca` read backwards. Without it every click would land in the
    /// client's top-left corner, which is the kind of wrong that looks like
    /// it works.
    pub fn donde(&self, w: u32, h: u32, x: f64, y: f64) -> Option<(f64, f64)> {
        let (ox, oy) = self.origen(w, h)?;
        let (cx, cy) = (x - ox, y - oy);
        (cx >= 0.0 && cy >= 0.0 && cx < self.ancho as f64 && cy < self.alto as f64)
            .then_some((cx, cy))
    }

    /// The top-left corner of the client's frame inside Helios' window.
    ///
    /// This is what the pointer is given as the surface's position: smithay
    /// subtracts it from the pointer's own place to get the coordinate the
    /// client is told. Handing it the already-translated point instead
    /// subtracts twice, and the client sees the pointer drift away from where
    /// it really is -- which is how this was got wrong the first time.
    pub fn origen(&self, w: u32, h: u32) -> Option<(f64, f64)> {
        if self.ancho == 0 || self.alto == 0 {
            return None;
        }
        Some((
            ((w as f64 - self.ancho as f64) / 2.0).floor(),
            ((h as f64 - self.alto as f64) / 2.0).floor(),
        ))
    }
}

/// A popup: a menu, a tooltip, the thing that opens beside a window.
///
/// It is kept beside the toplevel rather than inside a tree of surfaces,
/// because that is all the shape Helios needs: a popup is drawn after its
/// parent, at the place the client's positioner asked for.
pub struct Ventanuca {
    pub surface: PopupSurface,
    /// Where it goes, relative to the parent window's own corner.
    pub x: i32,
    pub y: i32,
    pub cuadro: Option<Cuadro>,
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
    /// Announced only so that it can be refused: see `XdgDecorationHandler`.
    _decoracion: smithay::wayland::shell::xdg::decoration::XdgDecorationState,
    /// Who is at the keyboard. Nothing is forwarded to the nested client
    /// yet, so this is empty; it is here because the xdg-shell of smithay
    /// does not compile without it (a popup grab is a seat grab), and it is
    /// where the input of the next batch goes.
    seat: SeatState<Anidado>,
    /// The clipboard. Helios does not carry anything between the nested
    /// client and labwc yet, but the global has to BE there: foot refuses to
    /// start without it («no clipboard available»), which is the first thing
    /// Moebius saw when he pointed a terminal at Helios.
    datos: DataDeviceState,
    /// The screen Helios offers: its own window, described as a monitor.
    ///
    /// A nested compositor has no monitor of its own, but a client asks for
    /// one before it draws anything -- foot refuses to start with «no
    /// monitors available» -- and for a window inside a window the honest
    /// answer is the window.
    pantalla: Output,
    /// The middle-click paste, which in a terminal is not a nicety.
    primaria: PrimarySelectionState,
    /// The windows that have asked to be on screen, oldest first. Helios
    /// shows the LAST one, which is the one most recently opened: a nested
    /// compositor that showed the first would hide every window after it.
    pub ventanas: Vec<ToplevelSurface>,
    /// The last frame of the window on show.
    pub cuadro: Option<Cuadro>,
    /// The popups that window has open, oldest first.
    pub popups: Vec<Ventanuca>,
    /// Set when something changed that the screen has not got yet.
    pub cambio: bool,
    /// What a client that offers a buffer Helios cannot read is told, once.
    pub queja: Option<String>,
    /// The keyboard Helios hands out, if xkb could build a keymap.
    pub teclado: Option<KeyboardHandle<Anidado>>,
    /// The pointer Helios hands out.
    pub raton: Option<PointerHandle<Anidado>>,
    /// Where the pointer was last seen inside the client's frame, so that a
    /// click can be sent with a position even if nothing moved since.
    pub donde: Option<(f64, f64)>,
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
            _decoracion: smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<Anidado>(
                dh,
            ),
            seat: SeatState::new(),
            datos: DataDeviceState::new::<Anidado>(dh),
            primaria: PrimarySelectionState::new::<Anidado>(dh),
            pantalla: Output::new(
                "helios".into(),
                PhysicalProperties {
                    // No millimetres to give: there is no glass. Zero is what
                    // a client reads as «unknown», which is the truth.
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Helios".into(),
                    model: "nested".into(),
                },
            ),
            ventanas: Vec::new(),
            cuadro: None,
            popups: Vec::new(),
            cambio: false,
            queja: None,
            teclado: None,
            raton: None,
            donde: None,
        }
    }

    /// Announce the screen, and say how big it is.
    ///
    /// The refresh rate is the one number here that is a polite fiction: a
    /// client wants one and Helios does not go at the rhythm of the monitor,
    /// by Moebius' own decision, so what is offered is the ordinary sixty
    /// rather than a zero that some clients divide by.
    pub fn abre_la_pantalla(&mut self, dh: &DisplayHandle, ancho: u32, alto: u32) {
        self.pantalla.create_global::<Anidado>(dh);
        self.mide_la_pantalla(ancho, alto);
    }

    /// The window changed size, so the «monitor» did.
    pub fn mide_la_pantalla(&mut self, ancho: u32, alto: u32) {
        let modo = Mode {
            size: (ancho.max(1) as i32, alto.max(1) as i32).into(),
            refresh: 60_000,
        };
        self.pantalla.change_current_state(
            Some(modo),
            Some(smithay::utils::Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        self.pantalla.set_preferred(modo);
    }

    /// Tell a surface it is on Helios' screen, which is how a client learns
    /// its scale and stops waiting to be told.
    fn mete_en_la_pantalla(&self, s: &WlSurface) {
        self.pantalla.enter(s);
    }

    /// Give the clients a keyboard and a pointer.
    ///
    /// Apart on purpose: a `Seat` needs the state it hangs off to be in its
    /// final place, and a keyboard can fail (xkb builds the keymap by reading
    /// files that a trimmed-down root may not carry). When it fails the
    /// pointer still works, which is better than no input at all.
    pub fn abre_el_seat(&mut self, dh: &DisplayHandle) {
        let mut seat: Seat<Anidado> = self.seat.new_wl_seat(dh, "helios");
        self.raton = Some(seat.add_pointer());
        // The same layout the session uses. labwc is started with
        // `XKB_DEFAULT_LAYOUT` (`es` in Eclipse), and a nested compositor
        // that handed its clients a US keymap would turn every accented key
        // into the wrong character -- and look like a bug in the client.
        let distribucion = distribucion();
        let xkb = XkbConfig {
            layout: &distribucion,
            ..XkbConfig::default()
        };
        match seat.add_keyboard(xkb, 200, 25) {
            Ok(k) => self.teclado = Some(k),
            Err(e) => {
                self.queja = Some(format!(
                    "no keyboard: xkb could not build a «{distribucion}» keymap ({e})"
                ))
            }
        }
    }

    /// A key, as it arrived from labwc.
    ///
    /// The code is a Wayland keycode (evdev), and xkb counts from eight more
    /// than that. smithay keeps the xkb state, so what is forwarded is the
    /// key, never a character: the client applies its own keymap, as it does
    /// when it talks to a real compositor.
    pub fn tecla(&mut self, code: u32, pulsada: bool, tiempo: u32) {
        let Some(k) = self.teclado.clone() else {
            return;
        };
        let estado = if pulsada {
            smithay::backend::input::KeyState::Pressed
        } else {
            smithay::backend::input::KeyState::Released
        };
        k.input::<(), _>(
            self,
            Keycode::new(code + 8),
            estado,
            SERIAL_COUNTER.next_serial(),
            tiempo,
            |_, _, _| smithay::input::keyboard::FilterResult::Forward,
        );
    }

    /// Who the keys go to: the window on show.
    pub fn da_el_foco(&mut self) {
        let Some(k) = self.teclado.clone() else {
            return;
        };
        let sup = self.arriba().map(|t| t.wl_surface().clone());
        k.set_focus(self, sup, SERIAL_COUNTER.next_serial());
    }

    /// The pointer at a point of Helios' window.
    pub fn raton_en(&mut self, w: u32, h: u32, x: f64, y: f64, tiempo: u32) {
        let Some(p) = self.raton.clone() else { return };
        let bajo = self.bajo(w, h, x, y);
        self.donde = bajo.as_ref().map(|(_, (sx, sy))| (x - sx, y - sy));
        let foco = bajo.map(|(s, o)| (s, o.into()));
        p.motion(
            self,
            foco,
            &MotionEvent {
                location: (x, y).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: tiempo,
            },
        );
        p.frame(self);
    }

    /// A pointer button, with the position the pointer was last at.
    pub fn raton_boton(&mut self, boton: u32, pulsado: bool, tiempo: u32) {
        let Some(p) = self.raton.clone() else { return };
        if self.donde.is_none() {
            return;
        }
        p.button(
            self,
            &ButtonEvent {
                button: boton,
                state: if pulsado {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                serial: SERIAL_COUNTER.next_serial(),
                time: tiempo,
            },
        );
        p.frame(self);
    }

    /// A scroll, forwarded as it came.
    pub fn rueda(&mut self, cuadro: AxisFrame) {
        let Some(p) = self.raton.clone() else { return };
        if self.donde.is_none() {
            return;
        }
        p.axis(self, cuadro);
        p.frame(self);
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
    pub fn configura(&mut self, ancho: u32, alto: u32) {
        self.mide_la_pantalla(ancho, alto);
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
        let suyas: Vec<WlSurface> = self
            .ventanas
            .iter()
            .map(|t| t.wl_surface().clone())
            .chain(self.popups.iter().map(|p| p.surface.wl_surface().clone()))
            .collect();
        for s in suyas {
            with_states(&s, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                for cb in attrs.current().frame_callbacks.drain(..) {
                    cb.done(tiempo);
                }
            });
        }
    }

    /// Draw everything Helios has into a window `w` x `h`: the client's own
    /// frame, and then each popup over it, in the order they were opened.
    pub fn compon(&self, destino: &mut [u8], w: u32, h: u32) {
        let Some(c) = self.cuadro.as_ref() else {
            return;
        };
        c.vuelca(destino, w, h);
        let Some((ox, oy)) = c.origen(w, h) else {
            return;
        };
        for p in &self.popups {
            if let Some(pc) = p.cuadro.as_ref() {
                pc.vuelca_en(
                    destino,
                    w,
                    h,
                    ox as i64 + p.x as i64,
                    oy as i64 + p.y as i64,
                );
            }
        }
    }

    /// What is under a point of Helios' window: the topmost popup that covers
    /// it, else the client's own frame. The surface and the point in ITS
    /// coordinates, and the surface's own corner for the pointer.
    fn bajo(&self, w: u32, h: u32, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
        let c = self.cuadro.as_ref()?;
        let (ox, oy) = c.origen(w, h)?;
        // Newest first: a menu opened over another is the one being used.
        for p in self.popups.iter().rev() {
            let Some(pc) = p.cuadro.as_ref() else {
                continue;
            };
            let (px, py) = (ox + p.x as f64, oy + p.y as f64);
            if x >= px && y >= py && x < px + pc.ancho as f64 && y < py + pc.alto as f64 {
                return Some((p.surface.wl_surface().clone(), (px, py)));
            }
        }
        c.donde(w, h, x, y)?;
        Some((self.arriba()?.wl_surface().clone(), (ox, oy)))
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
        let cual = if self.es_la_de_arriba(surface) {
            Cual::Ventana
        } else if let Some(i) = self
            .popups
            .iter()
            .position(|p| p.surface.wl_surface() == surface)
        {
            Cual::Popup(i)
        } else {
            return;
        };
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
                match cual {
                    Cual::Ventana => self.cuadro = Some(c),
                    Cual::Popup(i) => self.popups[i].cuadro = Some(c),
                }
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

    fn focus_changed(&mut self, _: &Seat<Anidado>, _: Option<&WlSurface>) {}

    /// The cursor the client asks for is ignored: Helios is a client of labwc
    /// too, and labwc draws the pointer over this window. Setting one here
    /// would be a second cursor that nobody sees.
    fn cursor_image(&mut self, _: &Seat<Anidado>, _: CursorImageStatus) {}
}

impl smithay::wayland::output::OutputHandler for Anidado {}

impl SelectionHandler for Anidado {
    type SelectionUserData = ();

    /// Helios is a client of labwc as well as a server, so a selection could
    /// be carried between the two. It is not yet: a copy inside the nested
    /// client reaches its own windows and no further.
    fn new_selection(
        &mut self,
        _: SelectionTarget,
        _: Option<smithay::wayland::selection::SelectionSource>,
        _: Seat<Anidado>,
    ) {
    }
}

impl DataDeviceHandler for Anidado {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.datos
    }
}

impl PrimarySelectionHandler for Anidado {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primaria
    }
}

/// **Helios draws no decorations, and says so.**
///
/// Without this a client falls back to drawing its own, and foot's title bar
/// is a SUBSURFACE -- so its window would arrive in two pieces, of which
/// Helios composes one, and the frame would come up short by the height of a
/// title bar. Saying «server side» is also the truth of the situation: this
/// window already has labwc's decorations around it, and a second title bar
/// inside the first is one too many.
impl XdgDecorationHandler for Anidado {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        usa_las_nuestras(&toplevel);
    }

    fn request_mode(
        &mut self,
        toplevel: ToplevelSurface,
        _: smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
    ) {
        usa_las_nuestras(&toplevel);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        usa_las_nuestras(&toplevel);
    }
}

/// Tell a window that its decorations are not its to draw.
fn usa_las_nuestras(t: &ToplevelSurface) {
    use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
    t.with_pending_state(|st| st.decoration_mode = Some(Mode::ServerSide));
    t.send_configure();
}

impl ClientDndGrabHandler for Anidado {}
impl ServerDndGrabHandler for Anidado {}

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
        self.mete_en_la_pantalla(surface.wl_surface());
        self.ventanas.push(surface);
        self.cambio = true;
        self.da_el_foco();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.ventanas.retain(|t| t != &surface);
        self.cuadro = None;
        self.cambio = true;
        self.donde = None;
        self.da_el_foco();
    }

    /// A menu, a tooltip: it is drawn where its own positioner asks, beside
    /// its parent. Helios does not move it to fit the window -- there is no
    /// screen edge here to keep it away from, and a popup moved out from
    /// under the pointer is worse than one clipped by the window.
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let caja = positioner.get_geometry();
        surface.with_pending_state(|st| {
            st.geometry = caja;
        });
        if surface.send_configure().is_err() {
            return;
        }
        self.mete_en_la_pantalla(surface.wl_surface());
        self.popups.push(Ventanuca {
            surface,
            x: caja.loc.x,
            y: caja.loc.y,
            cuadro: None,
        });
        self.cambio = true;
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        self.popups.retain(|p| p.surface != surface);
        self.cambio = true;
    }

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

/// Which of Helios' surfaces a commit is about.
enum Cual {
    Ventana,
    Popup(usize),
}

/// The keyboard layout of the session: what labwc was started with, then
/// what `eclipse-kbd` persisted, and failing both whatever xkb defaults to.
fn distribucion() -> String {
    distribucion_de(
        std::env::var("XKB_DEFAULT_LAYOUT").ok().as_deref(),
        std::fs::read_to_string("/etc/eclipse/keyboard")
            .ok()
            .as_deref(),
    )
}

/// The choice itself, apart from where the two answers come from, so that it
/// can be checked without touching the environment of the whole test run.
fn distribucion_de(env: Option<&str>, fichero: Option<&str>) -> String {
    if let Some(l) = env.map(str::trim).filter(|l| !l.is_empty()) {
        return l.to_string();
    }
    // `/etc/eclipse/keyboard` is written by `eclipse-kbd` and can hold other
    // preferences besides the layout, so only a bare word on the first line
    // is believed.
    if let Some(l) = fichero
        .and_then(|c| c.lines().next())
        .map(str::trim)
        .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return l.to_string();
    }
    XkbConfig::default().layout.to_string()
}

smithay::delegate_compositor!(Anidado);
smithay::delegate_seat!(Anidado);
smithay::delegate_data_device!(Anidado);
smithay::delegate_output!(Anidado);
smithay::delegate_primary_selection!(Anidado);
smithay::delegate_xdg_decoration!(Anidado);
smithay::delegate_shm!(Anidado);
smithay::delegate_xdg_shell!(Anidado);

#[cfg(test)]
#[path = "anidado_tests.rs"]
mod tests;
