//! Un tema de LunUI: diez papeles, y el reparto de esos diez entre los
//! recursos que nombran las plantillas de WinUI 3.
//!
//! Moebius eligio «formas de WinUI con nuestro estilo tecno», y eso es
//! exactamente lo que hace este fichero: **no forkea el tema**. WinUI 3 pone
//! las formas -- los margenes, los tamaños, las plantillas de cada control, el
//! sitio del foco -- y aqui solo se reescriben los **recursos de color** que
//! esas plantillas nombran. Un `Button` de LunUI es el `Button` de WinUI con
//! otra paleta, no un boton nuestro que se le parece.
//!
//! El reparto esta **una sola vez**, aqui, y los temas son tablas:
//! [`crate::tecno::PALETA`] hoy, y lo que venga despues. Si cada tema trajera
//! su propio reparto, el que se escribiera despues se dejaria recursos sin
//! poner y apareceria un azul de Microsoft en medio de la pantalla.

use crate::tema_alias::ALIAS;
use ferroui_base::controls::ResourceDictionary;
use ferroui_base::media::{Color, SolidColorBrush};
use ferroui_base::styling::ThemeVariant;
use ferroui_base::{CornerRadius, Ref};
use std::collections::HashMap;

/// Los papeles de un tema de LunUI.
///
/// Diez y no ochenta a proposito: lo que un tema decide es **que papel hace
/// cada color**, y el resto se deduce. Las sombras del acento salen de
/// [`mezcla`], no de la tabla, para que cambiar el acento las arrastre todas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Paleta {
    /// El fondo de una ventana.
    pub fondo: Color,
    /// La placa: barras de titulo, tarjetas, el fondo de un control.
    pub placa: Color,
    /// Bordes y reglas de 1 px.
    pub borde: Color,
    /// El acento: foco, seleccion, la aguja de un medidor.
    pub acento: Color,
    /// El texto.
    pub texto: Color,
    /// El texto secundario.
    pub texto_tenue: Color,
    /// Lo deshabilitado.
    pub apagado: Color,
    /// Aviso.
    pub aviso: Color,
    /// Peligro.
    pub peligro: Color,
    /// El fondo de lo seleccionado en un menu.
    pub seleccion: Color,
    /// El radio de esquina de los controles, en pixeles logicos. WinUI trae 4;
    /// un tema de reglas rectas pone 0.
    pub radio: f64,
}

/// Un color de `lunacolor` como `Color` de FerroUI.
///
/// Los numeros de los temas viven en `lunacolor`, una crate sin dependencias,
/// porque los leen a la vez esta libreria y gente que no puede enlazarla: el
/// fondo (`lunarbg`) se pinta a mano y no puede pagar las 119 crates de
/// FerroUI. Aqui solo se cambian de tipo, y por eso es `const`: una tabla de
/// colores no se construye en tiempo de ejecucion.
pub const fn de(c: lunacolor::Rgb) -> Color {
    Color::from_rgb(c.r, c.g, c.b)
}

/// Negro y blanco, los dos extremos hacia los que se mezcla el acento.
const NEGRO: Color = Color::from_rgb(0x00, 0x00, 0x00);
const BLANCO: Color = Color::from_rgb(0xff, 0xff, 0xff);

/// Mezcla dos colores: `cantidad` es el tanto por ciento de `b`.
///
/// Las sombras del acento de WinUI (`SystemAccentColorLight1`..`3` y
/// `Dark1`..`3`) se sacan de aqui en vez de a ojo, para que un cambio del
/// acento las arrastre todas.
pub const fn mezcla(a: Color, b: Color, cantidad: u32) -> Color {
    // Entero a proposito, y sin cierre: un `const fn` no puede llamar ni a una
    // funcion de coma flotante ni a un cierre.
    const fn canal(x: u8, y: u8, cantidad: u32) -> u8 {
        (((x as u32) * (100 - cantidad) + (y as u32) * cantidad) / 100) as u8
    }
    Color::from_argb(
        0xff,
        canal(a.r, b.r, cantidad),
        canal(a.g, b.g, cantidad),
        canal(a.b, b.b, cantidad),
    )
}

impl Paleta {
    /// El acento aclarado un paso, dos o tres, como los nombra WinUI
    /// (`SystemAccentColorLight1`..`3`).
    pub const fn acento_claro(&self, paso: u32) -> Color {
        mezcla(self.acento, BLANCO, 20 * paso)
    }

    /// El acento oscurecido un paso, dos o tres
    /// (`SystemAccentColorDark1`..`3`).
    pub const fn acento_oscuro(&self, paso: u32) -> Color {
        mezcla(self.acento, NEGRO, 20 * paso)
    }

