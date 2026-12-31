//! **Los controles para editar** de una pagina: `Interruptor`, `Desplegable`,
//! `Opciones`, `Deslizador`, `Interruptores`, `Seccion` y `Campo`.
//!
//! Ninguno trae su texto en el fichero. Cada uno nombra un ajuste por su
//! `Clave` (`<Deslizador Clave="fondo.fps"/>`) y de los datos de la pagina
//! saca su nombre, su ayuda, los valores que admite y el que tiene: el
//! fichero dice **que** ajustes van, en **que orden** y con **que control**, y
//! nada mas.
//!
//! # Lo que esperan de los datos
//!
//! ```text
//! Ajustes      un nodo por clave, con su nombre de bloque como campo:
//!   Id, Nombre, Ayuda, Tipo (elegir | si-no | numero),
//!   Valor        el elegido; los controles lo escriben aqui
//!   Valores      lista de {V, Etiqueta}, en el orden del bloque
//!   Min, Max, Paso   (solo numero)
//!   Cambiado     "si" mientras no se haya aplicado
//!   Visible      "no" si el filtro lo deja fuera
//! Orden        los mismos nodos, en el orden de los ficheros
//! Grupos       un nodo por grupo: Nombre, Total
//! SinAplicar   cuantos hay cambiados (lo que cuenta el pie)
//! Si, No, SinAplicarTexto   las palabras, en el idioma del escritorio
//! ```
//!
//! Lo rellena el programa que abre la pagina (en Eclipse, la fuente `claves`
//! de `lunarpagina`, que lee los mismos bloques de `claves.d` que el panel de
//! control). LunUI no sabe que es un fichero de claves: solo lee campos.
//!
//! # Un control que no cuadra
//!
//! Un `Interruptor` sobre un ajuste de seis valores, o una `Clave` que no
//! existe, **no se esconde**: en su sitio sale una linea en tono de aviso
//! que dice que pasa. Es lo mismo que hace el panel con un bloque malo: lo
//! malo se dice y no se aplica.

use super::controles::{pincel, pincel_de_tono, Pagina, HUECO, HUECO_COLUMNAS};
use super::datos::{Datos, Lista, Valor};
use ferroui_base::input::{
    InputElementImpl, InputElementImplExt, Key, KeyEventArgs, PointerEventArgs,
    PointerPressedEventArgs, PointerReleasedEventArgs,
};
use ferroui_base::interactivity::InteractiveImpl;
use ferroui_base::layout::LayoutableImpl;
use ferroui_base::media::{DrawingContext, FontWeight, IBrush, IPen, Pen};
use ferroui_base::{
    ferro_class, ferro_class_info, ferro_impl_classes, ferro_properties, instantiate,
    FerroObjectImpl, FerroObjectImplExt, FerroProperty, FerroPropertyChangedEventArgs, Rect, Ref,
    Size, StyledElementImpl, StyledElementImplExt, StyledProperty, StyledPropertyOptions,
    VisualImpl, VisualImplExt,
};
use ferroui_controls::{
    ComboBox, ComboBoxItem, Control, ControlImpl, Panel, PanelImpl, TextBlock, TextBox,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Lo que mide la llave de un interruptor: cinco pasos por dos y medio.
const LLAVE_ANCHO: f64 = 40.0;
const LLAVE_ALTO: f64 = 20.0;
/// El riel de un deslizador.
const RIEL_ANCHO: f64 = 300.0;
/// La raya que marca un ajuste sin aplicar, y lo que se aparta el texto de
/// ella.
const RAYA: f64 = 2.0;
const SANGRIA: f64 = 12.0;
/// El relleno de una ficha, a los lados.
const RELLENO_FICHA: f64 = 12.0;
/// Lo que se separa una fila de ajuste de la siguiente, arriba y abajo.
const RELLENO_FILA: f64 = 8.0;
/// El alto de un control: dos em de la letra de LunUI.
pub(crate) const ALTO_CONTROL: f64 = 32.0;

// ── leer los datos ──────────────────────────────────────────────────────────

/// Los datos de la pagina que tiene encima un control.
pub(crate) fn datos_de(control: &Control) -> Option<Datos> {
    control
        .data_context()
        .and_then(|d| d.downcast_ref::<Datos>().cloned())
}

/// El nodo del ajuste `clave` (`Ajustes.<clave>`). Se lee campo a campo y no
/// con una ruta, porque las claves llevan puntos (`fondo.fps`).
fn nodo_de(datos: &Datos, clave: &str) -> Option<Datos> {
    match datos.leer("Ajustes")? {
        Valor::Nodo(ajustes) => match ajustes.leer(clave)? {
            Valor::Nodo(n) => Some(n),
            _ => None,
        },
        _ => None,
    }
}

fn texto(n: &Datos, campo: &str) -> String {
    n.texto(campo).unwrap_or_default()
}

/// Una palabra de la interfaz que dan los datos (`Si`, `No`, `SinAplicarTexto`),
/// o la española si no la dan.
fn palabra(datos: Option<&Datos>, campo: &str, defecto: &str) -> String {
    datos
        .and_then(|d| d.texto(campo))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| defecto.to_string())
}

