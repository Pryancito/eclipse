//! Helios — the desktop that composes what you ask it for.
//!
//! You type a word with a window focused, and a window appears showing that.
//! The word is not looked up in a table: a model on the machine's own GPU
//! composes a **scene** for it, Helios draws the scene, and the scene is kept
//! so the same word opens instantly ever after.
//!
//! Two programs, because the expensive part is shared and the fragile part is
//! not:
//!
//! - **`heliosd`** — the server. It holds the connection to ollama, the queue
//!   in front of a card that generates one answer at a time, and the cache of
//!   scenes. Over a Unix socket; see [`protocolo`].
//! - **`helios`** — the Wayland client. The box the word is typed into
//!   (wlr-layer-shell, like `lunarrun`'s) and one window per scene
//!   (xdg-shell + wl_shm, like `lunarmon`'s), drawn with the panel's own
//!   `Canvas`.
//!
//! What the model emits is **not code**. It is a scene: a background and a
//! list of shapes with numbers and colours, bounded by [`escena`] and drawn by
//! [`pintor`]. It is never compiled, interpreted or executed, so there is
//! nothing in it that can open a file, a socket or a process however it is
//! worded. And the numbers on screen are Helios' own ([`medidas`]): a scene
//! binds a measurement by name and can never write a value into one, because a
//! meter whose reading came from the model would measure nothing.
//!
//! Configuration, all of it the machine's business and not this source's:
//! `HELIOS_OLLAMA` (default `127.0.0.1:11434`), `HELIOS_MODELO` (default
//! `gemma4`), `HELIOS_CTX` (the context window, 8192), `HELIOS_ESPERA` in
//! seconds, `HELIOS_SOCKET`,
//! `HELIOS_CACHE`, `HELIOS_GPU` (`0` draws on the CPU) and `HELIOS_TARJETA`
//! (which card, by the number `helios --gpu` prints or by a piece of its
//! name). **Nothing tells a «compute» card from a «console» one, here or
//! anywhere else in Eclipse**; the two are the same thing and `HELIOS_TARJETA`
//! is a plain choice between what is in the machine.
//!
//! **There are no words in here.** Moebius' examples — «benchmark»,
//! «medidor-de-fps», «glxgears» — are examples, and he said so: nothing in
//! Helios knows any word, there is no catalogue and no special case. The cache
//! fills with what its owner writes.

/// Where a letter lives on the card: the glyph atlas and its packing.
/// Helios as a Wayland SERVER: the nested compositor. Only with the
/// `compositor` feature, which only `heliosc` is built with.
#[cfg(feature = "compositor")]
pub mod anidado;
/// Los archivos que una ventana puede mirar: una sola carpeta.
pub mod archivos;
pub mod atlas;
pub mod cache;
/// Filas, columnas y rejillas, colocadas por taffy.
pub mod cajas;
/// Los canales: por donde se hablan dos ventanas.
pub mod canal;
pub mod controles;
/// Reading ollama's answer while it is still arriving, which is what a
/// percentage needs.
pub mod corriente;
/// El puntero dibujado por Helios, que en la sesion no lo pinta nadie mas.
pub mod cursor;
pub mod encargo;
pub mod escena;
pub mod estado;
/// Las ventanas contadas a quien las lista (wlr-foreign-toplevel), que es lo
/// que la barra pide. Solo con la bandera `compositor`.
#[cfg(feature = "compositor")]
pub mod exteriores;
/// Las reglas de los juegos que Helios sabe jugar: la escena solo dice cual.
pub mod formula;
/// The GPU painter's half of the question: which card, if any. Only with the
/// `gpu` feature, which the image turns on for `helios` alone.
#[cfg(feature = "gpu")]
pub mod gpu;
/// Las imagenes que el modelo mira: del fichero a los bytes que se le mandan.
pub mod imagen;
/// The hardware under Helios when it is Eclipse's own session: libseat, DRM
/// and libinput. Only with the `sesion` feature, which only the `heliosc` of
/// the image is built with.
#[cfg(feature = "compositor")]
pub mod importa;
pub mod juego;
/// Los controles hechos con LunUI.
#[cfg(feature = "lunui")]
pub mod mandos;
pub mod medidas;
/// Lo que una ventana se acuerda de una vez para la siguiente.
pub mod memoria;
pub mod ollama;
#[cfg(feature = "sesion")]
pub mod pantalla;
pub mod pintor;
/// The scene recorded as instances for the card. Only with the `gpu` feature.
#[cfg(feature = "gpu")]
pub mod pintor_gpu;
/// El reparto de una escena compleja en zonas, para componerla por partes.
pub mod plano;
pub mod programa;
pub mod protocolo;
pub mod relleno;
pub mod revision;
/// The device, the surface and the pipelines. Only with the `gpu` feature.
#[cfg(feature = "gpu")]
pub mod tarjeta;
#[cfg(target_env = "gnu")]
pub mod teclado;
/// Sin glibc no hay `dlopen` de libxkbcommon: no hay mapa y las teclas se
/// traducen a ciegas, como antes.
#[cfg(not(target_env = "gnu"))]
pub mod teclado {
    /// Nunca se crea: [`Teclado::nuevo`] siempre dice que no.
    pub struct Teclado(());

    impl Teclado {
        /// Sin libxkbcommon no hay mapa.
        pub fn nuevo(_mapa: &str) -> Option<Teclado> {
            None
        }

        /// Nada que llevar sin mapa.
        pub fn modificadores(&mut self, _puestos: u32, _pegados: u32, _fijos: u32, _grupo: u32) {}

        /// Sin mapa no sabe que escribe.
        pub fn escribe(&mut self, _tecla: u32) -> Option<String> {
            None
        }
    }
}
/// Cuadrar un teclado dibujado con coordenadas.
pub mod teclas;
/// Una escena anclada al escritorio en vez de abierta como ventana.
pub mod trazo;
pub mod widget;
