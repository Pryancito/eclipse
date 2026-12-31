//! **Los controles en español** de una pagina: `Pagina`, `Tabla`, `Columna`,
//! `Detalle`, `Pie`, `Cuenta` y `Boton`.
//!
//! Son controles de FerroUI de verdad, registrados para el lector de XAML en
//! el espacio de nombres de FerroUI (`xmlns="https://github.com/ferroui"`, el
//! de cualquier XAML suyo); un fichero los escribe como cualquier otro control
//! y puede mezclarlos con los de FerroUI (`TextBlock`, `StackPanel`...).
//!
//! **Ni un pixel ni un color en el fichero**: las medidas salen de aqui y del
//! texto (cada columna mide lo que su texto mas largo), y los colores de los
//! recursos del tema que este puesto (tecno o Corona), por su papel: texto
//! secundario, exito, aviso, peligro.

use super::datos::{Datos, Lista};
use ferroui_base::controls::ResourceKey;
use ferroui_base::data::core::ValueTypes;
use ferroui_base::input::{
    InputElementImpl, InputElementImplExt, Key, KeyEventArgs, PointerPressedEventArgs,
    PointerWheelEventArgs,
};
use ferroui_base::interactivity::InteractiveImpl;
use ferroui_base::layout::LayoutableImpl;
use ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs;
use ferroui_base::media::{DrawingContext, IBrush, SolidColorBrush};
use ferroui_base::metadata::{MarkupAssembly, XmlnsDefinition, FERRO_XML_NAMESPACE};
use ferroui_base::styling::ControlTheme;
use ferroui_base::{
    ferro_class, ferro_class_info, ferro_impl_classes, ferro_properties, instantiate,
    FerroObjectImpl, FerroObjectImplExt, FerroProperty, FerroPropertyChangedEventArgs, Rect, Ref,
    Size, StyledElement, StyledElementImpl, StyledElementImplExt, StyledProperty,
    StyledPropertyOptions, TypeInfo, VisualImpl, VisualImplExt,
};
use ferroui_controls::primitives::TemplatedControlImpl;
use ferroui_controls::{AssignedBinding, ContentControlImpl, TextBlockImpl};
use ferroui_controls::{
    Button, ButtonImpl, ButtonImplExt, Control, ControlImpl, Panel, PanelImpl, TextBlock,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// El espacio de nombres XML propio de LunUI, para quien quiera nombrar sus
/// controles con prefijo (`xmlns:l="https://eclipse.os/lunui"`, `<l:Tabla>`).
pub const XMLNS: &str = "https://eclipse.os/lunui";

/// El hueco entre las partes de una pagina y entre celdas: la rejilla de
/// 4 px de LunUI, dos pasos.
pub(crate) const HUECO: f64 = 8.0;
/// El relleno de una fila de la tabla, arriba y abajo.
const RELLENO_FILA: f64 = 6.0;
/// El hueco entre columnas: tres pasos de la rejilla.
pub(crate) const HUECO_COLUMNAS: f64 = 12.0;

const NAMESPACES: &[(&str, &str)] = &[
    ("lunui::pagina::controles", "LunUI.Paginas"),
    ("lunui::pagina::ajustes", "LunUI.Paginas"),
    ("lunui::pagina::identidad", "LunUI.Paginas"),
];

const TYPES: &[&TypeInfo] = &[
    Pagina::TYPE,
    Tabla::TYPE,
    Columna::TYPE,
    Detalle::TYPE,
    Pie::TYPE,
    Cuenta::TYPE,
    Boton::TYPE,
    super::ajustes::Interruptor::TYPE,
    super::ajustes::Desplegable::TYPE,
    super::ajustes::Opciones::TYPE,
    super::ajustes::Deslizador::TYPE,
    super::ajustes::Interruptores::TYPE,
    super::ajustes::Seccion::TYPE,
    super::ajustes::Campo::TYPE,
    super::ajustes::Fichas::TYPE,
    super::identidad::Cabecera::TYPE,
    super::identidad::Dato::TYPE,
    super::identidad::Botones::TYPE,
];

/// Registra los controles para el lector de XAML. Barato y se puede llamar
/// mas de una vez.
pub fn registrar() {
    static UNA: std::sync::Once = std::sync::Once::new();
    UNA.call_once(|| {
        TypeInfo::register_namespaces(NAMESPACES);
        TypeInfo::register_table(TYPES);
        ValueTypes::register_global(|| {
            ValueTypes::register_nullable::<Datos>();
            ValueTypes::register_nullable::<Lista>();
        });
        MarkupAssembly::register(&ENSAMBLADO);
    });
}

/// Lo que LunUI dice de si para el XAML: sus controles estan en el espacio
/// de nombres de FerroUI, el que una pagina pone por defecto, **ademas** de en
/// el suyo. Asi una pagina escribe `<Pagina>`, `{Binding}` y `<TextBlock>`
/// sin prefijos: un espacio de nombres de XAML solo reparte los tipos de su
/// propio ensamblado, y `Binding` es de FerroUI.
static ENSAMBLADO: MarkupAssembly = MarkupAssembly {
    name: "LunUI",
    crate_name: "lunui",
    xmlns_definitions: &[
        XmlnsDefinition {
            xml_namespace: FERRO_XML_NAMESPACE,
            namespace: "LunUI.Paginas",
        },
        XmlnsDefinition {
            xml_namespace: XMLNS,
            namespace: "LunUI.Paginas",
        },
    ],
    xmlns_prefixes: &[],
    metadata: &[],
};

// ── lo comun ────────────────────────────────────────────────────────────────

/// Un pincel del tema, por su clave de recurso (`TextFillColorSecondaryBrush`).
pub(crate) fn pincel(desde: &StyledElement, clave: &str) -> Option<Rc<dyn IBrush>> {
    let valor = desde.try_find_resource(&ResourceKey::String(clave.into()), None)??;
    if let Some(p) = valor.downcast_ref::<Rc<dyn IBrush>>() {
        return Some(p.clone());
    }
    valor
        .downcast_ref::<Ref<SolidColorBrush>>()
        .map(|p| p.clone().into())
}

/// El pincel de un tono, por su papel: lo que una pagina escribe en
/// `Tono="aviso"` o lo que un dato dice en el campo que una columna enlaza en
/// `Color`.
pub(crate) fn pincel_de_tono(desde: &StyledElement, tono: &str) -> Option<Rc<dyn IBrush>> {
    let clave = match tono {
        "bien" => "SystemFillColorSuccessBrush",
        "aviso" => "SystemFillColorCautionBrush",
        "peligro" | "mal" => "SystemFillColorCriticalBrush",
        "tenue" => "TextFillColorSecondaryBrush",
        "acento" => "AccentTextFillColorPrimaryBrush",
        _ => return None,
    };
    pincel(desde, clave)
}

/// El camino de un `{Binding Campo}`: lo que una columna lee de cada fila.
fn camino(enlace: &AssignedBinding) -> Option<String> {
    let binding = enlace
        .0
        .as_any()?
        .downcast_ref::<ferroui_base::data::ReflectionBinding>()?;
    Some(binding.path().to_string())
}

fn texto_de(valor: Option<super::Valor>) -> String {
    match valor {
        Some(super::Valor::Texto(t)) => t,
        _ => String::new(),
    }
}

// ── Pagina ──────────────────────────────────────────────────────────────────

/// La pagina: su titulo arriba, sus partes una debajo de otra, la primera
/// tabla con todo el alto que sobra y el pie abajo del todo.
///
/// Si no hay tabla y las partes no caben (una pagina de ajustes), lo de en
/// medio se desplaza con la rueda, y el control que recibe el foco con el
/// tabulador se pone a la vista; el titulo y el pie se quedan quietos.
///
/// `Datos="dispositivos"` dice que fuente de datos pide; el programa que la
/// abre le pone esos datos como `DataContext`.
#[repr(C)]
pub struct Pagina {
    base: Panel,
    titulo: RefCell<Option<Ref<TextBlock>>>,
    ordenes: RefCell<Option<Orden>>,
    /// Lo que se ha bajado lo de en medio, y lo que mide entero.
    desplazado: Cell<f64>,
    alto_medio: Cell<f64>,
    /// El hueco que se ve de lo de en medio: desde y alto.
    ventana_medio: Cell<(f64, f64)>,
    /// La columna de los controles de las filas de ajustes.
    columna: Cell<f64>,
}

ferro_class!(Pagina: Panel);
ferro_class_info!(Pagina { new: Pagina::new });
ferro_impl_classes!(Pagina: InteractiveImpl, ControlImpl, PanelImpl, VisualImpl);

ferro_properties! { impl Pagina {
    pub fn titulo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Pagina, _>("Titulo", None)
    }
    pub fn datos_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Pagina, _>("Datos", None)
    }
} }