/// Los valores que admite un ajuste, como `(valor, etiqueta)`: los de su
/// lista o, para un numero, de `Min` a `Max` de `Paso` en `Paso`.
fn valores_de(n: &Datos) -> Vec<(String, String)> {
    if texto(n, "Tipo") == "numero" {
        let num = |c: &str| texto(n, c).parse::<i64>().ok();
        let (Some(min), Some(max)) = (num("Min"), num("Max")) else {
            return Vec::new();
        };
        let paso = num("Paso").filter(|p| *p > 0).unwrap_or(1);
        // Un riel de mas de 256 paradas no se puede ni pintar ni recorrer con
        // las flechas; un bloque asi es un error de datos.
        if max < min || (max - min) / paso > 256 {
            return Vec::new();
        }
        return (0..=(max - min) / paso)
            .map(|i| (min + i * paso).to_string())
            .map(|v| (v.clone(), v))
            .collect();
    }
    match n.leer("Valores") {
        Some(Valor::Lista(Lista(filas))) => filas
            .iter()
            .map(|f| {
                let v = texto(f, "V");
                let e = f.texto("Etiqueta").filter(|e| !e.is_empty());
                (v.clone(), e.unwrap_or(v))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Coincide una clave con un patron de `Claves`: el nombre tal cual, o un
/// prefijo seguido de `*` (`lectura.*`).
pub fn encaja(patron: &str, clave: &str) -> bool {
    match patron.strip_suffix('*') {
        Some(prefijo) => clave.starts_with(prefijo),
        None => patron == clave,
    }
}

/// Un trazo de un pincel, de `grueso` px.
pub(crate) fn trazo(pincel: &Rc<dyn IBrush>, grueso: f64) -> Rc<dyn IPen> {
    Pen::with_brush(Some(pincel.clone()), grueso).into()
}

/// El radio de esquina del tema (4 en Corona y en tecno).
pub(crate) fn radio(desde: &Control) -> f32 {
    desde
        .try_find_resource(
            &ferroui_base::controls::ResourceKey::String("ControlCornerRadius".into()),
            None,
        )
        .flatten()
        .and_then(|v| v.downcast_ref::<ferroui_base::CornerRadius>().copied())
        .map_or(4.0, |r| r.top_left as f32)
}

/// El anillo de foco de LunUI: 2 px en el color del texto, separado 1 px.
pub(crate) fn pintar_foco(control: &Control, contexto: &mut DrawingContext, caja: Rect) {
    if !control.is_focused() {
        return;
    }
    if let Some(p) = pincel(control, "TextFillColorPrimaryBrush") {
        let r = radio(control) + 2.0;
        contexto.draw_rectangle_outline(
            &trazo(&p, 2.0),
            Rect::new(
                caja.x - 2.0,
                caja.y - 2.0,
                caja.width + 4.0,
                caja.height + 4.0,
            ),
            r,
        );
    }
}

type AlCambiar = RefCell<Option<Rc<dyn Fn(String)>>>;

fn avisar_cambio(f: &AlCambiar, v: String) {
    let f = f.borrow().clone();
    if let Some(f) = f {
        f(v);
    }
}

// ── Llave: el interruptor de dibujo ─────────────────────────────────────────

/// La llave de un interruptor y su texto al lado. Un clic, la barra
/// espaciadora o Intro la cambian.
#[repr(C)]
pub struct Llave {
    base: Panel,
    texto: RefCell<Option<Ref<TextBlock>>>,
    encendida: Cell<bool>,
    /// El texto es el estado (`Sí`/`No`) y se apaga con ella; en una rejilla
    /// es el nombre del ajuste, que solo se atenua.
    texto_es_estado: Cell<bool>,
    al_cambiar: AlCambiar,
}

ferro_class!(Llave: Panel);
ferro_impl_classes!(Llave: InteractiveImpl, ControlImpl, PanelImpl);

impl FerroObjectImpl for Llave {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        this.set_focusable(true);
        this.set_background(Some(
            ferroui_base::media::Brushes::transparent() as Rc<dyn IBrush>
        ));
        let t = TextBlock::new();
        this.children().add(t.clone());
        *this.texto.borrow_mut() = Some(t);
    }
}

impl InputElementImpl for Llave {
    fn on_pointer_pressed(this: &Self, e: &PointerPressedEventArgs) {
        Self::parent_on_pointer_pressed(this, e);
        this.focus();
        this.cambiar();
        e.set_handled(true);
    }

    fn on_key_down(this: &Self, e: &KeyEventArgs) {
        Self::parent_on_key_down(this, e);
        if matches!(e.key, Key::Space | Key::Return) {
            this.cambiar();
            e.set_handled(true);
        }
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

impl LayoutableImpl for Llave {
    fn measure_override(this: &Self, _disponible: Size) -> Size {
        let mut ancho = LLAVE_ANCHO;
        let mut alto = LLAVE_ALTO;
        if let Some(t) = this.texto.borrow().as_ref() {
            t.measure(Size::new(f64::INFINITY, f64::INFINITY));
            let d = t.desired_size();
            if d.width > 0.0 {
                ancho += HUECO + d.width;
            }
            alto = alto.max(d.height);
        }
        Size::new(ancho, alto)
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        if let Some(t) = this.texto.borrow().as_ref() {
            let d = t.desired_size();
            t.arrange(Rect::new(
                LLAVE_ANCHO + HUECO,
                (tamaño.height - d.height) / 2.0,
                d.width,
                d.height,
            ));
        }
        tamaño
    }
}

impl VisualImpl for Llave {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let caja = this.caja();
        let r = radio(this);
        let encendida = this.encendida.get();
        let lado = LLAVE_ALTO - 8.0;
        let y = caja.y + 4.0;
        if encendida {
            if let Some(acento) = pincel(this, "AccentFillColorDefaultBrush") {
                contexto.fill_rectangle(&acento, caja, r);
            }
            if let Some(fondo) = pincel(this, "SolidBackgroundFillColorBaseBrush") {
                contexto.fill_rectangle(
                    &fondo,
                    Rect::new(caja.x + LLAVE_ANCHO - 4.0 - lado, y, lado, lado),
                    (r / 2.0).max(1.0),
                );
            }
        } else {
            if let Some(placa) = pincel(this, "ControlFillColorDefaultBrush") {
                contexto.fill_rectangle(&placa, caja, r);
            }
            if let Some(borde) = pincel(this, "ControlStrongFillColorDisabledBrush") {
                contexto.draw_rectangle_outline(
                    &trazo(&borde, 1.0),
                    Rect::new(
                        caja.x + 0.5,
                        caja.y + 0.5,
                        caja.width - 1.0,
                        caja.height - 1.0,
                    ),
                    r,
                );
            }
            if let Some(tenue) = pincel(this, "TextFillColorSecondaryBrush") {
                contexto.fill_rectangle(
                    &tenue,
                    Rect::new(caja.x + 4.0, y, lado, lado),
                    (r / 2.0).max(1.0),
                );
            }
        }
        pintar_foco(this, contexto, caja);
    }
}

impl Llave {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            texto: RefCell::new(None),
            encendida: Cell::new(false),
            texto_es_estado: Cell::new(true),
            al_cambiar: RefCell::new(None),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    fn caja(&self) -> Rect {
        let alto = self.bounds().height;
        Rect::new(
            0.0,
            ((alto - LLAVE_ALTO) / 2.0).max(0.0),
            LLAVE_ANCHO,
            LLAVE_ALTO,
        )
    }

    pub fn encendida(&self) -> bool {
        self.encendida.get()
    }

    /// Enciende o apaga sin avisar (lo que viene de los datos).
    pub fn poner(&self, encendida: bool) {
        self.encendida.set(encendida);
        self.pintar_texto();
        self.invalidate_visual();
    }

    pub fn poner_texto(&self, texto: &str, es_estado: bool) {
        self.texto_es_estado.set(es_estado);
        if let Some(t) = self.texto.borrow().as_ref() {
            t.set_text(Some(texto));
        }
        self.pintar_texto();
    }

    fn pintar_texto(&self) {
        let clave = if self.encendida.get() {
            "TextFillColorPrimaryBrush"
        } else {
            "TextFillColorSecondaryBrush"
        };
        if let Some(t) = self.texto.borrow().as_ref() {
            t.set_foreground(pincel(self, clave));
        }
    }

    pub fn al_cambiar(&self, f: impl Fn(String) + 'static) {
        *self.al_cambiar.borrow_mut() = Some(Rc::new(f));
    }

    /// Lo que hace un clic: cambia y avisa (`"si"` o `"no"`).
    pub fn cambiar(&self) {
        let ahora = !self.encendida.get();
        self.poner(ahora);
        avisar_cambio(&self.al_cambiar, if ahora { "si" } else { "no" }.into());
    }

    /// El texto que se ve al lado (`Sí`, `No`, o el nombre en una rejilla).
    pub fn texto(&self) -> Option<String> {
        self.texto.borrow().as_ref().and_then(|t| t.text())
    }
}

impl StyledElementImpl for Llave {
    fn on_attached_to_logical_tree(
        this: &Self,
        e: &ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs,
    ) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.pintar_texto();
    }
}

// ── Fichas: las opciones a la vista ─────────────────────────────────────────

/// Una ficha por valor, en fila; la elegida en acento. Un clic elige, y las
/// flechas mueven la eleccion.
#[repr(C)]
pub struct Fichas {
    base: Panel,
    fichas: RefCell<Vec<(String, Ref<TextBlock>)>>,
    elegida: Cell<usize>,
    al_cambiar: AlCambiar,
    /// Se ve, atenuada, pero no se cambia (un servicio esencial).
    fijo: Cell<bool>,
}

ferro_class!(Fichas: Panel);
ferro_class_info!(Fichas { new: Fichas::new });
ferro_impl_classes!(Fichas: InteractiveImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Fichas {
    /// Las fichas: `valor:Etiqueta` separadas por espacios, con `_` donde la
    /// etiqueta lleva un espacio (`todos:Todos parados:Sin_arrancar`).
    pub fn valores_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Fichas, _>("Valores", None)
    }
    pub fn valor_property() -> StyledProperty<Option<String>> {
        // En los dos sentidos por defecto: la ficha elegida vuelve a los
        // datos.
        FerroProperty::register_with::<Fichas, _>(
            "Valor",
            StyledPropertyOptions::new(None).default_binding_mode(ferroui_base::data::BindingMode::TwoWay),
        )
    }
    /// `Fijo="si"`: se ve pero no se cambia.
    pub fn fijo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Fichas, _>("Fijo", None)
    }
} }

impl FerroObjectImpl for Fichas {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        this.set_focusable(true);
        this.set_background(Some(
            ferroui_base::media::Brushes::transparent() as Rc<dyn IBrush>
        ));
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let p = cambio.property();
        if p == Self::valores_property().as_property() {
            let texto = this.get_value(Self::valores_property()).unwrap_or_default();
            this.poner_valores(&leer_valores(&texto));
            if let Some(v) = this.get_value(Self::valor_property()) {
                this.poner(&v);
            }
        } else if p == Self::valor_property().as_property() {
            if let Some(v) = this.get_value(Self::valor_property()) {
                this.poner(&v);
            }
        } else if p == Self::fijo_property().as_property() {
            this.poner_fijo(this.get_value(Self::fijo_property()).as_deref() == Some("si"));
        }
    }
}

/// `valor:Etiqueta valor2:Etiqueta_larga` en pares; sin `:`, la etiqueta es
/// el valor.
pub(crate) fn leer_valores(texto: &str) -> Vec<(String, String)> {
    texto
        .split_whitespace()
        .map(|par| {
            let (v, e) = par.split_once(':').unwrap_or((par, par));
            (v.to_string(), e.replace('_', " "))
        })
        .collect()
}

impl InputElementImpl for Fichas {
    fn on_pointer_pressed(this: &Self, e: &PointerPressedEventArgs) {
        Self::parent_on_pointer_pressed(this, e);
        if this.fijo.get() {
            return;
        }
        this.focus();
        let x = e.get_position(Some(this)).x;
        let i = this.fichas.borrow().iter().position(|(_, t)| {
            x >= t.bounds().x - RELLENO_FICHA && x < t.bounds().right() + RELLENO_FICHA
        });
        if let Some(i) = i {
            this.elegir(i);
        }
        e.set_handled(true);
    }

