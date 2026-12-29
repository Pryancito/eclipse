//! Los **menus emergentes** (`IPopupImpl`): un menu, un desplegable o un aviso
//! que sale de un panel como superficie propia de Wayland, `xdg_popup`.
//!
//! Sin esto FerroUI pinta los menus **dentro** del panel, en su capa de
//! superposicion, y un menu que sale de una barra de 32 pixeles de alto no
//! tiene donde caer: se corta en el borde. Con un `xdg_popup` el menu es otra
//! superficie, el compositor la pone donde quepa (le da la vuelta si se sale de
//! la pantalla), y un submenu cuelga del menu igual que el menu del panel.
//!
//! Tres cosas que conviene saber antes de tocar esto:
//!
//! * **El cliente no sabe donde esta.** En Wayland no hay coordenadas de
//!   pantalla: el menu pide «debajo de este boton» con un `xdg_positioner` y el
//!   compositor contesta donde lo ha puesto, **relativo al padre**. FerroUI
//!   razona en coordenadas de pantalla, asi que aqui la «pantalla» es la del
//!   panel: el panel esta en (0, 0) y cada menu suma lo que el compositor dijo.
//! * **Un menu no se puede pintar antes de que el compositor lo configure.**
//!   Mandar un buffer antes es un error de protocolo y corta la conexion.
//! * **Los menus se cierran de arriba abajo.** Cerrar un menu con un submenu
//!   abierto tambien es un error de protocolo; `Panel::cerrar_emergente`
//!   cierra los hijos primero.

use crate::plataforma::{Colocacion, Configuracion, IdEmergente, Padre, Puntero};
use crate::superficie::Superficie;
use crate::techo::{traducir_puntero, Concha};
use ferroui_base::input::raw::IRawInputEventArgs;
use ferroui_base::input::{
    IInputDevice, IInputRoot, MouseDevice, Pointer, PointerType, RawInputModifiers,
};
use ferroui_base::platform::surfaces::IPlatformRenderSurface;
use ferroui_base::platform::{ICursorImpl, IOptionalFeatureProvider, PlatformThemeVariant};
use ferroui_base::reactive::IDisposable;
use ferroui_base::rendering::composition::Compositor;
use ferroui_base::{PixelPoint, Point, Rect, Size};
use ferroui_controls::platform::{IPlatformHandle, IPopupImpl, ITopLevelImpl, IWindowBaseImpl};
use ferroui_controls::primitives::popup_positioning::{
    IPopupPositioner, PopupAnchor, PopupGravity, PopupPositionerConstraintAdjustment,
    PopupPositionerParameters,
};
use ferroui_controls::{
    AcrylicPlatformCompensationLevels, WindowResizeReason, WindowTransparencyLevel,
};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_positioner::{
    Anchor, ConstraintAdjustment, Gravity,
};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Instant;

/// Los menus abiertos de un panel, para que el bucle del programa les reparta
/// el raton y entregue sus fotogramas. Se guardan debiles: el que manda sobre
/// la vida de un menu es FerroUI.
pub(crate) type Registro<C> = Rc<RefCell<Vec<Weak<Emergente<C>>>>>;

/// Lo que un menu necesita de quien lo abre, el panel u otro menu.
pub(crate) trait PadreDeEmergente {
    /// El padre en el protocolo, o `None` si todavia no esta en pantalla (un
    /// menu cuyo propio padre no ha salido aun no puede abrir un submenu).
    fn padre(&self) -> Option<Padre>;
    /// Donde esta, en la «pantalla» del panel.
    fn posicion(&self) -> PixelPoint;
    /// Donde empieza su geometria dentro de su buffer: la sombra de arriba y la
    /// de la izquierda. El ancla de un submenu se cuenta desde ahi.
    fn origen(&self) -> (i32, i32);
    /// Lo que mide su geometria, para que el ancla no se salga de ella.
    fn geometria(&self) -> (i32, i32);
    fn escala(&self) -> f64;
}

