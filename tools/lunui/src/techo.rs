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

use crate::emergente::{copiar, Emergente, PadreDeEmergente, Registro};
use crate::plataforma::{
    Boton, Colocacion, Configuracion, Error, IdEmergente, Padre, Panel, Puntero, Shape, Tecla,
};
use crate::superficie::Superficie;
use crate::teclas;
use ferroui_base::input::raw::{
    IRawInputEventArgs, RawKeyEventArgs, RawKeyEventType, RawMouseWheelEventArgs,
    RawPointerEventArgs, RawPointerEventType, RawTextInputEventArgs,
};
use ferroui_base::input::{
    IInputDevice, IInputRoot, IKeyboardDevice, KeyDeviceType, MouseDevice, PhysicalKey, Pointer,
    PointerType, RawInputModifiers,
};
use ferroui_base::platform::surfaces::IPlatformRenderSurface;
use ferroui_base::platform::{ICursorImpl, IOptionalFeatureProvider};
use ferroui_base::reactive::IDisposable;
use ferroui_base::rendering::composition::Compositor;
use ferroui_base::{FerroLocator, LocatorExtensions};
use ferroui_base::{PixelPoint, Point, Rect, Size, Vector};
use ferroui_controls::platform::{IPlatformHandle, IPopupImpl, ITopLevelImpl};
use ferroui_controls::{
    AcrylicPlatformCompensationLevels, WindowResizeReason, WindowTransparencyLevel,
};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Instant;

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

/// Lo que el techo le pide a la **concha de Wayland** que tiene debajo.
///
/// Un techo no sabe si lo que hay bajo el es un panel anclado
/// ([`Panel`](crate::plataforma::Panel)) o una ventana
/// ([`Ventana`](crate::ventana::Ventana)), y no le hace falta: le pide la
/// medida, la escala, un lienzo donde pintar, una vuelta de la cola y lo que
/// hayan hecho el raton y el teclado. Todo lo demas -- que un panel tenga
/// borde y zona exclusiva, que una ventana tenga titulo, marco y cruz -- es de
/// cada una y no pasa por aqui.
///
/// Es un trait y no un enumerado para que añadir una concha nueva (un
/// `xdg_popup` para los menus, que es lo que falta) no sea tocar el techo.
pub trait Concha {
    /// La escala de la pantalla donde esta.
    fn escala(&self) -> i32;

    /// Lo que mide en pixeles, con la escala ya aplicada.
    fn medida(&self) -> (u32, u32);

    /// Pinta un fotograma y lo entrega al compositor.
    ///
    /// El pintor recibe los pixeles en **BGRA premultiplicado**. Es
    /// `&mut dyn FnMut` y no `impl FnOnce` porque un metodo generico no deja
    /// usar el trait como objeto, y porque asi el techo no se vuelve generico
    /// en cada llamada.
    fn pintar(&mut self, pintor: &mut dyn FnMut(&mut [u8], u32, u32)) -> Result<(), Error>;

    /// La forma que quiere una superficie de esta concha para el puntero
    /// (`donde` es `None` para la concha y el menu para un menu; `forma` es
    /// `None` para esconderlo). Una concha sin `cursor-shape-v1` la ignora.
    fn poner_forma(&mut self, _donde: Option<IdEmergente>, _forma: Option<Shape>) {}

    /// Copia `datos` (tipo y bytes) al portapapeles del escritorio; vacio, lo
    /// vacia. Una concha sin portapapeles no hace nada.
    fn poner_portapapeles(&mut self, _datos: Vec<(String, Arc<[u8]>)>) {}

    /// Los tipos de lo que hay en el portapapeles.
    fn tipos_del_portapapeles(&self) -> Vec<String> {
        Vec::new()
    }

    /// Lee lo que hay en el portapapeles con un tipo. Ver
    /// [`Portapapeles::leer`](crate::portapapeles::Portapapeles::leer).
    fn leer_portapapeles(&self, _tipo: &str) -> Option<crate::portapapeles::Lectura> {
        None
    }

    /// Si lo que hay en el portapapeles lo copiamos nosotros.
    fn portapapeles_es_nuestro(&self) -> bool {
        false
    }

    /// Si de esta concha pueden salir menus como superficies propias
    /// (`xdg_popup`). Si no, FerroUI pinta los menus dentro de ella.
    fn sirve_emergentes(&self) -> bool {
        false
    }

    /// Abre un menu. Ver [`Panel::abrir_emergente`].
    fn abrir_emergente(
        &mut self,
        _padre: Padre,
        _colocacion: Colocacion,
        _agarrar: bool,
    ) -> Result<IdEmergente, Error> {
        Err(Error::SinProtocolo("xdg_popup"))
    }

