//! **Los controles de una ficha**: una `Cabecera` con un QR a la izquierda y
//! sus `Dato` al lado (titulo y valor, en dos columnas), y `Botones`, una fila
//! de botones dentro de la pagina que actuan sobre lo elegido.
//!
//! ```xml
//! <Cabecera Qr="{Binding Codigo}">
//!   <Dato Titulo="Nombre" Texto="{Binding Nombre}" Tono="acento"/>
//!   <Dato Titulo="Firma" Firma="{Binding Bytes}"/>
//!   <Dato Titulo="Visible en la red" Llave="{Binding Visible}"
//!         Debajo="{Binding SobreRed}"/>
//! </Cabecera>
//! ```
//!
//! Como el resto de LunUI: ni medidas ni colores en el fichero. El QR mide lo
//! que sus modulos (con los cuatro de margen que pide la norma, para que un
//! movil lo lea en una pantalla oscura), la columna de titulos lo que el mas
//! largo, y los colores son los del tema por su papel.

use super::ajustes::{datos_de, radio, Llave};
use super::controles::{pincel, pincel_de_tono, Boton, HUECO, HUECO_COLUMNAS};
use ferroui_base::input::InputElementImpl;
use ferroui_base::interactivity::InteractiveImpl;
use ferroui_base::layout::LayoutableImpl;
use ferroui_base::media::{DrawingContext, IBrush};
use ferroui_base::{
    ferro_class, ferro_class_info, ferro_impl_classes, ferro_properties, instantiate,
    FerroObjectImpl, FerroObjectImplExt, FerroProperty, FerroPropertyChangedEventArgs, Rect, Ref,
    Size, StyledElementImpl, StyledElementImplExt, StyledProperty, StyledPropertyOptions,
    VisualImpl, VisualImplExt,
};
use ferroui_controls::{Control, ControlImpl, Panel, PanelImpl, TextBlock};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// El margen del QR, en modulos (ISO/IEC 18004).
const MARGEN_QR: usize = 4;
/// Lo que mide un modulo del QR.
const PASO_QR: f64 = 4.0;
/// Entre el QR y sus datos.
const SEPARA: f64 = 40.0;
/// Las barras de una firma: su paso mas ancho y su hueco, y el alto de la mas
/// alta.
const FIRMA_PASO: f64 = 8.0;
const FIRMA_HUECO: f64 = 2.0;
const FIRMA_ALTO: f64 = 32.0;
/// El aire de un dato, arriba y abajo.
const RELLENO_DATO: f64 = 4.0;

/// `Ver="no"` quita un control de la pagina; cualquier otra cosa (o nada) lo
/// deja.
pub(crate) fn ver(control: &Control, valor: Option<String>) {
    control.set_is_visible(valor.as_deref() != Some("no"));
}

/// Los bytes de un texto en hexadecimal (`"a0b1bd"`); lo que no lo es se
/// salta.
pub fn bytes_de(hex: &str) -> Vec<u8> {
    let cifras: Vec<u8> = hex
        .chars()
        .filter_map(|c| c.to_digit(16))
        .map(|d| d as u8)
        .collect();
    (0..cifras.len() / 2)
        .map(|i| cifras[2 * i] << 4 | cifras[2 * i + 1])
        .collect()
}

/// Pinta las barras de una huella: una por byte, `paso` de separacion (con
/// `hueco` sin pintar), apoyadas en `abajo`, la de 255 de `alto`. El alto va
/// en ocho escalones, como el panel de siempre: se comparan a ojo.
pub(crate) fn pintar_firma(
    contexto: &mut DrawingContext,
    tinta: &Rc<dyn IBrush>,
    bytes: &[u8],
    x: f64,
    abajo: f64,
    (paso, hueco): (f64, f64),
    alto: f64,
) {
    let escalon = alto / 8.0;
    for (i, &b) in bytes.iter().enumerate() {
        let h = escalon * (1.0 + (b as f64 / 255.0 * 7.0).round());
        contexto.fill_rectangle(
            tinta,
            Rect::new(x + i as f64 * paso, abajo - h, (paso - hueco).max(1.0), h),
            0.0,
        );
    }
}

