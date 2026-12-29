//! El **sistema**: la plataforma de LunUI vista desde FerroUI.
//!
//! Un programa de FerroUI no crea sus ventanas a mano, se las pide a la
//! plataforma, y la plataforma es un puñado de servicios registrados en el
//! localizador: quien dibuja, quien reparte los fotogramas, quien sabe de
//! pantallas y de teclado. Esto es ese puñado para el escritorio de Eclipse,
//! con una sola forma de ventana: el **panel anclado** del
//! [`crate::plataforma`], servido como el techo del [`crate::techo`].
//!
//! Lo que hay y lo que no, a proposito:
//!
//! * **No hay `IWindowImpl`.** Una ventana de verdad (xdg-shell, decoracion de
//!   servidor) no la sirve esta plataforma, y pedirla es un panico claro en vez
//!   de una ventana a medias. Un panel se pide con [`montar`], que es la unica
//!   puerta.
//! * **El reloj de fotogramas es de fondo** (`SleepLoopRenderTimer`), asi que
//!   quien pinta es el hilo de render y no el de la interfaz. Es justo el
//!   reparto para el que esta hecha la [`Superficie`](crate::superficie):
//!   el fotograma se queda en ella y lo entrega
//!   [`Techo::presentar`](crate::techo::Techo::presentar) desde el hilo de la
//!   interfaz, que es el unico que puede tocar el `wl_surface`.

use crate::plataforma::{Borde, Error, Panel, Teclas};
use crate::techo::Techo;
use crate::ventana::{Marco, Ventana};
use ferroui_base::input::platform::{KeyGestureFormatInfo, PlatformHotkeyConfiguration};
use crate::bucle::Bucle;
use crate::portapapeles::PortapapelesDeFerroUI;
use ferroui_base::input::platform::{Clipboard, IClipboard, IClipboardImpl};
use ferroui_base::input::StandardCursorType;
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use ferroui_base::input::{IKeyboardDevice, KeyboardDevice};
use ferroui_base::platform::{
    DefaultPlatformSettings, ICursorFactory, ICursorImpl, IPlatformSettings,
};
use ferroui_base::rendering::composition::Compositor;
use ferroui_base::rendering::{IRenderLoop, IRenderTimer, RenderLoop, SleepLoopRenderTimer};
use ferroui_base::threading::Dispatcher;
use ferroui_base::FerroLocator;
use ferroui_base::Ref;
use ferroui_controls::embedding::EmbeddableControlRoot;
use ferroui_controls::platform::{ITopLevelImpl, ITrayIconImpl, IWindowImpl, IWindowingPlatform};
use ferroui_controls::AppBuilder;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

ferroui_base::ferro_thread_local! {
    /// El compositor de la plataforma, que es del hilo que la inicio.
    static COMPOSITOR: RefCell<Option<Rc<Compositor>>> = const { RefCell::new(None) };
    /// El bucle del hilo de la interfaz, que es quien hace vencer los
    /// temporizadores de FerroUI.
    static BUCLE: RefCell<Option<Rc<Bucle>>> = const { RefCell::new(None) };
}

/// La plataforma de ventanas de LunUI.
///
/// No crea nada: esta para que FerroUI tenga a quien preguntar, y para que
/// pedir lo que no servimos falle fuerte y pronto.
struct PlataformaDeVentanas;

impl IWindowingPlatform for PlataformaDeVentanas {
    /// # Panics
    /// Siempre. Las ventanas con marco son `xdg-shell`, que esta plataforma no
    /// habla; lo que sirve son paneles, con [`montar`].
    fn create_window(&self) -> Rc<dyn IWindowImpl> {
        panic!("LunUI sirve paneles anclados, no ventanas: usa lunui::sistema::montar.");
    }

    /// # Panics
    /// Siempre: un panel necesita saber a que borde se ancla y cuanto mide, y
    /// eso no cabe en esta llamada. Se pide con [`montar`].
    fn create_embeddable_top_level(&self) -> Rc<dyn ITopLevelImpl> {
        panic!("Un panel se pide con lunui::sistema::montar, que necesita borde y grosor.");
    }