    fn recolocar_emergente(
        &mut self,
        _id: IdEmergente,
        _colocacion: Colocacion,
    ) -> Result<(), Error> {
        Ok(())
    }

    fn cerrar_emergente(&mut self, _id: IdEmergente) {}

    fn configuracion_del_emergente(&self, _id: IdEmergente) -> Option<Configuracion> {
        None
    }

    fn emergente_terminado(&self, _id: IdEmergente) -> bool {
        true
    }

    fn eventos_del_emergente(&mut self, _id: IdEmergente) -> Vec<Puntero> {
        Vec::new()
    }

    fn pintar_emergente(
        &mut self,
        _id: IdEmergente,
        _pintor: &mut dyn FnMut(&mut [u8], u32, u32),
    ) -> Result<(), Error> {
        Ok(())
    }
}

// Lo que NO esta en el trait, y es la mitad del motivo de que sea tan corto:
// bombear la cola y recoger lo que hicieron el raton y el teclado. Eso no se lo
// pide el techo a su concha, se lo pide el **bucle del programa**, que conoce de
// sobra cual de las dos tiene delante (`PanelMontado::atender` y
// `VentanaMontada::atender`, en `crate::sistema`). Meterlo aqui seria un metodo
// que nadie llama por el trait, o sea una costura sin probar.

/// El techo de un panel.
pub struct Techo<C: Concha = Panel> {
    this: Weak<Techo<C>>,
    concha: Rc<RefCell<C>>,
    /// Los menus abiertos sobre esta concha, los suyos y los de sus menus.
    emergentes: Registro<C>,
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
    /// El raton tal como lo ve FerroUI. Es **uno por panel**: cada techo tiene
    /// su puntero, como en las plataformas de escritorio, porque la captura y
    /// la cuenta de clics son de la ventana.
    raton: Rc<MouseDevice>,
    /// El teclado tal como lo ve FerroUI, que es el del localizador: uno por
    /// programa, como en cualquier escritorio.
    teclado: RefCell<Option<Rc<dyn IKeyboardDevice>>>,
    /// Desde cuando se cuentan las marcas de tiempo de los eventos. FerroUI las
    /// quiere en milisegundos y crecientes, no en una hora del dia.
    empezo: Instant,
    soltado: Cell<bool>,
}

impl<C: Concha> Techo<C> {
    /// Monta el techo sobre un panel ya configurado por el compositor.
    pub fn new(concha: C, compositor: Option<Rc<Compositor>>) -> Rc<Techo<C>> {
        let escala = f64::from(concha.escala());
        let medida = medida_logica(&concha);
        Rc::new_cyclic(|this| Techo {
            this: this.clone(),
            concha: Rc::new(RefCell::new(concha)),
            emergentes: Rc::new(RefCell::new(Vec::new())),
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
            raton: MouseDevice::with_pointer(Pointer::new(
                Pointer::get_next_free_id(),
                PointerType::Mouse,
                true,
            )),
            teclado: RefCell::new(None),
            empezo: Instant::now(),
            soltado: Cell::new(false),
        })
    }

    /// La superficie donde se pinta, por si hace falta mirarla desde fuera (un
    /// test, sin ir mas lejos).
    pub fn superficie(&self) -> &Arc<Superficie> {
        &self.superficie
    }

    /// La concha de debajo, para bombear sus eventos. En un techo de panel es
    /// el [`Panel`](crate::plataforma::Panel) y en uno de ventana la
    /// [`Ventana`](crate::ventana::Ventana), asi que lo propio de cada una (el
    /// foco de teclas, el marco, el titulo) se pide por aqui.
    pub fn concha(&self) -> &Rc<RefCell<C>> {
        &self.concha
    }

    /// La concha, con el nombre con el que nacio: es por donde la llaman los
    /// `lunar*` y los tests del panel, y por eso sigue estando.
    pub fn panel(&self) -> &Rc<RefCell<C>> {
        &self.concha
    }