/// Lo que baja un golpe de rueda: tres lineas de 16 px.
const PASO_DE_RUEDA: f64 = 48.0;

impl FerroObjectImpl for Pagina {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        let titulo = TextBlock::new();
        titulo.set_font_weight(ferroui_base::media::FontWeight::Bold);
        // Encima de lo que se desplaza, y tapandolo.
        titulo.set_z_index(1);
        this.children().add(titulo.clone());
        *this.titulo.borrow_mut() = Some(titulo);
        // Lo que se desplaza no asoma fuera de la pagina.
        this.set_clip_to_bounds(true);
        // Con fondo (transparente) la rueda llega aunque el puntero este en
        // un hueco entre filas, y no solo sobre la tinta de las letras.
        this.set_background(Some(
            ferroui_base::media::Brushes::transparent() as Rc<dyn IBrush>
        ));
        // El control que coge el foco (con el tabulador) se pone a la vista.
        let yo = this.to_ref().downgrade();
        this.add_handler(
            ferroui_base::input::InputElement::got_focus_event(),
            move |_, e: &ferroui_base::input::FocusChangedEventArgs| {
                let Some(yo) = yo.upgrade() else { return };
                let Some(v) = e.source().and_then(|s| s.cast::<ferroui_base::Visual>()) else {
                    return;
                };
                yo.a_la_vista(&v);
            },
        );
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        if cambio.property() == Self::titulo_property().as_property() {
            if let Some(t) = this.titulo.borrow().as_ref() {
                t.set_text(this.titulo().map(|t| t.to_uppercase()).as_deref());
            }
        }
    }
}

impl StyledElementImpl for Pagina {
    /// El fondo del titulo y del pie es el de la ventana, para que tapen lo
    /// que pasa por debajo al desplazar. Es un recurso del tema: se busca al
    /// entrar en el arbol.
    fn on_attached_to_logical_tree(this: &Self, e: &LogicalTreeAttachmentEventArgs) {
        Self::parent_on_attached_to_logical_tree(this, e);
        let fondo = pincel(this, "SolidBackgroundFillColorBaseBrush");
        if let Some(t) = this.titulo.borrow().as_ref() {
            t.set_background(fondo.clone());
        }
        for h in this.children().snapshot().iter() {
            if let Some(pie) = h.cast::<Pie>() {
                pie.set_background(fondo.clone());
                pie.set_z_index(1);
            }
        }
    }
}

impl InputElementImpl for Pagina {
    fn on_pointer_wheel_changed(this: &Self, e: &PointerWheelEventArgs) {
        Self::parent_on_pointer_wheel_changed(this, e);
        if e.handled() {
            return;
        }
        let golpes = e.delta().y;
        if golpes != 0.0 && this.desplazar(this.desplazado.get() - golpes * PASO_DE_RUEDA) {
            e.set_handled(true);
        }
    }
}

impl LayoutableImpl for Pagina {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let mut ancho: f64 = 0.0;
        let mut alto: f64 = 0.0;
        let hijos = this.children().snapshot();
        let n = hijos.len();
        for hijo in hijos.iter() {
            hijo.measure(Size::new(disponible.width, f64::INFINITY));
            ancho = ancho.max(hijo.desired_size().width);
            alto += hijo.desired_size().height;
        }
        alto += HUECO * n.saturating_sub(1) as f64;
        this.columna.set(super::ajustes::columna_de(
            &this.to_ref().upcast::<Control>(),
        ));
        Size::new(ancho.min(disponible.width), alto.min(disponible.height))
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let hijos = this.children().snapshot();
        // El pie va abajo; la primera tabla se queda lo que sobre.
        let (pies, resto): (Vec<_>, Vec<_>) = hijos
            .iter()
            .cloned()
            .partition(|h| h.cast::<Pie>().is_some());
        let alto_pies: f64 = pies.iter().map(|p| p.desired_size().height + HUECO).sum();
        let mut y = tamaño.height;
        for pie in pies.iter().rev() {
            let alto = pie.desired_size().height;
            y -= alto;
            pie.arrange(Rect::new(0.0, y, tamaño.width, alto));
            y -= HUECO;
        }
        // La tabla no pide: se queda con lo que dejan los demas, y si sus
        // filas no caben, se desplaza.
        let tabla = resto.iter().position(|h| h.cast::<Tabla>().is_some());
        if let Some(tabla) = tabla {
            let alto_otros: f64 = resto
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != tabla)
                .map(|(_, h)| h.desired_size().height)
                .sum::<f64>()
                + HUECO * resto.len().saturating_sub(1) as f64;
            let para_tabla = (tamaño.height - alto_pies - alto_otros).max(0.0);
            let mut y = 0.0;
            for (i, hijo) in resto.iter().enumerate() {
                let alto = if i == tabla {
                    para_tabla
                } else {
                    hijo.desired_size().height
                };
                hijo.arrange(Rect::new(0.0, y, tamaño.width, alto));
                y += alto + HUECO;
            }
            return tamaño;
        }
        // Sin tabla: el titulo quieto arriba y lo de en medio desplazable
        // entre el y el pie.
        let mut y = 0.0;
        let mut medio = Vec::new();
        for hijo in resto.iter() {
            if this.es_titulo(hijo) {
                // Con el hueco de debajo, que tambien tapa.
                let alto = hijo.desired_size().height;
                hijo.arrange(Rect::new(0.0, 0.0, tamaño.width, alto + HUECO));
                y = alto + HUECO;
            } else {
                medio.push(hijo.clone());
            }
        }
        let arriba = y;
        let alto_visible = (tamaño.height - alto_pies - arriba).max(0.0);
        let alto_medio: f64 = medio
            .iter()
            .map(|h| h.desired_size().height)
            .filter(|a| *a > 0.0)
            .map(|a| a + HUECO)
            .sum::<f64>();
        this.alto_medio.set(alto_medio);
        this.ventana_medio.set((arriba, alto_visible));
        let maximo = (alto_medio - alto_visible).max(0.0);
        let d = this.desplazado.get().clamp(0.0, maximo);
        this.desplazado.set(d);
        let mut y = arriba - d;
        for hijo in medio {
            let alto = hijo.desired_size().height;
            hijo.arrange(Rect::new(0.0, y, tamaño.width, alto));
            if alto > 0.0 {
                y += alto + HUECO;
            }
        }
        tamaño
    }
}

impl Pagina {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            titulo: RefCell::new(None),
            ordenes: RefCell::new(None),
            desplazado: Cell::new(0.0),
            alto_medio: Cell::new(0.0),
            ventana_medio: Cell::new((0.0, 0.0)),
            columna: Cell::new(0.0),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    pub fn titulo(&self) -> Option<String> {
        self.get_value(Self::titulo_property())
    }