/// Declara el par de metodos de un aviso de la plataforma: el que lo lee y el
/// que lo pone. Es la misma macro que la del techo.
macro_rules! aviso {
    ($campo:ident, $lee:ident, $pon:ident, $tipo:ty) => {
        fn $lee(&self) -> Option<Rc<$tipo>> {
            self.$campo.borrow().clone()
        }

        fn $pon(&self, valor: Option<Rc<$tipo>>) {
            *self.$campo.borrow_mut() = valor;
        }
    };
}

type Aviso<T> = RefCell<Option<Rc<T>>>;

/// Un menu de FerroUI sobre un `xdg_popup`.
pub struct Emergente<C: Concha> {
    this: Weak<Emergente<C>>,
    panel: Rc<RefCell<C>>,
    padre: Rc<dyn PadreDeEmergente>,
    registro: Registro<C>,
    compositor: Option<Rc<Compositor>>,
    superficie: Arc<Superficie>,
    /// El menu en el protocolo, mientras este a la vista.
    id: Cell<Option<IdEmergente>>,
    /// Lo ultimo que FerroUI pidio. Se guarda porque FerroUI coloca el menu
    /// **antes** de enseñarlo, y es al enseñarlo cuando se abre el `xdg_popup`.
    colocacion: Cell<Option<Colocacion>>,
    /// Lo ultimo que el compositor contesto y ya se le conto a FerroUI.
    visto: Cell<Option<Configuracion>>,
    posicion: Cell<PixelPoint>,
    entrada: Aviso<dyn Fn(Rc<dyn IRawInputEventArgs>)>,
    pintado: Aviso<dyn Fn(Rect)>,
    redimension: Aviso<dyn Fn(Size, WindowResizeReason)>,
    escala_cambiada: Aviso<dyn Fn(f64)>,
    transparencia_cambiada: Aviso<dyn Fn(WindowTransparencyLevel)>,
    cerrado: Aviso<dyn Fn()>,
    foco_perdido: Aviso<dyn Fn()>,
    posicion_cambiada: Aviso<dyn Fn(PixelPoint)>,
    activado: Aviso<dyn Fn()>,
    desactivado: Aviso<dyn Fn()>,
    raiz: Aviso<dyn IInputRoot>,
    /// Cada menu tiene su raton, como cada ventana: la captura y la cuenta de
    /// clics son de la superficie.
    raton: Rc<MouseDevice>,
    empezo: Instant,
    soltado: Cell<bool>,
}

