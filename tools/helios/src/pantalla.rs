//! The hardware under Helios when it is Eclipse's own session.
//!
//! `heliosc` nested inside labwc was spared all of this: labwc owned the
//! card, the seat and the input devices, and Helios only had a window. As
//! Eclipse's session (`desktop=helios`, Moebius asked for it on 27-dic)
//! there is nobody underneath, so this module is what there is instead of a
//! window: **libseat** to be GIVEN the card and the input nodes without being
//! root, **DRM/KMS** to find a screen and put a mode on it, and **libinput**
//! for the keyboard and the mouse.
//!
//! What it deliberately is NOT is a renderer. The frame Helios composes is
//! already a buffer of ARGB rows (`anidado::Anidado::compon`), and a **dumb
//! buffer** is a buffer of ARGB rows the card can scan out. Copying rows into
//! it is the whole of the presentation path: no GBM, no EGL, no GLES. The
//! card's own painter is a later batch, and it needs dmabuf first.
//!
//! None of this can be exercised in the container it was written in: there is
//! no `/dev/dri` here and no way to make one. What IS tested here is every
//! decision it makes -- which connector, which mode, where a row lands --
//! pulled out into functions that take data instead of a card.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::Session;
use smithay::reexports::drm::control::{connector, crtc, Device as ControlDevice, Mode};
use smithay::reexports::drm::Device as BasicDevice;
use smithay::reexports::rustix::fs::OFlags;

/// The card, as the `drm` crate wants to be handed one: something with a file
/// descriptor. The descriptor is libseat's, so it stays open only while the
/// session is ours.
pub struct Tarjeta(OwnedFd);

impl AsFd for Tarjeta {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl BasicDevice for Tarjeta {}
impl ControlDevice for Tarjeta {}

/// Which card to open.
///
/// `card0` is the one the monitor is on in Eclipse (see the graphics index:
/// `nvidia.monitor=BB.DD.F` decides it), and `HELIOSC_TARJETA_DRM` is the way
/// past that without rebuilding anything on a machine where it is not.
pub fn ruta_de_la_tarjeta() -> PathBuf {
    std::env::var("HELIOSC_TARJETA_DRM")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/dri/card0"))
}

/// A screen Helios would drive: the connector that has something plugged in,
/// and the mode to put on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eleccion {
    pub conector: connector::Handle,
    pub modo: Mode,
}

/// Which connector, of everything the card lists.
///
/// The rule is the plainest one that is right: **a connector with something
/// plugged into it**, the first in the card's own order. Eclipse's graphics
/// notes say `card0` is the monitor's card, so the first connected one there
/// is his screen. A disconnected connector is not a screen to fall back to:
/// a mode set on it is a session nobody can see.
pub fn elige_conector(
    conectados: &[(connector::Handle, connector::State)],
) -> Option<connector::Handle> {
    conectados
        .iter()
        .find(|(_, e)| *e == connector::State::Connected)
        .map(|(h, _)| *h)
}

/// One mode as the choice sees it: size, refresh, and whether the monitor
/// says it prefers this one.
pub type Candidato = (u32, u32, u32, bool);

/// Which mode, of the ones a connector offers: its place in the list.
///
/// The one the monitor says it prefers, and the biggest otherwise. **Not the
/// first**: the card lists them in its own order and the first is promised
/// nothing. A monitor with no modes at all is not a screen.
///
/// Over plain numbers and not over `Mode`, so that the decision can be
/// checked in a container with no card: a `Mode` can only be had from a
/// driver.
pub fn elige_modo(modos: &[Candidato]) -> Option<usize> {
    if let Some(i) = modos.iter().position(|(_, _, _, pref)| *pref) {
        return Some(i);
    }
    modos
        .iter()
        .enumerate()
        .max_by_key(|(_, (w, h, hz, _))| (w * h, *hz))
        .map(|(i, _)| i)
}

/// The same over what a connector hands back.
fn candidatos(modos: &[Mode]) -> Vec<Candidato> {
    use smithay::reexports::drm::control::ModeTypeFlags;
    modos
        .iter()
        .map(|m| {
            (
                m.size().0 as u32,
                m.size().1 as u32,
                m.vrefresh(),
                m.mode_type().contains(ModeTypeFlags::PREFERRED),
            )
        })
        .collect()
}

