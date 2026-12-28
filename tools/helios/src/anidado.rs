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
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::{Client, DisplayHandle};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_states, with_surface_tree_downward, BufferAssignment, CompositorClientState,
    CompositorHandler, CompositorState, SurfaceAttributes, TraversalAction,
};
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};
use smithay::wayland::shell::wlr_layer::{
    Anchor, ExclusiveZone, KeyboardInteractivity, Layer, LayerSurface, LayerSurfaceCachedState,
    WlrLayerShellHandler, WlrLayerShellState,
};
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{with_buffer_contents, ShmHandler, ShmState};
use wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1;
use wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1;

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
        self.vuelca_a(destino, w, h, ox, oy, false)
    }

    /// Lo mismo, pero dejando ver lo que hay debajo por donde este cuadro es
    /// transparente. Es como se pinta un cursor.
    pub fn vuelca_mezclando(&self, destino: &mut [u8], w: u32, h: u32, ox: i64, oy: i64) {
        self.vuelca_a(destino, w, h, ox, oy, true)
    }

    fn vuelca_a(&self, destino: &mut [u8], w: u32, h: u32, ox: i64, oy: i64, mezclando: bool) {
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
                    if mezclando {
                        // **ARGB de Wayland viene PREMULTIPLICADO**: el color
                        // ya lleva su alfa dentro, asi que lo de debajo entra
                        // con lo que queda. Sin esto un cursor, que es casi
                        // todo transparente, se pinta como un CUADRADO NEGRO
                        // con la flecha dentro.
                        let a = self.pixeles[o + 3] as u32;
                        if a == 0 {
                            continue;
                        }
                        for c in 0..4 {
                            let s = self.pixeles[o + c] as u32;
                            let t = destino[d + c] as u32;
                            destino[d + c] = (s + t * (255 - a) / 255).min(255) as u8;
                        }
                    } else {
                        destino[d..d + 4].copy_from_slice(&self.pixeles[o..o + 4]);
                    }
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

/// Que se esta haciendo con una ventana mientras se arrastra el raton.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Que {
    Mueve,
    /// Estirar por los bordes que diga: `(izquierda, arriba, derecha, abajo)`.
    Estira(Bordes),
}

/// Por que lados se estira una ventana.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bordes {
    pub izq: bool,
    pub arriba: bool,
    pub der: bool,
    pub abajo: bool,
}

impl Bordes {
    /// Los que trae el protocolo, que los numera en vez de nombrarlos.
    pub fn de_xdg(e: xdg_toplevel::ResizeEdge) -> Bordes {
        use xdg_toplevel::ResizeEdge as E;
        match e {
            E::Top => Bordes {
                arriba: true,
                ..Bordes::default()
            },
            E::Bottom => Bordes {
                abajo: true,
                ..Bordes::default()
            },
            E::Left => Bordes {
                izq: true,
                ..Bordes::default()
            },
            E::Right => Bordes {
                der: true,
                ..Bordes::default()
            },
            E::TopLeft => Bordes {
                arriba: true,
                izq: true,
                ..Bordes::default()
            },
            E::BottomLeft => Bordes {
                abajo: true,
                izq: true,
                ..Bordes::default()
            },
            E::TopRight => Bordes {
                arriba: true,
                der: true,
                ..Bordes::default()
            },
            E::BottomRight => Bordes {
                abajo: true,
                der: true,
                ..Bordes::default()
            },
            // `None` y lo que venga de un cliente al dia que Helios no
            // conozca: estirar por abajo y la derecha, que es lo que hace
            // cualquiera arrastrando una esquina.
            _ => Bordes {
                abajo: true,
                der: true,
                ..Bordes::default()
            },
        }
    }
}

/// Un arrastre en marcha.
///
/// Se guarda **desde donde** empezo, no cuanto se ha movido: sumar
/// incrementos acumula el error de cada paso y la ventana se despega del
/// puntero segun se arrastra.
#[derive(Debug)]
pub struct Arrastre {
    pub surface: WlSurface,
    pub que: Que,
    /// El raton al empezar, en la pantalla.
    pub raton0: (f64, f64),
    /// La esquina de la ventana al empezar.
    pub sitio0: (i32, i32),
    /// Y su tamaño.
    pub tam0: (i32, i32),
}

/// El boton derecho, que es con el que se estira.
pub const BOTON_DERECHO: u32 = 0x111;

/// Lo menos que puede medir una ventana estirada.
///
/// Una ventana de dos pixeles es una ventana perdida: no se puede volver a
/// coger por ningun borde.
pub const MINIMO: i32 = 80;