impl<C: Concha + 'static> Emergente<C> {
    pub(crate) fn new(
        panel: Rc<RefCell<C>>,
        padre: Rc<dyn PadreDeEmergente>,
        registro: Registro<C>,
        compositor: Option<Rc<Compositor>>,
    ) -> Rc<Emergente<C>> {
        let escala = padre.escala();
        let emergente = Rc::new_cyclic(|this| Emergente {
            this: this.clone(),
            panel,
            padre,
            registro: registro.clone(),
            compositor,
            superficie: Superficie::new(Size::new(1.0, 1.0), escala),
            id: Cell::new(None),
            colocacion: Cell::new(None),
            visto: Cell::new(None),
            posicion: Cell::new(PixelPoint::default()),
            entrada: RefCell::new(None),
            pintado: RefCell::new(None),
            redimension: RefCell::new(None),
            escala_cambiada: RefCell::new(None),
            transparencia_cambiada: RefCell::new(None),
            cerrado: RefCell::new(None),
            foco_perdido: RefCell::new(None),
            posicion_cambiada: RefCell::new(None),
            activado: RefCell::new(None),
            desactivado: RefCell::new(None),
            raiz: RefCell::new(None),
            raton: MouseDevice::with_pointer(Pointer::new(
                Pointer::get_next_free_id(),
                PointerType::Mouse,
                true,
            )),
            empezo: Instant::now(),
            soltado: Cell::new(false),
        });
        registro.borrow_mut().push(emergente.this.clone());
        emergente
    }

    /// Si el menu esta a la vista.
    pub fn visible(&self) -> bool {
        self.id.get().is_some()
    }

    /// Donde lo puso el compositor, relativo a su padre, cuando ya lo ha dicho
    /// y se le ha contado a FerroUI. Hasta entonces el menu esta abierto pero
    /// no se ve.
    pub fn configuracion(&self) -> Option<Configuracion> {
        self.visto.get()
    }

    /// El menu en el protocolo, para un test que quiera mirar el panel.
    pub fn id(&self) -> Option<IdEmergente> {
        self.id.get()
    }

    /// La superficie donde se pinta.
    pub fn superficie(&self) -> &Arc<Superficie> {
        &self.superficie
    }

    /// Una vuelta del menu dentro del bucle del panel: lo que el compositor
    /// haya dicho de el, y lo que el raton haya hecho encima.
    ///
    /// Se llama **despues** de bombear la cola, nunca dentro: atender un clic
    /// puede cerrar el menu, y cerrar un `xdg_popup` en mitad del reparto de su
    /// propio evento es como se entra en un prestamo doble.
    pub(crate) fn atender(&self) {
        let Some(id) = self.id.get() else {
            return;
        };
        if self.panel.borrow().emergente_terminado(id) {
            // El compositor lo ha cerrado (un clic fuera). Despues de
            // `popup_done` el objeto ya no sirve: el menu se suelta entero, y
            // al soltarse avisa a FerroUI de que se ha cerrado.
            self.dispose();
            return;
        }
        let configuracion = self.panel.borrow().configuracion_del_emergente(id);
        if configuracion.is_some() && configuracion != self.visto.get() {
            self.visto.set(configuracion);
            self.actualizar_posicion();
            // El primer fotograma solo se puede mandar ahora: se pide entero.
            self.repintar();
        }
        let eventos = self.panel.borrow_mut().eventos_del_emergente(id);
        if !eventos.is_empty() {
            self.repartir_entrada(&eventos);
        }
    }

    /// Entrega al compositor el ultimo fotograma pintado, si hay alguno y el
    /// compositor ya ha dicho donde va el menu.
    pub(crate) fn presentar(&self) -> Result<bool, crate::plataforma::Error> {
        let (Some(id), Some(_)) = (self.id.get(), self.visto.get()) else {
            return Ok(false);
        };
        let Some(fotograma) = self.superficie.tomar_fotograma() else {
            return Ok(false);
        };
        self.panel
            .borrow_mut()
            .pintar_emergente(id, &mut |lienzo, ancho, alto| {
                copiar(lienzo, ancho, alto, &fotograma);
            })?;
        Ok(true)
    }

    fn repintar(&self) {
        let medida = self.superficie.medida_logica();
        // Se suelta el prestamo antes de llamar: el aviso puede cambiarse a si mismo.
        let pintado = self.pintado.borrow().clone();
        if let Some(pintado) = pintado {
            pintado(Rect::new(0.0, 0.0, medida.width, medida.height));
        }
    }

    fn repartir_entrada(&self, eventos: &[Puntero]) {
        let (Some(raiz), Some(entrada)) =
            (self.raiz.borrow().clone(), self.entrada.borrow().clone())
        else {
            return;
        };
        let device: Rc<dyn IInputDevice> = self.raton.clone();
        let tiempo = self.empezo.elapsed().as_millis() as u64;
        for evento in eventos {
            entrada(traducir_puntero(
                *evento,
                &device,
                tiempo,
                &raiz,
                RawInputModifiers::NONE,
            ));
        }
    }

    /// Donde ha quedado el menu en la «pantalla» del panel: la posicion del
    /// padre, mas donde empieza su geometria, mas lo que el compositor dijo,
    /// menos la sombra propia (la posicion de FerroUI es la del buffer).
    fn actualizar_posicion(&self) {
        let Some(configuracion) = self.visto.get() else {
            return;
        };
        let padre = self.padre.posicion();
        let (padre_x, padre_y) = self.padre.origen();
        let (propio_x, propio_y) = self.origen();
        // Lo del compositor viene en pixeles logicos y la posicion de FerroUI
        // va en pixeles de verdad.
        let escala = self.superficie.escala();
        let posicion = PixelPoint::new(
            padre.x + (f64::from(padre_x + configuracion.x - propio_x) * escala).round() as i32,
            padre.y + (f64::from(padre_y + configuracion.y - propio_y) * escala).round() as i32,
        );
        if self.posicion.replace(posicion) != posicion {
            // Se suelta el prestamo antes de llamar: el aviso puede cambiarse a si mismo.
            let cambiada = self.posicion_cambiada.borrow().clone();
            if let Some(cambiada) = cambiada {
                cambiada(posicion);
            }
        }
    }

    fn ocultar(&self) {
        if let Some(id) = self.id.take() {
            self.panel.borrow_mut().cerrar_emergente(id);
        }
        self.visto.set(None);
    }

    /// Lo que FerroUI pide, en las palabras del protocolo.
    fn colocar(&self, parametros: &PopupPositionerParameters) {
        let colocacion = colocacion(parametros, self.padre.origen(), self.padre.geometria());
        self.colocacion.set(Some(colocacion));
        // FerroUI da la medida al colocar, y la pinta ya: el compositor puede
        // tardar en contestar, y el primer fotograma tiene que estar listo.
        let medida = parametros.size;
        if medida.width > 0.0 && medida.height > 0.0 && medida != self.superficie.medida_logica() {
            self.superficie.set_medida_logica(medida);
            // Se suelta el prestamo antes de llamar: el aviso puede cambiarse a si mismo.
            let redimension = self.redimension.borrow().clone();
            if let Some(redimension) = redimension {
                redimension(medida, WindowResizeReason::Layout);
            }
        }
        if let Some(id) = self.id.get() {
            // Si el panel no puede, el menu se queda donde estaba, que es
            // mejor que cerrarlo; el fallo de verdad (la conexion caida) lo
            // vera el siguiente bombeo.
            let _ = self.panel.borrow_mut().recolocar_emergente(id, colocacion);
        }
    }
}