/// Copy one composed frame into a scanout buffer.
///
/// The frame is `ancho * alto` ARGB pixels with no padding; the card's buffer
/// has a **pitch** of its own, which is the number of bytes from one row to
/// the next and is NOT `ancho * 4` -- cards round it up. Writing rows at
/// `ancho * 4` into a buffer whose pitch is larger is the classic slanted
/// picture, so the copy is row by row, and anything the frame does not cover
/// is left as it was.
pub fn vuelca_con_pitch(destino: &mut [u8], pitch: usize, origen: &[u8], ancho: u32, alto: u32) {
    let fila = ancho as usize * 4;
    if fila == 0 || pitch < fila {
        return;
    }
    for y in 0..alto as usize {
        let (d, o) = (y * pitch, y * fila);
        if d + fila > destino.len() || o + fila > origen.len() {
            return;
        }
        destino[d..d + fila].copy_from_slice(&origen[o..o + fila]);
    }
}

/// Open the seat and the card, find a screen and put a mode on it.
///
/// Every step that can fail says what it was: a session that comes up to a
/// black screen is one Moebius can only debug by what is in
/// `/tmp/helios-sesion.log`.
pub struct Pantalla {
    pub tarjeta: Tarjeta,
    pub crtc: crtc::Handle,
    pub conector: connector::Handle,
    pub modo: Mode,
    pub fb: smithay::reexports::drm::control::framebuffer::Handle,
    buffer: smithay::reexports::drm::control::dumbbuffer::DumbBuffer,
    pub ancho: u32,
    pub alto: u32,
    /// How this card is asked to show what was just written.
    como: Como,
}

/// How a frame already written into the scanout buffer is PUT ON THE SCREEN.
///
/// Writing the mapped dumb buffer is not enough, and this was measured, not
/// guessed: Eclipse's own KMS presents on `SETCRTC` and on `PAGE_FLIP` and
/// copies the framebuffer then (see `linux-object`'s drm scheme), so a
/// session that only writes the mapping sets the mode once and then paints a
/// screen nobody ever reads. In QEMU that was a black screen that stayed
/// black while Helios said it had painted every frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Como {
    /// Ask for a page flip, which is what a compositor does.
    Flip,
    /// Set the mode again: what is left when the card refuses a flip.
    Modeset,
}

/// What to do next after asking for a flip.
///
/// A card that refuses the flip is not a card that cannot present: every KMS
/// driver takes a modeset, and a session that gave up at the first `EINVAL`
/// would leave the screen on its first frame forever. So one refusal moves
/// this session to modesets for good, rather than trying a flip per frame and
/// paying for it 60 times a second.
pub fn tras_el_flip(r: Result<(), String>) -> (Como, Option<String>) {
    match r {
        Ok(()) => (Como::Flip, None),
        Err(e) => (
            Como::Modeset,
            Some(format!(
                "the card refused a page flip ({e}); presenting with a modeset per frame"
            )),
        ),
    }
}

