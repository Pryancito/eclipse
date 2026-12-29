//! **LunUI**: la libreria de dibujo de interfaz de Eclipse.
//!
//! Un boton de `lunarbar`, uno de `lunarrun` y uno de una escena de Helios
//! tienen que ser **el mismo boton**. Hasta ahora cada programa del escritorio
//! traia su propio dibujo: `lunarbar` pinta a mano con `tiny-skia` y pone las
//! letras con `lunartext`, Helios reusa ese pintor y le ha puesto `taffy`
//! encima, y cada control nuevo (un campo de texto, una lista, un menu) habia
//! que escribirlo otra vez. LunUI es el sitio donde se escribe una vez.
//!
//! # De que esta hecha
//!
//! La base es **FerroUI** (MIT), que trae el sistema de propiedades, el arbol
//! visual, el reparto de sitio, la entrada, el enlace de datos, el compositor y
//! **el juego de controles entero con el tema WinUI 3**, que es la forma que
//! Moebius eligio. Encima van dos cosas nuestras:
//!
//! * [`tecno`]: la paleta de Eclipse puesta sobre WinUI 3, sin forkear el
//!   tema. Las formas son de WinUI; los colores, los del `#2429`.
//! * La plataforma (en tandas siguientes): el `wlr-layer-shell` que el panel
//!   necesita, sobre la pila Wayland de Rust puro que `lunarbar` ya habla.
//!   **El `ferroui-wayland` de ellos no sirve para esto**: habla xdg-shell,
//!   no tiene layer-shell y carga libwayland con `dlopen`, que un musl
//!   estatico no puede hacer.
//!
//! # Lo que NO entra, y por que importa
//!
//! FerroUI pinta por defecto con **Skia** y moldea las letras con
//! **HarfBuzz**, las dos de C++, y la primera compilacion se baja un Skia ya
//! hecho. Eso romperia las dos cosas que hacen a los lunar* lo que son: ser
//! **musl estaticos** y no depender de ninguna biblioteca del sistema. Aqui se
//! pinta con **Vello**, que lleva su propio rasterizador de CPU
//! (`vello_cpu`) y su propio motor de letras, los dos Rust puro; el camino de
//! GPU de Vello es wgpu sobre Vulkan, o sea el mismo que Helios ya recorre
//! sobre NVK.
//!
//! # Como se usa
//!
//! ```no_run
//! # use ferroui_controls::{AppBuilder, Application, ApplicationImpl, NewApplication};
//! # use ferroui_base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref};
//! # #[repr(C)]
//! # struct MiApp { base: Application }
//! # ferro_class!(MiApp: Application);
//! # ferro_impl_classes!(MiApp: FerroObjectImpl);
//! impl NewApplication for MiApp {
//!     fn new_application() -> Ref<Self> {
//!         let app = instantiate(Self { base: Application::construct() });
//!         lunui::vestir(&app.clone().upcast::<Application>(), &lunui::tecno::PALETA);
//!         app
//!     }
//! }
//! # impl ApplicationImpl for MiApp {}
//! ```
//!
//! y el constructor del programa se arma con [`constructor`], que es lo que
//! elige el pintor.

pub mod bucle;
pub mod corona;
pub mod emergente;
pub mod letras;
pub mod moldeado;
pub mod pagina;
pub mod plataforma;
pub mod portapapeles;
pub mod sistema;
pub mod superficie;
pub mod techo;
pub mod teclas;
pub mod tecno;
pub mod tema;
mod tema_alias;
pub mod ventana;

// La pila, re-exportada: un lunar* nombra `lunui` y nada mas, para que subir
// FerroUI de version sea un solo sitio. Upstream avisa de que la 0.7.0 puede
// cambiar la API, asi que esa tanda llegara.
pub use ferroui_base as base;
pub use ferroui_controls as controls;
pub use ferroui_themes_winui as winui;

use ferroui_base::styling::ThemeVariant;
use ferroui_base::Ref;
use ferroui_controls::{AppBuilder, Application, NewApplication};
use ferroui_themes_winui::WinUITheme;
use ferroui_vello::VelloApplicationExtensions;

/// Pone en una aplicacion el tema WinUI 3 y encima la paleta de LunUI que se
/// le diga ([`tecno::PALETA`] hoy).
///
/// El orden no es de gusto: el tema va a los **estilos** y la paleta a los
/// **recursos**, y la busqueda de un recurso mira los recursos de la
/// aplicacion antes que sus estilos. Al reves el tema ganaria y las ventanas
/// saldrian azul Microsoft.
///
/// Fija tambien la variante **oscura**: Eclipse no tiene aspecto claro, y
/// dejarla al gusto del sistema significaria, en una maquina sin ajustes de
/// escritorio, preguntar y quedarse con el claro.
pub fn vestir(app: &Ref<Application>, paleta: &tema::Paleta) {
    app.styles().add(WinUITheme::new().as_style());
    app.resources()
        .add_merged_dictionary(tema::diccionario(paleta));
    app.set_requested_theme_variant(Some(ThemeVariant::dark()));
}

/// El constructor de un programa de LunUI: la aplicacion `A` con el pintor de
/// Vello y las letras de Eclipse.
///
/// Las letras se montan aqui y no en [`vestir`]: el gestor de fuentes lee sus opciones
/// una sola vez, al construirse, que es antes de que la aplicacion exista.
///
/// Sin plataforma: cada binario añade la suya (`use_headless` en un test, y el
/// layer-shell nuestro en la barra), que es lo unico que cambia entre un
/// programa del escritorio y otro.
pub fn constructor<A: NewApplication>() -> AppBuilder {
    AppBuilder::configure::<A>()
        .with(letras::opciones())
        .after_setup(|_| {
            letras::registrar();
        })
        .use_text_shaping_subsystem(moldeado::registrar, "rustybuzz")
        .use_vello()
}