    /// La fuente de datos que pide la pagina (`Datos="dispositivos"`).
    pub fn datos(&self) -> Option<String> {
        self.get_value(Self::datos_property())
    }

    /// Lo que hace el programa cuando se pulsa un `<Boton Orden="...">`.
    pub fn al_ordenar(&self, orden: impl Fn(&str) + 'static) {
        *self.ordenes.borrow_mut() = Some(Rc::new(orden));
    }

    fn ordenar(&self, orden: &str) {
        let f = self.ordenes.borrow().clone();
        if let Some(f) = f {
            f(orden);
        }
    }

    fn es_titulo(&self, hijo: &Ref<Control>) -> bool {
        self.titulo
            .borrow()
            .as_ref()
            .is_some_and(|t| t.clone().upcast::<Control>() == *hijo)
    }

    /// Donde empiezan los controles de las filas de ajustes, contado desde la
    /// derecha: lo que pide el mas ancho de la pagina.
    pub fn columna_de_ajustes(&self) -> f64 {
        self.columna.get()
    }

    /// Lo que se ha bajado lo de en medio, en px.
    pub fn desplazado(&self) -> f64 {
        self.desplazado.get()
    }

    /// Lo baja hasta `y` (o lo mas cerca que se pueda). Dice si se movio.
    pub fn desplazar(&self, y: f64) -> bool {
        let (_, visible) = self.ventana_medio.get();
        let maximo = (self.alto_medio.get() - visible).max(0.0);
        let y = y.clamp(0.0, maximo);
        if (y - self.desplazado.get()).abs() < 0.5 {
            return false;
        }
        self.desplazado.set(y);
        self.invalidate_arrange();
        true
    }

    /// Desplaza lo justo para que `v` se vea entero.
    fn a_la_vista(&self, v: &ferroui_base::Ref<ferroui_base::Visual>) {
        let Some(p) = v.translate_point(ferroui_base::Point::new(0.0, 0.0), self) else {
            return;
        };
        let alto = v.bounds().height;
        let (arriba, visible) = self.ventana_medio.get();
        if visible <= 0.0 {
            return;
        }
        let d = self.desplazado.get();
        if p.y < arriba {
            self.desplazar(d - (arriba - p.y) - HUECO);
        } else if p.y + alto > arriba + visible {
            self.desplazar(d + (p.y + alto - arriba - visible) + HUECO);
        }
    }
}

// ── Columna ─────────────────────────────────────────────────────────────────

/// Una columna de una tabla: su titulo y que campo de cada fila muestra
/// (`Texto`), cual debajo en tenue (`Debajo`) y cual dice su tono (`Color`,
/// o `Tono="acento"` para toda la columna).
/// No se pinta: la tabla la lee.
///
/// Ademas del texto, una celda puede llevar:
/// * `Punto="si"`: un punto del color de la celda delante del texto (un
///   estado que se lee de un vistazo).
/// * `Firma="{Binding Bytes}"`: las barras de una huella (bytes en
///   hexadecimal) delante del texto, en pequeño.
/// * `Barra="{Binding Vida}"`: una barra debajo del texto, llena lo que diga
///   el campo (de 0 a 1), del color de la celda.
/// * `Fichas="{Binding AlArrancar}" Opciones="si:sí no:no"`: en vez de
///   texto, fichas para elegir; lo elegido vuelve al campo de la fila.
///   `Fijo="{Binding Esencial}"` las deja quietas en las filas que digan
///   `si`.
/// * `Marca="{Binding Cambiado}"`: la fila que diga `si` lleva a la izquierda
///   la raya de «sin aplicar».
#[repr(C)]
pub struct Columna {
    base: Control,
}

ferro_class!(Columna: Control);
ferro_class_info!(Columna { new: Columna::new });
ferro_impl_classes!(Columna: FerroObjectImpl, StyledElementImpl, VisualImpl, InteractiveImpl, InputElementImpl, ControlImpl);

ferro_properties! { impl Columna {
    pub fn titulo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Columna, _>("Titulo", None)
    }
    pub fn texto_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Texto", StyledPropertyOptions::new(None).assign_binding(true))
    }
    pub fn debajo_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Debajo", StyledPropertyOptions::new(None).assign_binding(true))
    }
    pub fn color_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Color", StyledPropertyOptions::new(None).assign_binding(true))
    }
    /// Un tono fijo para toda la columna (`Tono="acento"`), cuando no lo
    /// dice cada fila con `Color`.
    pub fn tono_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Columna, _>("Tono", None)
    }
    pub fn punto_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Columna, _>("Punto", None)
    }
    pub fn firma_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Firma", StyledPropertyOptions::new(None).assign_binding(true))
    }
    pub fn barra_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Barra", StyledPropertyOptions::new(None).assign_binding(true))
    }
    pub fn fichas_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Fichas", StyledPropertyOptions::new(None).assign_binding(true))
    }
    pub fn opciones_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Columna, _>("Opciones", None)
    }
    pub fn fijo_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Fijo", StyledPropertyOptions::new(None).assign_binding(true))
    }
    pub fn marca_property() -> StyledProperty<Option<AssignedBinding>> {
        FerroProperty::register_with::<Columna, _>("Marca", StyledPropertyOptions::new(None).assign_binding(true))
    }
} }

impl LayoutableImpl for Columna {
    fn measure_override(_this: &Self, _disponible: Size) -> Size {
        Size::new(0.0, 0.0)
    }
}

