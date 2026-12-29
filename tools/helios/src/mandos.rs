//! Los controles de una escena, hechos con **LunUI**.
//!
//! Lo decidio Moebius el 29-dic: «Helios va a usar LunUI». Hasta aqui los
//! botones, las cajas de escribir y los deslizadores los pintaba Helios a mano
//! (`controles.rs`); ahora son los mismos que los del resto del escritorio, y
//! traen de serie lo que a los de Helios les faltaba: seleccionar texto, mover
//! el cursor por el medio de lo escrito, ir de uno a otro con el tabulador.
//!
//! # Como conviven con lo que Helios dibuja
//!
//! Una escena es dibujo libre con controles encima, y el dibujo va a todo lo
//! que da la grafica. Asi que LunUI no se queda con la ventana: vive **dentro**,
//! en la plataforma sin pantalla de FerroUI, que pinta en memoria y a la que
//! Helios le pasa el raton y las teclas. Lo que sale es una capa transparente
//! del tamaño de la ventana que solo se vuelve a pintar cuando un control
//! cambia; lo que gira debajo no la toca.
//!
//! # Quien manda
//!
//! El [`Estado`] sigue siendo quien sabe lo que vale cada cosa, porque es quien
//! lo recuerda, lo publica por los canales y se lo da a las formulas. Un control
//! cuenta lo que le han hecho ([`Suceso`]) y [`Mandos::pon`] le enseña lo que el
//! estado dice. El sitio de cada uno lo sigue calculando `cajas.rs`.

use crate::controles::{es_uno, AIRE_DE_TITULO};
use crate::escena::{self, Elemento, Escena, Tipo, SI};
use crate::estado::Estado;
use crate::medidas::Medidas;
use ferroui_headless::{
    FerroHeadlessPlatformExtensions, FerroHeadlessPlatformOptions, HeadlessWindowExtensions,
};
use lunarbar::draw::Rgb;
use lunui::base::input::{InputElement, Key, MouseButton, PhysicalKey, RawInputModifiers};
use lunui::base::layout::VerticalAlignment;
use lunui::base::media::{Color, SolidColorBrush, TextDecorations};
use lunui::base::styling::{Selectors, Setter, Style};
use lunui::base::{
    ferro_class, ferro_impl_classes, instantiate, CornerRadius, FerroObjectImpl, PixelRect, Point,
    Ref, Thickness, Vector, Visual,
};
use lunui::controls::primitives::{Thumb, ToggleButton};
use lunui::controls::{
    Application, ApplicationImpl, Border, Button, Canvas, CheckBox, Control, NewApplication,
    ScrollViewer, SelectorBar, SelectorBarItem, Slider, StackPanel, TextBlock, TextBox,
    ToggleSwitch, TopLevel, Window,
};
use lunui::tema::Paleta;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// Lo que alguien le ha hecho a un control. El numero es su sitio en la escena
/// colocada.
#[derive(Clone, Debug, PartialEq)]
pub enum Suceso {
    /// Se ha pulsado un boton.
    Pulsa(usize),
    /// Un control vale ahora otra cosa.
    Dice(usize, String),
    /// Se ha marcado o desmarcado una linea de una lista.
    Marca(usize, usize, bool),
    /// Se escribe en esta caja, o en ninguna.
    Foco(Option<usize>),
}

#[repr(C)]
struct Aplicacion {
    base: Application,
}

ferro_class!(Aplicacion: Application);
ferro_impl_classes!(Aplicacion: FerroObjectImpl);

impl NewApplication for Aplicacion {
    fn new_application() -> Ref<Self> {
        let app = instantiate(Self {
            base: Application::construct(),
        });
        lunui::vestir(&app.clone().upcast::<Application>(), &lunui::tecno::PALETA);
        app
    }
}

impl ApplicationImpl for Aplicacion {}

/// Pone en marcha LunUI. Es de un solo hilo, el primero que lo pide: en los
/// demas dice que no, y sus ventanas se pintan los controles como antes.
fn arranca() -> bool {
    static HILO: OnceLock<ThreadId> = OnceLock::new();
    let yo = std::thread::current().id();
    let mut primera = false;
    let suyo = *HILO.get_or_init(|| {
        primera = true;
        yo
    });
    if primera {
        let _ = lunui::constructor::<Aplicacion>()
            .use_headless(FerroHeadlessPlatformOptions {
                use_headless_drawing: false,
                ..FerroHeadlessPlatformOptions::default()
            })
            .setup_without_starting();
    }
    suyo == yo
}

/// `HELIOS_LUNUI=0` vuelve a los controles que Helios pinta el solo.
fn apagado() -> bool {
    std::env::var("HELIOS_LUNUI").is_ok_and(|v| v == "0")
}