impl<C: Concha + 'static> PadreDeEmergente for Emergente<C> {
    fn padre(&self) -> Option<Padre> {
        self.id.get().map(Padre::Emergente)
    }

    fn posicion(&self) -> PixelPoint {
        self.posicion.get()
    }

    fn origen(&self) -> (i32, i32) {
        self.colocacion
            .get()
            .map(|c| (c.sombra.0, c.sombra.1))
            .unwrap_or_default()
    }

    fn geometria(&self) -> (i32, i32) {
        self.colocacion
            .get()
            .map(|c| (c.ancho, c.alto))
            .unwrap_or((1, 1))
    }

    fn escala(&self) -> f64 {
        self.superficie.escala()
    }
}

/// Copia un fotograma al buffer de Wayland, fila a fila: el paso del que pinta
/// no tiene por que ser el del buffer.
pub(crate) fn copiar(
    lienzo: &mut [u8],
    ancho: u32,
    alto: u32,
    fotograma: &crate::superficie::Fotograma,
) {
    let paso_destino = ancho as usize * 4;
    let paso_origen = fotograma.paso as usize;
    let filas = (alto as usize).min(fotograma.medida.height.max(0) as usize);
    let bytes = paso_destino.min(paso_origen);
    for fila in 0..filas {
        let destino = fila * paso_destino;
        let origen = fila * paso_origen;
        lienzo[destino..destino + bytes]
            .copy_from_slice(&fotograma.pixeles[origen..origen + bytes]);
    }
}