/// Los modulos del QR de `texto`: filas de `true` (oscuro) y `false`.
pub fn qr_de(texto: &str) -> Vec<Vec<bool>> {
    use qrcodegen::{QrCode, QrCodeEcc};
    if texto.is_empty() {
        return Vec::new();
    }
    let Ok(q) = QrCode::encode_text(texto, QrCodeEcc::Medium) else {
        return Vec::new();
    };
    let n = q.size();
    (0..n)
        .map(|y| (0..n).map(|x| q.get_module(x, y)).collect())
        .collect()
}

// ── Cabecera ────────────────────────────────────────────────────────────────

/// El QR de `Qr` a la izquierda, con su texto debajo en tenue, y los `Dato`
/// que lleva dentro a su lado, uno debajo de otro, con sus titulos en una
/// columna que mide lo que el mas largo.
#[repr(C)]
pub struct Cabecera {
    base: Panel,
    modulos: RefCell<Vec<Vec<bool>>>,
    codigo: RefCell<Option<Ref<TextBlock>>>,
}

ferro_class!(Cabecera: Panel);
ferro_class_info!(Cabecera { new: Cabecera::new });
ferro_impl_classes!(Cabecera: InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Cabecera {
    pub fn qr_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Cabecera, _>("Qr", None)
    }
} }

impl FerroObjectImpl for Cabecera {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        let t = TextBlock::new();
        t.set_text_trimming(<dyn ferroui_base::media::TextTrimming>::character_ellipsis());
        this.children().add(t.clone());
        *this.codigo.borrow_mut() = Some(t);
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        if cambio.property() == Self::qr_property().as_property() {
            let texto = this.get_value(Self::qr_property()).unwrap_or_default();
            *this.modulos.borrow_mut() = qr_de(&texto);
            if let Some(t) = this.codigo.borrow().as_ref() {
                t.set_text(Some(texto.as_str()));
            }
            this.pintar();
            this.invalidate_measure();
            this.invalidate_visual();
        }
    }
}

impl StyledElementImpl for Cabecera {
    /// El tenue del codigo es un recurso del tema: fuera del arbol no se
    /// encuentra.
    fn on_attached_to_logical_tree(
        this: &Self,
        e: &ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs,
    ) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.pintar();
    }
}

impl LayoutableImpl for Cabecera {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let lado = this.lado();
        let datos = this.datos();
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        let mut alto_qr = 0.0;
        if let Some(t) = this.codigo.borrow().as_ref() {
            t.measure(libre);
            if lado > 0.0 {
                alto_qr = lado + HUECO + t.desired_size().height;
            }
        }
        // La columna de los titulos: la del mas largo.
        let columna =
            datos.iter().map(|d| d.ancho_titulo()).fold(0.0, f64::max) + 2.0 * HUECO_COLUMNAS;
        let x = this.x_datos();
        let ancho_datos = (disponible.width - x).max(0.0);
        let mut alto = 0.0;
        let mut ancho: f64 = 0.0;
        for d in &datos {
            d.columna.set(columna);
            d.measure(Size::new(ancho_datos, f64::INFINITY));
            alto += d.desired_size().height;
            ancho = ancho.max(d.desired_size().width);
        }
        Size::new((x + ancho).min(disponible.width), f64::max(alto, alto_qr))
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let lado = this.lado();
        if let Some(t) = this.codigo.borrow().as_ref() {
            if lado > 0.0 {
                let d = t.desired_size();
                t.arrange(Rect::new(0.0, lado + HUECO, lado, d.height));
            } else {
                t.arrange(Rect::new(0.0, 0.0, 0.0, 0.0));
            }
        }
        let x = this.x_datos();
        let mut y = 0.0;
        for d in this.datos() {
            let alto = d.desired_size().height;
            d.arrange(Rect::new(x, y, (tamaño.width - x).max(0.0), alto));
            y += alto;
        }
        tamaño
    }
}