    /// El color con el mismo tono pero sin nada de alfa: lo que WinUI llama
    /// un relleno transparente, que no es el mismo que el negro
    /// transparente.
    pub const fn transparente(&self) -> Color {
        Color::from_argb(0x00, self.fondo.r, self.fondo.g, self.fondo.b)
    }
}

/// Los recursos de color de una paleta, con sus dos nombres por entrada:
/// WinUI nombra unas plantillas por el **color** (`TextFillColorPrimary`) y
/// otras por la **brocha** (`TextFillColorPrimaryBrush`), y las dos tienen que
/// existir o la plantilla que busca la que falta se queda con la de WinUI y
/// aparece un azul de Microsoft en medio de la pantalla.
fn colores(p: &Paleta) -> Vec<(&'static str, Color)> {
    vec![
        // El acento y sus sombras.
        ("SystemAccentColor", p.acento),
        ("SystemAccentColorLight1", p.acento_claro(1)),
        ("SystemAccentColorLight2", p.acento_claro(2)),
        ("SystemAccentColorLight3", p.acento_claro(3)),
        ("SystemAccentColorDark1", p.acento_oscuro(1)),
        ("SystemAccentColorDark2", p.acento_oscuro(2)),
        ("SystemAccentColorDark3", p.acento_oscuro(3)),
        // Fondos: la ventana, la placa, la tarjeta.
        ("SolidBackgroundFillColorBase", p.fondo),
        ("SolidBackgroundFillColorSecondary", p.fondo),
        ("SolidBackgroundFillColorTertiary", p.placa),
        ("SolidBackgroundFillColorQuarternary", p.placa),
        ("LayerFillColorDefault", p.placa),
        ("LayerFillColorAlt", p.placa),
        ("CardBackgroundFillColorDefault", p.placa),
        ("CardBackgroundFillColorSecondary", p.fondo),
        // El relleno de un control y sus estados.
        ("ControlFillColorDefault", p.placa),
        ("ControlFillColorSecondary", p.seleccion),
        ("ControlFillColorTertiary", p.fondo),
        ("ControlFillColorDisabled", p.fondo),
        ("ControlFillColorTransparent", p.transparente()),
        ("ControlAltFillColorSecondary", p.placa),
        ("ControlAltFillColorTertiary", p.seleccion),
        ("ControlAltFillColorQuarternary", p.seleccion),
        ("ControlAltFillColorDisabled", p.fondo),
        ("ControlStrongFillColorDefault", p.texto_tenue),
        ("ControlStrongFillColorDisabled", p.apagado),
        ("SubtleFillColorTransparent", p.transparente()),
        ("SubtleFillColorSecondary", p.seleccion),
        ("SubtleFillColorTertiary", p.placa),
        ("SubtleFillColorDisabled", p.fondo),
        // Trazos: el borde de 1 px es la firma del aspecto.
        ("ControlStrokeColorDefault", p.borde),
        ("ControlStrokeColorSecondary", p.borde),
        ("ControlStrokeColorOnAccentDefault", p.acento_oscuro(1)),
        ("ControlStrokeColorOnAccentSecondary", p.acento_oscuro(2)),
        ("ControlStrokeColorOnAccentTertiary", p.acento_oscuro(3)),
        ("ControlStrokeColorOnAccentDisabled", p.apagado),
        ("ControlStrongStrokeColorDefault", p.texto_tenue),
        ("ControlStrongStrokeColorDisabled", p.apagado),
        ("DividerStrokeColorDefault", p.borde),
        ("CardStrokeColorDefault", p.borde),
        ("SurfaceStrokeColorDefault", p.borde),
        ("SurfaceStrokeColorFlyout", p.borde),
        ("FocusStrokeColorOuter", p.acento),
        ("FocusStrokeColorInner", p.fondo),
        // Texto.
        ("TextFillColorPrimary", p.texto),
        ("TextFillColorSecondary", p.texto_tenue),
        ("TextFillColorTertiary", p.texto_tenue),
        ("TextFillColorDisabled", p.apagado),
        ("TextFillColorInverse", p.fondo),
        ("TextOnAccentFillColorPrimary", p.fondo),
        ("TextOnAccentFillColorSecondary", p.fondo),
        ("TextOnAccentFillColorDisabled", p.apagado),
        ("TextOnAccentFillColorSelectedText", p.fondo),
        ("AccentTextFillColorPrimary", p.acento),
        ("AccentTextFillColorSecondary", p.acento_claro(1)),
        ("AccentTextFillColorTertiary", p.acento_claro(2)),
        ("AccentTextFillColorDisabled", p.apagado),
        // El acento como relleno: el boton de acento, la barra de progreso, el
        // tirador de un deslizador.
        ("AccentFillColorDefault", p.acento),
        ("AccentFillColorSecondary", p.acento_oscuro(1)),
        ("AccentFillColorTertiary", p.acento_oscuro(2)),
        ("AccentFillColorDisabled", p.apagado),
        ("AccentAAFillColorDefault", p.acento),
        // Los colores con los que el sistema avisa.
        ("SystemFillColorSuccess", p.acento),
        ("SystemFillColorCaution", p.aviso),
        ("SystemFillColorCritical", p.peligro),
        ("SystemFillColorAttention", p.acento),
        ("SystemFillColorNeutral", p.texto_tenue),
        ("SystemFillColorSolidNeutral", p.texto_tenue),
        ("SystemFillColorAttentionBackground", p.seleccion),
        ("SystemFillColorSuccessBackground", p.seleccion),
        ("SystemFillColorCautionBackground", p.placa),
        ("SystemFillColorCriticalBackground", p.placa),
        ("SystemFillColorNeutralBackground", p.placa),
        // Lo que hay detras de una ventana modal.
        (
            "SmokeFillColorDefault",
            Color::from_argb(0xa0, p.fondo.r, p.fondo.g, p.fondo.b),
        ),
    ]
}