/// Traduce lo que pide FerroUI a una [`Colocacion`].
///
/// `origen` y `geometria` son los del padre: FerroUI da el ancla en el buffer
/// del padre, y el protocolo la quiere en su geometria, que empieza despues de
/// la sombra. Y la quiere **dentro**: un ancla que se sale es un error fatal,
/// asi que se recorta.
pub(crate) fn colocacion(
    parametros: &PopupPositionerParameters,
    origen: (i32, i32),
    geometria: (i32, i32),
) -> Colocacion {
    let sombra = parametros.deflate;
    let medida = parametros.size.deflate(sombra);
    let ancla = parametros.anchor_rectangle;
    let (geo_ancho, geo_alto) = (geometria.0.max(1), geometria.1.max(1));
    let x0 = (ancla.x.round() as i32 - origen.0).clamp(0, geo_ancho - 1);
    let y0 = (ancla.y.round() as i32 - origen.1).clamp(0, geo_alto - 1);
    let x1 = (ancla.x.round() as i32 - origen.0 + (ancla.width.round() as i32).max(1))
        .clamp(x0 + 1, geo_ancho);
    let y1 = (ancla.y.round() as i32 - origen.1 + (ancla.height.round() as i32).max(1))
        .clamp(y0 + 1, geo_alto);
    Colocacion {
        ancho: (medida.width.ceil() as i32).max(1),
        alto: (medida.height.ceil() as i32).max(1),
        ancla: (x0, y0, x1 - x0, y1 - y0),
        borde: ancla_de(parametros.anchor()),
        gravedad: gravedad_de(parametros.gravity()),
        ajuste: ajuste_de(parametros.constraint_adjustment),
        desplazamiento: (
            parametros.offset.x.round() as i32,
            parametros.offset.y.round() as i32,
        ),
        sombra: (
            sombra.left.round() as i32,
            sombra.top.round() as i32,
            sombra.right.round() as i32,
            sombra.bottom.round() as i32,
        ),
    }
}

/// FerroUI cuenta los bordes con bits (arriba 1, abajo 2, izquierda 4,
/// derecha 8) y el protocolo con un numero por caso. Una combinacion que no es
/// ni borde ni esquina (arriba y abajo a la vez) no existe en el protocolo: se
/// queda en el centro, que es mejor que cortar la conexion.
fn ancla_de(a: PopupAnchor) -> Anchor {
    match a {
        a if a == PopupAnchor::TOP => Anchor::Top,
        a if a == PopupAnchor::BOTTOM => Anchor::Bottom,
        a if a == PopupAnchor::LEFT => Anchor::Left,
        a if a == PopupAnchor::RIGHT => Anchor::Right,
        a if a == PopupAnchor::TOP_LEFT => Anchor::TopLeft,
        a if a == PopupAnchor::TOP_RIGHT => Anchor::TopRight,
        a if a == PopupAnchor::BOTTOM_LEFT => Anchor::BottomLeft,
        a if a == PopupAnchor::BOTTOM_RIGHT => Anchor::BottomRight,
        _ => Anchor::None,
    }
}

/// Como [`ancla_de`], para hacia donde crece el menu.
fn gravedad_de(g: PopupGravity) -> Gravity {
    match g {
        g if g == PopupGravity::TOP => Gravity::Top,
        g if g == PopupGravity::BOTTOM => Gravity::Bottom,
        g if g == PopupGravity::LEFT => Gravity::Left,
        g if g == PopupGravity::RIGHT => Gravity::Right,
        g if g == PopupGravity::TOP_LEFT => Gravity::TopLeft,
        g if g == PopupGravity::TOP_RIGHT => Gravity::TopRight,
        g if g == PopupGravity::BOTTOM_LEFT => Gravity::BottomLeft,
        g if g == PopupGravity::BOTTOM_RIGHT => Gravity::BottomRight,
        _ => Gravity::None,
    }
}

/// Bit a bit, y no copiando el numero: hoy coinciden, pero nadie lo promete.
fn ajuste_de(a: PopupPositionerConstraintAdjustment) -> ConstraintAdjustment {
    let pares = [
        (
            PopupPositionerConstraintAdjustment::SLIDE_X,
            ConstraintAdjustment::SlideX,
        ),
        (
            PopupPositionerConstraintAdjustment::SLIDE_Y,
            ConstraintAdjustment::SlideY,
        ),
        (
            PopupPositionerConstraintAdjustment::FLIP_X,
            ConstraintAdjustment::FlipX,
        ),
        (
            PopupPositionerConstraintAdjustment::FLIP_Y,
            ConstraintAdjustment::FlipY,
        ),
        (
            PopupPositionerConstraintAdjustment::RESIZE_X,
            ConstraintAdjustment::ResizeX,
        ),
        (
            PopupPositionerConstraintAdjustment::RESIZE_Y,
            ConstraintAdjustment::ResizeY,
        ),
    ];
    pares
        .into_iter()
        .filter(|(de, _)| a.contains(*de))
        .fold(ConstraintAdjustment::None, |todo, (_, a)| todo | a)
}

