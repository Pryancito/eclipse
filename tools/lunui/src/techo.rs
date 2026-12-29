//! El **techo** (`ITopLevelImpl`): lo que convierte el panel de Wayland en un
//! sitio donde FerroUI pinta sus controles.
//!
//! Un «top level» de FerroUI es la raiz de un arbol visual: tiene una medida,
//! una escala, unas superficies donde pintar y unos avisos que la plataforma le
//! manda (te han repintado, te han cambiado de tamaño, te han mandado una
//! tecla). Lo que FerroUI llama ventana aqui es un **panel anclado**, y por eso
//! esto implementa `ITopLevelImpl` **y no** `IWindowImpl`: un panel no se mueve,
//! no se minimiza, no tiene barra de titulo y no tiene posicion que dar. Las
//! ventanas de verdad, con `xdg-shell` y la decoracion del servidor, son otra
//! pieza y van al lado de esta, no debajo.
//!
//! El reparto de hilos es el que FerroUI impone y conviene no perder de vista:
//! el **techo es del hilo de la interfaz**, la [`Superficie`] la comparten los
//! dos, y el panel -- su `wl_surface`, su pool de memoria compartida -- es
//! tambien del hilo de la interfaz. Por eso el fotograma no viaja directo al
//! compositor: se queda en la superficie y lo entrega [`Techo::presentar`].

use crate::plataforma::{Error, Panel};
use crate::superficie::Superficie;
use ferroui_base::input::raw::IRawInputEventArgs;
use ferroui_base::input::IInputRoot;
use ferroui_base::platform::surfaces::IPlatformRenderSurface;
use ferroui_base::platform::{ICursorImpl, IOptionalFeatureProvider};
use ferroui_base::reactive::IDisposable;
use ferroui_base::rendering::composition::Compositor;
use ferroui_base::{PixelPoint, Point, Rect, Size};
use ferroui_controls::platform::{IPlatformHandle, IPopupImpl, ITopLevelImpl};
use ferroui_controls::{
    AcrylicPlatformCompensationLevels, WindowResizeReason, WindowTransparencyLevel,
};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

/// Declara el par de metodos de un aviso de la plataforma: el que lo lee y el
/// que lo pone.
///
/// Son once pares iguales, y escribirlos a mano once veces es once sitios donde
/// equivocarse de campo sin que el compilador diga nada.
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

/// Un aviso que FerroUI deja puesto: un cierre opcional que se cambia desde
/// fuera. Solo esta aqui para que los diez campos del contrato no sean diez
/// tipos distintos de leer.
type Aviso<T> = RefCell<Option<Rc<T>>>;

/// El techo de un panel.
pub struct Techo {
    panel: Rc<RefCell<Panel>>,
    superficie: Arc<Superficie>,
    compositor: Option<Rc<Compositor>>,
    entrada: Aviso<dyn Fn(Rc<dyn IRawInputEventArgs>)>,
    pintado: Aviso<dyn Fn(Rect)>,
    redimension: Aviso<dyn Fn(Size, WindowResizeReason)>,
    escala_cambiada: Aviso<dyn Fn(f64)>,
    transparencia_cambiada: Aviso<dyn Fn(WindowTransparencyLevel)>,
    cerrado: Aviso<dyn Fn()>,
    foco_perdido: Aviso<dyn Fn()>,
    raiz: Aviso<dyn IInputRoot>,
    soltado: Cell<bool>,
}

impl Techo {
    /// Monta el techo sobre un panel ya configurado por el compositor.
    pub fn new(panel: Panel, compositor: Option<Rc<Compositor>>) -> Rc<Techo> {
        let escala = f64::from(panel.escala());
        let medida = medida_logica(&panel);
        Rc::new(Techo {
            panel: Rc::new(RefCell::new(panel)),
            superficie: Superficie::new(medida, escala),
            compositor,
            entrada: RefCell::new(None),
            pintado: RefCell::new(None),
            redimension: RefCell::new(None),
            escala_cambiada: RefCell::new(None),
            transparencia_cambiada: RefCell::new(None),
            cerrado: RefCell::new(None),
            foco_perdido: RefCell::new(None),
            raiz: RefCell::new(None),
            soltado: Cell::new(false),
        })
    }

    /// La superficie donde se pinta, por si hace falta mirarla desde fuera (un
    /// test, sin ir mas lejos).
    pub fn superficie(&self) -> &Arc<Superficie> {
        &self.superficie
    }

    /// El panel, para bombear sus eventos.
    pub fn panel(&self) -> &Rc<RefCell<Panel>> {
        &self.panel
    }