impl Pantalla {
    /// The card opened through libseat, with a mode set on the first screen
    /// that has something plugged in.
    pub fn abre(sesion: &mut LibSeatSession, ruta: &Path) -> Result<Self, String> {
        let fd = sesion
            .open(
                ruta,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(|e| format!("seatd did not give us {}: {e}", ruta.display()))?;
        let tarjeta = Tarjeta(fd);
        let recursos = tarjeta
            .resource_handles()
            .map_err(|e| format!("{} has no KMS resources ({e})", ruta.display()))?;

        let estados: Vec<(connector::Handle, connector::State)> = recursos
            .connectors()
            .iter()
            .filter_map(|h| {
                tarjeta
                    .get_connector(*h, false)
                    .ok()
                    .map(|c| (*h, c.state()))
            })
            .collect();
        let conector = elige_conector(&estados)
            .ok_or_else(|| "no connector has a screen plugged into it".to_string())?;
        let info = tarjeta
            .get_connector(conector, true)
            .map_err(|e| format!("the connector says nothing about itself ({e})"))?;
        let modo = elige_modo(&candidatos(info.modes()))
            .and_then(|i| info.modes().get(i).copied())
            .ok_or_else(|| "the screen offers no mode at all".to_string())?;

        // The CRTC: the one the screen's encoder is already on when there is
        // one, or the first the encoder can drive. Taking any CRTC would be a
        // mode set the card refuses.
        let crtc = Self::elige_crtc(&tarjeta, &recursos, &info)
            .ok_or_else(|| "no CRTC can drive that screen".to_string())?;

        let (ancho, alto) = (modo.size().0 as u32, modo.size().1 as u32);
        let buffer = tarjeta
            .create_dumb_buffer(
                (ancho, alto),
                smithay::reexports::drm::buffer::DrmFourcc::Xrgb8888,
                32,
            )
            .map_err(|e| format!("the card refused a {ancho}x{alto} buffer ({e})"))?;
        let fb = tarjeta
            .add_framebuffer(&buffer, 24, 32)
            .map_err(|e| format!("the card refused a framebuffer ({e})"))?;
        tarjeta
            .set_crtc(crtc, Some(fb), (0, 0), &[conector], Some(modo))
            .map_err(|e| format!("the mode set was refused ({e})"))?;

        Ok(Self {
            tarjeta,
            crtc,
            conector,
            modo,
            fb,
            buffer,
            ancho,
            alto,
            como: Como::Flip,
        })
    }

    fn elige_crtc(
        tarjeta: &Tarjeta,
        recursos: &smithay::reexports::drm::control::ResourceHandles,
        info: &connector::Info,
    ) -> Option<crtc::Handle> {
        // Already lit: keep it. Changing CRTC under a working screen is a
        // flicker at best and a refusal at worst.
        if let Some(e) = info.current_encoder() {
            if let Ok(enc) = tarjeta.get_encoder(e) {
                if let Some(c) = enc.crtc() {
                    return Some(c);
                }
            }
        }
        for e in info.encoders() {
            if let Ok(enc) = tarjeta.get_encoder(*e) {
                if let Some(c) = recursos.filter_crtcs(enc.possible_crtcs()).first() {
                    return Some(*c);
                }
            }
        }
        None
    }

    /// Put a composed frame on the screen.
    ///
    /// Straight into the buffer the card is scanning out: **no waiting for
    /// the monitor**, which is Moebius' standing decision for Helios, and no
    /// second buffer to flip to. The cost is tearing on a moving scene; the
    /// gain is that this path has nothing in it that can wedge.
    pub fn presenta(&mut self, cuadro: &[u8]) -> Result<Option<String>, String> {
        let (ancho, alto) = (self.ancho, self.alto);
        let pitch = {
            use smithay::reexports::drm::buffer::Buffer;
            self.buffer.pitch() as usize
        };
        {
            let mut mapa = self
                .tarjeta
                .map_dumb_buffer(&mut self.buffer)
                .map_err(|e| format!("the scanout buffer cannot be mapped ({e})"))?;
            vuelca_con_pitch(mapa.as_mut(), pitch, cuadro, ancho, alto);
        }
        // And now ASK FOR IT TO BE SHOWN. Without this the mode is set once
        // and the screen never changes again: see [`Como`].
        let mut queja = None;
        if self.como == Como::Flip {
            use smithay::reexports::drm::control::PageFlipFlags;
            let r = self
                .tarjeta
                .page_flip(self.crtc, self.fb, PageFlipFlags::empty(), None)
                .map_err(|e| e.to_string());
            let (como, q) = tras_el_flip(r);
            self.como = como;
            queja = q;
        }
        if self.como == Como::Modeset {
            self.tarjeta
                .set_crtc(
                    self.crtc,
                    Some(self.fb),
                    (0, 0),
                    &[self.conector],
                    Some(self.modo),
                )
                .map_err(|e| format!("the card took neither a flip nor a modeset ({e})"))?;
        }
        Ok(queja)
    }
}

/// The keyboard and the mouse, straight from libinput.
///
/// No calloop: `heliosc` already polls three descriptors by hand and this is
/// a fourth. libinput is opened THROUGH libseat (`LibinputSessionInterface`),
/// because a session that is not root cannot open `/dev/input/event*` itself
/// and must be handed each node.
/// The file the session touches after its FIRST frame, and what the wrapper
/// waits for.
///
/// `eclipse-helios-sesion` gives the screen back to labwc when this does not
/// appear, so the two have to agree on the name; `HELIOS_VIVO` moves it, and
/// it is the same variable the wrapper reads, so a test box can point both at
/// a temporary directory.
pub fn marca_de_vivo() -> std::path::PathBuf {
    std::env::var_os("HELIOS_VIVO")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/run/helios-vivo"))
}

pub struct Teclas {
    /// `None` when libinput would not open: a screen with no keyboard is
    /// still better than no session, and the loop goes on without it rather
    /// than the session dying at the one moment nobody can read a log.
    contexto: Option<smithay::reexports::input::Libinput>,
}

/// One thing the person did, in the shape `anidado::Anidado` already takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hecho {
    /// An evdev key code and whether it went down.
    Tecla(u32, bool),
    /// How far the pointer moved, in pixels, to be added to where it was.
    Mueve(f64, f64),
    /// A button code and whether it went down.
    Boton(u32, bool),
    /// A scroll, vertical when `vertical`.
    Rueda(bool, f64),
}