impl VisualImpl for Cabecera {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let modulos = this.modulos.borrow();
        if modulos.is_empty() {
            return;
        }
        // Una placa clara y una celda oscura por modulo: el QR se lee
        // oscuro sobre claro aunque el tema sea oscuro.
        let lado = this.lado();
        if let Some(placa) = pincel(this, "TextFillColorPrimaryBrush") {
            contexto.fill_rectangle(&placa, Rect::new(0.0, 0.0, lado, lado), radio(this));
        }
        let Some(tinta) = pincel(this, "SolidBackgroundFillColorBaseBrush") else {
            return;
        };
        let o = MARGEN_QR as f64 * PASO_QR;
        for (y, fila) in modulos.iter().enumerate() {
            for (x, &oscuro) in fila.iter().enumerate() {
                if oscuro {
                    contexto.fill_rectangle(
                        &tinta,
                        Rect::new(
                            o + x as f64 * PASO_QR,
                            o + y as f64 * PASO_QR,
                            PASO_QR,
                            PASO_QR,
                        ),
                        0.0,
                    );
                }
            }
        }
    }
}

impl Cabecera {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            modulos: RefCell::new(Vec::new()),
            codigo: RefCell::new(None),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    fn pintar(&self) {
        if let Some(p) = pincel(self, "TextFillColorSecondaryBrush") {
            if let Some(t) = self.codigo.borrow().as_ref() {
                t.set_foreground(Some(p));
            }
        }
    }

    /// Lo que mide de lado el QR con su margen (cero sin QR).
    pub fn lado(&self) -> f64 {
        let n = self.modulos.borrow().len();
        if n == 0 {
            0.0
        } else {
            (n + 2 * MARGEN_QR) as f64 * PASO_QR
        }
    }

    /// Cuantos modulos tiene de lado el QR (cero sin QR).
    pub fn modulos(&self) -> usize {
        self.modulos.borrow().len()
    }

    fn x_datos(&self) -> f64 {
        let lado = self.lado();
        if lado > 0.0 {
            lado + SEPARA
        } else {
            0.0
        }
    }

    /// Los datos que escribio la pagina, en orden.
    pub fn datos(&self) -> Vec<Ref<Dato>> {
        self.children()
            .snapshot()
            .iter()
            .filter_map(|h| h.cast::<Dato>())
            .collect()
    }
}

// ── Dato ────────────────────────────────────────────────────────────────────

/// Un titulo y su valor: un texto (`Texto`, con `Tono` por su papel), las
/// barras de una huella (`Firma`, bytes en hexadecimal) o una llave
/// (`Llave="{Binding Visible}"`, `si` o `no`, que vuelve a los datos al
/// cambiarla). `Debajo` es una linea en tenue bajo el valor.
#[repr(C)]
pub struct Dato {
    base: Panel,
    titulo: RefCell<Option<Ref<TextBlock>>>,
    texto: RefCell<Option<Ref<TextBlock>>>,
    debajo: RefCell<Option<Ref<TextBlock>>>,
    llave: RefCell<Option<Ref<Llave>>>,
    /// Donde empieza el valor: lo pone la cabecera, igual para todos.
    columna: Cell<f64>,
}

ferro_class!(Dato: Panel);
ferro_class_info!(Dato { new: Dato::new });
ferro_impl_classes!(Dato: InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

ferro_properties! { impl Dato {
    pub fn titulo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Dato, _>("Titulo", None)
    }
    pub fn texto_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Dato, _>("Texto", None)
    }
    pub fn debajo_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Dato, _>("Debajo", None)
    }
    pub fn tono_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Dato, _>("Tono", None)
    }
    pub fn firma_property() -> StyledProperty<Option<String>> {
        FerroProperty::register::<Dato, _>("Firma", None)
    }
    pub fn llave_property() -> StyledProperty<Option<String>> {
        // En los dos sentidos por defecto: lo que se cambia vuelve a los
        // datos.
        FerroProperty::register_with::<Dato, _>(
            "Llave",
            StyledPropertyOptions::new(None).default_binding_mode(ferroui_base::data::BindingMode::TwoWay),
        )
    }
} }

impl FerroObjectImpl for Dato {
    fn constructed(this: &Self) {
        Self::parent_constructed(this);
        let titulo = TextBlock::new();
        let texto = TextBlock::new();
        let debajo = TextBlock::new();
        for t in [&titulo, &texto, &debajo] {
            t.set_text_trimming(<dyn ferroui_base::media::TextTrimming>::character_ellipsis());
            this.children().add(t.clone());
        }
        *this.titulo.borrow_mut() = Some(titulo);
        *this.texto.borrow_mut() = Some(texto);
        *this.debajo.borrow_mut() = Some(debajo);
    }