    /// Pide a FerroUI que repinte el panel entero.
    ///
    /// Es lo que hay que llamar cuando el compositor ha cambiado la medida, o
    /// cuando el programa sabe que lo que se ve ya no vale.
    pub fn repintar(&self) {
        let medida = medida_logica(&self.panel.borrow());
        self.superficie.set_medida_logica(medida);
        if let Some(pintado) = self.pintado.borrow().clone() {
            pintado(Rect::new(0.0, 0.0, medida.width, medida.height));
        }
    }

    /// Entrega al compositor el ultimo fotograma que se haya pintado.
    ///
    /// `Ok(false)` cuando no habia ninguno, que no es un fallo: significa que
    /// nadie ha pintado desde la ultima entrega y que lo que el compositor tiene
    /// delante sigue valiendo.
    ///
    /// La copia va fila a fila y no de golpe porque **el paso del fotograma no
    /// tiene por que ser el del panel**: el que pinta redondea sus filas a
    /// cuatro bytes por su cuenta.
    pub fn presentar(&self) -> Result<bool, Error> {
        let Some(fotograma) = self.superficie.tomar_fotograma() else {
            return Ok(false);
        };
        let mut panel = self.panel.borrow_mut();
        panel.pintar(|lienzo, ancho, alto| {
            let paso_panel = ancho as usize * 4;
            let paso_fotograma = fotograma.paso as usize;
            let filas = (alto as usize).min(fotograma.medida.height.max(0) as usize);
            let bytes = paso_panel.min(paso_fotograma);
            for fila in 0..filas {
                let destino = fila * paso_panel;
                let origen = fila * paso_fotograma;
                lienzo[destino..destino + bytes]
                    .copy_from_slice(&fotograma.pixeles[origen..origen + bytes]);
            }
        })?;
        Ok(true)
    }
}

/// La medida del panel en pixeles **logicos**, que es en los que piensa
/// FerroUI: los de verdad divididos por la escala de la pantalla.
fn medida_logica(panel: &Panel) -> Size {
    let (ancho, alto) = panel.medida();
    let escala = f64::from(panel.escala()).max(1.0);
    Size::new(f64::from(ancho) / escala, f64::from(alto) / escala)
}

impl ITopLevelImpl for Techo {
    fn desktop_scaling(&self) -> f64 {
        f64::from(self.panel.borrow().escala()).max(1.0)
    }

    fn handle(&self) -> Option<Rc<dyn IPlatformHandle>> {
        // Un `wl_surface` no es un «handle» de los que FerroUI sabe envolver, y
        // el unico que lo querria es un control nativo incrustado, que un panel
        // no tiene.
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
        Point::new(f64::from(punto.x) / escala, f64::from(punto.y) / escala)
    }

    fn point_to_screen(&self, punto: Point) -> PixelPoint {
        // El panel no sabe donde esta en la pantalla, y en Wayland **no puede
        // saberlo**: un cliente no conoce su propia posicion. Lo que devuelve es
        // el punto relativo al propio panel, que es lo unico cierto.
        let escala = self.desktop_scaling();
        PixelPoint::new((punto.x * escala) as i32, (punto.y * escala) as i32)
    }

    fn set_cursor(&self, _cursor: Option<Rc<dyn ICursorImpl>>) {
        // El puntero sobre el panel llega con el raton, que es otra tanda.
    }

    fn create_popup(&self) -> Option<Rc<dyn IPopupImpl>> {
        // Un menu que sale de la barra es un `xdg_popup` colgado de la
        // superficie de capa. Llega con las ventanas.
        None
    }

    fn set_transparency_level_hint(&self, _niveles: &[WindowTransparencyLevel]) {}

    fn transparency_level(&self) -> WindowTransparencyLevel {
        // El panel SI es transparente: su buffer lleva alfa y el compositor lo
        // mezcla con lo que haya detras, que es lo que deja que una barra tenga
        // esquinas biseladas y no un rectangulo opaco.
        WindowTransparencyLevel::transparent()
    }

    fn acrylic_compensation_levels(&self) -> AcrylicPlatformCompensationLevels {
        // Sin desenfoque: labwc no desenfoca lo de detras, que ya se decidio al
        // mirar labwc-blur.
        AcrylicPlatformCompensationLevels::new(1.0, 0.0, 0.0)
    }

    fn set_frame_theme_variant(
        &self,
        _variante: Option<ferroui_controls::platform::PlatformThemeVariant>,
    ) {
        // Un panel no tiene marco que pintar: el marco de las ventanas lo pone
        // labwc.
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl IOptionalFeatureProvider for Techo {
    fn try_get_feature(&self, _tipo: TypeId) -> Option<Rc<dyn Any>> {
        None
    }
}

impl IDisposable for Techo {
    fn dispose(&self) {
        if self.soltado.replace(true) {
            return;
        }
        if let Some(cerrado) = self.cerrado.borrow().clone() {
            cerrado();
        }
    }
}