    /// # Panics
    /// Siempre, como la anterior.
    fn create_embeddable_window(&self) -> Rc<dyn IWindowImpl> {
        self.create_window()
    }

    /// No hay bandeja de iconos en este escritorio: los avisos los lleva
    /// `avisos` y la barra es `lunarbar`.
    fn create_tray_icon(&self) -> Option<Rc<dyn ITrayIconImpl>> {
        None
    }

    /// En Wayland un cliente no sabe en que orden estan las ventanas, ni
    /// siquiera las suyas: eso lo decide el compositor y no lo cuenta.
    fn get_windows_z_order(&self, _windows: &[Rc<dyn IWindowImpl>], z_order: &mut [i64]) {
        z_order.fill(0);
    }
}

/// Un cursor del raton: la forma que FerroUI pide, ya en las palabras de
/// `cursor-shape-v1`.
///
/// El puntero no se pinta aqui: con `cursor-shape-v1` el cliente dice **que**
/// forma quiere (texto, mano, redimensionar) y el compositor la pinta con su
/// tema de cursores. Asi el puntero de un `lunar*` es el mismo que el del resto
/// del escritorio, y no hace falta leer un tema de cursores del disco.
pub(crate) struct Cursor(
    /// `None` es «sin puntero», que es lo que pide `StandardCursorType::None`.
    pub(crate) Option<Shape>,
);

impl ICursorImpl for Cursor {
    fn dispose(&self) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// La forma que pide un cursor de FerroUI. `None` de FerroUI es el cursor por
/// defecto, la flecha.
pub(crate) fn forma(cursor: Option<&Rc<dyn ICursorImpl>>) -> Option<Shape> {
    match cursor.and_then(|c| c.as_any().downcast_ref::<Cursor>()) {
        Some(Cursor(forma)) => *forma,
        None => Some(Shape::Default),
    }
}

/// Cada cursor de FerroUI con su forma del protocolo. Los que no tienen una
/// igual (la flecha hacia arriba) se quedan con la mas parecida.
fn forma_de(tipo: StandardCursorType) -> Option<Shape> {
    use StandardCursorType as T;
    Some(match tipo {
        T::Arrow | T::UpArrow => Shape::Default,
        T::Ibeam => Shape::Text,
        T::Wait => Shape::Wait,
        T::Cross => Shape::Crosshair,
        T::SizeWestEast => Shape::EwResize,
        T::SizeNorthSouth => Shape::NsResize,
        T::SizeAll | T::DragMove => Shape::Move,
        T::No => Shape::NotAllowed,
        T::Hand => Shape::Pointer,
        T::AppStarting => Shape::Progress,
        T::Help => Shape::Help,
        T::TopSide => Shape::NResize,
        T::BottomSide => Shape::SResize,
        T::LeftSide => Shape::WResize,
        T::RightSide => Shape::EResize,
        T::TopLeftCorner => Shape::NwResize,
        T::TopRightCorner => Shape::NeResize,
        T::BottomLeftCorner => Shape::SwResize,
        T::BottomRightCorner => Shape::SeResize,
        T::DragCopy => Shape::Copy,
        T::DragLink => Shape::Alias,
        T::None => return None,
    })
}

/// La fabrica de cursores de la plataforma.
struct Cursores;

impl ICursorFactory for Cursores {
    fn get_cursor(&self, tipo: StandardCursorType) -> Rc<dyn ICursorImpl> {
        Rc::new(Cursor(forma_de(tipo)))
    }
}

/// Como se arranca la plataforma.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opciones {
    /// Fotogramas por segundo del reloj de dibujo. 60 por defecto.
    pub fps: i32,
}

impl Default for Opciones {
    fn default() -> Self {
        Self { fps: 60 }
    }
}

/// Lo que una ventana o un menu de LunUI ofrece a FerroUI como rasgo opcional:
/// hoy el portapapeles, que es por donde lo pide un `TextBox`.
pub(crate) fn rasgo(tipo: std::any::TypeId) -> Option<Rc<dyn std::any::Any>> {
    if tipo == std::any::TypeId::of::<dyn IClipboard>() {
        use ferroui_base::LocatorExtensions;
        let portapapeles = FerroLocator::current().get_service::<dyn IClipboard>()?;
        return Some(Rc::new(portapapeles));
    }
    None
}

