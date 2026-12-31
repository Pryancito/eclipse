//! **La ventana de la galeria**: la lista de controles a la izquierda, el
//! control elegido en medio (su ejemplo vivo, sus propiedades y su teclado) y
//! su codigo a la derecha.
//!
//! El ejemplo de en medio **es** el fichero de la derecha: una
//! [`PaginaViva`] que lee `ejemplo.xaml` con sus datos, y que se rehace al
//! guardarlo. Lo que se ve es lo que LunUI pinta hoy, no un dibujo.
//!
//! Lo que se pulsa no se atiende dentro del reparto de la entrada: se apunta
//! en [`Accion`] y lo hace [`Galeria::atender`] desde el bucle, despues. Rehacer
//! media ventana en mitad de un clic es como se entra en un prestamo doble.

use crate::color::{self, Formato, Tinta};
use crate::ficha::{Ficha, Fuente, Grupo};
use crate::muestra::{self, DeClaves};
use crate::textos::{t, T};
use lunui::base::input::{InputElement, Key, KeyEventArgs};
use lunui::base::layout::{HorizontalAlignment, Orientation, VerticalAlignment};
use lunui::base::media::immutable::ImmutableSolidColorBrush;
use lunui::base::media::{Color, FontWeight, IBrush, TextWrapping};
use lunui::base::{CornerRadius, Ref, Thickness};
use lunui::controls::{
    Border, ColumnDefinition, ContentControl, Control, Dock, DockPanel, Grid, GridLength,
    GridUnitType, RowDefinition, ScrollViewer, StackPanel, TextBlock, TextBox,
};
use lunui::pagina::PaginaViva;
use lunui::tema::Paleta;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::SystemTime;

/// La rejilla de LunUI: todo en pasos de 4.
const HUECO: f64 = 8.0;
/// Lo mas que mide lo de debajo del ejemplo (propiedades y teclas).
const ALTO_DE_ABAJO: f64 = 300.0;
const ANCHO_LISTA: f64 = 248.0;
const ANCHO_CODIGO: f64 = 500.0;