impl Columna {
    pub fn construct() -> Self {
        Self {
            base: Control::construct(),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    pub fn titulo(&self) -> Option<String> {
        self.get_value(Self::titulo_property())
    }
    pub fn texto(&self) -> Option<AssignedBinding> {
        self.get_value(Self::texto_property())
    }
    pub fn debajo(&self) -> Option<AssignedBinding> {
        self.get_value(Self::debajo_property())
    }
    pub fn color(&self) -> Option<AssignedBinding> {
        self.get_value(Self::color_property())
    }

    /// Lo que la tabla necesita saber de la columna, leido una vez.
    fn forma(&self) -> FormaDeColumna {
        let ruta = |p: &'static StyledProperty<Option<AssignedBinding>>| {
            self.get_value(p).as_ref().and_then(camino)
        };
        FormaDeColumna {
            punto: self.get_value(Self::punto_property()).as_deref() == Some("si"),
            color: ruta(Self::color_property()),
            tono: self.get_value(Self::tono_property()),
            firma: ruta(Self::firma_property()),
            barra: ruta(Self::barra_property()),
            fichas: ruta(Self::fichas_property()),
            opciones: super::ajustes::leer_valores(
                &self
                    .get_value(Self::opciones_property())
                    .unwrap_or_default(),
            ),
            fijo: ruta(Self::fijo_property()),
            marca: ruta(Self::marca_property()),
        }
    }
}

/// Lo que una columna pide, ademas del texto: los campos de cada fila que
/// lee.
#[derive(Clone, Default)]
struct FormaDeColumna {
    punto: bool,
    color: Option<String>,
    tono: Option<String>,
    firma: Option<String>,
    barra: Option<String>,
    fichas: Option<String>,
    opciones: Vec<(String, String)>,
    fijo: Option<String>,
    marca: Option<String>,
}

/// El punto de estado, de lado.
const PUNTO: f64 = 8.0;
/// Las barras de una firma en una celda: cuantas, su paso y su hueco.
const FIRMA_BARRAS: usize = 16;
const FIRMA_PASO: f64 = 4.0;
/// La barra de debajo de una celda: su largo maximo, su alto y su aire.
const BARRA_LARGO: f64 = 88.0;
const BARRA_ALTO: f64 = 4.0;
const BARRA_AIRE: f64 = 4.0;

impl FormaDeColumna {
    /// Lo que ocupa delante del texto lo que se pinta (punto o firma).
    fn adorno(&self) -> f64 {
        if self.firma.is_some() {
            FIRMA_BARRAS as f64 * FIRMA_PASO + HUECO
        } else if self.punto {
            PUNTO + HUECO
        } else {
            0.0
        }
    }
}

/// Lo que hace el programa con un `<Boton Orden="...">`.
type Orden = Rc<dyn Fn(&str)>;

// ── Tabla ───────────────────────────────────────────────────────────────────

/// Una tabla: una fila por cada elemento de `Filas`, una columna por cada
/// `<Columna>`. Cada columna mide lo que su texto mas largo (titulo incluido)
/// y la primera se queda con lo que sobre. Un clic elige una fila, que queda
/// en `Elegida` (y vuelve a los datos si la pagina la enlaza con
/// `Mode=TwoWay`).
#[repr(C)]
pub struct Tabla {
    base: Panel,
    /// Lo que la tabla genero: la cabecera y una fila de celdas por dato.
    cabecera: RefCell<Vec<Ref<TextBlock>>>,
    filas: RefCell<Vec<FilaPintada>>,
    /// Los anchos de columna del ultimo reparto, y la altura de cada fila.
    anchos: RefCell<Vec<f64>>,
    altos: RefCell<Vec<f64>>,
    alto_cabecera: Cell<f64>,
    /// La primera fila que se ve, y cuantas caben desde ella: lo que la
    /// rueda desplaza.
    desde: Cell<usize>,
    caben: Cell<usize>,
    /// Lo que pide cada columna, y donde empieza cada una.
    formas: RefCell<Vec<FormaDeColumna>>,
    xs: RefCell<Vec<f64>>,
}

struct FilaPintada {
    datos: Datos,
    celdas: Vec<Celda>,
    /// Los vigias del tono de cada celda: mientras viva la fila.
    _vigias: Vec<Rc<dyn Fn()>>,
}

/// Una celda: su texto y el de debajo, o sus fichas.
struct Celda {
    arriba: Ref<TextBlock>,
    abajo: Ref<TextBlock>,
    fichas: Option<Ref<super::ajustes::Fichas>>,
}

ferro_class!(Tabla: Panel);
ferro_class_info!(Tabla { new: Tabla::new });
ferro_impl_classes!(Tabla: InteractiveImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Tabla {
    pub fn filas_property() -> StyledProperty<Option<Lista>> {
        FerroProperty::register::<Tabla, _>("Filas", None)
    }
    pub fn elegida_property() -> StyledProperty<Option<Datos>> {
        // En los dos sentidos por defecto: un clic en una fila la devuelve a
        // los datos, que es lo que lee el resto de la pagina.
        FerroProperty::register_with::<Tabla, _>(
            "Elegida",
            StyledPropertyOptions::new(None).default_binding_mode(ferroui_base::data::BindingMode::TwoWay),
        )
    }
} }

impl FerroObjectImpl for Tabla {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        // Se recorre con las flechas: arriba y abajo eligen fila, izquierda y
        // derecha mueven las fichas de la fila elegida.
        this.set_focusable(true);
        // Un fondo transparente hace que toda la tabla reciba el clic, y no
        // solo la tinta de las letras.
        this.set_background(Some(
            ferroui_base::media::Brushes::transparent() as Rc<dyn IBrush>
        ));
        // Las filas que se desplazan fuera no asoman por encima del pie.
        this.set_clip_to_bounds(true);
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        if cambio.property() == Self::filas_property().as_property() {
            this.rehacer();
        } else if cambio.property() == Self::elegida_property().as_property() {
            this.a_la_vista();
            this.invalidate_visual();
        }
    }
}

impl StyledElementImpl for Tabla {
    /// La pagina termino de leerse: ya estan todas las columnas.
    fn on_initialized(this: &Self) {
        Self::parent_on_initialized(this);
        this.rehacer();
    }
}

impl InputElementImpl for Tabla {
    fn on_pointer_pressed(this: &Self, e: &PointerPressedEventArgs) {
        Self::parent_on_pointer_pressed(this, e);
        this.focus();
        let y = e.get_position(Some(this)).y - this.alto_cabecera.get();
        let mut arriba = 0.0;
        let altos = this.altos.borrow().clone();
        for (i, alto) in this.visibles(&altos) {
            if y >= arriba && y < arriba + alto {
                let datos = this.filas.borrow().get(i).map(|f| f.datos.clone());
                this.set_current_value(Self::elegida_property(), datos);
                e.set_handled(true);
                return;
            }
            arriba += alto;
        }
    }

    /// La rueda desplaza de fila en fila (tres por golpe, como una lista de
    /// GTK o Qt).
    fn on_pointer_wheel_changed(this: &Self, e: &PointerWheelEventArgs) {
        Self::parent_on_pointer_wheel_changed(this, e);
        let golpes = e.delta().y;
        if golpes == 0.0 {
            return;
        }
        let paso = (golpes.abs() * 3.0).round().max(1.0) as usize;
        let desde = this.desde.get();
        let nuevo = if golpes > 0.0 {
            desde.saturating_sub(paso)
        } else {
            desde + paso
        };
        if this.desplazar_a(nuevo) {
            e.set_handled(true);
        }
    }

    fn on_key_down(this: &Self, e: &KeyEventArgs) {
        Self::parent_on_key_down(this, e);
        let n = this.filas.borrow().len();
        if n == 0 {
            return;
        }
        let elegida = this.elegida();
        let i = this
            .filas
            .borrow()
            .iter()
            .position(|f| Some(&f.datos) == elegida.as_ref());
        let pagina = this.caben.get().max(1);
        let nueva = match (e.key, i) {
            (Key::Up | Key::Down | Key::Home | Key::PageUp | Key::PageDown, None) => 0,
            (Key::End, _) => n - 1,
            (Key::Up, Some(i)) => i.saturating_sub(1),
            (Key::Down, Some(i)) => (i + 1).min(n - 1),
            (Key::Home, Some(_)) => 0,
            (Key::PageUp, Some(i)) => i.saturating_sub(pagina),
            (Key::PageDown, Some(i)) => (i + pagina).min(n - 1),
            (Key::Left | Key::Right, Some(i)) => {
                let fichas = this.filas.borrow()[i]
                    .celdas
                    .iter()
                    .find_map(|c| c.fichas.clone());
                if let Some(f) = fichas.filter(|f| !f.es_fijo() && f.numero() > 0) {
                    let j = f.indice();
                    let j = if e.key == Key::Left {
                        j.saturating_sub(1)
                    } else {
                        (j + 1).min(f.numero() - 1)
                    };
                    f.elegir(j);
                    e.set_handled(true);
                }
                return;
            }
            _ => return,
        };
        let datos = this.filas.borrow()[nueva].datos.clone();
        this.set_current_value(Self::elegida_property(), Some(datos));
        e.set_handled(true);
    }

    fn on_got_focus(this: &Self, e: &ferroui_base::input::FocusChangedEventArgs) {
        Self::parent_on_got_focus(this, e);
        this.invalidate_visual();
    }

    fn on_lost_focus(this: &Self, e: &ferroui_base::input::FocusChangedEventArgs) {
        Self::parent_on_lost_focus(this, e);
        this.invalidate_visual();
    }
}