/// El bucle del hilo de la interfaz, o `None` si la plataforma no se ha
/// iniciado.
pub fn bucle() -> Option<Rc<Bucle>> {
    BUCLE.with(|bucle| bucle.borrow().clone())
}

/// El compositor de la plataforma de este hilo, o `None` si no se ha iniciado.
pub fn compositor() -> Option<Rc<Compositor>> {
    COMPOSITOR.with(|compositor| compositor.borrow().clone())
}

/// Registra los servicios de la plataforma. La llama el constructor, no se
/// llama a mano.
fn iniciar(opciones: Opciones) {
    let reloj: Arc<dyn IRenderTimer> = Arc::new(SleepLoopRenderTimer::new(opciones.fps));
    let reparto: Arc<dyn IRenderLoop> = RenderLoop::from_timer(reloj);
    let teclado: Rc<dyn IKeyboardDevice> = KeyboardDevice::new();
    let plataforma: Rc<dyn IWindowingPlatform> = Rc::new(PlataformaDeVentanas);

    FerroLocator::current_mutable()
        .bind::<dyn ICursorFactory>()
        .to_constant(Rc::new(Cursores) as Rc<dyn ICursorFactory>)
        .bind::<dyn IPlatformSettings>()
        .to_singleton::<DefaultPlatformSettings>(|instancia| instancia)
        .bind::<dyn IKeyboardDevice>()
        .to_constant(teclado)
        .bind::<Arc<dyn IRenderLoop>>()
        .to_constant(Rc::new(reparto))
        .bind::<dyn IWindowingPlatform>()
        .to_constant(plataforma)
        // Los atajos del sistema (copiar, pegar, ir a la palabra siguiente) y
        // como se escriben los nombres de las teclas. Sin esto un campo de
        // texto se cae al construirse, porque los pide al nacer.
        .bind_to_self_singleton::<PlatformHotkeyConfiguration>()
        .bind_to_self(Rc::new(KeyGestureFormatInfo::new(
            Some(std::collections::HashMap::new()),
            // En Linux la tecla de «comando» es la de Windows, y los nombres
            // son los de siempre.
            "Super",
            "Ctrl",
            "Alt",
            "Shift",
        )));

    // El bucle va antes que nada que pueda poner un temporizador. Sin el, los
    // de FerroUI (el submenu que se abre al rato, el cursor que parpadea) no
    // vencerian nunca: el bucle de FerroUI duerme sin mirar Wayland, y el de
    // un panel mira Wayland sin saber de temporizadores.
    let bucle = Rc::new(Bucle::new().expect("un tubo para despertar el hilo de la interfaz"));
    Dispatcher::initialize_ui_thread_dispatcher(bucle.clone());
    BUCLE.with(|slot| *slot.borrow_mut() = Some(bucle));

    // El portapapeles: FerroUI lo pide como servicio y como rasgo de la
    // ventana ([`rasgo`]). La mitad de Wayland vive en cada concha.
    let portapapeles: Rc<dyn IClipboardImpl> = Rc::new(PortapapelesDeFerroUI);
    let envoltorio: Rc<dyn IClipboard> = Clipboard::new(portapapeles.clone());
    FerroLocator::current_mutable()
        .bind::<dyn IClipboardImpl>()
        .to_constant(portapapeles)
        .bind::<dyn IClipboard>()
        .to_constant(envoltorio);

    let compositor = Compositor::new(None, false);
    COMPOSITOR.with(|slot| *slot.borrow_mut() = Some(compositor));
}

/// El panel con el arbol de FerroUI montado encima.
pub struct PanelMontado {
    /// La raiz del arbol visual: a su `content` se le cuelgan los controles.
    pub raiz: Ref<EmbeddableControlRoot>,
    techo: Rc<Techo>,
}

impl PanelMontado {
    /// El techo, por si hace falta el panel de debajo.
    pub fn techo(&self) -> &Rc<Techo> {
        &self.techo
    }