/// Lo que se ha pulsado, para hacerlo fuera del reparto.
#[derive(Clone, Debug, PartialEq)]
pub enum Accion {
    Elegir(usize),
    Mover(i32),
    Tema(&'static str),
    Idioma(bool),
    CopiarXaml,
    CopiarDatos,
    CopiarRust,
    Abrir,
    Filtrar,
    /// Un `<Boton Orden="...">` del ejemplo.
    Orden(String),
}

/// Lo que el bucle tiene que hacer despues de atender.
pub enum Salida {
    Copiar(String),
    /// Abrir la galeria otra vez con otro tema o idioma, en el mismo control.
    Relanzar {
        tema: String,
        en: bool,
        control: String,
    },
}

type Acciones = Rc<RefCell<Vec<Accion>>>;

fn brocha(c: Color) -> Rc<dyn IBrush> {
    Rc::new(ImmutableSolidColorBrush::new(c))
}

fn texto(s: &str, c: Color) -> Ref<TextBlock> {
    let t = TextBlock::new();
    t.set_text(Some(s));
    t.set_foreground(Some(brocha(c)));
    t
}

fn negrita(t: &Ref<TextBlock>) {
    t.set_font_weight(FontWeight::Bold);
}

fn horizontal(hueco: f64) -> Ref<StackPanel> {
    let s = StackPanel::new();
    s.set_orientation(Orientation::Horizontal);
    s.set_spacing(hueco);
    s
}

fn vertical(hueco: f64) -> Ref<StackPanel> {
    let s = StackPanel::new();
    s.set_orientation(Orientation::Vertical);
    s.set_spacing(hueco);
    s
}

fn fila(alto: GridUnitType, v: f64) -> Ref<RowDefinition> {
    RowDefinition::with_height(GridLength::new(v, alto))
}

fn columna(ancho: GridUnitType, v: f64) -> Ref<ColumnDefinition> {
    ColumnDefinition::with_width(GridLength::new(v, ancho))
}

fn en_rejilla(g: &Ref<Grid>, c: Ref<Control>, fila: i32, col: i32) {
    Grid::set_row(&c, fila);
    Grid::set_column(&c, col);
    g.children().add(c);
}

/// `TITULO ─────────── 05`: la cabecera de un grupo, como la de una `Seccion`.
fn cabecera(p: &Paleta, titulo: &str, cuenta: Option<usize>) -> Ref<Control> {
    let g = Grid::new();
    g.column_definitions().add(columna(GridUnitType::Auto, 0.0));
    g.column_definitions().add(columna(GridUnitType::Star, 1.0));
    g.column_definitions().add(columna(GridUnitType::Auto, 0.0));
    g.set_column_spacing(12.0);
    g.set_margin(Thickness::new(0.0, 4.0, 0.0, 4.0));
    let t = texto(titulo, p.texto_tenue);
    negrita(&t);
    en_rejilla(&g, t.upcast(), 0, 0);
    let raya = Border::new();
    raya.set_height(1.0);
    raya.set_background(Some(brocha(p.borde)));
    raya.set_vertical_alignment(VerticalAlignment::Center);
    en_rejilla(&g, raya.upcast(), 0, 1);
    if let Some(n) = cuenta {
        en_rejilla(&g, texto(&format!("{n:02}"), p.texto_tenue).upcast(), 0, 2);
    }
    g.upcast()
}

/// Una ficha pulsable: el tema, el idioma.
fn ficha_pulsable(
    p: &Paleta,
    s: &str,
    puesta: bool,
    acciones: &Acciones,
    a: Accion,
) -> Ref<Control> {
    let b = Border::new();
    b.set_corner_radius(CornerRadius::uniform(p.radio));
    b.set_border_thickness(Thickness::uniform(1.0));
    b.set_padding(Thickness::new(12.0, 6.0, 12.0, 6.0));
    let t = texto(s, if puesta { p.acento } else { p.texto });
    if puesta {
        negrita(&t);
        b.set_border_brush(Some(brocha(p.acento)));
        b.set_background(Some(brocha(p.seleccion)));
    } else {
        b.set_border_brush(Some(brocha(p.borde)));
        b.set_background(Some(brocha(p.placa)));
    }
    b.set_child(t.upcast::<Control>());
    let ac = acciones.clone();
    b.pointer_pressed(move |_, _| ac.borrow_mut().push(a.clone()));
    b.upcast()
}

/// Un boton de verdad de LunUI (el `Button` de FerroUI vestido por el tema).
fn boton(s: &str, principal: bool, acciones: &Acciones, a: Accion) -> Ref<lunui::controls::Button> {
    let b = lunui::controls::Button::new();
    let etq = TextBlock::new();
    etq.set_text(Some(s));
    b.set_content(Some(Control::boxed(etq.upcast::<Control>())));
    if principal {
        b.classes().add("accent");
    }
    let ac = acciones.clone();
    b.click(move |_, _| ac.borrow_mut().push(a.clone()));
    b
}

/// Una caja de codigo: su cabecera con el boton de copiar y las lineas en
/// color.
struct Caja {
    marco: Ref<Border>,
    titulo: Ref<TextBlock>,
    lineas: Ref<StackPanel>,
    texto: RefCell<String>,
}

impl Caja {
    fn nueva(p: &Paleta, acciones: &Acciones, copiar: Accion, extra: Option<Ref<Control>>) -> Caja {
        let marco = Border::new();
        marco.set_corner_radius(CornerRadius::uniform(p.radio));
        marco.set_border_thickness(Thickness::uniform(1.0));
        marco.set_border_brush(Some(brocha(p.borde)));
        marco.set_background(Some(brocha(p.placa)));
        let dentro = DockPanel::new();
        dentro.set_last_child_fill(true);
        let cab = DockPanel::new();
        cab.set_last_child_fill(true);
        cab.set_margin(Thickness::new(12.0, 4.0, 4.0, 4.0));
        let botones = horizontal(HUECO);
        if let Some(e) = extra {
            botones.children().add(e);
        }
        botones
            .children()
            .add(boton(&t(T::Copiar), false, acciones, copiar).upcast::<Control>());
        DockPanel::set_dock(&botones.clone().upcast::<Control>(), Dock::Right);
        cab.children().add(botones.upcast::<Control>());
        let titulo = texto("", p.texto_tenue);
        negrita(&titulo);
        titulo.set_vertical_alignment(VerticalAlignment::Center);
        cab.children().add(titulo.clone().upcast::<Control>());
        let raya = Border::new();
        raya.set_border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0));
        raya.set_border_brush(Some(brocha(p.borde)));
        raya.set_child(cab.upcast::<Control>());
        DockPanel::set_dock(&raya.clone().upcast::<Control>(), Dock::Top);
        dentro.children().add(raya.upcast::<Control>());
        let lineas = vertical(0.0);
        lineas.set_margin(Thickness::new(12.0, 10.0, 12.0, 10.0));
        dentro.children().add(lineas.clone().upcast::<Control>());
        marco.set_child(dentro.upcast::<Control>());
        Caja {
            marco,
            titulo,
            lineas,
            texto: RefCell::new(String::new()),
        }
    }

    fn poner(&self, p: &Paleta, titulo: &str, codigo: &str, formato: Formato) {
        self.titulo.set_text(Some(titulo));
        *self.texto.borrow_mut() = codigo.to_string();
        self.lineas.children().clear();
        for l in color::colorear(codigo, formato) {
            let f = horizontal(0.0);
            if l.is_empty() {
                // Una fila vacia mide cero: la linea en blanco desaparece.
                let hueco = TextBlock::new();
                hueco.set_text(Some(" "));
                f.children().add(hueco.upcast::<Control>());
            }
            for (trozo, tinta) in l {
                let c = match tinta {
                    Tinta::Etiqueta => p.acento,
                    Tinta::Atributo => p.texto_tenue,
                    Tinta::Texto => p.texto,
                    Tinta::Comentario => p.apagado,
                };
                f.children().add(texto(&trozo, c).upcast::<Control>());
            }
            self.lineas.children().add(f.upcast::<Control>());
        }
        self.marco.set_is_visible(true);
    }

    fn quitar(&self) {
        self.texto.borrow_mut().clear();
        self.marco.set_is_visible(false);
    }
}

