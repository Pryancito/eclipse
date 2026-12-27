//! Reading the card's own frames: `zwp_linux_dmabuf_v1`, imported.
//!
//! A client that paints with the card does not hand over pixels. It hands
//! over a **dmabuf**: a file descriptor naming memory that belongs to the
//! GPU, in whatever layout that GPU likes. There is nothing to `memcpy` out
//! of it, which is why Helios' whole picture path -- "take the buffer, copy
//! the rows, release it" -- stops at the door, and why a Helios inside Helios
//! said «this compositor offers no zwp_linux_dmabuf_v1» and fell back to its
//! CPU painter. Moebius' photo, 27-dic.
//!
//! To read one you need a renderer. This is the smallest one that does the
//! job: a render node (`/dev/dri/renderD128`), GBM over it, an EGL display
//! and context on that, and smithay's GLES renderer on top. The dmabuf comes
//! in as a texture and goes out as ARGB8888 bytes, which is what the rest of
//! Helios already knows how to compose.
//!
//! **The read-back is on purpose, and it is not free.** The frame travels
//! card -> memory once per frame. The alternative, keeping it on the card all
//! the way out to labwc, is the whole renderer: Helios composes on the CPU
//! because that is twenty lines of row copies instead of a second drawing
//! stack beside the one `helios` already has. This gets the picture through
//! today; the all-GPU chain is its own round.

use crate::anidado::Cuadro;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::Fourcc;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::{Bind, ExportMem, Frame, ImportDma, Offscreen, Renderer, Texture};
use smithay::utils::{Buffer, Physical, Rectangle, Size, Transform};

/// The node to render on, which is **not** the card that scans out.
///
/// A render node (`renderD*`) is the one a process may open without being the
/// session's master, and importing a buffer is all this does: no mode, no
/// CRTC, no screen. `HELIOSC_RENDER` names another.
pub fn ruta_del_nodo() -> std::path::PathBuf {
    std::env::var_os("HELIOSC_RENDER")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/dev/dri/renderD128"))
}

/// The renderer that turns a client's dmabuf into pixels.
pub struct Importador {
    gles: GlesRenderer,
}