impl VisualImpl for Tabla {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let ancho = this.bounds().width;
        let elegida = this.elegida();
        let mut y = this.alto_cabecera.get();
        let regla = pincel(this, "DividerStrokeColorDefaultBrush");
        let marca = pincel(this, "ControlFillColorSecondaryBrush");
        if let Some(regla) = &regla {
            contexto.fill_rectangle(regla, Rect::new(0.0, y - 1.0, ancho, 1.0), 0.0);
        }
        let filas = this.filas.borrow();
        let altos = this.altos.borrow();
        let formas = this.formas.borrow();
        let xs = this.xs.borrow();
        let acento = pincel(this, "AccentFillColorDefaultBrush");
        let pozo = pincel(this, "ControlStrokeColorDefaultBrush");
        for (i, alto) in this.visibles(&altos) {
            let fila = &filas[i];
            let es_elegida = elegida.as_ref() == Some(&fila.datos);
            if es_elegida {
                if let Some(marca) = &marca {
                    contexto.fill_rectangle(marca, Rect::new(0.0, y, ancho, alto), 0.0);
                }
            }
            let sin_aplicar = formas.iter().any(|f| {
                f.marca
                    .as_ref()
                    .is_some_and(|m| texto_de(fila.datos.ruta(m)) == "si")
            });
            if sin_aplicar {
                if let Some(a) = &acento {
                    contexto.fill_rectangle(a, Rect::new(0.0, y, 2.0, alto), 0.0);
                }
            }
            for (c, celda) in fila.celdas.iter().enumerate() {
                let (Some(forma), Some(&x)) = (formas.get(c), xs.get(c)) else {
                    continue;
                };
                let b = celda.arriba.bounds();
                let tinta = celda
                    .arriba
                    .foreground()
                    .or_else(|| pincel(this, "TextFillColorPrimaryBrush"));
                if forma.punto {
                    if let Some(t) = &tinta {
                        let py = (b.y + (b.height - PUNTO) / 2.0).round();
                        contexto.fill_rectangle(
                            t,
                            Rect::new(x, py, PUNTO, PUNTO),
                            PUNTO as f32 / 2.0,
                        );
                    }
                }
                if let (Some(campo), Some(a)) = (&forma.firma, &acento) {
                    let bytes = super::identidad::bytes_de(&texto_de(fila.datos.ruta(campo)));
                    super::identidad::pintar_firma(
                        contexto,
                        a,
                        &bytes[..bytes.len().min(FIRMA_BARRAS)],
                        x,
                        b.bottom(),
                        (FIRMA_PASO, 1.0),
                        b.height.max(8.0),
                    );
                }
                if let Some(campo) = &forma.barra {
                    let lleno = texto_de(fila.datos.ruta(campo)).parse::<f64>().ok();
                    if let Some(lleno) = lleno {
                        let debajo = if celda.abajo.text().is_some_and(|t| !t.is_empty()) {
                            celda.abajo.bounds().bottom()
                        } else {
                            b.bottom()
                        };
                        let largo = BARRA_LARGO.min(b.width.max(BARRA_LARGO / 2.0));
                        let caja = Rect::new(b.x, debajo + BARRA_AIRE, largo, BARRA_ALTO);
                        if let Some(p) = &pozo {
                            contexto.fill_rectangle(p, caja, 1.0);
                        }
                        let color = forma
                            .color
                            .as_ref()
                            .map(|c| texto_de(fila.datos.ruta(c)))
                            .or_else(|| forma.tono.clone())
                            .filter(|t| !t.is_empty())
                            .and_then(|t| pincel_de_tono(this, &t))
                            .or_else(|| acento.clone());
                        if let Some(p) = &color {
                            let w = (largo * lleno.clamp(0.0, 1.0)).round();
                            contexto.fill_rectangle(
                                p,
                                Rect::new(caja.x, caja.y, w, BARRA_ALTO),
                                1.0,
                            );
                        }
                    }
                }
            }
            if es_elegida && this.is_focused() {
                super::ajustes::pintar_foco(
                    this,
                    contexto,
                    Rect::new(2.0, y + 2.0, (ancho - 4.0).max(0.0), (alto - 4.0).max(0.0)),
                );
            }
            y += alto;
            if let Some(regla) = &regla {
                contexto.fill_rectangle(regla, Rect::new(0.0, y - 1.0, ancho, 1.0), 0.0);
            }
        }
        // Si no se ven todas, una barra fina a la derecha dice cuantas hay y
        // donde se esta, como la de cualquier lista.
        let n = filas.len();
        let caben = this.caben.get();
        if caben < n && n > 0 {
            let arriba = this.alto_cabecera.get();
            let alto = (this.bounds().height - arriba).max(0.0);
            let largo = (alto * caben as f64 / n as f64).max(HUECO * 2.0);
            let pos = (alto - largo) * this.desde.get() as f64 / (n - caben).max(1) as f64;
            if let Some(barra) = pincel(this, "TextFillColorSecondaryBrush") {
                contexto.fill_rectangle(
                    &barra,
                    Rect::new(ancho - 3.0, arriba + pos, 3.0, largo),
                    1.5,
                );
            }
        }
    }
}

impl LayoutableImpl for Tabla {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let columnas = this.columnas();
        let n = columnas.len();
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        for hijo in this.children().snapshot().iter() {
            hijo.measure(libre);
        }
        // El ancho de cada columna es lo que pide su texto mas largo.
        let mut anchos = vec![0.0_f64; n];
        for (i, t) in this.cabecera.borrow().iter().enumerate() {
            anchos[i] = anchos[i].max(t.desired_size().width);
        }
        let formas = this.formas.borrow().clone();
        let mut altos = Vec::new();
        for fila in this.filas.borrow().iter() {
            let mut alto: f64 = 0.0;
            for (i, celda) in fila.celdas.iter().enumerate() {
                let forma = formas.get(i).cloned().unwrap_or_default();
                if let Some(f) = &celda.fichas {
                    anchos[i] = anchos[i].max(f.desired_size().width);
                    alto = alto.max(f.desired_size().height);
                    continue;
                }
                let (arriba, abajo) = (&celda.arriba, &celda.abajo);
                let mut ancho = arriba.desired_size().width.max(abajo.desired_size().width);
                if forma.barra.is_some() {
                    ancho = ancho.max(BARRA_LARGO);
                }
                anchos[i] = anchos[i].max(ancho + forma.adorno());
                let a = arriba.desired_size().height
                    + if abajo.text().is_some_and(|t| !t.is_empty()) {
                        abajo.desired_size().height
                    } else {
                        0.0
                    }
                    + if forma.barra.is_some() {
                        BARRA_AIRE + BARRA_ALTO
                    } else {
                        0.0
                    };
                alto = alto.max(a);
            }
            altos.push(alto + 2.0 * RELLENO_FILA);
        }
        let alto_cabecera = this
            .cabecera
            .borrow()
            .iter()
            .map(|t| t.desired_size().height)
            .fold(0.0, f64::max)
            + RELLENO_FILA;
        this.alto_cabecera.set(alto_cabecera);
        let total: f64 = anchos.iter().sum::<f64>() + HUECO_COLUMNAS * n.saturating_sub(1) as f64;
        *this.anchos.borrow_mut() = anchos;
        let alto = alto_cabecera + altos.iter().sum::<f64>();
        *this.altos.borrow_mut() = altos;
        Size::new(total.min(disponible.width), alto.min(disponible.height))
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let mut anchos = this.anchos.borrow().clone();
        let n = anchos.len();
        if n == 0 {
            return tamaño;
        }
        let altos = this.altos.borrow().clone();
        let cuerpo = (tamaño.height - this.alto_cabecera.get()).max(0.0);
        // Cuantas caben, y que la primera no deje hueco abajo si se agranda
        // la ventana.
        let filas = altos.len();
        let mut caben_al_final = 0;
        let mut suma = 0.0;
        for alto in altos.iter().rev() {
            if suma + alto > cuerpo {
                break;
            }
            suma += alto;
            caben_al_final += 1;
        }
        this.desde
            .set(this.desde.get().min(filas - caben_al_final.min(filas)));
        let desde = this.desde.get();
        let mut caben = 0;
        let mut suma = 0.0;
        for alto in &altos[desde..] {
            if suma + alto > cuerpo {
                break;
            }
            suma += alto;
            caben += 1;
        }
        this.caben.set(caben);
        // La primera columna se queda con lo que sobre (o cede lo que falte:
        // su texto se corta antes que el de las demas).
        let otras: f64 = anchos[1..].iter().sum::<f64>() + HUECO_COLUMNAS * (n - 1) as f64;
        // Si no caben todas las filas, a la derecha queda sitio para la barra.
        let barra = if caben < filas { HUECO } else { 0.0 };
        anchos[0] = (tamaño.width - barra - otras).max(0.0);
        let xs: Vec<f64> = anchos
            .iter()
            .scan(0.0, |x, a| {
                let este = *x;
                *x += a + HUECO_COLUMNAS;
                Some(este)
            })
            .collect();
        for columna in this.columnas() {
            columna.arrange(Rect::new(0.0, 0.0, 0.0, 0.0));
        }
        let formas = this.formas.borrow().clone();
        for (i, t) in this.cabecera.borrow().iter().enumerate() {
            let ad = formas
                .get(i)
                .map_or(0.0, |f| if f.punto { f.adorno() } else { 0.0 });
            t.arrange(Rect::new(
                xs[i] + ad,
                0.0,
                anchos[i],
                t.desired_size().height,
            ));
        }
        *this.xs.borrow_mut() = xs.clone();
        let mut y = this.alto_cabecera.get();
        for (i, fila) in this.filas.borrow().iter().enumerate() {
            let se_ve = i >= desde && i < desde + caben;
            // Las que no se ven se aparcan debajo, fuera del recorte; no se
            // ocultan, porque una celda oculta mide cero y la fila
            // pareceria caber.
            let arriba_de_fila = if se_ve {
                y
            } else {
                tamaño.height + RELLENO_FILA
            };
            for (c, celda) in fila.celdas.iter().enumerate() {
                let (arriba, abajo) = (&celda.arriba, &celda.abajo);
                if let Some(f) = &celda.fichas {
                    let d = f.desired_size();
                    let y = arriba_de_fila + ((altos[i] - d.height) / 2.0).max(0.0);
                    f.arrange(Rect::new(xs[c], y, d.width, d.height));
                }
                let ad = formas.get(c).map_or(0.0, FormaDeColumna::adorno);
                let alto_arriba = arriba.desired_size().height;
                arriba.arrange(Rect::new(
                    xs[c] + ad,
                    arriba_de_fila + RELLENO_FILA,
                    (anchos[c] - ad).max(0.0),
                    alto_arriba,
                ));
                abajo.arrange(Rect::new(
                    xs[c] + ad,
                    arriba_de_fila + RELLENO_FILA + alto_arriba,
                    (anchos[c] - ad).max(0.0),
                    abajo.desired_size().height,
                ));
            }
            if se_ve {
                y += altos[i];
            }
        }
        tamaño
    }
}