    fn on_key_down(this: &Self, e: &KeyEventArgs) {
        Self::parent_on_key_down(this, e);
        let n = this.fichas.borrow().len();
        if n == 0 || this.fijo.get() {
            return;
        }
        let i = this.elegida.get();
        let nuevo = match e.key {
            Key::Left => i.saturating_sub(1),
            Key::Right => (i + 1).min(n - 1),
            Key::Home => 0,
            Key::End => n - 1,
            _ => return,
        };
        this.elegir(nuevo);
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

impl LayoutableImpl for Fichas {
    fn measure_override(this: &Self, _disponible: Size) -> Size {
        let mut ancho = 0.0;
        for (_, t) in this.fichas.borrow().iter() {
            t.measure(Size::new(f64::INFINITY, f64::INFINITY));
            ancho += t.desired_size().width + 2.0 * RELLENO_FICHA;
        }
        let n = this.fichas.borrow().len();
        ancho += 4.0 * n.saturating_sub(1) as f64;
        Size::new(ancho, ALTO_CONTROL)
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let mut x = 0.0;
        for (_, t) in this.fichas.borrow().iter() {
            let d = t.desired_size();
            t.arrange(Rect::new(
                x + RELLENO_FICHA,
                (tamaño.height - d.height) / 2.0,
                d.width,
                d.height,
            ));
            x += d.width + 2.0 * RELLENO_FICHA + 4.0;
        }
        tamaño
    }
}

impl VisualImpl for Fichas {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let r = radio(this);
        let alto = this.bounds().height;
        let placa = pincel(this, "ControlFillColorDefaultBrush");
        let borde = pincel(this, "ControlStrokeColorDefaultBrush");
        let acento = pincel(this, "AccentFillColorDefaultBrush");
        let sel = pincel(this, "ControlFillColorSecondaryBrush");
        for (i, (_, t)) in this.fichas.borrow().iter().enumerate() {
            let b = t.bounds();
            let caja = Rect::new(
                b.x - RELLENO_FICHA,
                0.0,
                b.width + 2.0 * RELLENO_FICHA,
                alto,
            );
            let elegida = i == this.elegida.get();
            if let Some(f) = if elegida { &sel } else { &placa } {
                contexto.fill_rectangle(f, caja, r);
            }
            if let Some(b) = if elegida { &acento } else { &borde } {
                contexto.draw_rectangle_outline(
                    &trazo(b, 1.0),
                    Rect::new(caja.x + 0.5, 0.5, caja.width - 1.0, alto - 1.0),
                    r,
                );
            }
            if elegida && this.is_focused() {
                pintar_foco(this, contexto, caja);
            }
        }
    }
}

impl Fichas {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            fichas: RefCell::new(Vec::new()),
            elegida: Cell::new(0),
            al_cambiar: RefCell::new(None),
            fijo: Cell::new(false),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    pub fn poner_valores(&self, valores: &[(String, String)]) {
        let hijos = self.children();
        for (_, t) in self.fichas.borrow_mut().drain(..) {
            hijos.remove(t);
        }
        let mut fichas = Vec::new();
        for (v, e) in valores {
            let t = TextBlock::new();
            t.set_text(Some(e.as_str()));
            hijos.add(t.clone());
            fichas.push((v.clone(), t));
        }
        *self.fichas.borrow_mut() = fichas;
        self.pintar_textos();
        self.invalidate_measure();
    }

    /// Elige el valor `v` sin avisar.
    pub fn poner(&self, v: &str) {
        if let Some(i) = self.fichas.borrow().iter().position(|(x, _)| x == v) {
            self.elegida.set(i);
        }
        self.pintar_textos();
        self.invalidate_visual();
    }

    pub fn elegida(&self) -> Option<String> {
        self.fichas
            .borrow()
            .get(self.elegida.get())
            .map(|(v, _)| v.clone())
    }

    pub fn al_cambiar(&self, f: impl Fn(String) + 'static) {
        *self.al_cambiar.borrow_mut() = Some(Rc::new(f));
    }

    pub fn elegir(&self, i: usize) {
        let v = self.fichas.borrow().get(i).map(|(v, _)| v.clone());
        let Some(v) = v else { return };
        let cambia = i != self.elegida.get();
        self.elegida.set(i);
        self.pintar_textos();
        self.invalidate_visual();
        if cambia {
            self.set_current_value(Self::valor_property(), Some(v.clone()));
            avisar_cambio(&self.al_cambiar, v);
        }
    }

    /// Fija o suelta: fija se ve atenuada y no admite cambios.
    pub fn poner_fijo(&self, fijo: bool) {
        self.fijo.set(fijo);
        self.set_focusable(!fijo);
        self.set_opacity(if fijo { 0.55 } else { 1.0 });
        self.invalidate_visual();
    }

    pub fn es_fijo(&self) -> bool {
        self.fijo.get()
    }

    /// Cuantas fichas tiene, y cual esta elegida.
    pub fn numero(&self) -> usize {
        self.fichas.borrow().len()
    }

    pub fn indice(&self) -> usize {
        self.elegida.get()
    }

    fn pintar_textos(&self) {
        let acento = pincel(self, "AccentTextFillColorPrimaryBrush");
        let texto = pincel(self, "TextFillColorPrimaryBrush");
        for (i, (_, t)) in self.fichas.borrow().iter().enumerate() {
            let elegida = i == self.elegida.get();
            t.set_foreground(if elegida {
                acento.clone()
            } else {
                texto.clone()
            });
            t.set_font_weight(if elegida {
                FontWeight::Bold
            } else {
                FontWeight::Normal
            });
        }
    }
}

impl StyledElementImpl for Fichas {
    fn on_attached_to_logical_tree(
        this: &Self,
        e: &ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs,
    ) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.pintar_textos();
    }
}

// ── Riel: el deslizador de dibujo ───────────────────────────────────────────

/// Un riel con una parada por valor admitido: el tirador solo se para en
/// ellas. Se arrastra, se pulsa donde se quiera o se mueve con las flechas
/// (Inicio y Fin van a los extremos). A la derecha, el valor elegido.
#[repr(C)]
pub struct Riel {
    base: Panel,
    paradas: RefCell<Vec<(String, String)>>,
    /// Los numeros bajo el riel: unos pocos, no todos.
    marcas: RefCell<Vec<(usize, Ref<TextBlock>)>>,
    valor: RefCell<Option<Ref<TextBlock>>>,
    elegida: Cell<usize>,
    arrastrando: Cell<bool>,
    al_cambiar: AlCambiar,
}

ferro_class!(Riel: Panel);
ferro_impl_classes!(Riel: InteractiveImpl, ControlImpl, PanelImpl);

/// Cuantos numeros caben bajo el riel sin pisarse.
const MARCAS_MAX: usize = 9;

impl FerroObjectImpl for Riel {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        this.set_focusable(true);
        this.set_background(Some(
            ferroui_base::media::Brushes::transparent() as Rc<dyn IBrush>
        ));
        let v = TextBlock::new();
        this.children().add(v.clone());
        *this.valor.borrow_mut() = Some(v);
    }
}

impl InputElementImpl for Riel {
    fn on_pointer_pressed(this: &Self, e: &PointerPressedEventArgs) {
        Self::parent_on_pointer_pressed(this, e);
        this.focus();
        let x = e.get_position(Some(this)).x;
        if x <= RIEL_ANCHO + HUECO {
            this.arrastrando.set(true);
            e.pointer().capture(Some(&this.to_ref().upcast()));
            this.ir_a_x(x);
        }
        e.set_handled(true);
    }

    fn on_pointer_moved(this: &Self, e: &PointerEventArgs) {
        Self::parent_on_pointer_moved(this, e);
        if this.arrastrando.get() {
            this.ir_a_x(e.get_position(Some(this)).x);
        }
    }

    fn on_pointer_released(this: &Self, e: &PointerReleasedEventArgs) {
        Self::parent_on_pointer_released(this, e);
        if this.arrastrando.replace(false) {
            e.pointer().capture(None);
        }
    }