/// Un control de la lista.
struct FilaDeLista {
    ficha: usize,
    marco: Ref<Border>,
    nombre: Ref<TextBlock>,
}

pub struct Galeria {
    paleta: &'static Paleta,
    en: bool,
    tema: String,
    fichas: Vec<Ficha>,
    elegida: usize,
    acciones: Acciones,
    raiz: Ref<Control>,
    filas: Vec<FilaDeLista>,
    cabeceras: Vec<(Grupo, Ref<Control>)>,
    busqueda: Ref<TextBox>,
    titulo: Ref<TextBlock>,
    fuente: Ref<TextBlock>,
    descripcion: Ref<TextBlock>,
    hueco: Ref<ContentControl>,
    propiedades: Ref<StackPanel>,
    teclas: Ref<StackPanel>,
    /// Propiedades y teclas: un control por hacer no tiene ninguna de las dos.
    abajo: Ref<Grid>,
    caja_xaml: Caja,
    caja_datos: Caja,
    caja_rust: Caja,
    nota: Ref<TextBlock>,
    estado: Ref<TextBlock>,
    viva: Option<Rc<PaginaViva>>,
    claves: Option<DeClaves>,
    /// La fecha y el tamaño de los ficheros del ejemplo, para rehacerlo si
    /// alguien los guarda.
    firma: Vec<(PathBuf, Option<(SystemTime, u64)>)>,
    /// Donde van las copias que se editan.
    dir_propio: PathBuf,
}