/// Una ventana: su toplevel, su ultimo cuadro y donde esta puesta.
///
/// **Cada ventana lleva SU cuadro.** Mientras Helios solo enseñaba la de
/// arriba bastaba uno suelto, y el commit de cualquier otra se tiraba: al
/// volver a ella salia en negro hasta que volviera a dibujar.
#[derive(Debug)]
pub struct Marco {
    pub surface: ToplevelSurface,
    pub cuadro: Option<Cuadro>,
    /// Lo que de esta ventana se le ha contado a quien las lista (la barra),
    /// un asa por cada uno que se haya apuntado.
    pub asas: Vec<ZwlrForeignToplevelHandleV1>,
    /// Lo ultimo que se conto, para no repetirlo en cada commit: un `done`
    /// por cuadro es una barra redibujandose sesenta veces por segundo.
    pub dicho: (String, String, crate::exteriores::Estados),
    /// Su esquina de arriba a la izquierda, cuando Helios coloca (la sesion).
    /// Anidado dentro de labwc no se usa: ahi la ventana va centrada.
    pub x: i32,
    pub y: i32,
    /// Donde estaba y cuanto media antes de maximizarla, para poder
    /// devolverla ahi. Sin esto, restaurar deja la ventana a pantalla
    /// completa en otro sitio, que no es restaurar.
    pub antes: Option<(i32, i32, i32, i32)>,
    /// Minimizada: no se pinta ni recibe el raton, pero sigue viva y en la
    /// barra, que es de donde vuelve.
    pub escondida: bool,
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

/// A layer-shell surface: a panel, a bar, Helios' own box.
///
/// It is the protocol the desktop's furniture uses, and the one Helios' box
/// (`Super+H`) opens with -- so without it, Helios inside Helios dies with
/// «the compositor has no wlr-layer-shell» before it draws anything.
pub struct Capa {
    pub surface: LayerSurface,
    /// Where it was put and how big it was told to be, in window coordinates.
    pub x: i32,
    pub y: i32,
    pub ancho: u32,
    pub alto: u32,
    pub cuadro: Option<Cuadro>,
}

/// Lo que queda de pantalla despues de las barras.
///
/// **Una ventana maximizada no puede taparlas**: `lunarbar` pone una arriba y
/// otra abajo y pide ZONA EXCLUSIVA, que es justamente decir «esto es mio, no
/// pongas nada debajo». Con la pantalla entera, el terminal queda con sus dos
/// primeras lineas y su barra de estado debajo de la barra de Eclipse.
///
/// Solo cuentan las ancladas a un lado y con zona exclusiva pedida; una capa
/// que no la pide (un fondo, un aviso flotante) no quita sitio a nadie.
pub fn hueco(capas: &[(Anchor, i32, u32, u32)], w: u32, h: u32) -> (i32, i32, i32, i32) {
    let (mut x, mut y) = (0i32, 0i32);
    let (mut ancho, mut alto) = (w as i32, h as i32);
    for (anchor, zona, cw, ch) in capas.iter() {
        if *zona <= 0 {
            continue;
        }
        let arriba = anchor.contains(Anchor::TOP);
        let abajo = anchor.contains(Anchor::BOTTOM);
        let izq = anchor.contains(Anchor::LEFT);
        let der = anchor.contains(Anchor::RIGHT);
        // Una barra anclada ARRIBA Y ABAJO a la vez no deja hueco por ningun
        // lado: es una columna, y entonces manda su lado horizontal.
        if arriba && !abajo {
            y += *ch as i32;
            alto -= *ch as i32;
        } else if abajo && !arriba {
            alto -= *ch as i32;
        } else if izq && !der {
            x += *cw as i32;
            ancho -= *cw as i32;
        } else if der && !izq {
            ancho -= *cw as i32;
        }
    }
    // Y si las barras se comieran la pantalla, mejor una ventana pequeña que
    // una de tamaño negativo.
    (x, y, ancho.max(MINIMO), alto.max(MINIMO))
}

/// Where a layer surface goes and how big it is, from what it asked for.
///
/// The rules are the protocol's: a side it is anchored to is a side it is
/// stuck to by its margin; anchored to both sides of an axis with a size of
/// zero on that axis, it is stretched to the whole width (or height) minus
/// the margins; anchored to neither, it is centred.
pub fn coloca(st: &LayerSurfaceCachedState, w: u32, h: u32) -> (i32, i32, u32, u32) {
    let (iz, de) = (
        st.anchor.contains(Anchor::LEFT),
        st.anchor.contains(Anchor::RIGHT),
    );
    let (ar, ab) = (
        st.anchor.contains(Anchor::TOP),
        st.anchor.contains(Anchor::BOTTOM),
    );
    let m = st.margin;
    let ancho = if st.size.w > 0 {
        st.size.w as u32
    } else if iz && de {
        (w as i32 - m.left - m.right).max(1) as u32
    } else {
        w.max(1)
    };
    let alto = if st.size.h > 0 {
        st.size.h as u32
    } else if ar && ab {
        (h as i32 - m.top - m.bottom).max(1) as u32
    } else {
        h.max(1)
    };
    // Nothing bigger than the window: a client that asks for more gets what
    // there is, and a layer wider than the window would be drawn from a
    // negative corner, which is a box half off the screen.
    let ancho = ancho.min(w.max(1));
    let alto = alto.min(h.max(1));
    let x = match (iz, de) {
        (true, false) => m.left,
        (false, true) => w as i32 - ancho as i32 - m.right,
        // Centred, and the margins still pull it: that is what a bar with a
        // left margin and no anchor means.
        _ => (w as i32 - ancho as i32) / 2 + (m.left - m.right) / 2,
    };
    let y = match (ar, ab) {
        (true, false) => m.top,
        (false, true) => h as i32 - alto as i32 - m.bottom,
        _ => (h as i32 - alto as i32) / 2 + (m.top - m.bottom) / 2,
    };
    (
        x.clamp(0, (w as i32 - ancho as i32).max(0)),
        y.clamp(0, (h as i32 - alto as i32).max(0)),
        ancho,
        alto,
    )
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
    capa: WlrLayerShellState,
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
    /// The windows that have asked to be on screen, bottom first: the LAST
    /// one is the one on top, and the one that gets the keyboard.
    pub ventanas: Vec<Marco>,
    /// Whether Helios places the windows itself, which it does as Eclipse'
    /// session and does not do nested.
    ///
    /// **Nested the right answer is one window filling Helios' own window**:
    /// labwc already frames and places it, and a second placement inside
    /// would be a window in a corner of a window. **As a session there is no
    /// labwc**, so the windows come out at the size they ask for, stacked
    /// down and to the right, which is where every desktop has put them since
    /// there were two of them.
    pub escritorio: bool,
    /// The popups that window has open, oldest first.
    pub popups: Vec<Ventanuca>,
    /// The layer-shell surfaces, in the order they were created.
    pub capas: Vec<Capa>,
    /// The keys Helios kept while they are down, so their release is kept
    /// too. At most two at a time.
    nuestras: Vec<u32>,
    /// Los botones del raton que un cliente tiene pulsados ahora.
    botones: Vec<u32>,
    /// How big Helios' own window is, which is what a layer surface is
    /// placed against.
    pub vw: u32,
    pub vh: u32,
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
    /// La superficie que el puntero tiene debajo, para saber que ventana
    /// levanta un clic sin volver a buscarla.
    pub bajo_el_raton: Option<WlSurface>,
    /// Quien ha pedido que le cuenten las ventanas (la barra).
    pub gestores: Vec<ZwlrForeignToplevelManagerV1>,
    /// La ventana que se esta moviendo o estirando ahora mismo.
    pub arrastre: Option<Arrastre>,
    /// Si la tecla Super esta pulsada, que es con lo que se coge una ventana
    /// sin barra de titulo que arrastrar.
    pub logo: bool,
    /// Donde esta el raton en la PANTALLA (lo otro, `donde`, es dentro de la
    /// superficie).
    pub raton_pantalla: (f64, f64),
    /// The card's own frames: the renderer that reads a dmabuf, and the
    /// global that lets a client offer one.
    ///
    /// `None` when there is no render node, no EGL or no GLES. Then the
    /// global is NOT announced and every client paints on the CPU, which is
    /// what Helios did before any of this and still works.
    /// Si el cliente con el foco pidio que no se vea el puntero.
    pub cursor_oculto: bool,
    /// El cursor que el cliente dibuja el mismo: su superficie, su ultimo
    /// cuadro y su punto caliente.
    ///
    /// **La barra de un terminal es la I de texto, no una flecha**: dibujar
    /// siempre la flecha de Helios hace que seleccionar texto parezca que no
    /// se puede.
    pub cursor_sup: Option<WlSurface>,
    pub cursor_cuadro: Option<Cuadro>,
    /// El punto de ESE dibujo que esta donde esta el raton. En una I es el
    /// centro, no la esquina: con la esquina, el cursor sale desplazado media
    /// letra y el texto se selecciona donde no es.
    pub cursor_punto: (i32, i32),
    pub importador: Option<crate::importa::Importador>,
    dma: Option<smithay::wayland::dmabuf::DmabufState>,
    /// The global itself, kept so that it can be TAKEN AWAY: a renderer that
    /// turns out not to be able to read what it said it could must stop
    /// saying it, or every client after this one walks into the same wall.
    dma_global: Option<smithay::wayland::dmabuf::DmabufGlobal>,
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
            capa: WlrLayerShellState::new::<Anidado>(dh),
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
            escritorio: false,
            popups: Vec::new(),
            capas: Vec::new(),
            nuestras: Vec::new(),
            botones: Vec::new(),
            vw: ANCHO,
            vh: ALTO,
            cambio: false,
            queja: None,
            teclado: None,
            raton: None,
            donde: None,
            bajo_el_raton: None,
            gestores: Vec::new(),
            arrastre: None,
            logo: false,
            raton_pantalla: (0.0, 0.0),
            cursor_oculto: false,
            cursor_sup: None,
            cursor_cuadro: None,
            cursor_punto: (0, 0),
            importador: None,
            dma: None,
            dma_global: None,
        }
    }

    /// Offer `zwp_linux_dmabuf_v1`, so a client that paints with the card can
    /// hand its frame over as the card made it.
    ///
    /// Without this a client asks, is told no and falls back to its CPU
    /// painter -- which is what `helios` inside `heliosc` did, out loud, in
    /// Moebius' photo of 27-dic. The formats offered are the renderer's own:
    /// offering one it cannot import would be a client drawing into a buffer
    /// Helios then refuses, i.e. a black window and nothing said.
    ///
    /// Returns what went wrong, for the caller to say once. A Helios with no
    /// renderer is not a broken Helios: it is the one from before.
    pub fn abre_la_tarjeta(&mut self, dh: &DisplayHandle) -> Result<(), String> {
        let importador = crate::importa::Importador::abre()?;
        let formatos = importador.formatos();
        if formatos.is_empty() {
            return Err("the renderer imports no format at all".into());
        }
        let mut estado = smithay::wayland::dmabuf::DmabufState::new();
        let global = estado.create_global::<Anidado>(dh, formatos);
        self.importador = Some(importador);
        self.dma = Some(estado);
        self.dma_global = Some(global);
        Ok(())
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
        self.vw = ancho.max(1);
        self.vh = alto.max(1);
        self.recoloca_las_capas();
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

    /// Work out where every layer surface goes and tell each one how big it
    /// may be. Called when one appears and when the window changes size.
    pub fn recoloca_las_capas(&mut self) {
        let (w, h) = (self.vw, self.vh);
        for c in &mut self.capas {
            let estado = with_states(c.surface.wl_surface(), |states| {
                *states
                    .cached_state
                    .get::<LayerSurfaceCachedState>()
                    .current()
            });
            let (x, y, ancho, alto) = coloca(&estado, w, h);
            c.x = x;
            c.y = y;
            c.ancho = ancho;
            c.alto = alto;
            c.surface.with_pending_state(|st| {
                st.size = Some((ancho as i32, alto as i32).into());
            });
            // **Solo si ha cambiado.** Esto se llama en cada `commit` de una
            // capa, y un cliente contesta a cada `configure` con otro: los dos
            // se quedaban dandose la razon sin parar.
            c.surface.send_pending_configure();
        }
    }

    /// The layers in the order they are drawn: background first, overlay
    /// last, and the client's own window in between.
    fn orden(&self) -> Vec<usize> {
        let mut i: Vec<usize> = (0..self.capas.len()).collect();
        i.sort_by_key(|&n| rango(capa_de(&self.capas[n])));
        i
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
    pub fn tecla(&mut self, code: u32, pulsada: bool, tiempo: u32) -> Option<Orden> {
        let k = self.teclado.clone()?;
        let nuestra = self.nuestras.contains(&code);
        let estado = if pulsada {
            smithay::backend::input::KeyState::Pressed
        } else {
            smithay::backend::input::KeyState::Released
        };
        // The two keys Helios keeps for itself, and nothing else: whatever is
        // intercepted here NEVER reaches the client, so a terminal inside
        // would lose it. The modifiers come from smithay's own xkb state,
        // which is the one that has been counting the Supers.
        let orden = k.input(
            self,
            Keycode::new(code + 8),
            estado,
            SERIAL_COUNTER.next_serial(),
            tiempo,
            |st, mods, sim| {
                use smithay::input::keyboard::FilterResult;
                // Quien lleva la cuenta de los Supers es el estado xkb de
                // smithay; aqui solo se apunta, para que un arrastre sepa si
                // la tecla esta puesta.
                st.logo = mods.logo;
                if !pulsada {
                    // The release of a key Helios kept is Helios' too: a
                    // client that saw a release it never saw pressed would
                    // have a key stuck down for ever.
                    return if nuestra {
                        FilterResult::Intercept(Orden::Soltada)
                    } else {
                        FilterResult::Forward
                    };
                }
                // Alt+Tab cambia de ventana, que es lo que hace en todas
                // partes. Se la queda Helios: dentro, un programa que
                // quisiera el Tab lo tiene sin Alt.
                if mods.alt && matches!(sim.modified_sym().raw(), 0xff09 | 0xfe20) {
                    return FilterResult::Intercept(Orden::Siguiente);
                }
                // Ctrl+Alt+Retroceso, la salida de siempre de un servidor
                // grafico: sin ella, la unica forma de volver a labwc era
                // reiniciar. Dentro de una ventana de labwc no hay sesion de
                // la que salir, y la tecla es del programa.
                if st.escritorio
                    && mods.ctrl
                    && mods.alt
                    && matches!(sim.modified_sym().raw(), 0xff08 | 0xfed5)
                {
                    return FilterResult::Intercept(Orden::Salir);
                }
                if !mods.logo {
                    return FilterResult::Forward;
                }
                match sim.modified_sym().raw() {
                    // Return and the numeric pad's Enter: a person who pressed
                    // the one by the digits meant the same thing.
                    0xff0d | 0xff8d => FilterResult::Intercept(Orden::Terminal),
                    0x0020 => FilterResult::Intercept(Orden::Cajetin),
                    // Super+Q cierra la ventana de arriba; se le PIDE a ella,
                    // que es quien puede preguntar si se guarda algo.
                    0x0071 | 0x0051 => FilterResult::Intercept(Orden::Cierra),
                    // Super+arriba la maximiza, y otra vez la devuelve.
                    0xff52 | 0xff97 => FilterResult::Intercept(Orden::Maximiza),
                    _ => FilterResult::Forward,
                }
            },
        );
        match orden {
            Some(Orden::Soltada) => {
                self.nuestras.retain(|&c| c != code);
                None
            }
            // Lo que Helios hace el mismo: no hay nada que lanzar, asi que
            // el binario no se entera.
            Some(Orden::Siguiente) => {
                self.nuestras.push(code);
                self.rota();
                None
            }
            Some(Orden::Cierra) => {
                self.nuestras.push(code);
                if let Some(s) = self.arriba().map(|t| t.wl_surface().clone()) {
                    self.pide_que_cierre(&s);
                }
                None
            }
            Some(Orden::Maximiza) => {
                self.nuestras.push(code);
                if let Some(s) = self.arriba().map(|t| t.wl_surface().clone()) {
                    if self.esta_maximizada(&s) {
                        self.restaura(&s);
                    } else {
                        self.maximiza(&s);
                    }
                }
                None
            }
            Some(o) => {
                self.nuestras.push(code);
                Some(o)
            }
            None => None,
        }
    }

    /// Who the keys go to: the window on show.
    pub fn da_el_foco(&mut self) {
        let Some(k) = self.teclado.clone() else {
            return;
        };
        // A layer surface that asked for the keyboard gets it: that is what
        // Helios' own box is, and a box that cannot be typed into is not a
        // box. The topmost one wins.
        let capa = self
            .orden()
            .iter()
            .rev()
            .map(|n| &self.capas[*n])
            .find(|c| quiere_teclas(c))
            .map(|c| c.surface.wl_surface().clone());
        let sup = capa.or_else(|| self.arriba().map(|t| t.wl_surface().clone()));
        k.set_focus(self, sup, SERIAL_COUNTER.next_serial());
    }

    /// The pointer at a point of Helios' window.
    pub fn raton_en(&mut self, w: u32, h: u32, x: f64, y: f64, tiempo: u32) {
        self.raton_pantalla = (x, y);
        // Mientras se arrastra, el raton es de Helios.
        if self.arrastra(x, y) {
            return;
        }
        let Some(p) = self.raton.clone() else { return };
        let bajo = self.bajo(w, h, x, y);
        self.donde = bajo.as_ref().map(|(_, (sx, sy))| (x - sx, y - sy));
        self.bajo_el_raton = bajo.as_ref().map(|(s, _)| s.clone());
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
        // **El soltar es de quien recibio el pulsar**, este donde este el raton:
        // un cliente que no lo ve se queda con el boton apretado, y todo lo que
        // pase por encima lo selecciona o lo arrastra.
        let suyo = !pulsado && self.botones.contains(&boton);
        if self.donde.is_none() && !suyo {
            return;
        }
        // Super y arrastrar: con decoraciones del servidor la ventana no
        // trae barra de titulo que coger, asi que la tecla hace de barra.
        // Izquierdo mueve, derecho estira, como en cualquier escritorio que
        // lo ofrece.
        if pulsado && self.logo && self.escritorio {
            if let Some(s) = self.bajo_el_raton.clone() {
                let que = if boton == BOTON_DERECHO {
                    Que::Estira(Bordes {
                        der: true,
                        abajo: true,
                        ..Bordes::default()
                    })
                } else {
                    Que::Mueve
                };
                self.coge(&s, que);
                // Y no le llega al cliente: seria un clic suyo en medio de un
                // arrastre que no es suyo.
                return;
            }
        }
        if !pulsado && self.arrastre.is_some() {
            self.suelta();
            if !suyo {
                return;
            }
        }
        if pulsado {
            self.botones.push(boton);
        } else {
            self.botones.retain(|&b| b != boton);
        }
        // Pulsar en una ventana la levanta y le da el teclado, que es lo que
        // hace que se pueda escribir en la que se esta mirando. Al soltar no:
        // seria levantarla dos veces por clic.
        if pulsado {
            if let Some(s) = self.bajo_el_raton.clone() {
                self.levanta(&s);
            }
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

    /// The window on top: the most recent one, or the last one raised.
    pub fn arriba(&self) -> Option<&ToplevelSurface> {
        self.ventanas
            .iter()
            .rev()
            .find(|m| !m.escondida)
            .map(|m| &m.surface)
    }

    /// The frame of the window on top, which is the whole picture when there
    /// is only one of them.
    pub fn cuadro(&self) -> Option<&Cuadro> {
        self.ventanas
            .iter()
            .rev()
            .find(|m| !m.escondida)
            .and_then(|m| m.cuadro.as_ref())
    }

    /// Where a window's corner goes.
    ///
    /// Nested, centred in Helios' window, which is what it has always done.
    /// As a session, where Helios put it.
    fn sitio_de(&self, m: &Marco, w: u32, h: u32) -> Option<(f64, f64)> {
        if m.escondida {
            // Minimizada: no esta en ningun sitio, asi que ni se pinta ni se
            // pulsa. Un solo sitio que decida las dos cosas, o acabaria
            // habiendo una ventana invisible que se traga los clics.
            return None;
        }
        let c = m.cuadro.as_ref()?;
        if self.escritorio {
            Some((m.x as f64, m.y as f64))
        } else {
            c.origen(w, h)
        }
    }

    /// The corner for the NEXT window, stepped down and to the right.
    ///
    /// A new window exactly on top of the last one looks like no new window
    /// at all. It wraps round rather than walking off the screen.
    pub fn siguiente_sitio(&self) -> (i32, i32) {
        let n = (self.ventanas.len() % 8) as i32;
        // Desde el hueco, no desde la esquina: la primera ventana no tiene
        // por que nacer debajo de la barra de arriba.
        let (hx, hy, _, _) = self.hueco_de_la_pantalla();
        (hx + 20 + n * 40, hy + 20 + n * 40)
    }

    /// Empezar a mover o estirar una ventana.
    ///
    /// **Solo como sesion**: anidado la ventana va centrada y llena la de
    /// Helios, asi que moverla seria dejar un hueco dentro de un marco que
    /// labwc ya coloca.
    pub fn coge(&mut self, s: &WlSurface, que: Que) {
        if !self.escritorio {
            return;
        }
        let Some(m) = self.ventanas.iter().find(|m| m.surface.wl_surface() == s) else {
            return;
        };
        let tam = m
            .cuadro
            .as_ref()
            .map(|c| (c.ancho as i32, c.alto as i32))
            .unwrap_or((MINIMO, MINIMO));
        self.arrastre = Some(Arrastre {
            surface: s.clone(),
            que,
            raton0: self.raton_pantalla,
            sitio0: (m.x, m.y),
            tam0: tam,
        });
        self.levanta(s);
    }

    /// Soltar lo que se estuviera arrastrando.
    pub fn suelta(&mut self) {
        self.arrastre = None;
    }

    /// Llevar el arrastre a donde esta ahora el raton.
    ///
    /// Devuelve si habia algo que arrastrar, porque entonces el movimiento es
    /// de Helios y **no se le manda al cliente**: un terminal al que le
    /// llegan los movimientos mientras se mueve su ventana se pone a
    /// seleccionar texto.
    pub fn arrastra(&mut self, x: f64, y: f64) -> bool {
        let Some(a) = self.arrastre.as_ref() else {
            return false;
        };
        let (dx, dy) = ((x - a.raton0.0) as i32, (y - a.raton0.1) as i32);
        let (que, sitio0, tam0) = (a.que, a.sitio0, a.tam0);
        let sup = a.surface.clone();
        let Some(i) = self
            .ventanas
            .iter()
            .position(|m| m.surface.wl_surface() == &sup)
        else {
            // La ventana se cerro mientras se arrastraba.
            self.arrastre = None;
            return false;
        };
        match que {
            Que::Mueve => {
                self.ventanas[i].x = sitio0.0 + dx;
                self.ventanas[i].y = sitio0.1 + dy;
            }
            Que::Estira(b) => {
                let (mut x0, mut y0) = (sitio0.0, sitio0.1);
                let (mut w, mut h) = (tam0.0, tam0.1);
                if b.der {
                    w = (tam0.0 + dx).max(MINIMO);
                }
                if b.izq {
                    w = (tam0.0 - dx).max(MINIMO);
                    // Al estirar por la izquierda la esquina se mueve, pero
                    // solo lo que el tamaño ha cambiado de verdad: pasado el
                    // minimo, el borde se queda donde esta.
                    x0 = sitio0.0 + (tam0.0 - w);
                }
                if b.abajo {
                    h = (tam0.1 + dy).max(MINIMO);
                }
                if b.arriba {
                    h = (tam0.1 - dy).max(MINIMO);
                    y0 = sitio0.1 + (tam0.1 - h);
                }
                self.ventanas[i].x = x0;
                self.ventanas[i].y = y0;
                // El tamaño lo pone el CLIENTE: Helios solo dice cuanto cabe,
                // y la ventana cambia cuando el conteste con su cuadro.
                self.ventanas[i].surface.with_pending_state(|st| {
                    st.size = Some((w, h).into());
                });
                self.ventanas[i].surface.send_configure();
            }
        }
        self.cambio = true;
        true
    }

    /// Maximizar: la ventana ocupa la pantalla y se apunta lo que ocupaba.
    ///
    /// Lo pide el cliente (su boton) o `Super+arriba`. El tamaño lo pone
    /// EL, como siempre: Helios dice cuanto cabe y manda el estado, y la
    /// ventana cambia cuando conteste con su cuadro.
    pub fn maximiza(&mut self, s: &WlSurface) {
        if !self.escritorio {
            return;
        }
        let (hx, hy, w, h) = self.hueco_de_la_pantalla();
        let Some(m) = self
            .ventanas
            .iter_mut()
            .find(|m| m.surface.wl_surface() == s)
        else {
            return;
        };
        if m.antes.is_none() {
            let tam = m
                .cuadro
                .as_ref()
                .map(|c| (c.ancho as i32, c.alto as i32))
                .unwrap_or((MINIMO, MINIMO));
            m.antes = Some((m.x, m.y, tam.0, tam.1));
        }
        m.x = hx;
        m.y = hy;
        m.surface.with_pending_state(|st| {
            st.size = Some((w, h).into());
            st.states.set(xdg_toplevel::State::Maximized);
        });
        m.surface.send_configure();
        self.cambio = true;
        self.repasa_las_ventanas();
    }

    /// Lo que queda de pantalla descontando las barras.
    pub fn hueco_de_la_pantalla(&self) -> (i32, i32, i32, i32) {
        let capas: Vec<(Anchor, i32, u32, u32)> = self
            .capas
            .iter()
            .map(|c| {
                let st = with_states(c.surface.wl_surface(), |states| {
                    *states
                        .cached_state
                        .get::<LayerSurfaceCachedState>()
                        .current()
                });
                // Solo `Exclusive(n)` reserva sitio: `Neutral` dice que no
                // le importa que la tapen, y `Ignore` que se pone encima.
                let zona = match st.exclusive_zone {
                    ExclusiveZone::Exclusive(n) => n as i32,
                    _ => 0,
                };
                (st.anchor, zona, c.ancho, c.alto)
            })
            .collect();
        hueco(&capas, self.vw, self.vh)
    }

    /// Y devolverla a donde estaba.
    pub fn restaura(&mut self, s: &WlSurface) {
        let Some(m) = self
            .ventanas
            .iter_mut()
            .find(|m| m.surface.wl_surface() == s)
        else {
            return;
        };
        let Some((x, y, w, h)) = m.antes.take() else {
            return;
        };
        m.x = x;
        m.y = y;
        m.surface.with_pending_state(|st| {
            st.size = Some((w, h).into());
            st.states.unset(xdg_toplevel::State::Maximized);
        });
        m.surface.send_configure();
        self.cambio = true;
        self.repasa_las_ventanas();
    }

    /// Si esa ventana esta maximizada ahora mismo.
    pub fn esta_maximizada(&self, s: &WlSurface) -> bool {
        self.ventanas
            .iter()
            .any(|m| m.surface.wl_surface() == s && m.antes.is_some())
    }

    /// Minimizar: se quita de la pantalla y se queda en la barra.
    ///
    /// **No se cierra ni se le quita el cuadro**: vuelve exactamente como
    /// estaba, y mientras tanto sigue dibujando si quiere.
    pub fn esconde(&mut self, s: &WlSurface) {
        if let Some(m) = self
            .ventanas
            .iter_mut()
            .find(|m| m.surface.wl_surface() == s)
        {
            m.escondida = true;
        }
        self.cambio = true;
        // El teclado se va con ella: escribir en una ventana que no se ve es
        // perder lo que se escribe.
        self.da_el_foco();
        self.repasa_las_ventanas();
    }

    /// Y traerla de vuelta, que es lo que hace su boton en la barra.
    pub fn saca(&mut self, s: &WlSurface) {
        if let Some(m) = self
            .ventanas
            .iter_mut()
            .find(|m| m.surface.wl_surface() == s)
        {
            m.escondida = false;
        }
        self.levanta(s);
        self.repasa_las_ventanas();
    }

    /// Pedirle a una ventana que se cierre.
    ///
    /// Se le pide A ELLA: es la unica que puede preguntar si se guarda lo que
    /// haya sin guardar. Un compositor que la mata se lleva por delante lo
    /// que estuviera escrito.
    pub fn pide_que_cierre(&mut self, s: &WlSurface) {
        if let Some(m) = self.ventanas.iter().find(|m| m.surface.wl_surface() == s) {
            m.surface.send_close();
        }
    }

    /// Pintar el puntero donde esta, sea el del cliente o el de Helios.
    ///
    /// **Lo ultimo de todo y por encima de todo**: en la sesion no hay un
    /// labwc detras que lo dibuje, y un raton invisible mueve el foco y pulsa
    /// botones sin que se vea donde.
    pub fn pinta_el_cursor(&self, destino: &mut [u8], w: u32, h: u32, x: f64, y: f64) {
        if self.cursor_oculto {
            return;
        }
        if let Some(c) = self.cursor_cuadro.as_ref() {
            c.vuelca_mezclando(
                destino,
                w,
                h,
                x.round() as i64 - self.cursor_punto.0 as i64,
                y.round() as i64 - self.cursor_punto.1 as i64,
            );
            return;
        }
        crate::cursor::pinta(destino, w, h, x, y);
    }

    /// Pasar a la siguiente ventana (Alt+Tab): la de mas abajo sube.
    ///
    /// Con dos ventanas es ir y volver, que es lo que hace todo el mundo con
    /// Alt+Tab; con mas, un ciclo.
    pub fn rota(&mut self) {
        if self.ventanas.len() < 2 {
            return;
        }
        let m = self.ventanas.remove(0);
        self.ventanas.push(m);
        self.cambio = true;
        self.activa_solo_la_de_arriba();
        self.da_el_foco();
    }

    /// Raise a window to the top and give it the keyboard.
    pub fn levanta(&mut self, s: &WlSurface) {
        let Some(i) = self
            .ventanas
            .iter()
            .position(|m| m.surface.wl_surface() == s)
        else {
            return;
        };
        if i + 1 != self.ventanas.len() {
            let m = self.ventanas.remove(i);
            self.ventanas.push(m);
            self.cambio = true;
        }
        self.activa_solo_la_de_arriba();
        self.da_el_foco();
    }

    /// Como se llama una ventana, segun ella misma.
    fn nombre_de(s: &WlSurface) -> (String, String) {
        with_states(s, |states| {
            let Some(d) = states.data_map.get::<XdgToplevelSurfaceData>() else {
                return (String::new(), String::new());
            };
            let d = d.lock().unwrap();
            (
                d.title.clone().unwrap_or_default(),
                d.app_id.clone().unwrap_or_default(),
            )
        })
    }

    /// Abrir el global de wlr-foreign-toplevel, que es de donde la barra saca
    /// sus botones.
    pub fn abre_la_lista_de_ventanas(&mut self, dh: &DisplayHandle) {
        dh.create_global::<Anidado, ZwlrForeignToplevelManagerV1, _>(
            crate::exteriores::VERSION,
            (),
        );
    }

    /// Contarle a uno que acaba de apuntarse todas las ventanas que ya hay.
    pub fn cuenta_las_ventanas_a(&mut self, dh: &DisplayHandle, g: &ZwlrForeignToplevelManagerV1) {
        for n in 0..self.ventanas.len() {
            let Some(asa) = self.nueva_asa(dh, g, n) else {
                continue;
            };
            let (t, a) = Self::nombre_de(self.ventanas[n].surface.wl_surface());
            let e = self.como_esta(n);
            crate::exteriores::cuenta(&asa, &t, &a, e);
            self.ventanas[n].dicho = (t, a, e);
            self.ventanas[n].asas.push(asa);
        }
    }

    /// Como esta la ventana `n`, en lo que la barra entiende.
    fn como_esta(&self, n: usize) -> crate::exteriores::Estados {
        let m = &self.ventanas[n];
        crate::exteriores::Estados {
            // La activa es la de mas arriba QUE SE VEA: minimizar la de
            // arriba no deja el escritorio sin ventana activa.
            activa: !m.escondida
                && self
                    .ventanas
                    .iter()
                    .rev()
                    .find(|v| !v.escondida)
                    .is_some_and(|v| v.surface == m.surface),
            maximizada: m.antes.is_some(),
            minimizada: m.escondida,
        }
    }

    /// Un asa nueva de la ventana `n` para quien la pide.
    fn nueva_asa(
        &self,
        dh: &DisplayHandle,
        g: &ZwlrForeignToplevelManagerV1,
        _n: usize,
    ) -> Option<ZwlrForeignToplevelHandleV1> {
        let cliente = g.client()?;
        let asa = cliente
            .create_resource::<ZwlrForeignToplevelHandleV1, (), Anidado>(dh, g.version(), ())
            .ok()?;
        g.toplevel(&asa);
        Some(asa)
    }

    /// Contar la ventana recien abierta a todos los que escuchan.
    pub fn cuenta_la_ultima_ventana(&mut self) {
        let n = self.ventanas.len().saturating_sub(1);
        let dh = self.dh.clone();
        let gestores = self.gestores.clone();
        let (t, a) = Self::nombre_de(self.ventanas[n].surface.wl_surface());
        let e = self.como_esta(n);
        for g in gestores.iter() {
            let Some(asa) = self.nueva_asa(&dh, g, n) else {
                continue;
            };
            crate::exteriores::cuenta(&asa, &t, &a, e);
            self.ventanas[n].asas.push(asa);
        }
        self.ventanas[n].dicho = (t, a, e);
    }

    /// Volver a contar lo que haya cambiado: el titulo, o cual esta activa.
    ///
    /// **Solo cuando cambia de verdad**: un `done` por cuadro es una barra
    /// redibujandose con cada parpadeo del cursor del terminal.
    pub fn repasa_las_ventanas(&mut self) {
        for n in 0..self.ventanas.len() {
            let (t, a) = Self::nombre_de(self.ventanas[n].surface.wl_surface());
            let e = self.como_esta(n);
            let d = &self.ventanas[n].dicho;
            if d.0 == t && d.1 == a && d.2 == e {
                continue;
            }
            for asa in self.ventanas[n].asas.iter() {
                crate::exteriores::cuenta(asa, &t, &a, e);
            }
            self.ventanas[n].dicho = (t, a, e);
        }
    }

    /// La ventana de la que es esta asa.
    pub fn ventana_del_asa(&self, asa: &ZwlrForeignToplevelHandleV1) -> Option<WlSurface> {
        self.ventanas
            .iter()
            .find(|m| m.asas.contains(asa))
            .map(|m| m.surface.wl_surface().clone())
    }

    /// Quitar un asa que el cliente ha soltado.
    pub fn quita_el_asa(&mut self, asa: &ZwlrForeignToplevelHandleV1) {
        for m in self.ventanas.iter_mut() {
            m.asas.retain(|a| a != asa);
        }
    }

    /// Tell each window whether it is the active one.
    ///
    /// A client that is not told draws itself greyed out, and TWO clients
    /// both told they are active both draw a live cursor: with one window it
    /// never came up.
    fn activa_solo_la_de_arriba(&mut self) {
        // La de arriba QUE SE VEA: minimizar la primera no puede dejar el
        // escritorio sin ninguna ventana activa.
        let ultima = self
            .ventanas
            .iter()
            .rposition(|m| !m.escondida)
            .unwrap_or(usize::MAX);
        for (n, m) in self.ventanas.iter().enumerate() {
            m.surface.with_pending_state(|st| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
                if n == ultima {
                    st.states.set(State::Activated);
                } else {
                    st.states.unset(State::Activated);
                }
            });
            m.surface.send_configure();
        }
        // Quien lista las ventanas tiene que enterarse de cual esta activa:
        // una barra con dos botones hundidos, o con ninguno, miente sobre
        // donde va lo que se escribe.
        self.repasa_las_ventanas();
    }

    /// Tell every window how big it may be, and that it is active.
    ///
    /// **As a session no size is imposed**: a window told it is as big as the
    /// screen fills the screen, and then there is no point in having two.
    /// Nested it still is, because there the window IS Helios' window.
    pub fn configura(&mut self, ancho: u32, alto: u32) {
        self.mide_la_pantalla(ancho, alto);
        for m in &self.ventanas {
            if !self.escritorio {
                m.surface.with_pending_state(|st| {
                    st.size = Some((ancho as i32, alto as i32).into());
                });
            }
            m.surface.send_configure();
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
            .map(|m| m.surface.wl_surface().clone())
            .chain(self.popups.iter().map(|p| p.surface.wl_surface().clone()))
            .chain(self.capas.iter().map(|c| c.surface.wl_surface().clone()))
            .collect();
        for s in suyas {
            // Y las superficies que cuelgan de cada una: un navegador o un
            // reproductor pintan el video en una hija y esperan SU aviso.
            with_surface_tree_downward(
                &s,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |_, states, _| {
                    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                    for cb in attrs.current().frame_callbacks.drain(..) {
                        cb.done(tiempo);
                    }
                },
                |_, _, _| true,
            );
        }
    }

    /// The frame a client just committed, whichever way it painted it.
    ///
    /// Apart from [`copia`] because it needs the renderer, which belongs to
    /// the server and not to a free function; and the dmabuf branch is tried
    /// FIRST because a dmabuf buffer has no shm pool to read and `copia`
    /// would only be able to say so.
    fn toma(&mut self, buffer: &WlBuffer) -> Result<Cuadro, Option<String>> {
        if let Ok(dma) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
            let dma = dma.clone();
            let Some(i) = self.importador.as_mut() else {
                // The dmabuf was already withdrawn and this is a frame the
                // client had in flight. It was said once; saying it again is
                // the line-per-frame flood Moebius photographed.
                return Err(None);
            };
            return match i.lee(&dma) {
                Ok(c) => Ok(c),
                Err(e) => Err(Some(self.retira_el_dmabuf(&e))),
            };
        }
        copia(buffer).map_err(Some)
    }

    /// Stop offering the card's frames, once, out loud.
    ///
    /// A renderer that cannot read what it said it could is worse than no
    /// renderer: the client draws on the card, hands the frame over and
    /// Helios drops it, so the window freezes on its last good frame. Taking
    /// the global away makes the NEXT client fall back to `wl_shm`, which is
    /// the picture Helios has always been able to draw -- and the message
    /// says the one thing that fixes the client already running, which is to
    /// start it again.
    fn retira_el_dmabuf(&mut self, por_que: &str) -> String {
        self.importador = None;
        if let (Some(estado), Some(global)) = (self.dma.as_mut(), self.dma_global.take()) {
            estado.destroy_global::<Anidado>(&self.dh, global);
        }
        format!(
            "{por_que}. Helios deja de ofrecer dmabuf: lo que se lance a partir \
             de ahora pintara en la CPU, y lo que ya estuviera corriendo hay \
             que relanzarlo"
        )
    }

    /// Draw everything Helios has into a window `w` x `h`: the client's own
    /// frame, and then each popup over it, in the order they were opened.
    pub fn compon(&self, destino: &mut [u8], w: u32, h: u32) {
        let orden = self.orden();
        // Background and bottom first, then the window and its popups, then
        // top and overlay: that is what the layers mean.
        for n in orden.iter() {
            let c = &self.capas[*n];
            if rango(capa_de(c)) >= rango(Layer::Top) {
                continue;
            }
            if let Some(cc) = c.cuadro.as_ref() {
                cc.vuelca_en(destino, w, h, c.x as i64, c.y as i64);
            }
        }
        // Las ventanas, de abajo arriba: la ultima tapa a las de antes, que
        // es lo que quiere decir estar encima.
        for m in self.ventanas.iter() {
            let (Some(c), Some((ox, oy))) = (m.cuadro.as_ref(), self.sitio_de(m, w, h)) else {
                continue;
            };
            c.vuelca_en(destino, w, h, ox as i64, oy as i64);
        }
        // Los popups son de la de arriba, y van sobre ella.
        if let Some(m) = self.ventanas.last() {
            if let Some((ox, oy)) = self.sitio_de(m, w, h) {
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
        }
        for n in orden.iter() {
            let c = &self.capas[*n];
            if rango(capa_de(c)) < rango(Layer::Top) {
                continue;
            }
            if let Some(cc) = c.cuadro.as_ref() {
                cc.vuelca_en(destino, w, h, c.x as i64, c.y as i64);
            }
        }
    }

    /// What is under a point of Helios' window: the topmost popup that covers
    /// it, else the client's own frame. The surface and the point in ITS
    /// coordinates, and the surface's own corner for the pointer.
    fn bajo(&self, w: u32, h: u32, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
        // The layers above the window come first: a panel over a window takes
        // the click, as it does anywhere.
        for n in self.orden().iter().rev() {
            let c = &self.capas[*n];
            if rango(capa_de(c)) < rango(Layer::Top) || c.cuadro.is_none() {
                continue;
            }
            if x >= c.x as f64
                && y >= c.y as f64
                && x < (c.x + c.ancho as i32) as f64
                && y < (c.y + c.alto as i32) as f64
            {
                return Some((c.surface.wl_surface().clone(), (c.x as f64, c.y as f64)));
            }
        }
        // Los popups, de la ventana de arriba y el mas nuevo primero: un menu
        // abierto sobre otro es el que se esta usando.
        if let Some(m) = self.ventanas.last() {
            if let Some((ox, oy)) = self.sitio_de(m, w, h) {
                for p in self.popups.iter().rev() {
                    let Some(pc) = p.cuadro.as_ref() else {
                        continue;
                    };
                    let (px, py) = (ox + p.x as f64, oy + p.y as f64);
                    if x >= px && y >= py && x < px + pc.ancho as f64 && y < py + pc.alto as f64 {
                        return Some((p.surface.wl_surface().clone(), (px, py)));
                    }
                }
            }
        }
        // Y las ventanas, de arriba abajo: el clic es de la que se ve en ese
        // punto, no siempre de la ultima abierta.
        for m in self.ventanas.iter().rev() {
            let (Some(c), Some((ox, oy))) = (m.cuadro.as_ref(), self.sitio_de(m, w, h)) else {
                continue;
            };
            if x >= ox && y >= oy && x < ox + c.ancho as f64 && y < oy + c.alto as f64 {
                return Some((m.surface.wl_surface().clone(), (ox, oy)));
            }
        }
        None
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
    /// Un cliente que se va se lleva su cursor.
    ///
    /// Si no, el dibujo del ultimo programa se queda pintado sobre el
    /// escritorio y ya no lo cambia nadie: su superficie esta muerta y no va
    /// a haber mas commits.
    fn destroyed(&mut self, surface: &WlSurface) {
        if self.cursor_sup.as_ref() == Some(surface) {
            self.cursor_sup = None;
            self.cursor_cuadro = None;
            self.cursor_oculto = false;
            self.cambio = true;
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        let cual = if let Some(i) = self
            .ventanas
            .iter()
            .position(|m| m.surface.wl_surface() == surface)
        {
            Cual::Ventana(i)
        } else if let Some(i) = self
            .popups
            .iter()
            .position(|p| p.surface.wl_surface() == surface)
        {
            Cual::Popup(i)
        } else if self.cursor_sup.as_ref() == Some(surface) {
            Cual::Cursor
        } else if let Some(i) = self
            .capas
            .iter()
            .position(|c| c.surface.wl_surface() == surface)
        {
            // A layer surface says what size it wants on its first commit,
            // so where it goes is only known once it has committed. The
            // keyboard is handed over here too and not only when the surface
            // appears: a client creates its `wl_keyboard` after the surface,
            // and a focus given before that one exists reaches nobody.
            self.recoloca_las_capas();
            self.da_el_foco();
            Cual::Capa(i)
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
        // Two kinds of buffer, one picture path. A client that paints on the
        // CPU attaches `wl_shm` and its rows are copied; a client that paints
        // on the CARD attaches a dmabuf, and that one is read back through
        // the renderer. Everything after this point -- layers, popups,
        // composing, the session -- never learns which it was.
        match self.toma(&buffer) {
            Ok(c) => {
                match cual {
                    Cual::Ventana(i) => {
                        self.ventanas[i].cuadro = Some(c);
                        // El titulo se sabe en el commit (un terminal escribe
                        // ahi su directorio), y solo se vuelve a contar si de
                        // verdad cambio.
                        self.repasa_las_ventanas();
                    }
                    Cual::Popup(i) => self.popups[i].cuadro = Some(c),
                    Cual::Capa(i) => self.capas[i].cuadro = Some(c),
                    Cual::Cursor => {
                        // El punto caliente lo apunta smithay en la propia
                        // superficie, y cambia con cada `set_cursor`.
                        let p = with_states(surface, |st| {
                            st.data_map
                                .get::<smithay::input::pointer::CursorImageSurfaceData>()
                                .map(|d| {
                                    let a = d.lock().unwrap();
                                    (a.hotspot.x, a.hotspot.y)
                                })
                                .unwrap_or((0, 0))
                        });
                        self.cursor_punto = p;
                        self.cursor_cuadro = Some(c);
                    }
                }
                self.cambio = true;
            }
            // `None` is a complaint already made: see `toma`.
            Err(Some(e)) => {
                if self.queja.is_none() {
                    self.queja = Some(e);
                }
            }
            Err(None) => {}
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

    /// A client asking for **no** pointer is obeyed; anything else is not.
    ///
    /// Nested, none of this matters: labwc draws the pointer over Helios'
    /// window and a second one would be a cursor nobody asked for. **As a
    /// session there is nobody behind**, so Helios draws its own arrow
    /// (`crate::cursor`), and a client that hides the pointer -- a video
    /// player, a game -- has to be able to hide it, or it is the one thing on
    /// the screen that it cannot control.
    ///
    /// A client's OWN cursor surface still gets Helios' arrow, which is a
    /// difference it can see (a terminal's I-beam comes out an arrow). The
    /// arrow is the shape that says where the pointer IS; the shape it means
    /// is worth less than that, and it is another surface to compose.
    fn cursor_image(&mut self, _: &Seat<Anidado>, imagen: CursorImageStatus) {
        self.cursor_oculto = matches!(imagen, CursorImageStatus::Hidden);
        match imagen {
            CursorImageStatus::Surface(s) => {
                // Su cuadro llega en el commit de esa superficie, como el de
                // cualquier otra: un camino de imagen, no dos.
                self.cursor_sup = Some(s.clone());
                self.cursor_cuadro = None;
                // **Y puede que ya haya hecho ese commit**: hasta este
                // momento la superficie no tenia rol, asi que el commit se
                // ignoro con su buffer dentro. Sin esto, el primer cursor que
                // pide un cliente que dibuja ANTES de pedirlo no se ve hasta
                // que lo cambia.
                CompositorHandler::commit(self, &s);
            }
            // Un cursor CON NOMBRE (la flecha, la mano, el reloj) hoy sale
            // como la flecha de Helios: dibujar un tema de cursores es meter
            // ficheros en la imagen, y el nombre dice la forma, no los
            // pixeles.
            _ => {
                self.cursor_sup = None;
                self.cursor_cuadro = None;
            }
        }
        self.cambio = true;
    }
}

impl WlrLayerShellHandler for Anidado {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.capa
    }

    fn new_layer_surface(
        &mut self,
        surface: LayerSurface,
        _: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
        _: Layer,
        _: String,
    ) {
        self.mete_en_la_pantalla(surface.wl_surface());
        self.capas.push(Capa {
            surface,
            x: 0,
            y: 0,
            ancho: 0,
            alto: 0,
            cuadro: None,
        });
        self.recoloca_las_capas();
        self.da_el_foco();
        self.cambio = true;
    }

    fn layer_destroyed(&mut self, surface: LayerSurface) {
        self.capas.retain(|c| c.surface != surface);
        self.cambio = true;
        self.da_el_foco();
    }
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
        let escritorio = self.escritorio;
        surface.with_pending_state(|st| {
            // Como sesion el tamaño lo elige el cliente: una ventana a la que
            // se le dice que mide lo que la pantalla tapa a las demas.
            if !escritorio {
                st.size = Some((ANCHO as i32, ALTO as i32).into());
            }
            st.states.set(
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Activated,
            );
        });
        surface.send_configure();
        self.mete_en_la_pantalla(surface.wl_surface());
        let (x, y) = self.siguiente_sitio();
        self.ventanas.push(Marco {
            surface,
            cuadro: None,
            asas: Vec::new(),
            dicho: (
                String::new(),
                String::new(),
                crate::exteriores::Estados::default(),
            ),
            x,
            y,
            antes: None,
            escondida: false,
        });
        self.cuenta_la_ultima_ventana();
        self.activa_solo_la_de_arriba();
        self.cambio = true;
        self.da_el_foco();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // Solo se va SU marco: con el cuadro suelto de antes, cerrar una
        // ventana dejaba en negro a la que quedaba debajo.
        if let Some(m) = self.ventanas.iter().find(|m| m.surface == surface) {
            // Y quien la listaba se entera: el boton de una ventana que ya no
            // existe se quedaria en la barra para siempre.
            for asa in m.asas.iter() {
                asa.closed();
            }
        }
        self.ventanas.retain(|m| m.surface != surface);
        self.activa_solo_la_de_arriba();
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

    /// El boton de maximizar del cliente, o su menu de ventana.
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        let s = surface.wl_surface().clone();
        self.maximiza(&s);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        let s = surface.wl_surface().clone();
        self.restaura(&s);
    }

    /// Minimizar: se va de la pantalla, no se cierra.
    fn minimize_request(&mut self, surface: ToplevelSurface) {
        let s = surface.wl_surface().clone();
        self.esconde(&s);
    }

    /// Pantalla completa: aqui es lo mismo que maximizada, porque Helios no
    /// pone nada alrededor de una ventana que pudiera quitarse.
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        _: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        let s = surface.wl_surface().clone();
        self.maximiza(&s);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let s = surface.wl_surface().clone();
        self.restaura(&s);
    }

    /// El cliente pide que le muevan la ventana: lo hace una barra de titulo
    /// suya (CSD) o un menu de ventana. Helios lo atiende con el mismo
    /// arrastre que el de Super.
    fn move_request(
        &mut self,
        surface: ToplevelSurface,
        _: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        _: smithay::utils::Serial,
    ) {
        let s = surface.wl_surface().clone();
        self.coge(&s, Que::Mueve);
    }

    /// Y que se la estiren, por los bordes que diga.
    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        _: smithay::utils::Serial,
        bordes: xdg_toplevel::ResizeEdge,
    ) {
        let s = surface.wl_surface().clone();
        self.coge(&s, Que::Estira(Bordes::de_xdg(bordes)));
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
    Ventana(usize),
    Popup(usize),
    Capa(usize),
    /// El dibujo del cursor que el cliente se pinta el mismo.
    Cursor,
}

/// How high a layer sits: Background lowest, Overlay highest. smithay's
/// `Layer` does not order itself, and what the protocol means by a layer is
/// precisely an order.
fn rango(l: Layer) -> u8 {
    match l {
        Layer::Background => 0,
        Layer::Bottom => 1,
        Layer::Top => 2,
        Layer::Overlay => 3,
    }
}

/// What a key kept by Helios asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orden {
    /// Super+Enter: a terminal.
    Terminal,
    /// Super+space: Helios' own box.
    Cajetin,
    /// Alt+Tab: la siguiente ventana. No sale del compositor.
    Siguiente,
    /// Super+Q: pedirle a la de arriba que se cierre.
    Cierra,
    /// Super+flecha arriba: maximizar, o devolverla a donde estaba.
    Maximiza,
    /// Ctrl+Alt+Retroceso: dejar la sesion de Helios y volver a labwc.
    Salir,
    /// Not an order: the release of a key Helios already kept, swallowed so
    /// that the client never sees half a keystroke.
    Soltada,
}

/// Which layer a surface asked to be on.
fn capa_de(c: &Capa) -> Layer {
    with_states(c.surface.wl_surface(), |states| {
        states
            .cached_state
            .get::<LayerSurfaceCachedState>()
            .current()
            .layer
    })
}

/// Whether a layer surface wants the keys.
fn quiere_teclas(c: &Capa) -> bool {
    with_states(c.surface.wl_surface(), |states| {
        !matches!(
            states
                .cached_state
                .get::<LayerSurfaceCachedState>()
                .current()
                .keyboard_interactivity,
            KeyboardInteractivity::None
        )
    })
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
smithay::delegate_layer_shell!(Anidado);
smithay::delegate_dmabuf!(Anidado);

/// The card's own frames.
///
/// `dmabuf_imported` is where Helios says yes or no to a buffer the client
/// has just built. Saying yes to one that cannot be read would be a window
/// that stays black with nothing said, so the answer is the renderer's: it
/// is asked to import the thing, and the client is told what came of it.
impl smithay::wayland::dmabuf::DmabufHandler for Anidado {
    fn dmabuf_state(&mut self) -> &mut smithay::wayland::dmabuf::DmabufState {
        // Only reachable through the global, and the global only exists
        // where `abre_la_tarjeta` put the state here.
        self.dma
            .as_mut()
            .expect("the dmabuf global exists only with its state")
    }

    fn dmabuf_imported(
        &mut self,
        _global: &smithay::wayland::dmabuf::DmabufGlobal,
        dmabuf: smithay::backend::allocator::dmabuf::Dmabuf,
        notificador: smithay::wayland::dmabuf::ImportNotifier,
    ) {
        let vale = self.importador.as_mut().is_some_and(|i| i.vale(&dmabuf));
        if vale {
            let _ = notificador.successful::<Anidado>();
        } else {
            notificador.failed();
        }
    }
}
smithay::delegate_shm!(Anidado);
smithay::delegate_xdg_shell!(Anidado);

#[cfg(test)]
#[path = "anidado_tests.rs"]
mod tests;