    fn on_key_down(this: &Self, e: &KeyEventArgs) {
        Self::parent_on_key_down(this, e);
        let n = this.paradas.borrow().len();
        if n == 0 {
            return;
        }
        let i = this.elegida.get();
        let nuevo = match e.key {
            Key::Left | Key::Down => i.saturating_sub(1),
            Key::Right | Key::Up => (i + 1).min(n - 1),
            Key::Home => 0,
            Key::End => n - 1,
            _ => return,
        };
        this.elegir(nuevo);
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

impl LayoutableImpl for Riel {
    fn measure_override(this: &Self, _disponible: Size) -> Size {
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        // El valor de la derecha mide lo que la etiqueta mas larga, para que
        // el riel no baile al moverlo.
        let mut ancho_valor: f64 = 0.0;
        if let Some(v) = this.valor.borrow().as_ref() {
            let antes = v.text();
            for (_, e) in this.paradas.borrow().iter() {
                v.set_text(Some(e.as_str()));
                v.measure(libre);
                ancho_valor = ancho_valor.max(v.desired_size().width);
            }
            v.set_text(antes.as_deref());
            v.measure(libre);
        }
        let mut alto_marcas: f64 = 0.0;
        for (_, m) in this.marcas.borrow().iter() {
            m.measure(libre);
            alto_marcas = alto_marcas.max(m.desired_size().height);
        }
        Size::new(
            RIEL_ANCHO + HUECO_COLUMNAS + ancho_valor,
            (LLAVE_ALTO + alto_marcas).max(ALTO_CONTROL),
        )
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let n = this.paradas.borrow().len();
        // Donde iria cada numero: centrado en su parada, y la primera y la
        // ultima sin salirse del riel.
        let marcas = this.marcas.borrow();
        let sitios: Vec<(f64, f64)> = marcas
            .iter()
            .map(|(i, m)| {
                let ancho = m.desired_size().width;
                let x = this.x_de(*i, n);
                let x = if *i == 0 {
                    x
                } else if *i + 1 == n {
                    x - ancho
                } else {
                    x - ancho / 2.0
                };
                (x, ancho)
            })
            .collect();
        // Los que pisarian al anterior no se escriben (una etiqueta larga
        // como «Automática» tapa a sus vecinos); el ultimo siempre, y si pisa,
        // cede el de antes.
        let mut se_ve = vec![false; sitios.len()];
        let mut fin = f64::NEG_INFINITY;
        for (k, (x, ancho)) in sitios.iter().enumerate() {
            if *x >= fin + HUECO {
                se_ve[k] = true;
                fin = x + ancho;
            }
        }
        if let Some(ultimo) = sitios.len().checked_sub(1) {
            if !se_ve[ultimo] {
                se_ve[ultimo] = true;
                let x_ultimo = sitios[ultimo].0;
                for k in (0..ultimo).rev() {
                    if se_ve[k] && sitios[k].0 + sitios[k].1 + HUECO > x_ultimo && k > 0 {
                        se_ve[k] = false;
                    } else if se_ve[k] {
                        break;
                    }
                }
            }
        }
        for (k, (_, m)) in marcas.iter().enumerate() {
            // Transparente y no oculto: ocultarlo aqui volveria a medir.
            let d = m.desired_size();
            m.set_opacity(if se_ve[k] { 1.0 } else { 0.0 });
            m.arrange(Rect::new(sitios[k].0, LLAVE_ALTO, d.width, d.height));
        }
        drop(marcas);
        if let Some(v) = this.valor.borrow().as_ref() {
            let d = v.desired_size();
            v.arrange(Rect::new(
                tamaño.width - d.width,
                (LLAVE_ALTO - d.height) / 2.0 + 2.0,
                d.width,
                d.height,
            ));
        }
        tamaño
    }
}

impl VisualImpl for Riel {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let n = this.paradas.borrow().len();
        if n == 0 {
            return;
        }
        let i = this.elegida.get().min(n - 1);
        let y = LLAVE_ALTO / 2.0;
        let apagado = pincel(this, "ControlStrongFillColorDisabledBrush");
        let acento = pincel(this, "AccentFillColorDefaultBrush");
        let fondo = pincel(this, "SolidBackgroundFillColorBaseBrush");
        let xi = this.x_de(i, n);
        if let Some(a) = &apagado {
            contexto.fill_rectangle(a, Rect::new(0.0, y - 1.0, RIEL_ANCHO, 2.0), 0.0);
        }
        if let Some(a) = &acento {
            contexto.fill_rectangle(a, Rect::new(0.0, y - 1.0, xi, 2.0), 0.0);
        }
        // Las paradas, si caben a la vista: una raya de 10 px por valor.
        if n <= 64 {
            for k in 0..n {
                let p = if k <= i { &acento } else { &apagado };
                if let Some(p) = p {
                    let x = this.x_de(k, n).min(RIEL_ANCHO - 1.0);
                    contexto.fill_rectangle(p, Rect::new(x, y - 5.0, 1.0, 10.0), 0.0);
                }
            }
        }
        let tirador = Rect::new((xi - 4.0).clamp(0.0, RIEL_ANCHO - 8.0), y - 10.0, 8.0, 20.0);
        if let Some(f) = &fondo {
            contexto.fill_rectangle(
                f,
                Rect::new(
                    tirador.x - 2.0,
                    tirador.y,
                    tirador.width + 4.0,
                    tirador.height,
                ),
                2.0,
            );
        }
        if let Some(a) = &acento {
            contexto.fill_rectangle(a, tirador, 2.0);
        }
        pintar_foco(this, contexto, tirador);
    }
}

impl Riel {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            paradas: RefCell::new(Vec::new()),
            marcas: RefCell::new(Vec::new()),
            valor: RefCell::new(None),
            elegida: Cell::new(0),
            arrastrando: Cell::new(false),
            al_cambiar: RefCell::new(None),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    fn x_de(&self, i: usize, n: usize) -> f64 {
        if n <= 1 {
            return 0.0;
        }
        RIEL_ANCHO * i as f64 / (n - 1) as f64
    }

    fn ir_a_x(&self, x: f64) {
        let n = self.paradas.borrow().len();
        if n == 0 {
            return;
        }
        let i = ((x / RIEL_ANCHO) * (n - 1) as f64)
            .round()
            .clamp(0.0, (n - 1) as f64);
        self.elegir(i as usize);
    }

    pub fn poner_valores(&self, paradas: Vec<(String, String)>) {
        let hijos = self.children();
        for (_, m) in self.marcas.borrow_mut().drain(..) {
            hijos.remove(m);
        }
        let n = paradas.len();
        // Que numeros se escriben debajo: todos si son pocos; si no, los
        // extremos y unos cuantos repartidos.
        let cuales: Vec<usize> = if n <= MARCAS_MAX {
            (0..n).collect()
        } else {
            let tramos = 4;
            (0..=tramos).map(|k| k * (n - 1) / tramos).collect()
        };
        let tenue = pincel(self, "TextFillColorDisabledBrush");
        let mut marcas = Vec::new();
        for i in cuales {
            let m = TextBlock::new();
            m.set_text(Some(paradas[i].1.as_str()));
            m.set_font_size(12.0);
            m.set_foreground(tenue.clone());
            hijos.add(m.clone());
            marcas.push((i, m));
        }
        *self.paradas.borrow_mut() = paradas;
        *self.marcas.borrow_mut() = marcas;
        self.pintar_textos();
        self.invalidate_measure();
    }

    pub fn poner(&self, v: &str) {
        if let Some(i) = self.paradas.borrow().iter().position(|(x, _)| x == v) {
            self.elegida.set(i);
        }
        self.pintar_textos();
        self.invalidate_visual();
    }

    pub fn elegida(&self) -> Option<String> {
        self.paradas
            .borrow()
            .get(self.elegida.get())
            .map(|(v, _)| v.clone())
    }

    pub fn al_cambiar(&self, f: impl Fn(String) + 'static) {
        *self.al_cambiar.borrow_mut() = Some(Rc::new(f));
    }

    pub fn elegir(&self, i: usize) {
        let v = self.paradas.borrow().get(i).map(|(v, _)| v.clone());
        let Some(v) = v else { return };
        let cambia = i != self.elegida.get();
        self.elegida.set(i);
        self.pintar_textos();
        self.invalidate_visual();
        if cambia {
            avisar_cambio(&self.al_cambiar, v);
        }
    }

    fn pintar_textos(&self) {
        let i = self.elegida.get();
        let acento = pincel(self, "AccentTextFillColorPrimaryBrush");
        let tenue = pincel(self, "TextFillColorDisabledBrush");
        for (k, m) in self.marcas.borrow().iter() {
            m.set_foreground(if *k == i {
                acento.clone()
            } else {
                tenue.clone()
            });
        }
        if let Some(v) = self.valor.borrow().as_ref() {
            let e = self.paradas.borrow().get(i).map(|(_, e)| e.clone());
            v.set_text(e.as_deref());
        }
    }
}

impl StyledElementImpl for Riel {
    fn on_attached_to_logical_tree(
        this: &Self,
        e: &ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs,
    ) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.pintar_textos();
    }
}

// ── la fila de un ajuste ────────────────────────────────────────────────────

/// Que control pide la pagina para un ajuste.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clase {
    Interruptor,
    Desplegable,
    Opciones,
    Deslizador,
}

impl Clase {
    fn nombre(self) -> &'static str {
        match self {
            Clase::Interruptor => "Interruptor",
            Clase::Desplegable => "Desplegable",
            Clase::Opciones => "Opciones",
            Clase::Deslizador => "Deslizador",
        }
    }

    /// Si este control sabe editar un ajuste de `tipo` con `n` valores, o
    /// por que no.
    pub fn admite(self, tipo: &str, n: usize) -> Result<(), String> {
        let ok = match self {
            Clase::Interruptor => tipo == "si-no" && n == 2,
            Clase::Desplegable | Clase::Opciones => matches!(tipo, "elegir" | "si-no") && n > 0,
            Clase::Deslizador => matches!(tipo, "elegir" | "numero") && n > 1,
        };
        if ok {
            return Ok(());
        }
        let pide = match self {
            Clase::Interruptor => "un si-no",
            Clase::Desplegable | Clase::Opciones => "un elegir",
            Clase::Deslizador => "un numero o un elegir de varios valores",
        };
        Err(format!(
            "{} pide {pide} y el bloque es {tipo} con {n} valores",
            self.nombre()
        ))
    }
}

/// Lo que comparten las cuatro filas: etiqueta y ayuda a la izquierda, el
/// control en la columna de la derecha (la misma para toda la pagina), y la
/// raya de «sin aplicar».
struct Fila {
    clase: Clase,
    etiqueta: RefCell<Option<Ref<TextBlock>>>,
    marca: RefCell<Option<Ref<TextBlock>>>,
    ayuda: RefCell<Option<Ref<TextBlock>>>,
    editor: RefCell<Option<Ref<Control>>>,
    nodo: RefCell<Option<Datos>>,
    cambiado: Cell<bool>,
    vigias: RefCell<Vec<Rc<dyn Fn()>>>,
    /// Lo que manda la vista: una fila de error ocupa todo el ancho.
    error: Cell<bool>,
    /// Lo que se suscribio al desplegable de FerroUI.
    suscripcion: RefCell<Option<Rc<dyn ferroui_base::reactive::IDisposable>>>,
}

impl Fila {
    fn nueva(clase: Clase) -> Self {
        Fila {
            clase,
            etiqueta: RefCell::new(None),
            marca: RefCell::new(None),
            ayuda: RefCell::new(None),
            editor: RefCell::new(None),
            nodo: RefCell::new(None),
            cambiado: Cell::new(false),
            vigias: RefCell::new(Vec::new()),
            error: Cell::new(false),
            suscripcion: RefCell::new(None),
        }
    }

    fn limpiar(&self, panel: &Panel) {
        if let Some(s) = self.suscripcion.borrow_mut().take() {
            s.dispose();
        }
        self.vigias.borrow_mut().clear();
        *self.nodo.borrow_mut() = None;
        self.etiqueta.borrow_mut().take();
        self.marca.borrow_mut().take();
        self.ayuda.borrow_mut().take();
        self.editor.borrow_mut().take();
        panel.children().clear();
    }