impl Teclas {
    /// Every input device of this seat, as udev lists them.
    pub fn abre(sesion: &LibSeatSession) -> (Self, Option<String>) {
        use smithay::backend::libinput::LibinputSessionInterface;
        let mut contexto = smithay::reexports::input::Libinput::new_with_udev(
            LibinputSessionInterface::from(sesion.clone()),
        );
        if contexto.udev_assign_seat(&sesion.seat()).is_err() {
            return (
                Self { contexto: None },
                Some(format!("libinput refused the seat «{}»", sesion.seat())),
            );
        }
        (
            Self {
                contexto: Some(contexto),
            },
            None,
        )
    }

    /// The descriptor to poll, or -1, which `poll` skips.
    pub fn fd(&self) -> i32 {
        use std::os::fd::AsRawFd;
        self.contexto.as_ref().map(|c| c.as_raw_fd()).unwrap_or(-1)
    }

    /// What has happened since the last call. Never blocks.
    pub fn lee(&mut self) -> Vec<Hecho> {
        use smithay::reexports::input::event::{
            keyboard::KeyboardEventTrait, pointer::PointerScrollEvent, KeyboardEvent, PointerEvent,
        };
        use smithay::reexports::input::Event;
        let Some(contexto) = self.contexto.as_mut() else {
            return Vec::new();
        };
        if contexto.dispatch().is_err() {
            return Vec::new();
        }
        let mut hechos = Vec::new();
        for ev in contexto {
            match ev {
                Event::Keyboard(KeyboardEvent::Key(k)) => {
                    use smithay::reexports::input::event::keyboard::KeyState;
                    hechos.push(Hecho::Tecla(k.key(), k.key_state() == KeyState::Pressed));
                }
                Event::Pointer(PointerEvent::Motion(m)) => {
                    hechos.push(Hecho::Mueve(m.dx(), m.dy()));
                }
                Event::Pointer(PointerEvent::Button(b)) => {
                    use smithay::reexports::input::event::pointer::ButtonState;
                    hechos.push(Hecho::Boton(
                        b.button(),
                        b.button_state() == ButtonState::Pressed,
                    ));
                }
                Event::Pointer(PointerEvent::ScrollWheel(w)) => {
                    use smithay::reexports::input::event::pointer::Axis;
                    for (eje, vertical) in [(Axis::Vertical, true), (Axis::Horizontal, false)] {
                        if w.has_axis(eje) {
                            hechos.push(Hecho::Rueda(vertical, w.scroll_value(eje)));
                        }
                    }
                }
                _ => {}
            }
        }
        hechos
    }
}

/// Where the pointer ends up after a relative move, kept inside the screen.
///
/// libinput hands over a MOVEMENT, not a place: there is no pointer position
/// on the hardware, only on the screen Helios draws. A pointer allowed past
/// the edge is a pointer that never comes back, which on his machine would
/// look like the mouse having died.
pub fn mueve_el_puntero(de: (f64, f64), por: (f64, f64), ancho: u32, alto: u32) -> (f64, f64) {
    let (w, h) = ((ancho.max(1) - 1) as f64, (alto.max(1) - 1) as f64);
    ((de.0 + por.0).clamp(0.0, w), (de.1 + por.1).clamp(0.0, h))
}

#[cfg(test)]
#[path = "pantalla_tests.rs"]
mod tests;