impl Tabla {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            cabecera: RefCell::new(Vec::new()),
            filas: RefCell::new(Vec::new()),
            anchos: RefCell::new(Vec::new()),
            altos: RefCell::new(Vec::new()),
            alto_cabecera: Cell::new(0.0),
            desde: Cell::new(0),
            caben: Cell::new(0),
            formas: RefCell::new(Vec::new()),
            xs: RefCell::new(Vec::new()),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    /// Las filas que se ven, con su altura: `(indice, alto)`.
    fn visibles<'a>(&self, altos: &'a [f64]) -> impl Iterator<Item = (usize, f64)> + 'a {
        let desde = self.desde.get().min(altos.len());
        let hasta = (desde + self.caben.get()).min(altos.len());
        (desde..hasta).map(move |i| (i, altos[i]))
    }

    /// La primera fila que se ve. Cambia con la rueda o con
    /// [`Tabla::desplazar_a`].
    pub fn desde(&self) -> usize {
        self.desde.get()
    }

    /// Cuantas filas se ven desde [`Tabla::desde`].
    pub fn caben(&self) -> usize {
        self.caben.get()
    }

    /// Pone `fila` arriba del todo (o lo mas cerca que se pueda sin dejar
    /// hueco abajo). Dice si algo cambio.
    pub fn desplazar_a(&self, fila: usize) -> bool {
        let n = self.filas.borrow().len();
        let fila = fila.min(n.saturating_sub(self.caben.get().max(1)));
        if fila == self.desde.get() {
            return false;
        }
        self.desde.set(fila);
        self.invalidate_arrange();
        self.invalidate_visual();
        true
    }

    /// Si la fila elegida no se ve, desplaza hasta que se vea.
    fn a_la_vista(&self) {
        let Some(elegida) = self.elegida() else {
            return;
        };
        let Some(i) = self.filas.borrow().iter().position(|f| f.datos == elegida) else {
            return;
        };
        let (desde, caben) = (self.desde.get(), self.caben.get());
        if caben == 0 || (i >= desde && i < desde + caben) {
            return;
        }
        self.desplazar_a(if i < desde { i } else { i + 1 - caben });
    }

    pub fn filas(&self) -> Option<Lista> {
        self.get_value(Self::filas_property())
    }

    pub fn elegida(&self) -> Option<Datos> {
        self.get_value(Self::elegida_property())
    }

    /// Las columnas que escribio la pagina, en orden.
    pub fn columnas(&self) -> Vec<Ref<Columna>> {
        self.children()
            .snapshot()
            .iter()
            .filter_map(|h| h.cast::<Columna>())
            .collect()
    }

    /// Cuantas filas pinta ahora.
    pub fn numero_de_filas(&self) -> usize {
        self.filas.borrow().len()
    }

    /// El texto de la celda `columna` de la fila `fila`, como se ve.
    pub fn celda(&self, fila: usize, columna: usize) -> Option<String> {
        self.filas
            .borrow()
            .get(fila)?
            .celdas
            .get(columna)?
            .arriba
            .text()
    }

    /// Las fichas de la celda `columna` de la fila `fila`, si las lleva.
    pub fn fichas_de(&self, fila: usize, columna: usize) -> Option<Ref<super::ajustes::Fichas>> {
        self.filas
            .borrow()
            .get(fila)?
            .celdas
            .get(columna)?
            .fichas
            .clone()
    }

    /// Donde se ve la fila `fila`, en px de la tabla (si se ve).
    pub fn caja_de_fila(&self, fila: usize) -> Option<Rect> {
        let altos = self.altos.borrow();
        let mut y = self.alto_cabecera.get();
        for (i, alto) in self.visibles(&altos) {
            if i == fila {
                return Some(Rect::new(0.0, y, self.bounds().width, alto));
            }
            y += alto;
        }
        None
    }

    /// El ancho que el ultimo reparto dio a cada columna.
    pub fn anchos(&self) -> Vec<f64> {
        self.anchos.borrow().clone()
    }

    /// Tira lo generado y lo vuelve a hacer con las columnas y filas de
    /// ahora. Pasa cuando cambian las filas y cuando la pagina termina de
    /// leerse.
    pub fn rehacer(&self) {
        let hijos = self.children();
        for t in self.cabecera.borrow_mut().drain(..) {
            hijos.remove(t);
        }
        for fila in self.filas.borrow_mut().drain(..) {
            for c in fila.celdas {
                hijos.remove(c.arriba);
                hijos.remove(c.abajo);
                if let Some(f) = c.fichas {
                    hijos.remove(f);
                }
            }
        }
        let columnas = self.columnas();
        let formas: Vec<FormaDeColumna> = columnas.iter().map(|c| c.forma()).collect();
        *self.formas.borrow_mut() = formas.clone();
        let tenue = pincel(self, "TextFillColorSecondaryBrush");
        let mut cabecera = Vec::new();
        for columna in &columnas {
            let t = TextBlock::new();
            t.set_text(columna.titulo().map(|t| t.to_uppercase()).as_deref());
            if let Some(p) = &tenue {
                t.set_foreground(Some(p.clone()));
            }
            hijos.add(t.clone());
            cabecera.push(t);
        }
        *self.cabecera.borrow_mut() = cabecera;

        let lista = self.filas().map(|l| l.0.clone()).unwrap_or_default();
        let mut filas = Vec::new();
        for datos in lista.iter() {
            let mut celdas = Vec::new();
            let mut vigias = Vec::new();
            for (columna, forma) in columnas.iter().zip(&formas) {
                let arriba = TextBlock::new();
                let abajo = TextBlock::new();
                let contexto: ferroui_base::BoxedValue = Rc::new(datos.clone());
                arriba.set_data_context(Some(contexto.clone()));
                abajo.set_data_context(Some(contexto));
                arriba.set_text_trimming(
                    <dyn ferroui_base::media::TextTrimming>::character_ellipsis(),
                );
                abajo.set_text_trimming(
                    <dyn ferroui_base::media::TextTrimming>::character_ellipsis(),
                );
                if let Some(enlace) = columna.texto() {
                    arriba.bind_binding(TextBlock::text_property().as_property(), &*enlace.0);
                }
                if let Some(enlace) = columna.debajo() {
                    abajo.bind_binding(TextBlock::text_property().as_property(), &*enlace.0);
                }
                if let Some(p) = &tenue {
                    abajo.set_foreground(Some(p.clone()));
                }
                // Lo que se pinta con los datos de la fila se vuelve a pintar
                // cuando cambian.
                for campo in [&forma.marca, &forma.barra, &forma.firma]
                    .into_iter()
                    .flatten()
                {
                    let tabla = self.to_ref().downgrade();
                    vigias.push(datos.vigilar(campo, move || {
                        if let Some(t) = tabla.upgrade() {
                            t.invalidate_visual();
                        }
                    }));
                }
                let fichas = forma
                    .fichas
                    .as_ref()
                    .map(|campo| self.fichas_para(datos, campo, forma, &mut vigias));
                if let Some(f) = &fichas {
                    hijos.add(f.clone());
                }
                if let Some(tono) = forma.tono.as_ref().filter(|_| forma.color.is_none()) {
                    arriba.set_foreground(pincel_de_tono(self, tono));
                }
                if let Some(campo) = columna.color().as_ref().and_then(camino) {
                    let pintar = {
                        let arriba = arriba.downgrade();
                        let datos = datos.clone();
                        let campo = campo.clone();
                        let tabla = self.to_ref().downgrade();
                        move || {
                            let (Some(arriba), Some(tabla)) = (arriba.upgrade(), tabla.upgrade())
                            else {
                                return;
                            };
                            let tono = texto_de(datos.ruta(&campo));
                            // Sin tono (o uno que no es de los del tema), el
                            // color del texto: sin pincel no se veria.
                            arriba.set_foreground(
                                pincel_de_tono(&tabla, &tono)
                                    .or_else(|| pincel(&tabla, "TextFillColorPrimaryBrush")),
                            );
                        }
                    };
                    pintar();
                    vigias.push(datos.vigilar(&campo, pintar));
                }
                hijos.add(arriba.clone());
                hijos.add(abajo.clone());
                celdas.push(Celda {
                    arriba,
                    abajo,
                    fichas,
                });
            }
            filas.push(FilaPintada {
                datos: datos.clone(),
                celdas,
                _vigias: vigias,
            });
        }
        *self.filas.borrow_mut() = filas;
        self.invalidate_measure();
    }

    /// Las fichas de una celda: muestran el campo de la fila y le devuelven
    /// lo que se elige (y eligen la fila). No cogen el foco: la tabla se lo
    /// da con las flechas.
    fn fichas_para(
        &self,
        datos: &Datos,
        campo: &str,
        forma: &FormaDeColumna,
        vigias: &mut Vec<Rc<dyn Fn()>>,
    ) -> Ref<super::ajustes::Fichas> {
        let f = super::ajustes::Fichas::new();
        f.poner_valores(&forma.opciones);
        let poner = {
            let f = f.downgrade();
            let datos = datos.clone();
            let campo = campo.to_string();
            move || {
                if let Some(f) = f.upgrade() {
                    f.poner(&texto_de(datos.ruta(&campo)));
                }
            }
        };
        poner();
        vigias.push(datos.vigilar(campo, poner));
        if let Some(fijo) = &forma.fijo {
            let fijar = {
                let f = f.downgrade();
                let datos = datos.clone();
                let fijo = fijo.clone();
                move || {
                    if let Some(f) = f.upgrade() {
                        f.poner_fijo(texto_de(datos.ruta(&fijo)) == "si");
                        f.set_focusable(false);
                    }
                }
            };
            fijar();
            vigias.push(datos.vigilar(fijo, fijar));
        }
        f.set_focusable(false);
        let tabla = self.to_ref().downgrade();
        let datos = datos.clone();
        let campo = campo.to_string();
        f.al_cambiar(move |v| {
            datos.poner(&campo, v);
            if let Some(t) = tabla.upgrade() {
                t.set_current_value(Self::elegida_property(), Some(datos.clone()));
                t.focus();
            }
        });
        f
    }
}

