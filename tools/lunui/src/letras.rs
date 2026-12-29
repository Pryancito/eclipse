//! De donde saca LunUI las letras, que es lo que fontconfig hacia y aqui no
//! hace nadie.
//!
//! `ferroui-vello` llega a `fontique` para descubrir fuentes, y a `fontique`
//! se le ha quitado ese descubrimiento al vendorizarla
//! (`vendor/fontique/LEEME-ECLIPSE.md`): arrastraba fontconfig, que es C, y con
//! ella se iba el musl estatico. Lo que queda sin eso es que **no hay ninguna
//! fuente** y el gestor de fuentes de FerroUI se cae con «Default font family
//! name can't be null or empty» en cuanto algo pinta una letra. Medido.
//!
//! Lo de aqui es el reemplazo, y es a proposito mas tonto que fontconfig: una
//! lista de directorios, el primero que tenga DejaVu gana. Los mismos
//! directorios que mira `lunartext`, y la misma variable `LUNAR_FONT_DIR` para
//! forzarlos, porque la letra de la barra y la letra de un boton tienen que ser
//! la misma letra.

use ferroui_base::media::fonts::EmbeddedFontCollection;
use ferroui_base::media::{FontFamily, FontManager, FontManagerOptions};
use std::collections::HashMap;
use std::rc::Rc;

/// La familia de Eclipse: la misma que pone `lunartext`.
pub const FAMILIA: &str = "DejaVu Sans Mono";

/// La clave de nuestra coleccion de fuentes. El esquema `fonts:` no es
/// decorativo: `FontManager::add_font_collection` se cae con cualquier otro.
pub const COLECCION: &str = "fonts:lunui";

/// El nombre con el que se pide la familia: **la clave de la coleccion, una
/// almohadilla y el nombre**.
///
/// Esto costo medirlo y es el detalle que decide si se pinta algo o se cae el
/// programa: con `"DejaVu Sans Mono"` a secas el gestor de fuentes contesta
/// **cero** tipos de letra aunque la coleccion este registrada y aunque el
/// nombre por defecto sea ese; con `"fonts:lunui#DejaVu Sans Mono"` contesta
/// los cuatro cortes que hay en el directorio. Una familia solo se encuentra
/// por su nombre pelado si viene del **sistema**, y aqui no hay sistema: eso
/// es justo lo que se quito con fontconfig.
pub fn familia() -> String {
    format!("{COLECCION}#{FAMILIA}")
}

/// Donde la imagen deja DejaVu: `font-dejavu` de Alpine, luego
/// `fonts-dejavu-core` de Debian. Copiada de `lunartext` a proposito; si una
/// de las dos cambia, las dos tienen que cambiar.
const DIRECTORIOS: &[&str] = &[
    "/usr/share/fonts/dejavu",
    "/usr/share/fonts/truetype/dejavu",
    "/usr/share/fonts/TTF",
];

/// El primer directorio de la lista que tenga DejaVu Sans Mono dentro.
///
/// `LUNAR_FONT_DIR` manda, como en `lunartext`: es lo que deja probar con otra
/// letra sin reconstruir la imagen.
pub fn directorio() -> Option<String> {
    let candidatos: Vec<String> = match std::env::var("LUNAR_FONT_DIR") {
        Ok(d) if !d.is_empty() => vec![d],
        _ => DIRECTORIOS.iter().map(|d| d.to_string()).collect(),
    };
    candidatos
        .into_iter()
        .find(|dir| std::path::Path::new(&format!("{dir}/DejaVuSansMono.ttf")).is_file())
}

/// Las letras que el tema WinUI 3 nombra y que aqui no existen.
///
/// Las plantillas de WinUI piden **Segoe UI**, que es de Microsoft y no viene
/// en ninguna imagen de Eclipse. Sin esta traduccion el gestor de fuentes se
/// cae con «Could not create glyphTypeface. Font family: Segoe UI Variable
/// Text» en el primer texto que se pinte: medido, no supuesto. Traducirlas es
/// mas barato que reescribir las plantillas, y deja el tema sin tocar.
const TRADUCCIONES: &[&str] = &[
    "Segoe UI",
    "Segoe UI Variable",
    "Segoe UI Variable Text",
    "Segoe UI Variable Display",
    "Segoe Fluent Icons",
];

/// Las opciones del gestor de fuentes: la familia por defecto.
///
/// Van al constructor del programa y no al arranque, porque el gestor las lee
/// **una vez**, al construirse, y eso pasa antes de que la aplicacion exista.
pub fn opciones() -> Rc<FontManagerOptions> {
    let nombre = familia();
    let destino = FontFamily::parse(&nombre).unwrap_or_else(|_| FontFamily::default());
    let mut traducciones = HashMap::new();
    for ajeno in TRADUCCIONES {
        traducciones.insert((*ajeno).to_string(), destino.clone());
    }
    Rc::new(FontManagerOptions {
        default_family_name: Some(nombre),
        font_fallbacks: None,
        font_family_mappings: Some(traducciones),
    })
}

/// Mete las fuentes del directorio encontrado en el gestor de fuentes.
///
/// Se llama con la aplicacion ya montada. Si no hay directorio no hace nada y
/// contesta `false`: el programa arranca igual y lo que no se pueda pintar se
/// vera, que es mejor que negarse a arrancar por una fuente.
pub fn registrar() -> bool {
    let Some(dir) = directorio() else {
        return false;
    };
    let Ok(fuente) = url::Url::from_directory_path(&dir) else {
        return false;
    };
    // La clave identifica la coleccion para poder quitarla; la de LunUI es una
    // sola, asi que la clave es fija ([`COLECCION`]).
    let clave = url::Url::parse(COLECCION).expect("la clave es una URL valida");
    FontManager::current().add_font_collection(Rc::new(EmbeddedFontCollection::new(clave, fuente)));
    true
}