impl Importador {
    /// Open the render node and build the renderer on it.
    ///
    /// Every failure is a `String` and none of them is fatal: a Helios with
    /// no importer serves no dmabuf global, and its clients paint on the CPU
    /// exactly as they did before. Saying which step failed matters more than
    /// usual here, because "no card" and "no render node" and "no EGL" look
    /// identical from the outside -- a client that quietly fell back.
    pub fn abre() -> Result<Self, String> {
        let ruta = ruta_del_nodo();
        let nodo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ruta)
            .map_err(|e| format!("{} could not be opened ({e})", ruta.display()))?;
        let gbm = gbm::Device::new(nodo)
            .map_err(|e| format!("{} is not a GBM device ({e})", ruta.display()))?;
        // SAFETY: the GBM device is kept alive by the EGLDisplay, which owns
        // it from here on, and this is smithay's own documented way in.
        let display = unsafe { EGLDisplay::new(gbm) }
            .map_err(|e| format!("EGL has no display on {} ({e})", ruta.display()))?;
        let contexto =
            EGLContext::new(&display).map_err(|e| format!("EGL gave no context ({e})"))?;
        // SAFETY: the context was just created and is not current anywhere
        // else; this thread is the only one that ever touches the renderer.
        let gles = unsafe { GlesRenderer::new(contexto) }
            .map_err(|e| format!("GLES did not start ({e})"))?;
        Ok(Self { gles })
    }

    /// The formats to advertise, which are the ones this renderer can import.
    ///
    /// Advertising more than it can read would be a client drawing into a
    /// buffer Helios then refuses: a black window and nothing said.
    pub fn formatos(&self) -> Vec<smithay::backend::allocator::Format> {
        self.gles.dmabuf_formats().into_iter().collect()
    }

    /// Whether this dmabuf can be read at all, for the client's `feedback`.
    pub fn vale(&mut self, d: &Dmabuf) -> bool {
        self.gles.import_dmabuf(d, None).is_ok()
    }

    /// The client's frame, as ARGB8888 rows, the right way up.
    ///
    /// **The imported texture is DRAWN INTO A TARGET OF OUR OWN and that one
    /// is read**, which is a detour with a reason. Reading the imported
    /// texture straight (`copy_texture`) hangs it off a framebuffer with
    /// `glFramebufferTexture2D(..., GL_TEXTURE_2D, ...)`, and a dmabuf comes
    /// in as an EXTERNAL texture (`GL_TEXTURE_EXTERNAL_OES`), which cannot be
    /// attached that way. Moebius' machine said so, once per frame:
    /// **«the card's frame could not be read back (Failed to bind
    /// Framebuffer)»**. An external texture can be SAMPLED, never rendered
    /// into, so the frame is sampled into a plain ARGB8888 buffer first.
    pub fn lee(&mut self, d: &Dmabuf) -> Result<Cuadro, String> {
        let tex = self
            .gles
            .import_dmabuf(d, None)
            .map_err(|e| format!("the card's frame could not be imported ({e})"))?;
        let (ancho, alto) = (tex.width(), tex.height());
        if ancho == 0 || alto == 0 {
            return Err(format!("the card's frame is {ancho}x{alto}"));
        }
        let (w, h) = (ancho as i32, alto as i32);
        let tam: Size<i32, Buffer> = Size::from((w, h));
        let fisico: Size<i32, Physical> = Size::from((w, h));
        let mut destino: GlesTexture = self
            .gles
            .create_buffer(Fourcc::Argb8888, tam)
            .map_err(|e| format!("no target to draw the card's frame into ({e})"))?;
        {
            let mut fb = self
                .gles
                .bind(&mut destino)
                .map_err(|e| format!("that target could not be bound ({e})"))?;
            let mut marco = self
                .gles
                .render(&mut fb, fisico, Transform::Normal)
                .map_err(|e| format!("that target took no frame ({e})"))?;
            let todo = Rectangle::from_size(fisico);
            Frame::render_texture_from_to(
                &mut marco,
                &tex,
                Rectangle::from_size(Size::from((w as f64, h as f64))),
                todo,
                &[todo],
                &[],
                Transform::Normal,
                1.0,
            )
            .map_err(|e| format!("the card's frame could not be drawn ({e})"))?;
            // Esperar el punto de sincronia: la lectura de vuelta sale del
            // MISMO contexto, asi que GL ya las ordena, pero rendirse aqui
            // seria leer un cuadro a medio dibujar si algun dia no lo fuera.
            marco
                .finish()
                .map_err(|e| format!("that frame did not finish ({e})"))?
                .wait()
                .map_err(|_| "the draw was interrupted".to_string())?;
        }
        let fb = self
            .gles
            .bind(&mut destino)
            .map_err(|e| format!("the target could not be read ({e})"))?;
        let mapa = self
            .gles
            .copy_framebuffer(&fb, Rectangle::from_size(tam), Fourcc::Argb8888)
            .map_err(|e| format!("the card's frame could not be read back ({e})"))?;
        let bytes = self
            .gles
            .map_texture(&mapa)
            .map_err(|e| format!("the read-back could not be mapped ({e})"))?;
        Ok(Cuadro {
            ancho,
            alto,
            pixeles: endereza(bytes, ancho, alto, LA_LECTURA_SALE_VOLTEADA),
        })
    }
}

/// GL counts rows from the BOTTOM. A frame copied as it comes out would be
/// the client's window upside down -- which looks like a bug in the client,
/// not in Helios, and is the first thing anyone would misread.
/// Si la lectura de vuelta de ESTE camino sale con las filas del reves.
///
/// **MEDIDO, no supuesto** (sonda con EGL por software, un cuadro con la fila
/// de arriba roja y la de abajo azul): **no sale del reves**. El `render` de
/// smithay dibuja en el destino con un `flip180`, y `glReadPixels` cuenta las
/// filas desde abajo; los dos se cancelan y los bytes salen ya derechos.
///
/// **`TextureMapping::flipped()` NO sirve para decidirlo**: el de smithay
/// devuelve `true` siempre, sea cual sea el destino, asi que aqui MIENTE.
/// Hacerle caso es lo que puso la escena boca abajo en la pantalla de Moebius
/// (foto del 27-dic) mientras el cajetin, que va por `wl_shm`, salia derecho.
const LA_LECTURA_SALE_VOLTEADA: bool = false;

pub fn endereza(bytes: &[u8], ancho: u32, alto: u32, volteado: bool) -> Vec<u8> {
    let paso = ancho as usize * 4;
    let alto = alto as usize;
    let util = paso * alto;
    if bytes.len() < util {
        // Short read-back: give back what there is, padded, rather than
        // panicking in the compositor's commit path.
        let mut v = vec![0u8; util];
        v[..bytes.len().min(util)].copy_from_slice(&bytes[..bytes.len().min(util)]);
        return v;
    }
    if !volteado {
        return bytes[..util].to_vec();
    }
    let mut v = vec![0u8; util];
    for y in 0..alto {
        let de = (alto - 1 - y) * paso;
        v[y * paso..(y + 1) * paso].copy_from_slice(&bytes[de..de + paso]);
    }
    v
}

#[cfg(test)]
#[path = "importa_tests.rs"]
mod tests;