fn firma_de(p: &PathBuf) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl Galeria {
    pub fn nueva(
        paleta: &'static Paleta,
        tema: &str,
        en: bool,
        fichas: Vec<Ficha>,
        elegida: usize,
        dir_propio: PathBuf,
    ) -> Galeria {
        let p = paleta;
        let acciones: Acciones = Rc::new(RefCell::new(Vec::new()));

        let raiz = Grid::new();
        raiz.set_margin(Thickness::new(20.0, 16.0, 20.0, 16.0));
        raiz.set_background(Some(brocha(p.fondo)));
        for (alto, v) in [
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Star, 1.0),
            (GridUnitType::Auto, 0.0),
        ] {
            raiz.row_definitions().add(fila(alto, v));
        }

        // ── arriba: el nombre, el tema y el idioma ─────────────────────────
        let arriba = DockPanel::new();
        arriba.set_last_child_fill(false);
        let izq = horizontal(16.0);
        let nombre = texto(&t(T::Titulo), p.texto);
        negrita(&nombre);
        izq.children().add(nombre.upcast::<Control>());
        izq.children()
            .add(texto(&t(T::Subtitulo), p.texto_tenue).upcast::<Control>());
        izq.set_vertical_alignment(VerticalAlignment::Center);
        DockPanel::set_dock(&izq.clone().upcast::<Control>(), Dock::Left);
        arriba.children().add(izq.upcast::<Control>());
        let der = horizontal(4.0);
        let etq_tema = texto(&t(T::Tema), p.texto_tenue);
        etq_tema.set_vertical_alignment(VerticalAlignment::Center);
        etq_tema.set_margin(Thickness::new(0.0, 0.0, 8.0, 0.0));
        der.children().add(etq_tema.upcast::<Control>());
        for (nombre, id) in [("Corona", "corona"), ("tecno", "tecno")] {
            der.children().add(ficha_pulsable(
                p,
                nombre,
                tema == id,
                &acciones,
                Accion::Tema(id),
            ));
        }
        let etq_idioma = texto(&t(T::Idioma), p.texto_tenue);
        etq_idioma.set_vertical_alignment(VerticalAlignment::Center);
        etq_idioma.set_margin(Thickness::new(20.0, 0.0, 8.0, 0.0));
        der.children().add(etq_idioma.upcast::<Control>());
        der.children().add(ficha_pulsable(
            p,
            "es",
            !en,
            &acciones,
            Accion::Idioma(false),
        ));
        der.children()
            .add(ficha_pulsable(p, "en", en, &acciones, Accion::Idioma(true)));
        DockPanel::set_dock(&der.clone().upcast::<Control>(), Dock::Right);
        arriba.children().add(der.upcast::<Control>());
        en_rejilla(&raiz, arriba.upcast(), 0, 0);

        let busqueda = TextBox::new();
        busqueda.set_placeholder_text(Some(&t(T::Buscar)));
        busqueda.set_margin(Thickness::new(0.0, 12.0, 0.0, 0.0));
        {
            let ac = acciones.clone();
            // La suscripcion vive lo que la caja: se suelta con ella.
            std::mem::forget(busqueda.property_changed(move |c| {
                if c.property() == TextBox::text_property().as_property() {
                    ac.borrow_mut().push(Accion::Filtrar);
                }
            }));
        }
        en_rejilla(&raiz, busqueda.clone().upcast(), 1, 0);

        // ── el cuerpo: lista, control y codigo ─────────────────────────────
        let cuerpo = Grid::new();
        cuerpo.set_margin(Thickness::new(0.0, 16.0, 0.0, 0.0));
        cuerpo.set_column_spacing(20.0);
        cuerpo
            .column_definitions()
            .add(columna(GridUnitType::Pixel, ANCHO_LISTA));
        cuerpo
            .column_definitions()
            .add(columna(GridUnitType::Star, 1.0));
        cuerpo
            .column_definitions()
            .add(columna(GridUnitType::Pixel, ANCHO_CODIGO));

        let lista = vertical(0.0);
        let mut filas = Vec::new();
        let mut cabeceras = Vec::new();
        for g in Grupo::TODOS {
            let de_este: Vec<usize> = (0..fichas.len())
                .filter(|&i| fichas[i].grupo == g)
                .collect();
            if de_este.is_empty() {
                continue;
            }
            let cab = cabecera(p, &t(T::Grupo(g)), Some(de_este.len()));
            lista.children().add(cab.clone());
            cabeceras.push((g, cab));
            for i in de_este {
                let marco = Border::new();
                marco.set_corner_radius(CornerRadius::uniform(p.radio));
                marco.set_padding(Thickness::new(12.0, 5.0, 12.0, 5.0));
                // Con fondo, para que el clic entre aunque no caiga en la tinta.
                marco.set_background(Some(brocha(Color::from_argb(0, 0, 0, 0))));
                marco.set_border_thickness(Thickness::new(2.0, 0.0, 0.0, 0.0));
                let color = if g == Grupo::PorHacer {
                    p.apagado
                } else {
                    p.texto
                };
                let nombre = texto(&fichas[i].nombre, color);
                marco.set_child(nombre.clone().upcast::<Control>());
                let ac = acciones.clone();
                marco.pointer_pressed(move |_, _| ac.borrow_mut().push(Accion::Elegir(i)));
                lista.children().add(marco.clone().upcast::<Control>());
                filas.push(FilaDeLista {
                    ficha: i,
                    marco,
                    nombre,
                });
            }
        }
        let desliza_lista = ScrollViewer::new();
        desliza_lista.set_content(Some(Control::boxed(lista.upcast::<Control>())));
        let borde_lista = Border::new();
        borde_lista.set_border_thickness(Thickness::new(0.0, 0.0, 1.0, 0.0));
        borde_lista.set_border_brush(Some(brocha(p.borde)));
        borde_lista.set_padding(Thickness::new(0.0, 0.0, 16.0, 0.0));
        borde_lista.set_child(desliza_lista.upcast::<Control>());
        en_rejilla(&cuerpo, borde_lista.upcast(), 0, 0);

        // En medio.
        let centro = Grid::new();
        for (alto, v) in [
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Star, 1.0),
            (GridUnitType::Auto, 0.0),
        ] {
            centro.row_definitions().add(fila(alto, v));
        }
        let cab_centro = horizontal(16.0);
        let titulo = texto("", p.texto);
        titulo.set_font_size(20.0);
        negrita(&titulo);
        let fuente = texto("", p.texto_tenue);
        fuente.set_vertical_alignment(VerticalAlignment::Bottom);
        cab_centro
            .children()
            .add(titulo.clone().upcast::<Control>());
        cab_centro
            .children()
            .add(fuente.clone().upcast::<Control>());
        en_rejilla(&centro, cab_centro.upcast(), 0, 0);
        let descripcion = texto("", p.texto_tenue);
        descripcion.set_text_wrapping(TextWrapping::Wrap);
        descripcion.set_margin(Thickness::new(0.0, HUECO, 0.0, HUECO));
        en_rejilla(&centro, descripcion.clone().upcast(), 1, 0);
        let marco_ejemplo = Border::new();
        marco_ejemplo.set_corner_radius(CornerRadius::uniform(p.radio));
        marco_ejemplo.set_border_thickness(Thickness::uniform(1.0));
        marco_ejemplo.set_border_brush(Some(brocha(p.borde)));
        let hueco = ContentControl::new();
        marco_ejemplo.set_child(hueco.clone().upcast::<Control>());
        en_rejilla(&centro, marco_ejemplo.clone().upcast(), 2, 0);
        let abajo = Grid::new();
        abajo.set_column_spacing(32.0);
        abajo
            .column_definitions()
            .add(columna(GridUnitType::Star, 1.0));
        abajo
            .column_definitions()
            .add(columna(GridUnitType::Pixel, 360.0));
        let col_props = vertical(0.0);
        col_props
            .children()
            .add(cabecera(p, &t(T::Propiedades), None));
        let propiedades = vertical(4.0);
        col_props
            .children()
            .add(propiedades.clone().upcast::<Control>());
        en_rejilla(&abajo, col_props.upcast(), 0, 0);
        let col_teclas = vertical(0.0);
        col_teclas.children().add(cabecera(p, &t(T::Teclas), None));
        let teclas = vertical(4.0);
        col_teclas
            .children()
            .add(teclas.clone().upcast::<Control>());
        en_rejilla(&abajo, col_teclas.upcast(), 0, 1);
        // Lo de abajo no se come el ejemplo: con muchas propiedades (Columna
        // tiene doce) se desplaza y el ejemplo se queda con su sitio.
        let desliza_abajo = ScrollViewer::new();
        desliza_abajo.set_max_height(ALTO_DE_ABAJO);
        desliza_abajo.set_content(Some(Control::boxed(abajo.clone().upcast::<Control>())));
        desliza_abajo.set_margin(Thickness::new(0.0, HUECO, 0.0, 0.0));
        abajo.set_margin(Thickness::new(0.0, 0.0, 12.0, 0.0));
        en_rejilla(&centro, desliza_abajo.upcast(), 3, 0);
        en_rejilla(&cuerpo, centro.upcast(), 0, 1);

        // A la derecha.
        let derecha = vertical(12.0);
        let abrir = boton(&t(T::Abrir), false, &acciones, Accion::Abrir);
        let caja_xaml = Caja::nueva(p, &acciones, Accion::CopiarXaml, Some(abrir.upcast()));
        let caja_datos = Caja::nueva(p, &acciones, Accion::CopiarDatos, None);
        let caja_rust = Caja::nueva(p, &acciones, Accion::CopiarRust, None);
        derecha
            .children()
            .add(caja_xaml.marco.clone().upcast::<Control>());
        derecha
            .children()
            .add(caja_datos.marco.clone().upcast::<Control>());
        derecha
            .children()
            .add(caja_rust.marco.clone().upcast::<Control>());
        let nota = texto("", p.texto_tenue);
        nota.set_text_wrapping(TextWrapping::Wrap);
        derecha.children().add(nota.clone().upcast::<Control>());
        let desliza_der = ScrollViewer::new();
        desliza_der.set_content(Some(Control::boxed(derecha.upcast::<Control>())));
        en_rejilla(&cuerpo, desliza_der.upcast(), 0, 2);
        en_rejilla(&raiz, cuerpo.upcast(), 2, 0);

        // ── el pie ─────────────────────────────────────────────────────────
        let pie = DockPanel::new();
        pie.set_last_child_fill(true);
        pie.set_margin(Thickness::new(0.0, 12.0, 0.0, 0.0));
        let hechos = fichas.iter().filter(|f| f.grupo != Grupo::PorHacer).count();
        let cuentas = horizontal(20.0);
        cuentas.set_vertical_alignment(VerticalAlignment::Center);
        let c1 = horizontal(8.0);
        c1.children()
            .add(texto(&hechos.to_string(), p.acento).upcast::<Control>());
        c1.children()
            .add(texto(&t(T::Controles), p.texto).upcast::<Control>());
        cuentas.children().add(c1.upcast::<Control>());
        cuentas.children().add(
            texto(
                &format!("{} {}", fichas.len() - hechos, t(T::PorHacerCuenta)),
                p.texto_tenue,
            )
            .upcast::<Control>(),
        );
        DockPanel::set_dock(&cuentas.clone().upcast::<Control>(), Dock::Left);
        pie.children().add(cuentas.upcast::<Control>());
        let botones = horizontal(HUECO);
        botones
            .children()
            .add(boton(&t(T::AbrirFichero), false, &acciones, Accion::Abrir).upcast::<Control>());
        botones
            .children()
            .add(boton(&t(T::CopiarXaml), true, &acciones, Accion::CopiarXaml).upcast::<Control>());
        DockPanel::set_dock(&botones.clone().upcast::<Control>(), Dock::Right);
        pie.children().add(botones.upcast::<Control>());
        let estado = texto("", p.texto_tenue);
        estado.set_vertical_alignment(VerticalAlignment::Center);
        estado.set_horizontal_alignment(HorizontalAlignment::Right);
        estado.set_margin(Thickness::new(0.0, 0.0, 16.0, 0.0));
        pie.children().add(estado.clone().upcast::<Control>());
        en_rejilla(&raiz, pie.upcast(), 3, 0);

        // Arriba y abajo cambian de control desde cualquier sitio que no se
        // quede las flechas (el campo de busqueda no las quiere).
        {
            let ac = acciones.clone();
            raiz.add_handler(
                InputElement::key_down_event(),
                move |_, e: &KeyEventArgs| {
                    let paso = match e.key {
                        Key::Up => -1,
                        Key::Down => 1,
                        _ => return,
                    };
                    ac.borrow_mut().push(Accion::Mover(paso));
                },
            );
        }

        let mut g = Galeria {
            paleta,
            en,
            tema: tema.to_string(),
            fichas,
            elegida: usize::MAX,
            acciones,
            raiz: raiz.upcast(),
            filas,
            cabeceras,
            busqueda,
            titulo,
            fuente,
            descripcion,
            hueco,
            propiedades,
            teclas,
            abajo,
            caja_xaml,
            caja_datos,
            caja_rust,
            nota,
            estado,
            viva: None,
            claves: None,
            firma: Vec::new(),
            dir_propio,
        };
        g.elegir(elegida.min(g.fichas.len().saturating_sub(1)));
        g
    }

    pub fn control(&self) -> Ref<Control> {
        self.raiz.clone()
    }

    pub fn ficha(&self) -> Option<&Ficha> {
        self.fichas.get(self.elegida)
    }

    /// Las fichas que deja ver la busqueda, en el orden de la lista.
    fn visibles(&self) -> Vec<usize> {
        let q = self.busqueda.text().unwrap_or_default();
        self.filas
            .iter()
            .map(|f| f.ficha)
            .filter(|&i| self.fichas[i].encaja(&q))
            .collect()
    }

    /// Enseña el control `i`: lista, ejemplo, propiedades, teclas y codigo.
    pub fn elegir(&mut self, i: usize) {
        let Some(f) = self.fichas.get(i).cloned() else {
            return;
        };
        let p = self.paleta;
        self.elegida = i;
        for fila in &self.filas {
            let es = fila.ficha == i;
            let gris = self.fichas[fila.ficha].grupo == Grupo::PorHacer;
            fila.marco.set_background(Some(brocha(if es {
                p.seleccion
            } else {
                Color::from_argb(0, 0, 0, 0)
            })));
            fila.marco.set_border_brush(Some(brocha(if es {
                p.acento
            } else {
                Color::from_argb(0, 0, 0, 0)
            })));
            let c = match (es, gris) {
                (true, _) => p.acento,
                (false, true) => p.apagado,
                (false, false) => p.texto,
            };
            fila.nombre.set_foreground(Some(brocha(c)));
            fila.nombre.set_font_weight(if es {
                FontWeight::Bold
            } else {
                FontWeight::Normal
            });
        }
        self.titulo.set_text(Some(&f.nombre.to_uppercase()));
        self.fuente.set_text(Some(&f.fuente));
        self.descripcion.set_text(Some(&f.descripcion));
        self.abajo.set_is_visible(f.grupo != Grupo::PorHacer);

        self.propiedades.children().clear();
        for [nombre, tipo, para] in &f.propiedades {
            let g = Grid::new();
            g.column_definitions()
                .add(columna(GridUnitType::Pixel, 136.0));
            g.column_definitions()
                .add(columna(GridUnitType::Pixel, 96.0));
            g.column_definitions().add(columna(GridUnitType::Star, 1.0));
            en_rejilla(&g, texto(nombre, p.texto).upcast(), 0, 0);
            en_rejilla(&g, texto(tipo, p.texto_tenue).upcast(), 0, 1);
            let para = texto(para, p.texto_tenue);
            para.set_text_wrapping(TextWrapping::Wrap);
            en_rejilla(&g, para.upcast(), 0, 2);
            self.propiedades.children().add(g.upcast::<Control>());
        }
        if f.propiedades.is_empty() {
            self.propiedades
                .children()
                .add(texto(&t(T::SinPropiedades), p.apagado).upcast::<Control>());
        }
        self.teclas.children().clear();
        for k in &f.teclas {
            let g = Grid::new();
            g.column_definitions()
                .add(columna(GridUnitType::Pixel, 144.0));
            g.column_definitions().add(columna(GridUnitType::Star, 1.0));
            let c = if k.falta { p.apagado } else { p.acento };
            en_rejilla(&g, texto(&k.tecla, c).upcast(), 0, 0);
            let hace = if k.falta {
                format!("{}: {}", t(T::Falta), k.hace)
            } else {
                k.hace.clone()
            };
            let hace = texto(&hace, if k.falta { p.apagado } else { p.texto_tenue });
            hace.set_text_wrapping(TextWrapping::Wrap);
            en_rejilla(&g, hace.upcast(), 0, 1);
            self.teclas.children().add(g.upcast::<Control>());
        }
        if f.teclas.is_empty() {
            self.teclas
                .children()
                .add(texto(&t(T::SinTeclas), p.apagado).upcast::<Control>());
        }
        self.montar_ejemplo(&f);
    }

    /// El ejemplo y su codigo, leidos de los ficheros de la ficha.
    fn montar_ejemplo(&mut self, f: &Ficha) {
        let p = self.paleta;
        self.viva = None;
        self.claves = None;
        self.firma.clear();
        let Some(xaml) = f.xaml() else {
            let aun = texto(&t(T::AunNo), p.texto_tenue);
            aun.set_margin(Thickness::uniform(12.0));
            aun.set_text_wrapping(TextWrapping::Wrap);
            self.hueco
                .set_content(Some(Control::boxed(aun.upcast::<Control>())));
            self.caja_xaml.quitar();
            self.caja_datos.quitar();
            self.caja_rust.quitar();
            self.nota.set_text(None);
            return;
        };
        self.firma.push((xaml.clone(), firma_de(&xaml)));
        let (datos, codigo_datos, titulo_datos, rust) = match f.datos() {
            Fuente::Claves(ruta) => {
                self.firma.push((ruta.clone(), firma_de(&ruta)));
                let txt = std::fs::read_to_string(&ruta).unwrap_or_default();
                let c =
                    muestra::de_claves(&txt, &ruta.display().to_string(), self.en, &f.sin_aplicar);
                for a in &c.avisos {
                    eprintln!("lunargaleria: {a}");
                }
                let raiz = c.raiz.clone();
                self.claves = Some(c);
                (
                    raiz,
                    Some(txt),
                    "ejemplo.claves",
                    muestra::en_rust_de_claves(self.en),
                )
            }
            Fuente::Datos(ruta) => {
                self.firma.push((ruta.clone(), firma_de(&ruta)));
                let txt = std::fs::read_to_string(&ruta).unwrap_or_default();
                match muestra::leer_datos(&txt) {
                    Ok(e) => (
                        muestra::datos_de(&e),
                        Some(txt),
                        "ejemplo.datos",
                        muestra::en_rust(&e),
                    ),
                    Err(err) => {
                        eprintln!("lunargaleria: {}: {err}", ruta.display());
                        (
                            lunui::pagina::Datos::nuevo(),
                            Some(txt),
                            "ejemplo.datos",
                            String::new(),
                        )
                    }
                }
            }
            Fuente::Ninguna => (
                lunui::pagina::Datos::nuevo(),
                None,
                "",
                muestra::en_rust(&[]),
            ),
        };
        let ac = self.acciones.clone();
        let viva = PaginaViva::abrir(&xaml, datos, move |orden| {
            ac.borrow_mut().push(Accion::Orden(orden.to_string()));
        });
        self.hueco.set_content(Some(Control::boxed(viva.control())));
        self.viva = Some(viva);
        self.pintar_codigo(f, codigo_datos.as_deref(), titulo_datos, &rust);
    }

    fn pintar_codigo(&self, f: &Ficha, datos: Option<&str>, titulo_datos: &str, rust: &str) {
        let p = self.paleta;
        let xaml = f
            .xaml()
            .and_then(|x| std::fs::read_to_string(x).ok())
            .unwrap_or_default();
        self.caja_xaml.poner(
            p,
            &format!("{} · ejemplo.xaml", t(T::Fichero)),
            &xaml,
            Formato::Xaml,
        );
        match datos {
            Some(d) => self.caja_datos.poner(
                p,
                &format!("{} · {titulo_datos}", t(T::Datos)),
                d,
                Formato::Claves,
            ),
            None => self.caja_datos.quitar(),
        }
        self.caja_rust.poner(p, &t(T::EnRust), rust, Formato::Rust);
        let propia = f.dir.starts_with(&self.dir_propio);
        let mut nota = t(T::Nota);
        if propia {
            nota = format!("{nota} {} {}", t(T::EsTuCopia), f.dir.display());
        }
        self.nota.set_text(Some(&nota));
    }

    /// Una vez por segundo: si se guardo un fichero del ejemplo, se rehace.
    /// El XAML lo rehace la propia pagina (y si queda roto, deja el ultimo
    /// bueno y dice la linea); los datos, volviendo a montar el ejemplo.
    pub fn mirar(&mut self) {
        let cambiado: Vec<PathBuf> = self
            .firma
            .iter()
            .filter(|(r, f)| firma_de(r) != *f)
            .map(|(r, _)| r.clone())
            .collect();
        if cambiado.is_empty() {
            return;
        }
        let Some(f) = self.ficha().cloned() else {
            return;
        };
        let solo_xaml = cambiado
            .iter()
            .all(|r| r.extension().is_some_and(|e| e == "xaml"));
        if solo_xaml {
            if let Some(v) = &self.viva {
                v.mirar();
                if let Some(e) = v.error() {
                    eprintln!("lunargaleria: {e}");
                }
            }
            for (r, firma) in self.firma.iter_mut() {
                *firma = firma_de(r);
            }
            // El codigo de la derecha enseña lo que hay en el fichero, este
            // bien o mal.
            let datos = match f.datos() {
                Fuente::Claves(r) | Fuente::Datos(r) => std::fs::read_to_string(r).ok(),
                Fuente::Ninguna => None,
            };
            let titulo = match f.datos() {
                Fuente::Claves(_) => "ejemplo.claves",
                _ => "ejemplo.datos",
            };
            let rust = self.caja_rust.texto.borrow().clone();
            self.pintar_codigo(&f, datos.as_deref(), titulo, &rust);
        } else {
            self.montar_ejemplo(&f);
        }
    }

    /// Hace lo que se pulso desde la ultima vuelta.
    pub fn atender(&mut self) -> Vec<Salida> {
        let pendientes: Vec<Accion> = self.acciones.borrow_mut().drain(..).collect();
        let mut salidas = Vec::new();
        for a in pendientes {
            match a {
                Accion::Elegir(i) => {
                    if i != self.elegida {
                        self.elegir(i);
                    }
                }
                Accion::Mover(paso) => {
                    let vis = self.visibles();
                    if vis.is_empty() {
                        continue;
                    }
                    let at = vis.iter().position(|&i| i == self.elegida);
                    let nuevo = match at {
                        Some(at) => (at as i32 + paso).clamp(0, vis.len() as i32 - 1) as usize,
                        None => 0,
                    };
                    if vis[nuevo] != self.elegida {
                        self.elegir(vis[nuevo]);
                    }
                }
                Accion::Filtrar => self.filtrar(),
                Accion::Tema(tema) => {
                    if tema != self.tema {
                        salidas.push(self.relanzar(tema.to_string(), self.en));
                    }
                }
                Accion::Idioma(en) => {
                    if en != self.en {
                        salidas.push(self.relanzar(self.tema.clone(), en));
                    }
                }
                Accion::CopiarXaml => {
                    self.copiar(&self.caja_xaml.texto.borrow().clone(), &mut salidas)
                }
                Accion::CopiarDatos => {
                    self.copiar(&self.caja_datos.texto.borrow().clone(), &mut salidas)
                }
                Accion::CopiarRust => {
                    self.copiar(&self.caja_rust.texto.borrow().clone(), &mut salidas)
                }
                Accion::Abrir => self.abrir(),
                Accion::Orden(o) => {
                    let aviso = t(T::Orden).replace("{}", &o);
                    if let Some(v) = &self.viva {
                        v.avisar(&aviso, "acento");
                    }
                }
            }
        }
        salidas
    }

    fn relanzar(&self, tema: String, en: bool) -> Salida {
        Salida::Relanzar {
            tema,
            en,
            control: self.ficha().map(|f| f.id.clone()).unwrap_or_default(),
        }
    }

    fn copiar(&self, texto: &str, salidas: &mut Vec<Salida>) {
        if texto.is_empty() {
            return;
        }
        salidas.push(Salida::Copiar(texto.to_string()));
        self.estado.set_text(Some(&t(T::Copiado)));
    }

    /// La busqueda: lo que no encaja se oculta, y un grupo sin nada visible
    /// se lleva su cabecera.
    fn filtrar(&mut self) {
        let vis = self.visibles();
        for f in &self.filas {
            f.marco.set_is_visible(vis.contains(&f.ficha));
        }
        for (g, cab) in &self.cabeceras {
            let alguno = vis.iter().any(|&i| self.fichas[i].grupo == *g);
            cab.set_is_visible(alguno);
        }
        if !vis.contains(&self.elegida) {
            if let Some(&primera) = vis.first() {
                self.elegir(primera);
            }
        }
    }

    /// Abrir el ejemplo para editarlo. Lo de serie no se toca: se copia la
    /// carpeta a la propia del usuario (la primera vez) y se abre la copia,
    /// que es la que la galeria enseña desde entonces.
    fn abrir(&mut self) {
        let Some(f) = self.ficha().cloned() else {
            return;
        };
        let Some(_) = f.xaml() else { return };
        let carpeta = match f.dir.file_name() {
            Some(n) => self.dir_propio.join(n),
            None => return,
        };
        if !f.dir.starts_with(&self.dir_propio) {
            if let Err(e) = copiar_carpeta(&f.dir, &carpeta) {
                self.estado
                    .set_text(Some(&format!("{}: {e}", carpeta.display())));
                return;
            }
            self.fichas[self.elegida].dir = carpeta.clone();
            let i = self.elegida;
            self.elegida = usize::MAX;
            self.elegir(i);
        }
        let fichero = carpeta.join("ejemplo.xaml");
        let hecho = std::process::Command::new("xdg-open")
            .arg(&fichero)
            .stdin(std::process::Stdio::null())
            .spawn();
        let msg = match hecho {
            Ok(_) => format!("{} {}", t(T::Abierto), fichero.display()),
            Err(_) => format!("{} {}", t(T::EditaAqui), fichero.display()),
        };
        self.estado.set_text(Some(&msg));
    }

    /// La fila de la lista del control `id`: lo que pulsa una prueba.
    pub fn fila_de(&self, id: &str) -> Option<Ref<Border>> {
        self.filas
            .iter()
            .find(|f| self.fichas[f.ficha].id == id)
            .map(|f| f.marco.clone())
    }

    /// El numero de la ficha `id`, para [`Accion::Elegir`].
    pub fn indice_de(&self, id: &str) -> Option<usize> {
        self.fichas.iter().position(|f| f.id == id)
    }

    /// Las filas de la lista que se ven ahora, por id.
    pub fn ids_visibles(&self) -> Vec<String> {
        self.filas
            .iter()
            .filter(|f| f.marco.is_visible())
            .map(|f| self.fichas[f.ficha].id.clone())
            .collect()
    }

    /// El ejemplo que se enseña.
    pub fn ejemplo(&self) -> Option<Rc<PaginaViva>> {
        self.viva.clone()
    }

    /// El campo de busqueda.
    pub fn busqueda(&self) -> Ref<TextBox> {
        self.busqueda.clone()
    }

    /// Lo que pone la caja de codigo del XAML.
    pub fn codigo_xaml(&self) -> String {
        self.caja_xaml.texto.borrow().clone()
    }

    /// La linea de estado del pie.
    pub fn estado(&self) -> String {
        self.estado.text().unwrap_or_default()
    }

    /// Apunta una accion, como si se hubiera pulsado.
    pub fn pulsar(&self, a: Accion) {
        self.acciones.borrow_mut().push(a);
    }

    pub fn tiene_pendientes(&self) -> bool {
        !self.acciones.borrow().is_empty()
    }
}

/// Copia los ficheros de una carpeta (sin subcarpetas: un ejemplo no tiene).
fn copiar_carpeta(de: &std::path::Path, a: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(a)?;
    for e in std::fs::read_dir(de)?.flatten() {
        let p = e.path();
        if p.is_file() {
            if let Some(n) = p.file_name() {
                std::fs::copy(&p, a.join(n))?;
            }
        }
    }
    Ok(())
}