// ── Detalle ─────────────────────────────────────────────────────────────────

/// Dos lineas sobre lo elegido: un titulo en acento y un texto.
#[repr(C)]
pub struct Detalle {
    base: Panel,
    lineas: RefCell<Option<(Ref<TextBlock>, Ref<TextBlock>)>>,
}

ferro_class!(Detalle: Panel);
ferro_class_info!(Detalle { new: Detalle::new });
ferro_impl_classes!(Detalle: VisualImpl, InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Detalle {
    pub fn titulo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Detalle, _>("Titulo", None)
    }
    pub fn texto_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Detalle, _>("Texto", None)
    }
} }

impl FerroObjectImpl for Detalle {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        let titulo = TextBlock::new();
        titulo.set_font_weight(ferroui_base::media::FontWeight::Bold);
        let texto = TextBlock::new();
        texto.set_text_wrapping(ferroui_base::media::TextWrapping::Wrap);
        this.children().add(titulo.clone());
        this.children().add(texto.clone());
        *this.lineas.borrow_mut() = Some((titulo, texto));
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let lineas = this.lineas.borrow();
        let Some((titulo, texto)) = lineas.as_ref() else {
            return;
        };
        if cambio.property() == Self::titulo_property().as_property() {
            titulo.set_text(this.get_value(Self::titulo_property()).as_deref());
        } else if cambio.property() == Self::texto_property().as_property() {
            texto.set_text(this.get_value(Self::texto_property()).as_deref());
        }
    }
}

impl StyledElementImpl for Detalle {
    /// El acento del titulo es un recurso del tema, y fuera del arbol no se
    /// encuentra: se pinta al entrar (la pagina puede recibir los datos antes
    /// de estar en la ventana).
    fn on_attached_to_logical_tree(this: &Self, e: &LogicalTreeAttachmentEventArgs) {
        Self::parent_on_attached_to_logical_tree(this, e);
        if let Some((titulo, _)) = this.lineas.borrow().as_ref() {
            if let Some(acento) = pincel(this, "AccentTextFillColorPrimaryBrush") {
                titulo.set_foreground(Some(acento));
            }
        }
    }
}