    /// Hace la fila otra vez con los datos de ahora.
    fn armar(&self, panel: &Panel, clave: Option<String>) {
        self.limpiar(panel);
        self.error.set(false);
        let Some(clave) = clave.filter(|c| !c.is_empty()) else {
            return;
        };
        let datos = datos_de(panel);
        let Some(datos) = datos else { return };
        let Some(nodo) = nodo_de(&datos, &clave) else {
            self.armar_error(
                panel,
                &format!("«{clave}»: no hay ningún ajuste con ese nombre"),
            );
            return;
        };
        let valores = valores_de(&nodo);
        let tipo = texto(&nodo, "Tipo");
        if let Err(e) = self.clase.admite(&tipo, valores.len()) {
            self.armar_error(panel, &format!("«{clave}»: {e}"));
            return;
        }

        let etiqueta = TextBlock::new();
        etiqueta.set_text(Some(texto(&nodo, "Nombre").as_str()));
        etiqueta.set_text_trimming(<dyn ferroui_base::media::TextTrimming>::character_ellipsis());
        let marca = TextBlock::new();
        marca.set_text(Some(
            format!(
                "· {}",
                palabra(Some(&datos), "SinAplicarTexto", "sin aplicar")
            )
            .as_str(),
        ));
        marca.set_font_size(13.0);
        marca.set_is_visible(false);
        marca.set_foreground(pincel(panel, "AccentTextFillColorPrimaryBrush"));
        let ayuda = TextBlock::new();
        ayuda.set_text(Some(texto(&nodo, "Ayuda").as_str()));
        ayuda.set_font_size(13.0);
        ayuda.set_text_trimming(<dyn ferroui_base::media::TextTrimming>::character_ellipsis());
        ayuda.set_foreground(pincel(panel, "TextFillColorSecondaryBrush"));
        panel.children().add(etiqueta.clone());
        panel.children().add(marca.clone());
        panel.children().add(ayuda.clone());

        let editor = self.armar_editor(panel, &datos, &nodo, valores);
        panel.children().add(editor.clone());
        *self.etiqueta.borrow_mut() = Some(etiqueta);
        *self.marca.borrow_mut() = Some(marca.clone());
        *self.ayuda.borrow_mut() = Some(ayuda);
        *self.editor.borrow_mut() = Some(editor);

        // Lo que cambia en los datos se ve sin rehacer la fila.
        let mut vigias = Vec::new();
        let visible = {
            let panel = panel.to_ref().downgrade();
            let nodo = nodo.clone();
            move || {
                if let Some(p) = panel.upgrade() {
                    p.set_is_visible(texto(&nodo, "Visible") != "no");
                }
            }
        };
        visible();
        vigias.push(nodo.vigilar("Visible", visible));
        let cambiado = {
            let panel = panel.to_ref().downgrade();
            let marca = marca.downgrade();
            let nodo = nodo.clone();
            move || {
                let si = texto(&nodo, "Cambiado") == "si";
                if let Some(m) = marca.upgrade() {
                    m.set_is_visible(si);
                }
                if let Some(p) = panel.upgrade() {
                    p.invalidate_visual();
                }
            }
        };
        cambiado();
        vigias.push(nodo.vigilar("Cambiado", cambiado));
        self.vigias.borrow_mut().extend(vigias);
        *self.nodo.borrow_mut() = Some(nodo);
    }

    fn armar_error(&self, panel: &Panel, texto: &str) {
        self.error.set(true);
        let t = TextBlock::new();
        t.set_text(Some(texto));
        t.set_text_wrapping(ferroui_base::media::TextWrapping::Wrap);
        t.set_foreground(pincel_de_tono(panel, "aviso"));
        panel.children().add(t.clone());
        *self.etiqueta.borrow_mut() = Some(t);
    }

    fn armar_editor(
        &self,
        panel: &Panel,
        datos: &Datos,
        nodo: &Datos,
        valores: Vec<(String, String)>,
    ) -> Ref<Control> {
        let valor = texto(nodo, "Valor");
        let escribir = {
            let nodo = nodo.clone();
            move |v: String| nodo.poner("Valor", v)
        };
        match self.clase {
            Clase::Interruptor => {
                // El primero de los dos valores es el encendido, como en
                // claves.d (`valores = si no`, `on off`, `0 1`).
                let llave = Llave::new();
                let (si, no) = (
                    palabra(Some(datos), "Si", "Sí"),
                    palabra(Some(datos), "No", "No"),
                );
                let pintar = {
                    let llave = llave.downgrade();
                    let nodo = nodo.clone();
                    let on = valores[0].0.clone();
                    move || {
                        if let Some(l) = llave.upgrade() {
                            let encendida = texto(&nodo, "Valor") == on;
                            l.poner(encendida);
                            l.poner_texto(if encendida { &si } else { &no }, true);
                        }
                    }
                };
                pintar();
                self.vigias.borrow_mut().push(nodo.vigilar("Valor", pintar));
                let (on, off) = (valores[0].0.clone(), valores[1].0.clone());
                llave.al_cambiar(move |v| {
                    escribir(if v == "si" { on.clone() } else { off.clone() })
                });
                llave.upcast()
            }
            Clase::Opciones => {
                let fichas = Fichas::new();
                fichas.poner_valores(&valores);
                fichas.poner(&valor);
                let pintar = {
                    let fichas = fichas.downgrade();
                    let nodo = nodo.clone();
                    move || {
                        if let Some(f) = fichas.upgrade() {
                            f.poner(&texto(&nodo, "Valor"));
                        }
                    }
                };
                self.vigias.borrow_mut().push(nodo.vigilar("Valor", pintar));
                fichas.al_cambiar(escribir);
                fichas.upcast()
            }
            Clase::Deslizador => {
                let riel = Riel::new();
                riel.poner_valores(valores);
                riel.poner(&valor);
                let pintar = {
                    let riel = riel.downgrade();
                    let nodo = nodo.clone();
                    move || {
                        if let Some(r) = riel.upgrade() {
                            r.poner(&texto(&nodo, "Valor"));
                        }
                    }
                };
                self.vigias.borrow_mut().push(nodo.vigilar("Valor", pintar));
                riel.al_cambiar(escribir);
                riel.upcast()
            }
            Clase::Desplegable => {
                let lista = ComboBox::new();
                for (_, e) in &valores {
                    let item = ComboBoxItem::new();
                    item.set_content(Some(Rc::new(e.clone()) as ferroui_base::BoxedValue));
                    lista.items().add(Some(Control::boxed(item)));
                }
                let indice = |v: &str| {
                    valores
                        .iter()
                        .position(|(x, _)| x == v)
                        .map_or(-1, |i| i as i32)
                };
                lista.set_selected_index(indice(&valor));
                let vs: Vec<String> = valores.iter().map(|(v, _)| v.clone()).collect();
                let pintar = {
                    let lista = lista.downgrade();
                    let nodo = nodo.clone();
                    let vs = vs.clone();
                    move || {
                        if let Some(l) = lista.upgrade() {
                            let v = texto(&nodo, "Valor");
                            let i = vs.iter().position(|x| *x == v).map_or(-1, |i| i as i32);
                            if l.selected_index() != i {
                                l.set_selected_index(i);
                            }
                        }
                    }
                };
                self.vigias.borrow_mut().push(nodo.vigilar("Valor", pintar));
                let susc = {
                    let lista_debil = lista.downgrade();
                    lista.property_changed(move |cambio| {
                        if cambio.property()
                            != ferroui_controls::primitives::SelectingItemsControl::selected_index_property()
                                .as_property()
                        {
                            return;
                        }
                        let Some(l) = lista_debil.upgrade() else { return };
                        let i = l.selected_index();
                        if i >= 0 {
                            if let Some(v) = vs.get(i as usize) {
                                escribir(v.clone());
                            }
                        }
                    })
                };
                *self.suscripcion.borrow_mut() = Some(susc);
                let _ = panel;
                lista.upcast()
            }
        }
    }

    /// El ancho que pide el control de la fila (0 si no hay).
    fn ancho_editor(&self) -> f64 {
        self.editor
            .borrow()
            .as_ref()
            .map_or(0.0, |e| e.desired_size().width)
    }

    fn medir(&self, panel: &Panel, disponible: Size) -> Size {
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        if self.error.get() {
            let mut alto = 0.0;
            if let Some(t) = self.etiqueta.borrow().as_ref() {
                t.measure(Size::new(disponible.width, f64::INFINITY));
                alto = t.desired_size().height;
            }
            return Size::new(disponible.width.min(1e6), alto + 2.0 * RELLENO_FILA);
        }
        let mut izquierda: f64 = 0.0;
        let mut ancho_izq: f64 = 0.0;
        for t in [&self.etiqueta, &self.ayuda]
            .into_iter()
            .filter_map(|t| t.borrow().clone())
        {
            t.measure(libre);
            izquierda += t.desired_size().height + 2.0;
            ancho_izq = ancho_izq.max(t.desired_size().width);
        }
        if let Some(m) = self.marca.borrow().as_ref() {
            m.measure(libre);
        }
        let mut editor = Size::new(0.0, 0.0);
        if let Some(e) = self.editor.borrow().as_ref() {
            e.measure(libre);
            editor = e.desired_size();
        }
        let _ = panel;
        let alto = izquierda.max(editor.height) + 2.0 * RELLENO_FILA;
        Size::new(
            (SANGRIA + ancho_izq + HUECO_COLUMNAS + editor.width).min(disponible.width),
            alto,
        )
    }