    fn on_property_changed(this: &Self, cambio: &FerroPropertyChangedEventArgs<'_>) {
        Self::parent_on_property_changed(this, cambio);
        let p = cambio.property();
        let poner = |celda: &RefCell<Option<Ref<TextBlock>>>, valor: Option<String>| {
            if let Some(t) = celda.borrow().as_ref() {
                t.set_text(valor.as_deref());
            }
        };
        if p == Self::titulo_property().as_property() {
            poner(&this.titulo, this.get_value(Self::titulo_property()));
        } else if p == Self::texto_property().as_property() {
            poner(&this.texto, this.get_value(Self::texto_property()));
            this.pintar_llave();
        } else if p == Self::debajo_property().as_property() {
            poner(&this.debajo, this.get_value(Self::debajo_property()));
        } else if p == Self::tono_property().as_property() {
            this.pintar();
        } else if p == Self::firma_property().as_property() {
            this.invalidate_measure();
            this.invalidate_visual();
        } else if p == Self::llave_property().as_property() {
            this.pintar_llave();
        }
    }
}

impl StyledElementImpl for Dato {
    fn on_attached_to_logical_tree(
        this: &Self,
        e: &ferroui_base::logical_tree::LogicalTreeAttachmentEventArgs,
    ) {
        Self::parent_on_attached_to_logical_tree(this, e);
        this.pintar();
        this.pintar_llave();
    }

    fn on_data_context_changed(this: &Self) {
        Self::parent_on_data_context_changed(this);
        this.pintar_llave();
    }
}

impl LayoutableImpl for Dato {
    fn measure_override(this: &Self, disponible: Size) -> Size {
        let libre = Size::new(f64::INFINITY, f64::INFINITY);
        let columna = this.columna_efectiva();
        let ancho_valor = (disponible.width - columna).max(0.0);
        let mut alto_titulo = 0.0;
        if let Some(t) = this.titulo.borrow().as_ref() {
            t.measure(libre);
            alto_titulo = t.desired_size().height;
        }
        let (mut ancho, mut alto) = (0.0_f64, alto_titulo);
        if let Some(t) = this.texto.borrow().as_ref() {
            t.measure(Size::new(ancho_valor, f64::INFINITY));
            if this.tiene_texto() {
                ancho = ancho.max(t.desired_size().width);
                alto = alto.max(t.desired_size().height);
            }
        }
        if let Some(l) = this.llave.borrow().as_ref() {
            l.measure(libre);
            ancho = ancho.max(l.desired_size().width);
            alto = alto.max(l.desired_size().height);
        }
        let barras = this.barras();
        if !barras.is_empty() {
            let (paso, _) = this.paso_firma(ancho_valor);
            ancho = ancho.max(paso * barras.len() as f64);
            alto = alto.max(FIRMA_ALTO);
        }
        if let Some(t) = this.debajo.borrow().as_ref() {
            t.measure(Size::new(ancho_valor, f64::INFINITY));
            if t.text().is_some_and(|t| !t.is_empty()) {
                alto += t.desired_size().height;
                ancho = ancho.max(t.desired_size().width);
            }
        }
        Size::new(
            (columna + ancho).min(disponible.width),
            alto + 2.0 * RELLENO_DATO,
        )
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let columna = this.columna_efectiva();
        let ancho_valor = (tamaño.width - columna).max(0.0);
        let mut alto_linea = 0.0_f64;
        if this.tiene_texto() {
            alto_linea = this
                .texto
                .borrow()
                .as_ref()
                .map_or(0.0, |t| t.desired_size().height);
        }
        if let Some(l) = this.llave.borrow().as_ref() {
            alto_linea = alto_linea.max(l.desired_size().height);
        }
        if !this.barras().is_empty() {
            alto_linea = alto_linea.max(FIRMA_ALTO);
        }
        let y = RELLENO_DATO;
        if let Some(t) = this.titulo.borrow().as_ref() {
            let d = t.desired_size();
            // El titulo, a la altura de la linea del valor.
            let ty = y + ((alto_linea - d.height) / 2.0).max(0.0);
            t.arrange(Rect::new(0.0, ty, (columna - HUECO).max(0.0), d.height));
            alto_linea = alto_linea.max(d.height);
        }
        let mut x = columna;
        if let Some(l) = this.llave.borrow().as_ref() {
            let d = l.desired_size();
            l.arrange(Rect::new(
                x,
                y + (alto_linea - d.height) / 2.0,
                d.width,
                d.height,
            ));
            x += d.width + HUECO_COLUMNAS;
        }
        if let Some(t) = this.texto.borrow().as_ref() {
            let d = t.desired_size();
            t.arrange(Rect::new(
                x,
                y + (alto_linea - d.height) / 2.0,
                (columna + ancho_valor - x).max(0.0),
                d.height,
            ));
        }
        if let Some(t) = this.debajo.borrow().as_ref() {
            let d = t.desired_size();
            t.arrange(Rect::new(columna, y + alto_linea, ancho_valor, d.height));
        }
        tamaño
    }
}