impl LayoutableImpl for Detalle {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let mut alto: f64 = 0.0;
        let mut ancho: f64 = 0.0;
        for h in this.children().snapshot().iter() {
            h.measure(Size::new(disponible.width, f64::INFINITY));
            alto += h.desired_size().height;
            ancho = ancho.max(h.desired_size().width);
        }
        Size::new(ancho, alto)
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let mut y = 0.0;
        for h in this.children().snapshot().iter() {
            let alto = h.desired_size().height;
            h.arrange(Rect::new(0.0, y, tamaño.width, alto));
            y += alto;
        }
        tamaño
    }
}

impl Detalle {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            lineas: RefCell::new(None),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }
}

// ── Pie, Cuenta y Boton ─────────────────────────────────────────────────────

/// El pie: las cuentas a la izquierda y los botones a la derecha, en una
/// linea si caben y en dos (cuentas arriba) si no.
#[repr(C)]
pub struct Pie {
    base: Panel,
    dos_lineas: Cell<bool>,
}

ferro_class!(Pie: Panel);
ferro_class_info!(Pie { new: Pie::new });
ferro_impl_classes!(Pie: FerroObjectImpl, StyledElementImpl, VisualImpl, InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

impl LayoutableImpl for Pie {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let (cuentas, botones) = this.partes();
        let medir = |v: &[Ref<Control>]| {
            let mut ancho = 0.0;
            let mut alto: f64 = 0.0;
            for h in v {
                h.measure(Size::new(f64::INFINITY, f64::INFINITY));
                ancho += h.desired_size().width + HUECO_COLUMNAS;
                alto = alto.max(h.desired_size().height);
            }
            (ancho, alto)
        };
        let (a1, h1) = medir(&cuentas);
        let (a2, h2) = medir(&botones);
        let dos = a1 + a2 > disponible.width;
        this.dos_lineas.set(dos);
        if dos {
            Size::new(a1.max(a2).min(disponible.width), h1 + HUECO + h2)
        } else {
            Size::new(a1 + a2, h1.max(h2))
        }
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let (cuentas, botones) = this.partes();
        let alto_cuentas = cuentas
            .iter()
            .map(|h| h.desired_size().height)
            .fold(0.0, f64::max);
        let alto_botones = botones
            .iter()
            .map(|h| h.desired_size().height)
            .fold(0.0, f64::max);
        let (y_cuentas, y_botones) = if this.dos_lineas.get() {
            (0.0, alto_cuentas + HUECO)
        } else {
            let alto = alto_cuentas.max(alto_botones);
            ((alto - alto_cuentas) / 2.0, (alto - alto_botones) / 2.0)
        };
        let mut x = 0.0;
        for h in &cuentas {
            let d = h.desired_size();
            h.arrange(Rect::new(x, y_cuentas, d.width, d.height));
            x += d.width + HUECO_COLUMNAS;
        }
        let mut x = tamaño.width;
        for h in botones.iter().rev() {
            let d = h.desired_size();
            x -= d.width;
            h.arrange(Rect::new(x, y_botones, d.width, d.height));
            x -= HUECO;
        }
        tamaño
    }
}

impl Pie {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            dos_lineas: Cell::new(false),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    fn partes(&self) -> (Vec<Ref<Control>>, Vec<Ref<Control>>) {
        self.children()
            .snapshot()
            .iter()
            .cloned()
            .partition(|h| h.cast::<Boton>().is_none())
    }
}

/// Un numero y lo que cuenta: `<Cuenta Valor="{Binding Total}" Texto="dispositivos"/>`
/// se lee «11 dispositivos». `Tono` le da color por su papel.
#[repr(C)]
pub struct Cuenta {
    base: TextBlock,
}

ferro_class!(Cuenta: TextBlock);
ferro_class_info!(Cuenta { new: Cuenta::new });
ferro_impl_classes!(Cuenta: TextBlockImpl, VisualImpl, LayoutableImpl, InteractiveImpl, InputElementImpl, ControlImpl);

ferro_properties! { impl Cuenta {
    pub fn valor_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Cuenta, _>("Valor", None)
    }
    pub fn texto_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Cuenta, _>("Texto", None)
    }
    pub fn tono_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Cuenta, _>("Tono", None)
    }
} }

impl FerroObjectImpl for Cuenta {
    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let p = cambio.property();
        if p == Self::valor_property().as_property() || p == Self::texto_property().as_property() {
            let valor = this.get_value(Self::valor_property());
            let texto = this.get_value(Self::texto_property());
            let junto = [valor, texto]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            this.set_text(Some(junto.as_str()));
        } else if p == Self::tono_property().as_property() {
            this.pintar_tono();
        }
    }
}

impl StyledElementImpl for Cuenta {
    fn on_attached_to_logical_tree(this: &Self, e: &LogicalTreeAttachmentEventArgs) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.pintar_tono();
    }
}

impl Cuenta {
    pub fn construct() -> Self {
        Self {
            base: TextBlock::construct(),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    fn pintar_tono(&self) {
        if let Some(tono) = self.get_value(Self::tono_property()) {
            if let Some(p) = pincel_de_tono(self, &tono) {
                self.set_foreground(Some(p));
            }
        }
    }
}

/// Un boton con su texto y la orden que da (`Orden="instalar"`): la pagina se
/// la pasa al programa. `Principal="si"` lo pinta con el acento.
#[repr(C)]
pub struct Boton {
    base: Button,
}

ferro_class!(Boton: Button);
ferro_class_info!(Boton { new: Boton::new });
ferro_impl_classes!(Boton: VisualImpl, LayoutableImpl, InteractiveImpl, InputElementImpl, ControlImpl, ContentControlImpl, TemplatedControlImpl);

ferro_properties! { impl Boton {
    pub fn texto_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Boton, _>("Texto", None)
    }
    pub fn orden_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Boton, _>("Orden", None)
    }
    pub fn principal_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Boton, _>("Principal", None)
    }
    /// `Ver="no"` lo quita (sin dejar hueco): `Ver="{Binding Llave.Raiz}"`
    /// lo saca solo cuando la fila elegida es la raiz.
    pub fn ver_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Boton, _>("Ver", None)
    }
} }

impl FerroObjectImpl for Boton {
    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        if cambio.property() == Self::texto_property().as_property() {
            let texto = this.get_value(Self::texto_property()).unwrap_or_default();
            this.set_content(Some(
                Rc::new(texto.to_uppercase()) as ferroui_base::BoxedValue
            ));
        } else if cambio.property() == Self::ver_property().as_property() {
            super::identidad::ver(this, this.get_value(Self::ver_property()));
        }
    }
}

impl StyledElementImpl for Boton {
    /// Un boton de pagina se viste como cualquier boton: sin esto el tema
    /// busca uno para `Boton`, no lo encuentra, y sale el texto pelado.
    fn style_key_override(_this: &Self) -> &'static ferroui_base::TypeInfo {
        Button::TYPE
    }

    fn on_attached_to_logical_tree(this: &Self, e: &LogicalTreeAttachmentEventArgs) {
        Self::parent_on_attached_to_logical_tree(this, e);
        if this.get_value(Self::principal_property()).as_deref() == Some("si") {
            let tema = this
                .try_find_resource(&ResourceKey::String("AccentButtonStyle".into()), None)
                .flatten()
                .and_then(|v| v.downcast_ref::<Ref<ControlTheme>>().cloned());
            if tema.is_some() {
                this.set_theme(tema);
            }
        }
    }
}

impl ButtonImpl for Boton {
    fn on_click(this: &Self) {
        Self::parent_on_click(this);
        let Some(orden) = this.orden() else { return };
        if let Some(pagina) = this.find_ancestor_of_type::<Pagina>(false) {
            pagina.ordenar(&orden);
        }
    }
}

impl Boton {
    pub fn construct() -> Self {
        Self {
            base: Button::construct(),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    pub fn orden(&self) -> Option<String> {
        self.get_value(Self::orden_property())
    }
}