    /// Una vuelta del bucle del programa: atiende al compositor, reparte lo
    /// que haya hecho el raton, deja que FerroUI haga su trabajo y entrega el
    /// fotograma si hay uno.
    ///
    /// Es lo que un `lunar*` llama en su bucle, y el orden importa: primero se
    /// escucha, despues se reparte (fuera de la cola de Wayland, que no admite
    /// reentradas), y pintar es lo ultimo.
    ///
    /// Con `bloquear` la espera del compositor duerme hasta que haya algo, que
    /// es lo que quiere una barra; sin el, da una vuelta y vuelve.
    pub fn atender(&self, bloquear: bool) -> Result<bool, Error> {
        match (bloquear, bucle()) {
            (true, Some(bucle)) => self.techo.panel().borrow_mut().esperar(&bucle, None)?,
            _ => self.techo.panel().borrow_mut().bombear(bloquear)?,
        }
        let eventos = self.techo.panel().borrow_mut().eventos_del_puntero();
        self.techo.repartir_entrada(&eventos);
        let teclas = self.techo.panel().borrow_mut().eventos_de_teclas();
        self.techo.repartir_teclas(&teclas);
        // Los menus, despues del panel: un clic en la barra puede haber
        // cerrado uno, y lo que el raton hizo encima de el ya no cuenta.
        for emergente in self.techo.emergentes() {
            emergente.atender();
        }
        if let Some(bucle) = bucle() {
            bucle.atender();
        }
        Dispatcher::ui_thread().run_jobs(None);
        self.presentar()
    }

    /// Entrega al compositor el ultimo fotograma pintado del panel y de cada
    /// menu, si hay alguno. Devuelve si habia algo que entregar.
    pub fn presentar(&self) -> Result<bool, Error> {
        let mut algo = self.techo.presentar()?;
        for emergente in self.techo.emergentes() {
            algo |= emergente.presentar()?;
        }
        Ok(algo)
    }
}

/// Abre un panel anclado y le monta encima una raiz de FerroUI.
///
/// Es la unica forma de pedir una ventana a esta plataforma. El grosor va en
/// pixeles logicos, que es en los que piensa FerroUI, y el panel se abre ya
/// configurado por el compositor.
pub fn montar(nombre: &str, borde: Borde, grosor: u32) -> Result<PanelMontado, Error> {
    montar_con(nombre, borde, grosor, Teclas::No)
}

/// Como [`montar`], diciendo ademas si el panel quiere teclado.
///
/// Una barra no lo quiere, porque le robaria las teclas a la ventana en la que
/// se estaba escribiendo; un cajetin como el de `lunarrun` no sirve sin el.
pub fn montar_con(
    nombre: &str,
    borde: Borde,
    grosor: u32,
    teclas: Teclas,
) -> Result<PanelMontado, Error> {
    let panel = Panel::abrir_con(nombre, borde, grosor, teclas)?;
    let techo = Techo::new(panel, compositor());
    let concha: Rc<RefCell<dyn crate::techo::Concha>> = techo.concha().clone();
    crate::portapapeles::usar(Rc::downgrade(&concha));
    let raiz = EmbeddableControlRoot::with_impl(techo.clone());
    raiz.prepare();
    // Sin esto el arbol esta montado y medido pero **nadie lo dibuja**: el que
    // reparte fotogramas es el contexto de medios, y una raiz no se apunta
    // sola. En una ventana normal lo hace `show`, que un panel no tiene.
    raiz.start_rendering();
    Ok(PanelMontado { raiz, techo })
}

/// El `use_lunar` del constructor de la aplicacion.
pub trait ConstructorDeLunUI {
    /// Usa la plataforma de LunUI: sus servicios y el reloj de dibujo.
    fn use_lunar(&self, opciones: Opciones) -> AppBuilder;
}

impl ConstructorDeLunUI for AppBuilder {
    fn use_lunar(&self, opciones: Opciones) -> AppBuilder {
        self.use_standard_runtime_platform_subsystem()
            .use_windowing_subsystem(move || iniciar(opciones), "LunUI")
    }
}