    /// Pide a FerroUI que repinte el panel entero.
    ///
    /// Es lo que hay que llamar cuando el compositor ha cambiado la medida, o
    /// cuando el programa sabe que lo que se ve ya no vale.
    pub fn repintar(&self) {
        let medida = medida_logica(&*self.concha.borrow());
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
    /// Reparte a FerroUI lo que el raton ha hecho sobre el panel.
    ///
    /// Los eventos de Wayland se apuntan en el panel y se reparten aqui, y no
    /// en el manejador de la cola, por una razon practica: atender un clic
    /// puede acabar pintando, y pintar en mitad del reparto de la cola de
    /// Wayland es como se entra en un prestamo doble o en una reentrada.
    ///
    /// Devuelve cuantos eventos ha repartido. Si FerroUI no ha dicho aun quien
    /// es la raiz de entrada, no reparte ninguno: no hay a quien.
    pub fn repartir_entrada(&self, eventos: &[Puntero]) -> usize {
        let (Some(raiz), Some(entrada)) =
            (self.raiz.borrow().clone(), self.entrada.borrow().clone())
        else {
            return 0;
        };
        let device: Rc<dyn IInputDevice> = self.raton.clone();
        let tiempo = self.empezo.elapsed().as_millis() as u64;
        // Sin teclado no hay modificadores que contar todavia: una barra no se
        // queda las teclas, asi que el compositor no nos manda su estado.
        let modificadores = RawInputModifiers::NONE;

        for evento in eventos {
            entrada(traducir_puntero(
                *evento,
                &device,
                tiempo,
                &raiz,
                modificadores,
            ));
        }
        eventos.len()
    }

    /// Reparte a FerroUI lo que el teclado ha hecho sobre el panel.
    ///
    /// Cada tecla que escribe manda **dos** eventos, como en cualquier
    /// plataforma: el de la tecla (que es lo que ve un atajo) y el del texto
    /// (que es lo que acaba en un campo). Y el segundo solo si el primero no se
    /// lo quedo nadie, o un `Ctrl+V` escribiria una `v`.
    pub fn repartir_teclas(&self, eventos: &[Tecla]) -> usize {
        let (Some(raiz), Some(entrada)) =
            (self.raiz.borrow().clone(), self.entrada.borrow().clone())
        else {
            return 0;
        };
        let device = self.dispositivo_de_teclado();
        let tiempo = self.empezo.elapsed().as_millis() as u64;

        let mut repartidos = 0;
        for evento in eventos {
            match evento {
                Tecla::Pulsa {
                    simbolo,
                    texto,
                    modificadores,
                    ..
                } => {
                    let tecla = simbolo.map(teclas::tecla_logica).unwrap_or_default();
                    let args = Rc::new(RawKeyEventArgs::new(
                        device.clone(),
                        tiempo,
                        raiz.clone(),
                        RawKeyEventType::KeyDown,
                        tecla,
                        teclas::modificadores_de(*modificadores),
                        // La tecla fisica (la posicion en el teclado, para un
                        // atajo que no mire la disposicion) todavia no se
                        // traduce: es otra tabla y va en su tanda.
                        PhysicalKey::None,
                        simbolo.map(|s| s.to_string()),
                        KeyDeviceType::Keyboard,
                    ));
                    entrada(args.clone() as Rc<dyn IRawInputEventArgs>);
                    repartidos += 1;
                    // El texto solo si la tecla no se la quedo nadie: con
                    // `Ctrl+V` atendido, mandar el texto escribiria una `v`.
                    if let (Some(texto), false) = (texto, args.handled()) {
                        let args: Rc<dyn IRawInputEventArgs> = Rc::new(RawTextInputEventArgs::new(
                            device.clone(),
                            tiempo,
                            raiz.clone(),
                            texto,
                        ));
                        entrada(args);
                        repartidos += 1;
                    }
                }
                Tecla::Suelta {
                    simbolo,
                    modificadores,
                    ..
                } => {
                    let tecla = simbolo.map(teclas::tecla_logica).unwrap_or_default();
                    let args: Rc<dyn IRawInputEventArgs> = Rc::new(RawKeyEventArgs::new(
                        device.clone(),
                        tiempo,
                        raiz.clone(),
                        RawKeyEventType::KeyUp,
                        tecla,
                        teclas::modificadores_de(*modificadores),
                        PhysicalKey::None,
                        simbolo.map(|s| s.to_string()),
                        KeyDeviceType::Keyboard,
                    ));
                    entrada(args);
                    repartidos += 1;
                }
                // Perder el teclado es perder el foco: si no se avisa, el
                // cursor se queda parpadeando en un campo que ya no escribe.
                Tecla::Foco(false) => {
                    if let Some(perdido) = self.foco_perdido.borrow().clone() {
                        perdido();
                        repartidos += 1;
                    }
                }
                Tecla::Foco(true) => {}
            }
        }
        repartidos
    }

    /// El teclado del localizador, pedido la primera vez que hace falta.
    ///
    /// No se pide al construir el techo porque un techo se puede montar antes
    /// de que la plataforma haya registrado sus servicios.
    fn dispositivo_de_teclado(&self) -> Rc<dyn IInputDevice> {
        let mut guardado = self.teclado.borrow_mut();
        if guardado.is_none() {
            *guardado = Some(FerroLocator::current().get_required_service::<dyn IKeyboardDevice>());
        }
        let teclado = guardado.clone().expect("acabamos de ponerlo");
        teclado as Rc<dyn IInputDevice>
    }

    pub fn presentar(&self) -> Result<bool, Error> {
        let Some(fotograma) = self.superficie.tomar_fotograma() else {
            return Ok(false);
        };
        let mut concha = self.concha.borrow_mut();
        concha.pintar(&mut |lienzo, ancho, alto| copiar(lienzo, ancho, alto, &fotograma))?;
        Ok(true)
    }

    /// Los menus abiertos sobre esta concha que siguen vivos.
    pub fn emergentes(&self) -> Vec<Rc<Emergente<C>>> {
        let mut registro = self.emergentes.borrow_mut();
        registro.retain(|e| e.strong_count() > 0);
        registro.iter().filter_map(Weak::upgrade).collect()
    }
}

impl<C: Concha> PadreDeEmergente for Techo<C> {
    fn padre(&self) -> Option<Padre> {
        Some(Padre::Panel)
    }