impl VisualImpl for Dato {
    fn render(this: &Self, contexto: &mut DrawingContext) {
        Self::parent_render(this, contexto);
        let barras = this.barras();
        if barras.is_empty() {
            return;
        }
        let Some(acento) = pincel(this, "AccentFillColorDefaultBrush") else {
            return;
        };
        let columna = this.columna_efectiva();
        let paso = this.paso_firma((this.bounds().width - columna).max(0.0));
        pintar_firma(
            contexto,
            &acento,
            &barras,
            columna,
            RELLENO_DATO + FIRMA_ALTO,
            paso,
            FIRMA_ALTO,
        );
    }
}

impl Dato {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
            titulo: RefCell::new(None),
            texto: RefCell::new(None),
            debajo: RefCell::new(None),
            llave: RefCell::new(None),
            columna: Cell::new(0.0),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    /// Lo que pide el titulo.
    fn ancho_titulo(&self) -> f64 {
        self.titulo.borrow().as_ref().map_or(0.0, |t| {
            t.measure(Size::new(f64::INFINITY, f64::INFINITY));
            t.desired_size().width
        })
    }

    fn columna_efectiva(&self) -> f64 {
        match self.columna.get() {
            c if c > 0.0 => c,
            _ => self.ancho_titulo() + 2.0 * HUECO_COLUMNAS,
        }
    }

    fn tiene_texto(&self) -> bool {
        self.get_value(Self::texto_property())
            .is_some_and(|t| !t.is_empty())
    }

    fn barras(&self) -> Vec<u8> {
        bytes_de(&self.get_value(Self::firma_property()).unwrap_or_default())
    }

    /// El paso y el hueco de las barras: el mas ancho que quepa.
    fn paso_firma(&self, ancho: f64) -> (f64, f64) {
        let n = self.barras().len().max(1) as f64;
        let paso = (ancho / n).floor().clamp(2.0, FIRMA_PASO);
        let hueco = if paso >= 4.0 { FIRMA_HUECO } else { 1.0 };
        (paso, hueco)
    }

    /// El color del valor, por su papel, y el titulo en tenue.
    fn pintar(&self) {
        if let Some(t) = self.titulo.borrow().as_ref() {
            t.set_foreground(pincel(self, "TextFillColorSecondaryBrush"));
        }
        if let Some(t) = self.debajo.borrow().as_ref() {
            t.set_foreground(pincel(self, "TextFillColorSecondaryBrush"));
        }
        let tono = self.get_value(Self::tono_property()).unwrap_or_default();
        if let Some(t) = self.texto.borrow().as_ref() {
            t.set_foreground(
                pincel_de_tono(self, &tono).or_else(|| pincel(self, "TextFillColorPrimaryBrush")),
            );
        }
    }