    fn colocar(&self, panel: &Panel, tamaño: Size) -> Size {
        if self.error.get() {
            if let Some(t) = self.etiqueta.borrow().as_ref() {
                let d = t.desired_size();
                t.arrange(Rect::new(
                    SANGRIA,
                    RELLENO_FILA,
                    tamaño.width - SANGRIA,
                    d.height,
                ));
            }
            return tamaño;
        }
        // La columna de los controles es la misma para toda la pagina: la
        // pide el mas ancho de todos.
        let columna = panel
            .find_ancestor_of_type::<Pagina>(false)
            .map_or(self.ancho_editor(), |p| p.columna_de_ajustes())
            .max(self.ancho_editor());
        let x_editor = (tamaño.width - columna).max(SANGRIA);
        let ancho_izq = (x_editor - HUECO_COLUMNAS - SANGRIA).max(0.0);
        let etiqueta = self.etiqueta.borrow().clone();
        let ayuda = self.ayuda.borrow().clone();
        let alto_et = etiqueta.as_ref().map_or(0.0, |t| t.desired_size().height);
        let alto_ay = ayuda.as_ref().map_or(0.0, |t| t.desired_size().height);
        let alto_izq = alto_et + 2.0 + alto_ay;
        let y = (tamaño.height - alto_izq) / 2.0;
        let mut ancho_et = 0.0;
        if let Some(t) = &etiqueta {
            ancho_et = t.desired_size().width.min(ancho_izq);
            t.arrange(Rect::new(SANGRIA, y, ancho_et, alto_et));
        }
        if let Some(m) = self.marca.borrow().as_ref() {
            let d = m.desired_size();
            let x = SANGRIA + ancho_et + HUECO;
            m.arrange(Rect::new(
                x,
                y + alto_et - d.height,
                d.width.min((SANGRIA + ancho_izq - x).max(0.0)),
                d.height,
            ));
        }
        if let Some(t) = &ayuda {
            t.arrange(Rect::new(SANGRIA, y + alto_et + 2.0, ancho_izq, alto_ay));
        }
        if let Some(e) = self.editor.borrow().as_ref() {
            let d = e.desired_size();
            e.arrange(Rect::new(
                x_editor,
                (tamaño.height - d.height) / 2.0,
                d.width,
                d.height,
            ));
        }
        tamaño
    }

    fn pintar(&self, panel: &Panel, contexto: &mut DrawingContext) {
        let alto = panel.bounds().height;
        let ancho = panel.bounds().width;
        if let Some(regla) = pincel(panel, "DividerStrokeColorDefaultBrush") {
            contexto.fill_rectangle(&regla, Rect::new(0.0, alto - 1.0, ancho, 1.0), 0.0);
        }
        let cambiado = self
            .nodo
            .borrow()
            .as_ref()
            .is_some_and(|n| texto(n, "Cambiado") == "si");
        self.cambiado.set(cambiado);
        if cambiado {
            if let Some(a) = pincel(panel, "AccentFillColorDefaultBrush") {
                contexto.fill_rectangle(
                    &a,
                    Rect::new(
                        0.0,
                        RELLENO_FILA + 4.0,
                        RAYA,
                        (alto - 2.0 * RELLENO_FILA - 8.0).max(0.0),
                    ),
                    0.0,
                );
            }
        }
    }
}

/// Las cuatro filas son la misma con otro control: esto escribe cada una.
macro_rules! fila_de_ajuste {
    ($(#[$doc:meta])* $tipo:ident, $clase:expr) => {
        $(#[$doc])*
        #[repr(C)]
        pub struct $tipo {
            base: Panel,
            fila: Fila,
        }

        ferro_class!($tipo: Panel);
        ferro_class_info!($tipo { new: $tipo::new });
        ferro_impl_classes!($tipo: InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

        ferro_properties! { impl $tipo {
            pub fn clave_property() -> StyledProperty<Option<String>> {
                FerroProperty::register::<$tipo, _>("Clave", None)
            }
        } }

        impl FerroObjectImpl for $tipo {
            fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
                Self::parent_on_property_changed(this, cambio);
                if cambio.property() == Self::clave_property().as_property() && this.is_initialized() {
                    this.armar();
                }
            }
        }

        impl StyledElementImpl for $tipo {
            fn on_initialized(this: &Self) {
                Self::parent_on_initialized(this);
                this.armar();
            }

            fn on_data_context_changed(this: &Self) {
                Self::parent_on_data_context_changed(this);
                if this.is_initialized() {
                    this.armar();
                }
            }
        }

        impl LayoutableImpl for $tipo {
            fn measure_override(this: &Self, disponible: Size) -> Size {
                this.fila.medir(&this.base, disponible)
            }

            fn arrange_override(this: &Self, tamaño: Size) -> Size {
                this.fila.colocar(&this.base, tamaño)
            }
        }

        impl VisualImpl for $tipo {
            fn render(this: &Self, contexto: &mut DrawingContext) {
                Self::parent_render(this, contexto);
                this.fila.pintar(&this.base, contexto);
            }
        }

        impl $tipo {
            pub fn construct() -> Self {
                Self {
                    base: Panel::construct(),
                    fila: Fila::nueva($clase),
                }
            }

            pub fn new() -> Ref<Self> {
                instantiate(Self::construct())
            }

            pub fn clave(&self) -> Option<String> {
                self.get_value(Self::clave_property())
            }

            fn armar(&self) {
                self.fila.armar(&self.base, self.clave());
            }

            /// El control que edita el ajuste (una [`Llave`], unas
            /// [`Fichas`], un [`Riel`] o un `ComboBox`), si el ajuste existe y
            /// cuadra.
            pub fn editor(&self) -> Option<Ref<Control>> {
                self.fila.editor.borrow().clone()
            }

            /// El ancho que pide su control: lo que mide la columna.
            pub fn ancho_editor(&self) -> f64 {
                self.fila.ancho_editor()
            }

            /// Si en su sitio sale un error (clave que no existe o control que
            /// no cuadra).
            pub fn es_error(&self) -> bool {
                self.fila.error.get()
            }

            /// El texto de la primera linea: el nombre del ajuste, o el error.
            pub fn etiqueta(&self) -> Option<String> {
                self.fila.etiqueta.borrow().as_ref().and_then(|t| t.text())
            }
        }
    };
}

fila_de_ajuste!(
    /// Un ajuste de dos valores como una llave: `<Interruptor Clave="efectos"/>`.
    Interruptor,
    Clase::Interruptor
);
fila_de_ajuste!(
    /// Un ajuste de muchos valores como una lista que se despliega.
    Desplegable,
    Clase::Desplegable
);
fila_de_ajuste!(
    /// Un ajuste de pocos valores con todos a la vista, como fichas.
    Opciones,
    Clase::Opciones
);
fila_de_ajuste!(
    /// Un numero, o una eleccion de valores ordenados, como un riel con
    /// paradas.
    Deslizador,
    Clase::Deslizador
);

/// El ancho que piden los controles de todas las filas que cuelgan de
/// `raiz`: la columna de los controles de una pagina.
pub(crate) fn columna_de(raiz: &Ref<Control>) -> f64 {
    let mut ancho: f64 = 0.0;
    if let Some(p) = raiz.cast::<Panel>() {
        for h in p.children().snapshot().iter() {
            ancho = ancho.max(if let Some(f) = h.cast::<Interruptor>() {
                f.ancho_editor()
            } else if let Some(f) = h.cast::<Desplegable>() {
                f.ancho_editor()
            } else if let Some(f) = h.cast::<Opciones>() {
                f.ancho_editor()
            } else if let Some(f) = h.cast::<Deslizador>() {
                f.ancho_editor()
            } else {
                columna_de(h)
            });
        }
    }
    ancho
}

// ── Interruptores: la rejilla ───────────────────────────────────────────────

/// Muchos si-no en rejilla, con un titulo: los ajustes cuya clave encaja con
/// alguno de los patrones de `Claves` (`fondo.reloj lectura.*`), en el orden
/// de los ficheros. Los que no son si-no no entran.
#[repr(C)]
pub struct Interruptores {
    base: Panel,
    titulo: RefCell<Option<Ref<TextBlock>>>,
    llaves: RefCell<Vec<(Datos, Ref<Llave>)>>,
    columnas: Cell<usize>,
    vigias: RefCell<Vec<Rc<dyn Fn()>>>,
}

ferro_class!(Interruptores: Panel);
ferro_class_info!(Interruptores {
    new: Interruptores::new
});
ferro_impl_classes!(Interruptores: InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Interruptores {
    pub fn titulo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Interruptores, _>("Titulo", None)
    }
    pub fn claves_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Interruptores, _>("Claves", None)
    }
} }

impl FerroObjectImpl for Interruptores {
    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let p = cambio.property();
        if (p == Self::claves_property().as_property()
            || p == Self::titulo_property().as_property())
            && this.is_initialized()
        {
            this.armar();
        }
    }
}

impl StyledElementImpl for Interruptores {
    fn on_initialized(this: &Self) {
        Self::parent_on_initialized(this);
        this.armar();
    }