    /// La concha es la «pantalla»: todo se cuenta desde su esquina.
    fn posicion(&self) -> PixelPoint {
        PixelPoint::default()
    }

    fn origen(&self) -> (i32, i32) {
        (0, 0)
    }

    fn geometria(&self) -> (i32, i32) {
        let medida = self.superficie.medida_logica();
        (medida.width as i32, medida.height as i32)
    }

    fn escala(&self) -> f64 {
        self.superficie.escala()
    }
}

/// La medida del panel en pixeles **logicos**, que es en los que piensa
/// FerroUI: los de verdad divididos por la escala de la pantalla.
fn medida_logica<C: Concha>(concha: &C) -> Size {
    let (ancho, alto) = concha.medida();
    let escala = f64::from(concha.escala()).max(1.0);
    Size::new(f64::from(ancho) / escala, f64::from(alto) / escala)
}

impl<C: Concha + 'static> ITopLevelImpl for Techo<C> {
    fn desktop_scaling(&self) -> f64 {
        f64::from(self.concha.borrow().escala()).max(1.0)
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

    fn set_cursor(&self, cursor: Option<Rc<dyn ICursorImpl>>) {
        self.concha
            .borrow_mut()
            .poner_forma(None, crate::sistema::forma(cursor.as_ref()));
    }

    /// Un menu que sale de la concha: un `xdg_popup` que puede salirse de
    /// ella. Si la concha no sabe abrirlos, `None`, y FerroUI pinta el menu
    /// dentro, en su capa de superposicion.
    fn create_popup(&self) -> Option<Rc<dyn IPopupImpl>> {
        if !self.concha.borrow().sirve_emergentes() {
            return None;
        }
        let padre: Rc<dyn PadreDeEmergente> = self.this.upgrade()?;
        Some(Emergente::new(
            self.concha.clone(),
            padre,
            self.emergentes.clone(),
            self.compositor.clone(),
        ))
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

impl<C: Concha> IOptionalFeatureProvider for Techo<C> {
    /// El portapapeles: es por aqui por donde un `TextBox` lo pide.
    fn try_get_feature(&self, tipo: TypeId) -> Option<Rc<dyn Any>> {
        crate::sistema::rasgo(tipo)
    }
}

impl<C: Concha> IDisposable for Techo<C> {
    fn dispose(&self) {
        if self.soltado.replace(true) {
            return;
        }
        if let Some(cerrado) = self.cerrado.borrow().clone() {
            cerrado();
        }
    }
}

/// Un evento del raton de Wayland, como lo quiere FerroUI.
///
/// Lo comparten la concha y sus menus: un clic tiene que ser el mismo clic
/// sobre la barra que sobre un menu que sale de ella.
pub(crate) fn traducir_puntero(
    evento: Puntero,
    device: &Rc<dyn IInputDevice>,
    tiempo: u64,
    raiz: &Rc<dyn IInputRoot>,
    modificadores: RawInputModifiers,
) -> Rc<dyn IRawInputEventArgs> {
    let puntero = |tipo, x, y| -> Rc<dyn IRawInputEventArgs> {
        Rc::new(RawPointerEventArgs::new(
            device.clone(),
            tiempo,
            raiz.clone(),
            tipo,
            Point::new(x, y),
            modificadores,
        ))
    };
    match evento {
        Puntero::Entra { x, y } | Puntero::Mueve { x, y } => {
            puntero(RawPointerEventType::Move, x, y)
        }
        // La posicion de una salida es la ultima que se supo, y FerroUI la
        // ignora en este evento: lo que importa es que se fue.
        Puntero::Sale => puntero(RawPointerEventType::LeaveWindow, 0.0, 0.0),
        Puntero::Pulsa { x, y, boton } => puntero(pulsacion(boton, true), x, y),
        Puntero::Suelta { x, y, boton } => puntero(pulsacion(boton, false), x, y),
        // FerroUI cuenta la rueda al reves que Wayland: hacia arriba es
        // positivo para el, y hacia abajo para el protocolo.
        Puntero::Rueda { x, y, dx, dy } => Rc::new(RawMouseWheelEventArgs::new(
            device.clone(),
            tiempo,
            raiz.clone(),
            Point::new(x, y),
            Vector::new(-dx, -dy),
            modificadores,
        )),
    }
}

/// El tipo de evento de un boton, pulsado o soltado.
fn pulsacion(boton: Boton, pulsa: bool) -> RawPointerEventType {
    match (boton, pulsa) {
        (Boton::Izquierdo, true) => RawPointerEventType::LeftButtonDown,
        (Boton::Izquierdo, false) => RawPointerEventType::LeftButtonUp,
        (Boton::Central, true) => RawPointerEventType::MiddleButtonDown,
        (Boton::Central, false) => RawPointerEventType::MiddleButtonUp,
        (Boton::Derecho, true) => RawPointerEventType::RightButtonDown,
        (Boton::Derecho, false) => RawPointerEventType::RightButtonUp,
        (Boton::Atras, true) => RawPointerEventType::XButton1Down,
        (Boton::Atras, false) => RawPointerEventType::XButton1Up,
        (Boton::Adelante, true) => RawPointerEventType::XButton2Down,
        (Boton::Adelante, false) => RawPointerEventType::XButton2Up,
    }
}

/// El panel anclado, visto como concha. Es una capa de traduccion y nada mas:
/// cada metodo es el del panel con el nombre que el techo usa.
impl Concha for Panel {
    fn escala(&self) -> i32 {
        Panel::escala(self)
    }

    fn medida(&self) -> (u32, u32) {
        Panel::medida(self)
    }

    fn pintar(&mut self, pintor: &mut dyn FnMut(&mut [u8], u32, u32)) -> Result<(), Error> {
        Panel::pintar(self, |lienzo, ancho, alto| pintor(lienzo, ancho, alto))
    }

    fn poner_forma(&mut self, donde: Option<IdEmergente>, forma: Option<Shape>) {
        Panel::poner_forma(self, donde, forma);
    }

    fn sirve_emergentes(&self) -> bool {
        Panel::sirve_emergentes(self)
    }

    fn poner_portapapeles(&mut self, datos: Vec<(String, Arc<[u8]>)>) {
        let _ = Panel::poner_portapapeles(self, datos);
    }

    fn tipos_del_portapapeles(&self) -> Vec<String> {
        self.portapapeles().tipos()
    }

    fn leer_portapapeles(&self, tipo: &str) -> Option<crate::portapapeles::Lectura> {
        self.portapapeles().leer(tipo)
    }

    fn portapapeles_es_nuestro(&self) -> bool {
        self.portapapeles().es_nuestro()
    }

    fn abrir_emergente(
        &mut self,
        padre: Padre,
        colocacion: Colocacion,
        agarrar: bool,
    ) -> Result<IdEmergente, Error> {
        Panel::abrir_emergente(self, padre, colocacion, agarrar)
    }

    fn recolocar_emergente(
        &mut self,
        id: IdEmergente,
        colocacion: Colocacion,
    ) -> Result<(), Error> {
        Panel::recolocar_emergente(self, id, colocacion)
    }

    fn cerrar_emergente(&mut self, id: IdEmergente) {
        Panel::cerrar_emergente(self, id);
    }

    fn configuracion_del_emergente(&self, id: IdEmergente) -> Option<Configuracion> {
        Panel::configuracion_del_emergente(self, id)
    }

    fn emergente_terminado(&self, id: IdEmergente) -> bool {
        Panel::emergente_terminado(self, id)
    }

    fn eventos_del_emergente(&mut self, id: IdEmergente) -> Vec<Puntero> {
        Panel::eventos_del_emergente(self, id)
    }

    fn pintar_emergente(
        &mut self,
        id: IdEmergente,
        pintor: &mut dyn FnMut(&mut [u8], u32, u32),
    ) -> Result<(), Error> {
        Panel::pintar_emergente(self, id, |lienzo, ancho, alto| pintor(lienzo, ancho, alto))
    }
}