impl<C: Concha + 'static> ITopLevelImpl for Emergente<C> {
    fn desktop_scaling(&self) -> f64 {
        self.superficie.escala()
    }

    fn handle(&self) -> Option<Rc<dyn IPlatformHandle>> {
        None
    }

    fn client_size(&self) -> Size {
        self.superficie.medida_logica()
    }

    fn render_scaling(&self) -> f64 {
        self.superficie.escala()
    }

    fn surfaces(&self) -> Vec<Arc<dyn IPlatformRenderSurface>> {
        vec![self.superficie.clone()]
    }

    fn compositor(&self) -> Option<Rc<Compositor>> {
        self.compositor.clone()
    }

    aviso!(
        entrada,
        input,
        set_input,
        dyn Fn(Rc<dyn IRawInputEventArgs>)
    );
    aviso!(pintado, paint, set_paint, dyn Fn(Rect));
    aviso!(
        redimension,
        resized,
        set_resized,
        dyn Fn(Size, WindowResizeReason)
    );
    aviso!(
        escala_cambiada,
        scaling_changed,
        set_scaling_changed,
        dyn Fn(f64)
    );
    aviso!(
        transparencia_cambiada,
        transparency_level_changed,
        set_transparency_level_changed,
        dyn Fn(WindowTransparencyLevel)
    );
    aviso!(cerrado, closed, set_closed, dyn Fn());
    aviso!(foco_perdido, lost_focus, set_lost_focus, dyn Fn());

    fn set_input_root(&self, raiz: Rc<dyn IInputRoot>) {
        *self.raiz.borrow_mut() = Some(raiz);
    }

    fn point_to_client(&self, punto: PixelPoint) -> Point {
        let escala = self.desktop_scaling();
        let origen = self.posicion.get();
        Point::new(
            f64::from(punto.x - origen.x) / escala,
            f64::from(punto.y - origen.y) / escala,
        )
    }

    fn point_to_screen(&self, punto: Point) -> PixelPoint {
        let escala = self.desktop_scaling();
        let origen = self.posicion.get();
        PixelPoint::new(
            origen.x + (punto.x * escala) as i32,
            origen.y + (punto.y * escala) as i32,
        )
    }

    fn set_cursor(&self, cursor: Option<Rc<dyn ICursorImpl>>) {
        if let Some(id) = self.id.get() {
            self.panel
                .borrow_mut()
                .poner_forma(Some(id), crate::sistema::forma(cursor.as_ref()));
        }
    }

    /// Un submenu cuelga de este menu, no del panel.
    fn create_popup(&self) -> Option<Rc<dyn IPopupImpl>> {
        let padre: Rc<dyn PadreDeEmergente> = self.this.upgrade()?;
        Some(Emergente::new(
            self.panel.clone(),
            padre,
            self.registro.clone(),
            self.compositor.clone(),
        ))
    }

    fn set_transparency_level_hint(&self, _niveles: &[WindowTransparencyLevel]) {}

    /// El buffer lleva alfa: la sombra y las esquinas del menu se mezclan con
    /// lo que haya detras.
    fn transparency_level(&self) -> WindowTransparencyLevel {
        WindowTransparencyLevel::transparent()
    }

    fn acrylic_compensation_levels(&self) -> AcrylicPlatformCompensationLevels {
        AcrylicPlatformCompensationLevels::new(1.0, 0.0, 0.0)
    }

    fn set_frame_theme_variant(&self, _variante: Option<PlatformThemeVariant>) {}

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_window_base_impl(&self) -> Option<&dyn IWindowBaseImpl> {
        Some(self)
    }

    fn as_popup_impl(&self) -> Option<&dyn IPopupImpl> {
        Some(self)
    }
}