    fn on_data_context_changed(this: &Self) {
        Self::parent_on_data_context_changed(this);
        if this.is_initialized() {
            this.armar();
        }
    }
}

impl LayoutableImpl for Interruptores {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        let mut alto_titulo = 0.0;
        if let Some(t) = this.titulo.borrow().as_ref() {
            t.measure(libre);
            alto_titulo = t.desired_size().height + HUECO;
        }
        let llaves = this.llaves.borrow();
        let visibles: Vec<_> = llaves.iter().filter(|(_, l)| l.is_visible()).collect();
        if visibles.is_empty() {
            return Size::new(0.0, 0.0);
        }
        let mut celda: f64 = 0.0;
        let mut alto_celda: f64 = 0.0;
        for (_, l) in llaves.iter() {
            l.measure(libre);
            celda = celda.max(l.desired_size().width);
            alto_celda = alto_celda.max(l.desired_size().height);
        }
        let ancho = disponible.width.min(1e6) - SANGRIA;
        let columnas = (((ancho + HUECO_COLUMNAS) / (celda + HUECO_COLUMNAS)).floor() as usize)
            .clamp(1, 4)
            .min(visibles.len());
        this.columnas.set(columnas);
        let filas = visibles.len().div_ceil(columnas);
        let alto = alto_titulo + filas as f64 * alto_celda + filas.saturating_sub(1) as f64 * HUECO;
        Size::new(
            SANGRIA + columnas as f64 * (celda + HUECO_COLUMNAS),
            alto + 2.0 * RELLENO_FILA,
        )
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let mut y = RELLENO_FILA;
        if let Some(t) = this.titulo.borrow().as_ref() {
            let d = t.desired_size();
            t.arrange(Rect::new(SANGRIA, y, d.width, d.height));
            y += d.height + HUECO;
        }
        let columnas = this.columnas.get().max(1);
        let ancho_col = (tamaño.width - SANGRIA) / columnas as f64;
        let mut k = 0;
        for (_, l) in this.llaves.borrow().iter() {
            if !l.is_visible() {
                continue;
            }
            let d = l.desired_size();
            let (fila, col) = (k / columnas, k % columnas);
            l.arrange(Rect::new(
                SANGRIA + col as f64 * ancho_col,
                y + fila as f64 * (d.height + HUECO),
                (ancho_col - HUECO_COLUMNAS).max(0.0),
                d.height,
            ));
            k += 1;
        }
        tamaño
    }
}

impl VisualImpl for Interruptores {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let b = this.bounds();
        if b.height <= 0.0 {
            return;
        }
        if let Some(regla) = pincel(this, "DividerStrokeColorDefaultBrush") {
            contexto.fill_rectangle(&regla, Rect::new(0.0, b.height - 1.0, b.width, 1.0), 0.0);
        }
        let hay_cambio = this
            .llaves
            .borrow()
            .iter()
            .any(|(n, _)| texto(n, "Cambiado") == "si");
        if hay_cambio {
            if let Some(a) = pincel(this, "AccentFillColorDefaultBrush") {
                contexto.fill_rectangle(
                    &a,
                    Rect::new(
                        0.0,
                        RELLENO_FILA + 4.0,
                        RAYA,
                        (b.height - 2.0 * RELLENO_FILA - 8.0).max(0.0),
                    ),
                    0.0,
                );
            }
        }
    }
}

impl Interruptores {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            titulo: RefCell::new(None),
            llaves: RefCell::new(Vec::new()),
            columnas: Cell::new(1),
            vigias: RefCell::new(Vec::new()),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    /// Las llaves que puso, con su texto: lo que ve quien las mira.
    pub fn llaves(&self) -> Vec<Ref<Llave>> {
        self.llaves
            .borrow()
            .iter()
            .map(|(_, l)| l.clone())
            .collect()
    }

    fn armar(&self) {
        self.vigias.borrow_mut().clear();
        self.llaves.borrow_mut().clear();
        self.titulo.borrow_mut().take();
        self.children().clear();
        if let Some(t) = self.get_value(Self::titulo_property()) {
            let titulo = TextBlock::new();
            titulo.set_text(Some(t.as_str()));
            titulo.set_font_size(13.0);
            titulo.set_foreground(pincel(self, "TextFillColorSecondaryBrush"));
            self.children().add(titulo.clone());
            *self.titulo.borrow_mut() = Some(titulo);
        }
        let patrones = self.get_value(Self::claves_property()).unwrap_or_default();
        let patrones: Vec<&str> = patrones.split_whitespace().collect();
        let Some(datos) = datos_de(self) else { return };
        let orden = match datos.leer("Orden") {
            Some(Valor::Lista(Lista(l))) => l,
            _ => return,
        };
        let mut llaves = Vec::new();
        let mut vigias: Vec<Rc<dyn Fn()>> = Vec::new();
        for nodo in orden.iter() {
            let id = texto(nodo, "Id");
            if !patrones.iter().any(|p| encaja(p, &id)) {
                continue;
            }
            let valores = valores_de(nodo);
            if Clase::Interruptor
                .admite(&texto(nodo, "Tipo"), valores.len())
                .is_err()
            {
                continue;
            }
            let llave = Llave::new();
            llave.poner_texto(&texto(nodo, "Nombre"), false);
            let on = valores[0].0.clone();
            let off = valores[1].0.clone();
            let pintar = {
                let llave = llave.downgrade();
                let nodo = nodo.clone();
                let on = on.clone();
                move || {
                    if let Some(l) = llave.upgrade() {
                        l.poner(texto(&nodo, "Valor") == on);
                        l.set_is_visible(texto(&nodo, "Visible") != "no");
                    }
                }
            };
            pintar();
            vigias.push(nodo.vigilar("Valor", pintar.clone()));
            vigias.push(nodo.vigilar("Visible", pintar));
            let repintar = {
                let yo = self.to_ref().downgrade();
                move || {
                    if let Some(y) = yo.upgrade() {
                        y.invalidate_visual();
                        y.invalidate_measure();
                    }
                }
            };
            vigias.push(nodo.vigilar("Cambiado", repintar.clone()));
            vigias.push(nodo.vigilar("Visible", repintar));
            {
                let nodo = nodo.clone();
                llave.al_cambiar(move |v| {
                    nodo.poner("Valor", if v == "si" { on.clone() } else { off.clone() })
                });
            }
            self.children().add(llave.clone());
            llaves.push((nodo.clone(), llave));
        }
        *self.llaves.borrow_mut() = llaves;
        *self.vigias.borrow_mut() = vigias;
        self.invalidate_measure();
    }
}

// ── Seccion ─────────────────────────────────────────────────────────────────

/// Un grupo de ajustes con su cabecera: el nombre del grupo en mayusculas,
/// una regla y cuantos ajustes tiene (`<Seccion Grupo="fondo">`). Si el
/// filtro deja fuera todas sus filas, la seccion entera desaparece.
#[repr(C)]
pub struct Seccion {
    base: Panel,
    cabecera: RefCell<Option<(Ref<TextBlock>, Ref<TextBlock>)>>,
    vacia: Cell<bool>,
}

ferro_class!(Seccion: Panel);
ferro_class_info!(Seccion { new: Seccion::new });
ferro_impl_classes!(Seccion: InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Seccion {
    pub fn grupo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Seccion, _>("Grupo", None)
    }
    pub fn titulo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Seccion, _>("Titulo", None)
    }
    /// Lo que se lee a la derecha de la cabecera en vez de la cuenta del
    /// grupo (`Nota="{Binding Carpeta}"`).
    pub fn nota_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Seccion, _>("Nota", None)
    }
} }

impl FerroObjectImpl for Seccion {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        let nombre = TextBlock::new();
        nombre.set_font_weight(FontWeight::Bold);
        let cuenta = TextBlock::new();
        this.children().add(nombre.clone());
        this.children().add(cuenta.clone());
        *this.cabecera.borrow_mut() = Some((nombre, cuenta));
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let p = cambio.property();
        if p == Self::grupo_property().as_property()
            || p == Self::titulo_property().as_property()
            || p == Self::nota_property().as_property()
        {
            this.rotular();
        }
    }
}

impl StyledElementImpl for Seccion {
    fn on_data_context_changed(this: &Self) {
        Self::parent_on_data_context_changed(this);
        this.rotular();
    }

    fn on_attached_to_logical_tree(
        this: &Self,
        e: &ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs,
    ) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.rotular();
    }
}

impl LayoutableImpl for Seccion {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        let cabecera = this.cabecera.borrow().clone();
        let mut alto_cab: f64 = 0.0;
        if let Some((n, c)) = &cabecera {
            n.measure(libre);
            c.measure(libre);
            alto_cab = n.desired_size().height.max(c.desired_size().height);
        }
        let mut alto = 0.0;
        let mut ancho: f64 = 0.0;
        let mut alguna = false;
        let filas = this.filas();
        for (i, h) in filas.iter().enumerate() {
            h.measure(Size::new(disponible.width, f64::INFINITY));
            let d = h.desired_size();
            if d.height > 0.0 {
                alguna = true;
                alto += hueco_antes(&filas, i);
            }
            alto += d.height;
            ancho = ancho.max(d.width);
        }
        this.vacia.set(!alguna);
        if !alguna {
            return Size::new(0.0, 0.0);
        }
        Size::new(ancho, alto_cab + HUECO + alto)
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let vacia = this.vacia.get();
        let mut y = 0.0;
        if let Some((n, c)) = this.cabecera.borrow().as_ref() {
            let dn = n.desired_size();
            let dc = c.desired_size();
            if vacia {
                n.arrange(Rect::new(0.0, 0.0, 0.0, 0.0));
                c.arrange(Rect::new(0.0, 0.0, 0.0, 0.0));
            } else {
                n.arrange(Rect::new(0.0, 0.0, dn.width, dn.height));
                c.arrange(Rect::new(tamaño.width - dc.width, 0.0, dc.width, dc.height));
            }
            y = dn.height.max(dc.height) + HUECO;
        }
        let filas = this.filas();
        for (i, h) in filas.iter().enumerate() {
            let alto = h.desired_size().height;
            if alto > 0.0 {
                y += hueco_antes(&filas, i);
            }
            h.arrange(Rect::new(0.0, y, tamaño.width, alto));
            y += alto;
        }
        tamaño
    }
}

