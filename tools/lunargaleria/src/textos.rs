//! **Las palabras de la galeria**, en los dos idiomas del escritorio. Lo que
//! cuenta cada control no esta aqui: esta en su ficha.

use crate::ficha::Grupo;
use std::sync::atomic::{AtomicBool, Ordering};

static INGLES: AtomicBool = AtomicBool::new(false);

/// El idioma de la galeria, una vez, al arrancar.
pub fn poner_ingles(en: bool) {
    INGLES.store(en, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug)]
pub enum T {
    Titulo,
    Subtitulo,
    Tema,
    Idioma,
    Buscar,
    Grupo(Grupo),
    Propiedades,
    Teclas,
    SinPropiedades,
    SinTeclas,
    Falta,
    AunNo,
    Copiar,
    Abrir,
    AbrirFichero,
    CopiarXaml,
    Fichero,
    Datos,
    EnRust,
    Nota,
    EsTuCopia,
    Controles,
    PorHacerCuenta,
    Copiado,
    Abierto,
    EditaAqui,
    Orden,
}

/// La palabra en el idioma puesto.
pub fn t(k: T) -> String {
    let en = INGLES.load(Ordering::Relaxed);
    let (es, ing) = match k {
        T::Titulo => ("GALERÍA DE LUNUI", "LUNUI GALLERY"),
        T::Subtitulo => (
            "los controles de Eclipse, con su código",
            "Eclipse's controls, with their code",
        ),
        T::Tema => ("tema", "theme"),
        T::Idioma => ("idioma", "language"),
        T::Buscar => ("buscar control", "search control"),
        T::Grupo(Grupo::Pagina) => ("PÁGINA", "PAGE"),
        T::Grupo(Grupo::Datos) => ("DATOS", "DATA"),
        T::Grupo(Grupo::Editar) => ("EDITAR", "EDIT"),
        T::Grupo(Grupo::PorHacer) => ("POR HACER", "TO DO"),
        T::Propiedades => ("PROPIEDADES", "PROPERTIES"),
        T::Teclas => ("TECLADO Y RATÓN", "KEYBOARD AND MOUSE"),
        T::SinPropiedades => ("sin propiedades propias", "no properties of its own"),
        T::SinTeclas => ("no recibe teclas", "takes no keys"),
        T::Falta => ("falta", "missing"),
        T::AunNo => (
            "Aún no está en LunUI. Cuando esté, su ejemplo saldrá aquí.",
            "Not in LunUI yet. When it is, its example will show here.",
        ),
        T::Copiar => ("Copiar", "Copy"),
        T::Abrir => ("Abrir", "Open"),
        T::AbrirFichero => ("Abrir el fichero", "Open the file"),
        T::CopiarXaml => ("COPIAR XAML", "COPY XAML"),
        T::Fichero => ("FICHERO", "FILE"),
        T::Datos => ("DATOS", "DATA"),
        T::EnRust => ("EN RUST", "IN RUST"),
        T::Nota => (
            "El ejemplo es este fichero, leído por LunUI. Edítalo y guarda: se repinta. \
             Si queda roto, se queda el último bueno y sale la línea del error.",
            "The example is this file, read by LunUI. Edit and save it: it repaints. \
             If it breaks, the last good one stays and the error line shows.",
        ),
        T::EsTuCopia => ("Es tu copia, en", "It is your copy, in"),
        T::Controles => ("controles", "controls"),
        T::PorHacerCuenta => ("por hacer", "to do"),
        T::Copiado => ("copiado", "copied"),
        T::Abierto => ("abierto:", "opened:"),
        T::EditaAqui => ("edítalo en", "edit it in"),
        T::Orden => (
            "Orden «{}»: aquí la atendería tu programa.",
            "Command «{}»: your program would handle it here.",
        ),
    };
    (if en { ing } else { es }).to_string()
}