/// La ventana con el arbol de FerroUI montado encima.
///
/// Es la hermana de [`PanelMontado`] y se usa igual: se le cuelga el contenido
/// a `raiz` y se llama a `atender` en el bucle del programa. Lo que cambia es
/// lo que hay debajo, y por eso [`VentanaMontada::ventana`] da la ventana: el
/// titulo, el marco, la cruz y la pantalla completa son suyos y no de un panel.
pub struct VentanaMontada {
    /// La raiz del arbol visual: a su `content` se le cuelgan los controles.
    pub raiz: Ref<EmbeddableControlRoot>,
    techo: Rc<Techo<Ventana>>,
}

impl VentanaMontada {
    /// El techo, por si hace falta la ventana de debajo.
    pub fn techo(&self) -> &Rc<Techo<Ventana>> {
        &self.techo
    }

    /// La ventana de debajo: el titulo, el marco, si esta activa y si han
    /// pedido cerrarla.
    pub fn ventana(&self) -> &Rc<RefCell<Ventana>> {
        self.techo.concha()
    }

    /// Una vuelta del bucle del programa, igual que la del panel: atiende al
    /// compositor, reparte raton y teclas, deja trabajar a FerroUI y entrega el
    /// fotograma si hay uno.
    ///
    /// El orden importa por lo mismo: primero se escucha, despues se reparte
    /// (fuera de la cola de Wayland, que no admite reentradas) y pintar es lo
    /// ultimo.
    pub fn atender(&self, bloquear: bool) -> Result<bool, Error> {
        match (bloquear, bucle()) {
            (true, Some(bucle)) => self.techo.concha().borrow_mut().esperar(&bucle, None)?,
            _ => self.techo.concha().borrow_mut().bombear(bloquear)?,
        }
        let eventos = self.techo.concha().borrow_mut().eventos_del_puntero();
        self.techo.repartir_entrada(&eventos);
        let teclas = self.techo.concha().borrow_mut().eventos_de_teclas();
        self.techo.repartir_teclas(&teclas);
        if let Some(bucle) = bucle() {
            bucle.atender();
        }
        Dispatcher::ui_thread().run_jobs(None);
        self.presentar()
    }

    /// Entrega al compositor el ultimo fotograma pintado, si hay alguno.
    pub fn presentar(&self) -> Result<bool, Error> {
        self.techo.presentar()
    }

    /// Si el compositor ha pedido cerrar la ventana (la cruz, o `Alt+F4`).
    pub fn cerrada(&self) -> bool {
        self.techo.concha().borrow().cerrada()
    }
}

/// Abre una ventana de escritorio y le monta encima una raiz de FerroUI.
///
/// La hermana de [`montar`] para las ventanas con marco. `ancho` y `alto` van
/// en pixeles logicos, que son en los que piensa FerroUI, y son una peticion:
/// el compositor puede dar otra medida, y un compositor de mosaico la da
/// siempre.
pub fn montar_ventana(titulo: &str, ancho: u32, alto: u32) -> Result<VentanaMontada, Error> {
    montar_ventana_con(titulo, titulo, ancho, alto, Marco::DelServidor)
}

/// Como [`montar_ventana`], diciendo ademas el `app_id` del programa y quien
/// pinta el marco.
pub fn montar_ventana_con(
    titulo: &str,
    id_app: &str,
    ancho: u32,
    alto: u32,
    marco: Marco,
) -> Result<VentanaMontada, Error> {
    let ventana = Ventana::abrir_con(titulo, id_app, ancho, alto, marco)?;
    let techo = Techo::new(ventana, compositor());
    let concha: Rc<RefCell<dyn crate::techo::Concha>> = techo.concha().clone();
    crate::portapapeles::usar(Rc::downgrade(&concha));
    let raiz = EmbeddableControlRoot::with_impl(techo.clone());
    raiz.prepare();
    // Igual que en el panel: sin esto el arbol esta montado y medido pero
    // **nadie lo dibuja**, porque una raiz no se apunta sola al reparto de
    // fotogramas. En una ventana de FerroUI lo haria `show`, que esta no tiene
    // porque quien la enseña es el compositor.
    raiz.start_rendering();
    Ok(VentanaMontada { raiz, techo })
}