/// Las filas de ajustes van pegadas (cada una lleva su relleno); una tabla,
/// una fila de botones o un campo se separan de lo de arriba un hueco.
fn hueco_antes(filas: &[Ref<Control>], i: usize) -> f64 {
    let suelta = |h: &Ref<Control>| {
        h.cast::<super::controles::Tabla>().is_some()
            || h.cast::<super::identidad::Botones>().is_some()
            || h.cast::<Campo>().is_some()
    };
    let antes = filas[..i].iter().any(|h| h.desired_size().height > 0.0);
    if antes && suelta(&filas[i]) {
        HUECO
    } else {
        0.0
    }
}

impl VisualImpl for Seccion {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        if this.vacia.get() {
            return;
        }
        // La regla de la cabecera, entre el nombre y la cuenta.
        let Some((n, c)) = this.cabecera.borrow().clone() else {
            return;
        };
        let (bn, bc) = (n.bounds(), c.bounds());
        let x0 = bn.right() + HUECO_COLUMNAS;
        let x1 = bc.x - HUECO_COLUMNAS;
        if x1 > x0 {
            if let Some(regla) = pincel(this, "DividerStrokeColorDefaultBrush") {
                let y = (bn.y + bn.height / 2.0).round();
                contexto.fill_rectangle(&regla, Rect::new(x0, y, x1 - x0, 1.0), 0.0);
            }
        }
    }
}

impl Seccion {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            cabecera: RefCell::new(None),
            vacia: Cell::new(false),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    /// Lo que escribio la pagina dentro: todo menos la cabecera.
    pub fn filas(&self) -> Vec<Ref<Control>> {
        let cab = self.cabecera.borrow().clone();
        self.children()
            .snapshot()
            .iter()
            .filter(|h| {
                cab.as_ref().is_none_or(|(n, c)| {
                    **h != n.clone().upcast::<Control>() && **h != c.clone().upcast::<Control>()
                })
            })
            .cloned()
            .collect()
    }

    /// El nombre que se ve en la cabecera.
    pub fn nombre(&self) -> Option<String> {
        self.cabecera.borrow().as_ref().and_then(|(n, _)| n.text())
    }

    /// Pone la cabecera: el `Titulo` si lo hay, si no el nombre del grupo en
    /// los datos; y cuantos ajustes tiene el grupo, con dos cifras.
    fn rotular(&self) {
        let Some((n, c)) = self.cabecera.borrow().clone() else {
            return;
        };
        let grupo = self.get_value(Self::grupo_property()).unwrap_or_default();
        let nodo = datos_de(self).and_then(|d| match d.leer("Grupos")? {
            Valor::Nodo(g) => match g.leer(&grupo)? {
                Valor::Nodo(n) => Some(n),
                _ => None,
            },
            _ => None,
        });
        let nombre = self
            .get_value(Self::titulo_property())
            .or_else(|| nodo.as_ref().and_then(|n| n.texto("Nombre")))
            .unwrap_or_else(|| grupo.clone());
        n.set_text(Some(nombre.to_uppercase().as_str()));
        let total = nodo
            .as_ref()
            .and_then(|n| n.texto("Total"))
            .and_then(|t| t.parse::<usize>().ok());
        match self.get_value(Self::nota_property()) {
            Some(nota) => c.set_text(Some(nota.as_str())),
            None => c.set_text(total.map(|t| format!("{t:02}")).as_deref()),
        }
        c.set_foreground(pincel(self, "TextFillColorSecondaryBrush"));
    }
}

// ── Campo ───────────────────────────────────────────────────────────────────

/// Un campo de texto de una linea: `<Campo Texto="{Binding Filtro,
/// Mode=TwoWay}" Pista="buscar ajuste"/>`. Es el `TextBox` de FerroUI (con su
/// seleccion, su portapapeles y sus teclas muertas), con la pista en tenue
/// mientras esta vacio.
#[repr(C)]
pub struct Campo {
    base: Panel,
    caja: RefCell<Option<Ref<TextBox>>>,
    suscripcion: RefCell<Option<Rc<dyn ferroui_base::reactive::IDisposable>>>,
    /// Mientras se copia el texto de un lado al otro, para no dar vueltas.
    copiando: Cell<bool>,
}

ferro_class!(Campo: Panel);
ferro_class_info!(Campo { new: Campo::new });
ferro_impl_classes!(Campo: StyledElementImpl, VisualImpl, InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Campo {
    pub fn texto_property() -> StyledProperty<Option<String>> {
        // En los dos sentidos por defecto: lo que se escribe vuelve a los
        // datos.
        FerroProperty::register_with::<Campo, _>(
            "Texto",
            StyledPropertyOptions::new(None).default_binding_mode(ferroui_base::data::BindingMode::TwoWay),
        )
    }
    pub fn pista_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Campo, _>("Pista", None)
    }
    /// `Ver="no"` lo quita de la pagina (sin dejar hueco).
    pub fn ver_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Campo, _>("Ver", None)
    }
} }

impl FerroObjectImpl for Campo {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        let caja = TextBox::new();
        this.children().add(caja.clone());
        let yo = this.to_ref().downgrade();
        let caja_debil = caja.downgrade();
        let s = caja.property_changed(move |cambio| {
            if cambio.property() != TextBox::text_property().as_property() {
                return;
            }
            let (Some(yo), Some(caja)) = (yo.upgrade(), caja_debil.upgrade()) else {
                return;
            };
            if yo.copiando.replace(true) {
                return;
            }
            yo.set_current_value(Self::texto_property(), caja.text());
            yo.copiando.set(false);
        });
        *this.suscripcion.borrow_mut() = Some(s);
        *this.caja.borrow_mut() = Some(caja);
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let Some(caja) = this.caja.borrow().clone() else {
            return;
        };
        if cambio.property() == Self::texto_property().as_property() {
            if this.copiando.replace(true) {
                return;
            }
            let t = this.get_value(Self::texto_property());
            if caja.text() != t {
                caja.set_text(t.as_deref());
            }
            this.copiando.set(false);
        } else if cambio.property() == Self::pista_property().as_property() {
            let pista = this.get_value(Self::pista_property());
            caja.set_placeholder_text(pista.as_deref());
        } else if cambio.property() == Self::ver_property().as_property() {
            super::identidad::ver(this, this.get_value(Self::ver_property()));
        }
    }
}

impl LayoutableImpl for Campo {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let Some(caja) = this.caja.borrow().clone() else {
            return Size::new(0.0, 0.0);
        };
        caja.measure(disponible);
        Size::new(disponible.width.min(1e6), caja.desired_size().height)
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        if let Some(caja) = this.caja.borrow().as_ref() {
            caja.arrange(Rect::new(0.0, 0.0, tamaño.width, tamaño.height));
        }
        tamaño
    }
}

impl Campo {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            caja: RefCell::new(None),
            suscripcion: RefCell::new(None),
            copiando: Cell::new(false),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    /// El `TextBox` de dentro.
    pub fn caja(&self) -> Option<Ref<TextBox>> {
        self.caja.borrow().clone()
    }

    pub fn texto(&self) -> Option<String> {
        self.get_value(Self::texto_property())
    }
}

#[cfg(test)]
mod tests {
    use super::{encaja, Clase};

    #[test]
    fn un_patron_con_asterisco_es_un_prefijo() {
        assert!(encaja("lectura.*", "lectura.cpu"));
        assert!(!encaja("lectura.*", "barra.cpu"));
        assert!(encaja("fondo.reloj", "fondo.reloj"));
        assert!(!encaja("fondo.reloj", "fondo.relojes"));
        assert!(encaja("*", "cualquiera"));
    }

    #[test]
    fn cada_control_dice_que_tipos_sabe_editar() {
        assert!(Clase::Interruptor.admite("si-no", 2).is_ok());
        assert!(Clase::Interruptor.admite("elegir", 2).is_err());
        assert!(Clase::Interruptor.admite("elegir", 6).is_err());
        assert!(Clase::Desplegable.admite("elegir", 6).is_ok());
        assert!(Clase::Opciones.admite("si-no", 2).is_ok());
        assert!(Clase::Deslizador.admite("numero", 11).is_ok());
        assert!(Clase::Deslizador.admite("elegir", 5).is_ok());
        assert!(Clase::Deslizador.admite("elegir", 1).is_err());
        assert!(Clase::Deslizador.admite("si-no", 2).is_err());
        let e = Clase::Interruptor.admite("elegir", 6).unwrap_err();
        assert!(e.contains("Interruptor pide un si-no"), "{e}");
    }
}