impl<C: Concha + 'static> IWindowBaseImpl for Emergente<C> {
    fn frame_size(&self) -> Option<Size> {
        None
    }

    /// Abre el `xdg_popup` con lo ultimo que FerroUI pidio al colocarlo.
    ///
    /// Si el padre todavia no esta en pantalla, o FerroUI aun no lo ha
    /// colocado, no se abre: un menu sin sitio es un error de protocolo, y es
    /// mejor un menu que no sale que un programa que se cae.
    fn show(&self, _activar: bool, _dialogo: bool) {
        if self.id.get().is_some() || self.soltado.get() {
            return;
        }
        let (Some(padre), Some(colocacion)) = (self.padre.padre(), self.colocacion.get()) else {
            return;
        };
        // Agarrar es lo que hace que un clic fuera cierre el menu. Solo el
        // primero de la cadena: un submenu ya esta dentro del agarre de su
        // padre.
        let agarrar = padre == Padre::Panel;
        match self
            .panel
            .borrow_mut()
            .abrir_emergente(padre, colocacion, agarrar)
        {
            Ok(id) => self.id.set(Some(id)),
            Err(error) => eprintln!("lunui: no se pudo abrir el menu: {error}"),
        }
    }

    fn hide(&self) {
        self.ocultar();
    }

    fn position(&self) -> PixelPoint {
        self.posicion.get()
    }

    aviso!(
        posicion_cambiada,
        position_changed,
        set_position_changed,
        dyn Fn(PixelPoint)
    );

    fn activate(&self) {}

    aviso!(desactivado, deactivated, set_deactivated, dyn Fn());
    aviso!(activado, activated, set_activated, dyn Fn());

    /// Un menu no deberia pasar de la pantalla, pero el cliente no sabe cuanto
    /// mide la pantalla; el compositor lo encoge si hace falta.
    fn max_auto_size_hint(&self) -> Size {
        Size::new(f64::INFINITY, f64::INFINITY)
    }

    fn set_topmost(&self, _valor: bool) {}
}

impl<C: Concha + 'static> IPopupImpl for Emergente<C> {
    fn popup_positioner(&self) -> Option<Rc<dyn IPopupPositioner>> {
        Some(Rc::new(Posicionador(self.this.clone())))
    }

    /// La sombra la pinta FerroUI dentro del buffer; el compositor no pone
    /// ninguna.
    fn set_window_manager_add_shadow_hint(&self, _activo: bool) {}

    fn take_focus(&self) {}

    fn set_hit_test_visible(&self, _visible: bool) {}
}

/// El puente entre el posicionador de FerroUI y [`Emergente::colocar`].
struct Posicionador<C: Concha>(Weak<Emergente<C>>);

impl<C: Concha + 'static> IPopupPositioner for Posicionador<C> {
    fn update(&self, parametros: PopupPositionerParameters) {
        if let Some(emergente) = self.0.upgrade() {
            emergente.colocar(&parametros);
        }
    }
}

impl<C: Concha + 'static> IOptionalFeatureProvider for Emergente<C> {
    /// El portapapeles, como el de la concha: un campo dentro de un menu
    /// tambien copia y pega.
    fn try_get_feature(&self, tipo: TypeId) -> Option<Rc<dyn Any>> {
        crate::sistema::rasgo(tipo)
    }
}

impl<C: Concha + 'static> IDisposable for Emergente<C> {
    fn dispose(&self) {
        if self.soltado.replace(true) {
            return;
        }
        self.ocultar();
        let este = self.this.clone();
        self.registro
            .borrow_mut()
            .retain(|otro| otro.strong_count() > 0 && !Weak::ptr_eq(otro, &este));
        // Se suelta el prestamo antes de llamar: el aviso puede cambiarse a si mismo.
        let cerrado = self.cerrado.borrow().clone();
        if let Some(cerrado) = cerrado {
            cerrado();
        }
    }
}
