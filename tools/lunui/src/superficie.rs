//! La superficie de dibujo: donde Vello deja el fotograma que va al panel.
//!
//! FerroUI pide a una plataforma una lista de «superficies de render», y la que
//! sirve para pintar por software es la de **framebuffer**: el que dibuja pide
//! un bloque de pixeles, pinta dentro y lo suelta. Lo de aqui es esa
//! superficie.
//!
//! El fotograma no se escribe directamente en la memoria compartida del panel,
//! y eso es a proposito: el que pinta **puede ser otro hilo** (FerroUI tiene un
//! hilo de render propio), mientras que el panel, su `wl_surface` y su pool son
//! del hilo de la interfaz y no se pueden tocar desde fuera. Asi que el
//! fotograma se queda aqui, en un sitio que los dos hilos comparten, y el hilo
//! de la interfaz lo entrega al compositor cuando le toca.
//!
//! El formato es **BGRA8888**, y no por gusto: es exactamente lo que `wl_shm`
//! llama `Argb8888` -- un ARGB de 32 bits en una maquina little-endian tiene el
//! azul en el byte 0 --, asi que el fotograma se copia al buffer del panel tal
//! cual, sin pasar por ninguna conversion de color.

use ferroui_base::platform::surfaces::{
    FuncFramebufferRenderTarget, IFramebufferPlatformSurface, IFramebufferRenderTarget,
    IPlatformRenderSurface,
};
use ferroui_base::platform::{AlphaFormat, ILockedFramebuffer, PixelFormat, PixelFormats};
use ferroui_base::{PixelSize, Size, Vector};
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// El formato en el que se pinta: el mismo que `wl_shm::Format::Argb8888`.
pub const FORMATO: PixelFormat = PixelFormats::BGRA8888;

/// Lo que mide la superficie, que el hilo de la interfaz escribe y el que
/// pinta lee.
#[derive(Clone, Copy)]
struct Medidas {
    medida_logica: Size,
    escala: f64,
}

/// Un fotograma pintado, listo para entregar al compositor.
pub struct Fotograma {
    /// Los pixeles, en BGRA8888.
    pub pixeles: Vec<u8>,
    /// Cuanto mide, en pixeles de verdad.
    pub medida: PixelSize,
    /// Bytes por fila. **No tiene por que ser `ancho * 4`**: va redondeado a
    /// cuatro bytes, que es lo que pide el que pinta.
    pub paso: i32,
}

/// La superficie de framebuffer de un panel.
pub struct Superficie {
    yo: Weak<Superficie>,
    medidas: Mutex<Medidas>,
    ultimo: Mutex<Option<Fotograma>>,
}