/// Los recursos de radio de esquina que un tema fija.
const RADIOS: &[&str] = &[
    "ControlCornerRadius",
    "OverlayCornerRadius",
    "TabViewItemHeaderCornerRadius",
];

/// Los alias de [`ALIAS`] cuyo destino ya no esta en la paleta.
///
/// Vacio es lo correcto. Un alias colgando significa que el tema de WinUI
/// movio esa clave y que el control que la usa ha vuelto al gris de Microsoft
/// sin decir nada, que es lo que hay que ver al subir el tema de version.
pub fn alias_sin_destino() -> Vec<&'static str> {
    let paleta = colores(&crate::tecno::PALETA);
    let mut nombres: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (nombre, _) in &paleta {
        nombres.insert((*nombre).to_string());
        nombres.insert(format!("{nombre}Brush"));
    }
    ALIAS
        .iter()
        .filter(|(_, apunta_a)| !nombres.contains(*apunta_a))
        .map(|(clave, _)| *clave)
        .collect()
}

/// El diccionario de recursos de una paleta.
///
/// Se cuelga de los recursos de la **aplicacion**, no de sus estilos: la
/// busqueda de un recurso sube por el arbol, llega a `Application::resources`
/// y solo despues mira los estilos, que es donde esta el tema WinUI. O sea que
/// lo que hay aqui **gana** sin tocar el tema. Al reves no funcionaria.
///
/// Todo va bajo la variante oscura y tambien suelto: Eclipse no tiene aspecto
/// claro, y una entrada suelta es la que contesta cuando algo pregunta sin
/// decir que variante quiere.
pub fn diccionario(p: &Paleta) -> Ref<ResourceDictionary> {
    let raiz = ResourceDictionary::new();
    let oscuro = ResourceDictionary::new();

    let paleta = colores(p);
    // Para resolver los alias: de nombre de recurso a color, con las dos formas
    // de cada entrada.
    let mut por_nombre: HashMap<String, Color> = HashMap::new();
    for (nombre, color) in &paleta {
        por_nombre.insert((*nombre).to_string(), *color);
        por_nombre.insert(format!("{nombre}Brush"), *color);
    }

    for destino in [&raiz, &oscuro] {
        for (nombre, color) in &paleta {
            destino.add_value(*nombre, *color);
            destino.add_value(
                format!("{nombre}Brush"),
                SolidColorBrush::with_color(*color),
            );
        }
        // Y la clave de CADA CONTROL, que es la que sus plantillas nombran de
        // verdad; ver `tema_alias.rs`. Sin esto la paleta se queda en el
        // diccionario y los controles salen grises de Microsoft.
        for (clave, apunta_a) in ALIAS {
            let Some(color) = por_nombre.get(*apunta_a) else {
                continue;
            };
            if apunta_a.ends_with("Brush") {
                destino.add_value(*clave, SolidColorBrush::with_color(*color));
            } else {
                destino.add_value(*clave, *color);
            }
        }
        for radio in RADIOS {
            destino.add_value(*radio, CornerRadius::uniform(p.radio));
        }
    }

    raiz.add_theme_dictionary(ThemeVariant::dark(), oscuro);
    raiz
}