    /// La llave, si el dato la pide: la crea la primera vez y la pone como
    /// diga el campo.
    fn pintar_llave(&self) {
        let Some(valor) = self.get_value(Self::llave_property()) else {
            return;
        };
        let llave = self.llave.borrow().clone();
        let llave = match llave {
            Some(l) => l,
            None => {
                let l = Llave::new();
                let yo = self.to_ref().downgrade();
                l.al_cambiar(move |v| {
                    if let Some(yo) = yo.upgrade() {
                        yo.set_current_value(Self::llave_property(), Some(v));
                    }
                });
                self.children().add(l.clone());
                *self.llave.borrow_mut() = Some(l.clone());
                self.invalidate_measure();
                l
            }
        };
        let si = valor == "si";
        llave.poner(si);
        // Sin texto propio, la llave dice su estado con las palabras de la
        // pagina (`Si` y `No` en los datos), como un interruptor.
        let palabra = if self.tiene_texto() {
            String::new()
        } else {
            let datos = datos_de(self);
            let (campo, defecto) = if si { ("Si", "Sí") } else { ("No", "No") };
            datos
                .and_then(|d| d.texto(campo))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| defecto.to_string())
        };
        llave.poner_texto(&palabra, true);
    }

    /// La llave del dato, si la tiene.
    pub fn llave(&self) -> Option<Ref<Llave>> {
        self.llave.borrow().clone()
    }

    /// El texto del valor, como se ve.
    pub fn texto(&self) -> Option<String> {
        self.texto.borrow().as_ref().and_then(|t| t.text())
    }
}

// ── Botones ─────────────────────────────────────────────────────────────────

/// Una fila de `<Boton>` a la derecha, dentro de la pagina (no en el pie):
/// los que actuan sobre la fila elegida de la tabla de encima. Un boton con
/// `Ver="no"` no deja hueco; si no se ve ninguno, la fila tampoco.
#[repr(C)]
pub struct Botones {
    base: Panel,
}

ferro_class!(Botones: Panel);
ferro_class_info!(Botones { new: Botones::new });
ferro_impl_classes!(Botones: FerroObjectImpl, StyledElementImpl, VisualImpl, InteractiveImpl, InputElementImpl, ControlImpl, PanelImpl);

impl LayoutableImpl for Botones {
    fn measure_override(this: &Self, _disponible: Size) -> Size {
        let (mut ancho, mut alto) = (0.0_f64, 0.0_f64);
        let mut n = 0;
        for b in this.botones() {
            b.measure(Size::new(f64::INFINITY, f64::INFINITY));
            let d = b.desired_size();
            if d.width > 0.0 {
                ancho += d.width;
                alto = alto.max(d.height);
                n += 1;
            }
        }
        ancho += HUECO * (n as f64 - 1.0).max(0.0);
        Size::new(ancho, alto)
    }

    fn arrange_override(this: &Self, tamaño: Size) -> Size {
        let mut x = tamaño.width;
        for b in this.botones().iter().rev() {
            let d = b.desired_size();
            if d.width <= 0.0 {
                b.arrange(Rect::new(0.0, 0.0, 0.0, 0.0));
                continue;
            }
            x -= d.width;
            b.arrange(Rect::new(x, 0.0, d.width, d.height));
            x -= HUECO;
        }
        tamaño
    }
}

impl Botones {
    pub fn construct() -> Self {
        Self {
            base: Panel::construct(),
        }
    }

    pub fn new() -> Ref<Self> {
        instantiate(Self::construct())
    }

    pub fn botones(&self) -> Vec<Ref<Control>> {
        self.children()
            .snapshot()
            .iter()
            .filter(|h| h.cast::<Boton>().is_some())
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{bytes_de, qr_de};

    #[test]
    fn los_bytes_se_leen_de_dos_en_dos() {
        assert_eq!(bytes_de("a0B1-bd"), vec![0xa0, 0xb1, 0xbd]);
        assert_eq!(bytes_de("abc"), vec![0xab]);
        assert!(bytes_de("").is_empty());
    }

    #[test]
    fn el_qr_de_un_codigo_es_cuadrado() {
        let q = qr_de("ECLIPSE2:XNGGEC7JABCDEFGHIJKLMNOPQRSTUVWXYZ234567");
        assert!(q.len() >= 21);
        assert!(q.iter().all(|f| f.len() == q.len()));
        assert!(qr_de("").is_empty());
    }
}