/// Toma un cerrojo. Si el otro hilo entro en panico lo que queda dentro son
/// valores planos, que siguen sirviendo.
fn cerrojo<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Superficie {
    pub fn new(medida_logica: Size, escala: f64) -> Arc<Self> {
        Arc::new_cyclic(|yo| Superficie {
            yo: yo.clone(),
            medidas: Mutex::new(Medidas {
                medida_logica,
                escala,
            }),
            ultimo: Mutex::new(None),
        })
    }

    pub fn medida_logica(&self) -> Size {
        cerrojo(&self.medidas).medida_logica
    }

    pub fn set_medida_logica(&self, medida: Size) {
        cerrojo(&self.medidas).medida_logica = medida;
    }

    pub fn escala(&self) -> f64 {
        cerrojo(&self.medidas).escala
    }

    pub fn set_escala(&self, escala: f64) {
        cerrojo(&self.medidas).escala = escala;
    }

    /// Se lleva el ultimo fotograma pintado, si hay uno.
    ///
    /// Se lo **lleva** y no lo copia: el que lo pide es quien lo va a entregar
    /// al compositor, y dejar una copia detras solo serviria para presentar dos
    /// veces el mismo.
    pub fn tomar_fotograma(&self) -> Option<Fotograma> {
        cerrojo(&self.ultimo).take()
    }

    /// Mira el ultimo fotograma pintado sin llevarselo, para quien quiera
    /// inspeccionarlo (un test de aspecto, una sonda) sin quitarselo al que lo
    /// tiene que entregar.
    pub fn mirar_fotograma<R>(&self, mirar: impl FnOnce(&Fotograma) -> R) -> Option<R> {
        cerrojo(&self.ultimo).as_ref().map(mirar)
    }

    /// Si hay un fotograma sin entregar.
    pub fn hay_fotograma(&self) -> bool {
        cerrojo(&self.ultimo).is_some()
    }

    /// El bloque de pixeles de un fotograma nuevo.
    fn bloquear(self: &Arc<Self>) -> Rc<dyn ILockedFramebuffer> {
        let medidas = *cerrojo(&self.medidas);
        let medida = PixelSize::from_size(medidas.medida_logica, medidas.escala);
        let medida = PixelSize::new(medida.width.max(1), medida.height.max(1));
        // Redondeado a cuatro bytes, como hace el resto de FerroUI; con BGRA el
        // ancho por cuatro ya lo esta, pero el redondeo se queda escrito porque
        // es lo que el contrato promete.
        let paso = 4 * ((medida.width * 4 + 3) / 4);

        Rc::new(Bloque {
            superficie: self.clone(),
            memoria: RefCell::new(Some(vec![0u8; (paso * medida.height) as usize])),
            medida,
            paso,
            ppp: Vector::new(96.0, 96.0) * medidas.escala,
        })
    }
}

impl IPlatformRenderSurface for Superficie {
    fn as_framebuffer_surface(&self) -> Option<&dyn IFramebufferPlatformSurface> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl IFramebufferPlatformSurface for Superficie {
    fn create_framebuffer_render_target(&self) -> Rc<dyn IFramebufferRenderTarget> {
        let superficie = self
            .yo
            .upgrade()
            .expect("la superficie vive mientras se usa");
        Rc::new(FuncFramebufferRenderTarget::new(move || {
            superficie.bloquear()
        }))
    }
}

/// Los pixeles de UN fotograma. Pertenece al hilo que lo pinta, y al soltarlo
/// se convierte en el ultimo fotograma de la superficie.
struct Bloque {
    superficie: Arc<Superficie>,
    memoria: RefCell<Option<Vec<u8>>>,
    medida: PixelSize,
    paso: i32,
    ppp: Vector,
}

impl ILockedFramebuffer for Bloque {
    fn address(&self) -> *mut u8 {
        match self.memoria.borrow_mut().as_mut() {
            Some(memoria) => memoria.as_mut_ptr(),
            None => std::ptr::null_mut(),
        }
    }

    fn with_data(&self, acceso: &mut dyn FnMut(&mut [u8])) {
        match self.memoria.borrow_mut().as_mut() {
            Some(memoria) => acceso(memoria),
            None => acceso(&mut []),
        }
    }

    fn size(&self) -> PixelSize {
        self.medida
    }

    fn row_bytes(&self) -> i32 {
        self.paso
    }

    fn dpi(&self) -> Vector {
        self.ppp
    }

    fn format(&self) -> PixelFormat {
        FORMATO
    }

    fn alpha_format(&self) -> AlphaFormat {
        // Premultiplicado, que es lo que `wl_shm` espera en `Argb8888`.
        AlphaFormat::Premul
    }

    fn dispose(&self) {
        let Some(pixeles) = self.memoria.borrow_mut().take() else {
            // Soltar dos veces no presenta dos veces.
            return;
        };
        let anterior = cerrojo(&self.superficie.ultimo).replace(Fotograma {
            pixeles,
            medida: self.medida,
            paso: self.paso,
        });
        // Si habia uno sin entregar se pierde, que es lo correcto: lo que el
        // compositor tiene que ver es el ultimo, no todos.
        drop(anterior);
    }
}