fn color((r, g, b): Rgb) -> Color {
    Color::from_rgb(r, g, b)
}

/// La paleta de una escena: sus dos colores, y lo demas sacado de ellos como lo
/// saca `controles.rs`.
fn paleta(es: &Escena, acento: Option<Rgb>) -> Paleta {
    let piel = crate::controles::Piel::de(es);
    let entre = |k: f32| color(crate::controles::mezcla(piel.fondo, piel.frente, k));
    Paleta {
        fondo: color(piel.fondo),
        placa: entre(0.06),
        borde: entre(0.14),
        acento: color(acento.unwrap_or(piel.acento)),
        texto: color(piel.frente),
        texto_tenue: entre(0.55),
        apagado: entre(0.35),
        seleccion: entre(0.10),
        radio: 4.0,
        ..lunui::tecno::PALETA
    }
}

/// Los recursos de los controles que Helios usa, por su nombre en WinUI.
///
/// Se nombran los de **cada control** y no los comunes de los que salen: el
/// tema resuelve esos por su cuenta al cargarse, asi que cambiar el comun aqui
/// abajo no llega a la plantilla.
fn recursos(p: &Paleta) -> Vec<(&'static str, Color)> {
    let hueco = p.transparente();
    let hundido = lunui::tema::mezcla(p.fondo, p.texto, 3);
    let encima = lunui::tema::mezcla(p.acento, p.texto, 14);
    let abajo = p.acento_oscuro(1);
    vec![
        ("ButtonBackground", p.placa),
        ("ButtonBackgroundPointerOver", p.seleccion),
        ("ButtonBackgroundPressed", hundido),
        ("ButtonBorderBrush", p.borde),
        ("ButtonBorderBrushPointerOver", p.acento),
        ("ButtonBorderBrushPressed", p.borde),
        ("ButtonForeground", p.texto),
        ("ButtonForegroundPointerOver", p.texto),
        ("ButtonForegroundPressed", p.texto_tenue),
        ("TextControlBackground", p.placa),
        ("TextControlBackgroundPointerOver", p.seleccion),
        ("TextControlBackgroundFocused", hundido),
        ("TextControlBorderBrush", p.borde),
        ("TextControlBorderBrushPointerOver", p.texto_tenue),
        ("TextControlBorderBrushFocused", p.acento),
        ("TextControlForeground", p.texto),
        ("TextControlForegroundPointerOver", p.texto),
        ("TextControlForegroundFocused", p.texto),
        ("TextControlPlaceholderForeground", p.texto_tenue),
        ("TextControlPlaceholderForegroundPointerOver", p.texto_tenue),
        ("TextControlPlaceholderForegroundFocused", p.texto_tenue),
        ("TextControlSelectionHighlightColor", p.acento_oscuro(2)),
        ("ToggleSwitchContentForeground", p.texto),
        ("ToggleSwitchFillOff", p.placa),
        ("ToggleSwitchFillOffPointerOver", p.seleccion),
        ("ToggleSwitchFillOffPressed", hundido),
        ("ToggleSwitchStrokeOff", p.texto_tenue),
        ("ToggleSwitchStrokeOffPointerOver", p.texto_tenue),
        ("ToggleSwitchStrokeOffPressed", p.texto_tenue),
        ("ToggleSwitchFillOn", p.acento),
        ("ToggleSwitchFillOnPointerOver", encima),
        ("ToggleSwitchFillOnPressed", abajo),
        ("ToggleSwitchStrokeOn", p.acento),
        ("ToggleSwitchStrokeOnPointerOver", encima),
        ("ToggleSwitchStrokeOnPressed", abajo),
        ("ToggleSwitchKnobFillOff", p.texto_tenue),
        ("ToggleSwitchKnobFillOffPointerOver", p.texto),
        ("ToggleSwitchKnobFillOffPressed", p.texto),
        ("ToggleSwitchKnobFillOn", p.fondo),
        ("ToggleSwitchKnobFillOnPointerOver", p.fondo),
        ("ToggleSwitchKnobFillOnPressed", p.fondo),
        ("CheckBoxForegroundUnchecked", p.texto),
        ("CheckBoxForegroundUncheckedPointerOver", p.texto),
        ("CheckBoxForegroundUncheckedPressed", p.texto),
        ("CheckBoxForegroundChecked", p.texto),
        ("CheckBoxForegroundCheckedPointerOver", p.texto),
        ("CheckBoxForegroundCheckedPressed", p.texto),
        ("CheckBoxCheckBackgroundStrokeUnchecked", p.texto_tenue),
        (
            "CheckBoxCheckBackgroundStrokeUncheckedPointerOver",
            p.acento,
        ),
        ("CheckBoxCheckBackgroundStrokeUncheckedPressed", p.acento),
        ("CheckBoxCheckBackgroundStrokeChecked", p.acento),
        ("CheckBoxCheckBackgroundStrokeCheckedPointerOver", encima),
        ("CheckBoxCheckBackgroundStrokeCheckedPressed", abajo),
        ("CheckBoxCheckBackgroundFillUnchecked", p.placa),
        (
            "CheckBoxCheckBackgroundFillUncheckedPointerOver",
            p.seleccion,
        ),
        ("CheckBoxCheckBackgroundFillUncheckedPressed", hundido),
        ("CheckBoxCheckBackgroundFillChecked", p.acento),
        ("CheckBoxCheckBackgroundFillCheckedPointerOver", encima),
        ("CheckBoxCheckBackgroundFillCheckedPressed", abajo),
        ("CheckBoxCheckGlyphForegroundChecked", p.fondo),
        ("CheckBoxCheckGlyphForegroundCheckedPointerOver", p.fondo),
        ("CheckBoxCheckGlyphForegroundCheckedPressed", p.fondo),
        ("SliderThumbBackground", p.acento),
        ("SliderThumbBackgroundPointerOver", encima),
        ("SliderThumbBackgroundPressed", abajo),
        ("SliderThumbBorderBrush", p.borde),
        ("SliderOuterThumbBackground", p.seleccion),
        ("SliderTrackFill", p.apagado),
        ("SliderTrackFillPointerOver", p.apagado),
        ("SliderTrackFillPressed", p.apagado),
        ("SliderTrackValueFill", p.acento),
        ("SliderTrackValueFillPointerOver", encima),
        ("SliderTrackValueFillPressed", abajo),
        ("SelectorBarItemPillFill", p.acento),
        ("SelectorBarItemForeground", p.texto_tenue),
        ("SelectorBarItemForegroundPointerOver", p.texto),
        ("SelectorBarItemForegroundSelected", p.texto),
        ("SelectorBarItemForegroundPressed", p.texto_tenue),
        ("SelectorBarItemBackground", hueco),
    ]
}

/// Una tecla de color: el suyo en el fondo y el de la ventana en la letra.
fn tecla_de_color(p: &Paleta) -> Vec<(&'static str, Color)> {
    let c = p.acento;
    let blanco = Color::from_rgb(255, 255, 255);
    vec![
        ("ButtonBackground", c),
        (
            "ButtonBackgroundPointerOver",
            lunui::tema::mezcla(c, blanco, 14),
        ),
        ("ButtonBackgroundPressed", p.acento_oscuro(1)),
        ("ButtonBorderBrush", lunui::tema::mezcla(c, blanco, 22)),
        (
            "ButtonBorderBrushPointerOver",
            lunui::tema::mezcla(c, blanco, 40),
        ),
        ("ButtonBorderBrushPressed", p.acento_oscuro(1)),
        ("ButtonForeground", p.fondo),
        ("ButtonForegroundPointerOver", p.fondo),
        ("ButtonForegroundPressed", p.fondo),
    ]
}

fn viste(c: &Control, colores: &[(&'static str, Color)]) {
    let r = c.resources();
    for (nombre, color) in colores {
        r.add_value(*nombre, SolidColorBrush::with_color(*color));
    }
}

fn letrero(texto: &str, px: f32) -> Ref<TextBlock> {
    let b = TextBlock::new();
    b.set_text(Some(texto));
    b.set_font_size(f64::from(px));
    b
}

/// Lo que hay de cada elemento de la escena que se toca.
enum Pieza {
    Boton(Ref<TextBlock>),
    Entrada(Ref<TextBox>),
    /// Con el rotulo de encendido y el de apagado, que son el mismo.
    Encendido(Ref<ToggleButton>, [Ref<TextBlock>; 2]),
    Deslizador(Ref<Slider>, Ref<TextBlock>),
    Tira(Ref<SelectorBar>, Vec<(String, Ref<SelectorBarItem>)>),
    Lista(Ref<StackPanel>, Vec<(String, bool)>),
}

/// Lo que mide de alto una linea de DejaVu a 16, y la raya de la pestaña
/// abierta.
const LINEA: f64 = 19.0;
const RAYA: f64 = 3.0;
/// Y lo menos que mide un interruptor: 10 por encima de la pildora y 10 por
/// debajo, que su plantilla lleva escritos.
const PILDORA: f64 = 40.0;

/// Los controles de una ventana.
pub struct Mandos {
    ventana: Ref<Window>,
    /// Cada pieza con el sitio de su elemento en la escena colocada y lo que se
    /// coloca, que es lo que se enseña y se esconde.
    piezas: Vec<(usize, Ref<Control>, Pieza)>,
    sucesos: Rc<RefCell<Vec<Suceso>>>,
    /// Puesto mientras es Helios quien cambia un control: entonces lo que
    /// cuente no se lo ha hecho nadie.
    callado: Rc<Cell<bool>>,
    escena: Escena,
    /// La ultima capa pintada, y lo que mide.
    cuadro: Vec<u8>,
    tamano: (u32, u32),
    /// La caja en la que se escribe.
    foco: Rc<Cell<Option<usize>>>,
    /// Y en la que se escribia al apretar el boton del raton.
    escribia: Option<usize>,
    /// Si se ha llegado con el tabulador a lo que tiene el foco: entonces las
    /// teclas son suyas y no de la escena.
    tabulado: bool,
    /// Hasta cuando puede haber algo encendiendose o apagandose.
    despierto: Cell<Instant>,
    ultimo: Instant,
}

/// Lo que tarda en asentarse un control: la transicion mas larga de las de
/// WinUI, con holgura.
const ASENTARSE: Duration = Duration::from_millis(500);
/// Entre un cuadro de los controles y el siguiente mientras algo se mueve.
const PASO: Duration = Duration::from_millis(12);
/// Y cuando lo unico vivo es el cursor de una caja.
const PASO_DEL_CURSOR: Duration = Duration::from_millis(120);

impl Mandos {
    /// Los controles de `es`, que ya viene colocada al tamaño de la ventana.
    ///
    /// `None` si no tiene ninguno (una ventana de solo dibujo no arranca nada)
    /// o si LunUI no puede con ella.
    pub fn nuevos(es: &Escena, est: &Estado, m: &Medidas) -> Option<Mandos> {
        let hay = es.elementos.iter().any(es_uno) && es.ancho > 0 && es.alto > 0;
        if !hay || apagado() || !arranca() {
            return None;
        }
        let ventana = Window::new();
        ventana.set_background(None);
        ventana.set_transparency_background_fallback(None);
        let mut suyos = Mandos {
            ventana,
            piezas: Vec::new(),
            sucesos: Rc::default(),
            callado: Rc::default(),
            escena: es.clone(),
            tamano: (0, 0),
            cuadro: Vec::new(),
            foco: Rc::default(),
            escribia: None,
            tabulado: false,
            despierto: Cell::new(Instant::now()),
            ultimo: Instant::now(),
        };
        suyos.mide(es);
        suyos.ventana.show();
        suyos.monta(es);
        suyos.pon(est, m);
        suyos.enfoca_el_del_estado(est);
        Some(suyos)
    }

    fn mide(&self, es: &Escena) {
        self.ventana.set_width(f64::from(es.ancho));
        self.ventana.set_height(f64::from(es.alto));
    }

    /// La escena es otra, o esta en otros sitios.
    ///
    /// Al estirar la ventana los controles son los mismos y solo se mueven; con
    /// una escena distinta se hacen de nuevo.
    pub fn acomoda(&mut self, es: &Escena, est: &Estado, m: &Medidas) {
        self.mide(es);
        if son_los_mismos(&self.escena, es) {
            self.escena = es.clone();
            for (n, control, pieza) in &self.piezas {
                coloca(&self.escena.elementos[*n], control, pieza);
            }
            self.pon(est, m);
        } else {
            self.monta(es);
            self.pon(est, m);
            self.enfoca_el_del_estado(est);
        }
        self.despierta();
    }

    fn enfoca_el_del_estado(&mut self, est: &Estado) {
        let suya = |el: &Elemento| el.clase() == Some(Tipo::Entrada) && est.con_foco(&el.nombre);
        if let Some(n) = self.escena.elementos.iter().position(suya) {
            self.callado.set(true);
            self.enfoca(n);
            if let Some(t) = self.caja(n) {
                t.set_caret_index(largo(&t.text().unwrap_or_default()));
            }
            self.callado.set(false);
        }
    }

    fn caja(&self, cual: usize) -> Option<&Ref<TextBox>> {
        self.piezas.iter().find_map(|(n, _, p)| match p {
            Pieza::Entrada(t) if *n == cual => Some(t),
            _ => None,
        })
    }

    fn enfoca(&self, cual: usize) {
        if let Some(t) = self.caja(cual) {
            t.focus();
        }
    }

    /// Hace los controles de una escena y los pone en su sitio.
    fn monta(&mut self, es: &Escena) {
        self.callado.set(true);
        self.foco.set(None);
        let raiz = Canvas::new();
        let p = paleta(es, None);
        viste(&raiz, &recursos(&p));
        for nombre in ["ControlCornerRadius", "OverlayCornerRadius"] {
            raiz.resources()
                .add_value(nombre, CornerRadius::uniform(p.radio));
        }
        // La bola de un deslizador asoma dos pixeles de su sitio por cada lado,
        // y recortada a el sale cuadrada.
        raiz.styles().add(Style::with_setters(
            Selectors::of_type::<Thumb>(),
            [Setter::new(Visual::clip_to_bounds_property(), false)],
        ));
        self.piezas.clear();
        for (n, el) in es.elementos.iter().enumerate().filter(|(_, e)| es_uno(e)) {
            let (control, pieza) = self.pieza(es, el, n);
            coloca(el, &control, &pieza);
            raiz.children().add(control.clone());
            self.piezas.push((n, control, pieza));
        }
        self.ventana.set_content(Some(Control::boxed(raiz)));
        self.escena = es.clone();
        self.callado.set(false);
        self.despierta();
    }

    fn cuenta(&self) -> impl Fn(Suceso) + 'static {
        let (sucesos, callado) = (self.sucesos.clone(), self.callado.clone());
        move |s| {
            if !callado.get() {
                sucesos.borrow_mut().push(s);
            }
        }
    }

    fn pieza(&self, es: &Escena, el: &Elemento, n: usize) -> (Ref<Control>, Pieza) {
        let cuenta = self.cuenta();
        let suyo = escena::color(&el.color);
        let p = paleta(es, suyo);
        match el.clase() {
            Some(Tipo::Boton) => {
                let b = Button::new();
                let t = letrero("", 16.0);
                b.set_content(Some(Control::boxed(t.clone())));
                b.set_padding(Thickness::uniform(0.0));
                b.set_corner_radius(CornerRadius::uniform(f64::from(el.radio.max(0.0))));
                b.set_opacity(f64::from(el.alfa.clamp(0.0, 1.0)));
                if suyo.is_some() {
                    viste(&b, &tecla_de_color(&p));
                }
                b.click(move |_, _| cuenta(Suceso::Pulsa(n)));
                (b.clone().upcast(), Pieza::Boton(t))
            }
            Some(Tipo::Entrada) => {
                let t = TextBox::new();
                t.set_placeholder_text(Some(&el.texto));
                t.set_vertical_content_alignment(VerticalAlignment::Center);
                t.set_max_length(escena::MAX_CAMPO as i32);
                if suyo.is_some() {
                    viste(&t, &recursos(&p));
                }
                let otra = t.clone();
                t.text_changing(move |_, _| {
                    cuenta(Suceso::Dice(n, otra.text().unwrap_or_default()));
                });
                let (cuenta, foco) = (self.cuenta(), self.foco.clone());
                t.add_handler(InputElement::got_focus_event(), move |_, _| {
                    foco.set(Some(n));
                    cuenta(Suceso::Foco(Some(n)));
                });
                let (cuenta, foco) = (self.cuenta(), self.foco.clone());
                t.add_handler(InputElement::lost_focus_event(), move |_, _| {
                    foco.set(None);
                    cuenta(Suceso::Foco(None));
                });
                (t.clone().upcast(), Pieza::Entrada(t))
            }
            Some(Tipo::Interruptor | Tipo::Casilla) => {
                let (t, otro) = (letrero("", 16.0), letrero("", 16.0));
                let b: Ref<ToggleButton> = if el.clase() == Some(Tipo::Casilla) {
                    let c = CheckBox::new();
                    c.set_content(Some(Control::boxed(t.clone())));
                    c.upcast()
                } else {
                    let s = ToggleSwitch::new();
                    s.set_on_content(Some(Control::boxed(t.clone())));
                    s.set_off_content(Some(Control::boxed(otro.clone())));
                    s.upcast()
                };
                if suyo.is_some() {
                    viste(&b, &recursos(&p));
                }
                let suyo = b.clone();
                b.is_checked_changed(move |_, _| {
                    let si = suyo.is_checked() == Some(true);
                    let v = if si { SI } else { escena::NO };
                    cuenta(Suceso::Dice(n, v.to_string()));
                });
                (b.clone().upcast(), Pieza::Encendido(b, [t, otro]))
            }
            Some(Tipo::Deslizador) => {
                let s = Slider::new();
                s.set_minimum(f64::from(el.minimo));
                s.set_maximum(f64::from(el.maximo));
                if suyo.is_some() {
                    viste(&s, &recursos(&p));
                }
                let numero = letrero("", 16.0);
                numero.set_foreground(Some(SolidColorBrush::with_color(p.texto).into()));
                let suyo = el.clone();
                s.value_changed(move |_, e| {
                    cuenta(Suceso::Dice(n, suyo.en_su_paso(e.new_value() as f32)));
                });
                let caja = Canvas::new();
                caja.children().add(s.clone());
                caja.children().add(numero.clone());
                Canvas::set_right(&numero, 0.0);
                (caja.upcast(), Pieza::Deslizador(s, numero))
            }
            Some(Tipo::Tira) => {
                let t = SelectorBar::new();
                let mut titulos = Vec::new();
                for titulo in el.titulos() {
                    let i = SelectorBarItem::new();
                    i.set_text(Some(titulo));
                    i.set_font_size(16.0);
                    t.items().add(Some(Control::boxed(i.clone())));
                    titulos.push((titulo.to_string(), i));
                }
                if suyo.is_some() {
                    viste(&t, &recursos(&p));
                }
                let otra = t.clone();
                let v: Vec<String> = titulos.iter().map(|(t, _)| t.clone()).collect();
                t.selection_changed(move |_, _| {
                    if let Some(titulo) = v.get(otra.selected_index().max(0) as usize) {
                        cuenta(Suceso::Dice(n, titulo.clone()));
                    }
                });
                (t.clone().upcast(), Pieza::Tira(t, titulos))
            }
            _ => {
                let lineas = StackPanel::new();
                let v = ScrollViewer::new();
                v.set_content(Some(Control::boxed(lineas.clone())));
                let marco = Border::new();
                marco.set_child(&v);
                marco.set_background(Some(SolidColorBrush::with_color(p.placa).into()));
                marco.set_border_brush(Some(SolidColorBrush::with_color(p.borde).into()));
                marco.set_border_thickness(Thickness::uniform(1.0));
                marco.set_corner_radius(CornerRadius::uniform(p.radio));
                marco.set_padding(Thickness::uniform(4.0));
                (marco.upcast(), Pieza::Lista(lineas, Vec::new()))
            }
        }
    }

    /// Enseña lo que el estado dice. Se puede llamar en cada cuadro: lo que ya
    /// esta puesto no se toca.
    pub fn pon(&mut self, est: &Estado, m: &Medidas) {
        self.callado.set(true);
        let mut piezas = std::mem::take(&mut self.piezas);
        for (n, control, pieza) in &mut piezas {
            let el = &self.escena.elementos[*n];
            let se_ve = est.se_ve(el);
            if control.is_visible() != se_ve {
                control.set_is_visible(se_ve);
                self.despierta();
            }
            let dice = est.valor(&el.nombre).unwrap_or("");
            match pieza {
                Pieza::Boton(t) => {
                    let rotulo = m.rellena(&est.rellena(&el.texto));
                    let px = f64::from(crate::pintor::letra_que_cabe(el, &rotulo));
                    if t.font_size() != px || t.text().as_deref() != Some(rotulo.as_str()) {
                        t.set_font_size(px);
                        t.set_text(Some(&rotulo));
                        self.despierta();
                    }
                }
                Pieza::Entrada(t) => {
                    if t.text().unwrap_or_default() != dice {
                        t.set_text(Some(dice));
                        t.set_caret_index(largo(dice));
                        self.despierta();
                    }
                }
                Pieza::Encendido(b, t) => {
                    let rotulo = m.rellena(&est.rellena(&el.texto));
                    for t in t.iter() {
                        if t.text().as_deref() != Some(rotulo.as_str()) {
                            t.set_text(Some(&rotulo));
                            self.despierta();
                        }
                    }
                    if b.is_checked() != Some(dice == SI) {
                        b.set_is_checked(Some(dice == SI));
                        self.despierta();
                    }
                }
                Pieza::Deslizador(s, numero) => {
                    let v = escena::paso_de(dice).unwrap_or(f64::from(el.minimo));
                    // Mientras se arrastra manda la mano, no el redondeo.
                    if !s.is_dragging() && el.en_su_paso(s.value() as f32) != dice {
                        s.set_range_value(v);
                        self.despierta();
                    }
                    if numero.text().as_deref() != Some(dice) {
                        numero.set_text(Some(dice));
                        self.despierta();
                    }
                }
                Pieza::Tira(t, titulos) => {
                    let i = titulos.iter().position(|(t, _)| t == dice).unwrap_or(0) as i32;
                    if t.selected_index() != i {
                        t.set_selected_index(i);
                        self.despierta();
                    }
                }
                Pieza::Lista(panel, puestas) => {
                    let Some(l) = est.lista(&el.nombre) else {
                        continue;
                    };
                    let ahora: Vec<(String, bool)> = l
                        .lineas
                        .iter()
                        .cloned()
                        .zip(l.hechas.iter().copied().chain(std::iter::repeat(false)))
                        .collect();
                    if ahora == *puestas {
                        continue;
                    }
                    panel.children().clear();
                    for (i, (linea, hecha)) in ahora.iter().enumerate() {
                        let c = CheckBox::new();
                        let t = letrero(linea, el.letra());
                        if *hecha {
                            t.set_text_decorations(Some(TextDecorations::strikethrough()));
                            t.set_opacity(0.5);
                        }
                        c.set_content(Some(Control::boxed(t)));
                        c.set_is_checked(Some(*hecha));
                        c.set_margin(Thickness::new(8.0, 0.0, 8.0, 0.0));
                        let (cuenta, n, otra) = (self.cuenta(), *n, c.clone());
                        c.is_checked_changed(move |_, _| {
                            cuenta(Suceso::Marca(n, i, otra.is_checked() == Some(true)));
                        });
                        panel.children().add(c);
                    }
                    *puestas = ahora;
                    self.despierta();
                }
            }
        }
        self.piezas = piezas;
        self.callado.set(false);
    }

    fn despierta(&self) {
        self.despierto.set(Instant::now() + ASENTARSE);
    }

    fn arriba(&self) -> Ref<TopLevel> {
        self.ventana.clone().upcast()
    }

    /// El raton esta en este punto, o se ha ido de la ventana.
    pub fn raton(&mut self, donde: Option<(f32, f32)>) {
        self.despierta();
        let (x, y) = donde.unwrap_or((-1.0, -1.0));
        self.arriba()
            .mouse_move(punto(x, y), RawInputModifiers::empty());
    }

    pub fn aprieta(&mut self, (x, y): (f32, f32), si: bool) {
        self.despierta();
        let (w, p, nada) = (self.arriba(), punto(x, y), RawInputModifiers::empty());
        // Marcar una casilla o pulsar «Añadir» no quita de donde se estaba
        // escribiendo: lo siguiente suele ser seguir escribiendo.
        // Se le devuelve al soltar y no antes: un boton que pierde el foco a
        // medio pulsar da la pulsacion por perdida.
        if si {
            self.tabulado = false;
            self.escribia = self.foco.get();
            w.mouse_down(p, MouseButton::Left, nada);
        } else {
            w.mouse_up(p, MouseButton::Left, nada);
            if let (Some(n), None) = (self.escribia.take(), self.foco.get()) {
                self.enfoca(n);
            }
        }
    }

    pub fn rueda(&mut self, (x, y): (f32, f32), pasos: f32) {
        self.despierta();
        self.arriba().mouse_wheel(
            punto(x, y),
            Vector::new(0.0, f64::from(-pasos)),
            RawInputModifiers::empty(),
        );
    }

    /// Si las teclas son de los controles: se escribe en una caja, o se ha
    /// llegado a uno con el tabulador.
    pub fn quiere_teclas(&self) -> bool {
        self.tabulado || self.foco.get().is_some()
    }

    /// Letras que se han escrito.
    pub fn escribe(&mut self, s: &str) {
        self.despierta();
        self.arriba().key_text_input(s);
    }

    /// Una tecla que no es una letra.
    pub fn tecla(&mut self, k: Key, m: RawInputModifiers) {
        self.despierta();
        self.tabulado |= k == Key::Tab;
        let w = self.arriba();
        w.key_press(k, m, PhysicalKey::None, None);
        w.key_release(k, m, PhysicalKey::None, None);
    }

    /// Lo que ha pasado desde la ultima vez que se pregunto.
    pub fn sucesos(&mut self) -> Vec<Suceso> {
        std::mem::take(&mut *self.sucesos.borrow_mut())
    }

    /// Una vuelta: pinta lo que haga falta y dice si la capa ha cambiado.
    pub fn vuelta(&mut self) -> bool {
        let ahora = Instant::now();
        let paso = if ahora < self.despierto.get() {
            PASO
        } else if self.foco.get().is_some() {
            PASO_DEL_CURSOR
        } else {
            return false;
        };
        if !self.cuadro.is_empty() && ahora.duration_since(self.ultimo) < paso {
            return false;
        }
        self.ultimo = ahora;
        self.pinta()
    }

    /// Si algo se esta encendiendo o apagando.
    pub fn en_marcha(&self) -> bool {
        Instant::now() < self.despierto.get()
    }

    /// Da vueltas hasta que todo este quieto: para un volcado, que es un solo
    /// cuadro.
    pub fn asienta(&mut self) {
        while self.en_marcha() {
            self.vuelta();
            std::thread::sleep(PASO);
        }
        self.pinta();
    }

    fn pinta(&mut self) -> bool {
        let Some(f) = self.arriba().capture_rendered_frame() else {
            return false;
        };
        let t = f.pixel_size();
        let fila = t.width * 4;
        let mut v = vec![0u8; (fila * t.height) as usize];
        f.copy_pixels(PixelRect::new(0, 0, t.width, t.height), &mut v, fila);
        self.tamano = (t.width as u32, t.height as u32);
        let cambio = v != self.cuadro;
        self.cuadro = v;
        cambio
    }

    /// La capa: RGBA con el alfa ya multiplicado, y su tamaño.
    pub fn capa(&self) -> (&[u8], u32, u32) {
        (&self.cuadro, self.tamano.0, self.tamano.1)
    }

    /// Pega la capa sobre un cuadro ya pintado, en BGRA como los de Wayland.
    pub fn pega(&self, cuadro: &mut [u8], ancho: usize) {
        let suyo = self.tamano.0 as usize;
        if suyo == 0 || ancho == 0 {
            return;
        }
        let filas = self.cuadro.chunks_exact(suyo * 4);
        for (de, a) in filas.zip(cuadro.chunks_exact_mut(ancho * 4)) {
            let (de, a) = (de.as_chunks::<4>().0, a.as_chunks_mut::<4>().0);
            for (c, d) in de.iter().zip(a) {
                let deja = 255 - u32::from(c[3]);
                let junta = |c: u8, d: u8| {
                    (u32::from(c) + (u32::from(d) * deja + 127) / 255).min(255) as u8
                };
                let de = [c[2], c[1], c[0]];
                for (d, c) in d.iter_mut().zip(de) {
                    *d = junta(c, *d);
                }
            }
        }
    }
}

/// Lleva al estado lo que ha pasado en un control. Dice si cambio algo y, si lo
/// que ha pasado es que se ha pulsado un boton, cual: lo que hace un boton es
/// cosa de la ventana.
pub fn aplica(es: &Escena, est: &mut Estado, s: Suceso) -> (bool, Option<usize>) {
    let nombre = |n: usize| es.elementos.get(n).map(|el| el.nombre.as_str());
    match s {
        Suceso::Pulsa(n) => (false, Some(n).filter(|n| *n < es.elementos.len())),
        Suceso::Dice(n, v) => (nombre(n).is_some_and(|c| est.dice(c, v)), None),
        Suceso::Marca(n, i, si) => (nombre(n).is_some_and(|c| est.marca(c, i, si)), None),
        Suceso::Foco(n) => {
            est.enfoca(n.and_then(nombre));
            (false, None)
        }
    }
}

/// Las letras que tiene un texto, contadas como las cuenta una caja.
fn largo(s: &str) -> i32 {
    s.encode_utf16().count() as i32
}

/// Si dos escenas tienen los mismos controles, aunque esten en otro sitio.
fn son_los_mismos(a: &Escena, b: &Escena) -> bool {
    let igual = |a: &Elemento, b: &Elemento| {
        let quieto = Elemento {
            x: b.x,
            y: b.y,
            ancho: b.ancho,
            alto: b.alto,
            tam: b.tam,
            radio: b.radio,
            ..a.clone()
        };
        a.tipo == b.tipo && (!es_uno(a) || quieto == *b)
    };
    (&a.fondo, &a.frente) == (&b.fondo, &b.frente)
        && a.elementos.len() == b.elementos.len()
        && a.elementos
            .iter()
            .zip(&b.elementos)
            .all(|(a, b)| igual(a, b))
}

/// Pone un control donde dice su elemento.
fn coloca(el: &Elemento, control: &Ref<Control>, pieza: &Pieza) {
    let (w, h) = (f64::from(el.ancho.max(1.0)), f64::from(el.alto.max(1.0)));
    Canvas::set_left(control, f64::from(el.x));
    Canvas::set_top(control, f64::from(el.y));
    control.set_width(w);
    control.set_height(h);
    match pieza {
        Pieza::Entrada(t) => {
            let px = if el.tam > 0.0 { el.letra() } else { 16.0 };
            t.set_font_size(f64::from(px.min(el.alto * 0.6)));
        }
        Pieza::Deslizador(s, numero) => {
            // El numero va a la derecha, donde lo tienen los de Helios.
            let (_, rail) = crate::controles::rail(el);
            s.set_width(f64::from(rail + 18.0));
            Canvas::set_top(s, h / 2.0 - 16.0);
            Canvas::set_top(numero, h / 2.0 - 10.0);
        }
        // WinUI les da mas alto del que les deja `cajas.rs`: aqui se reparte lo
        // que hay a los dos lados de la letra y de la raya.
        Pieza::Tira(tira, titulos) => {
            // Todo el alto para los titulos: con su aire de fabrica la raya se
            // quedaba fuera.
            tira.set_padding(Thickness::uniform(0.0));
            let aire = ((h - LINEA) / 2.0).max(0.0);
            let lado = f64::from(AIRE_DE_TITULO);
            for (_, i) in titulos {
                i.set_padding(Thickness::new(lado, aire, lado, (aire - RAYA).max(0.0)));
            }
        }
        Pieza::Encendido(..) if el.clase() == Some(Tipo::Interruptor) && h < PILDORA => {
            control.set_height(PILDORA);
            Canvas::set_top(control, f64::from(el.y) - (PILDORA - h) / 2.0);
        }
        _ => {}
    }
}

impl Drop for Mandos {
    fn drop(&mut self) {
        self.callado.set(true);
        self.ventana.close();
    }
}

fn punto(x: f32, y: f32) -> Point {
    Point::new(f64::from(x), f64::from(y))
}
