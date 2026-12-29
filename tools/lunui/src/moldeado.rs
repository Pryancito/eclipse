//! El moldeador de texto de LunUI: **rustybuzz**.
//!
//! FerroUI pide un `ITextShaperImpl` y trae uno solo, `ferroui-harfbuzz`, que
//! compila **HarfBuzz desde el fuente** con `cc`. Aqui eso no vale, y no es una
//! opinion: cruzando a `x86_64-unknown-linux-musl` su build se para en
//! `failed to find tool "x86_64-linux-musl-g++"`, porque haria falta un
//! compilador de C++ cruzado a musl en la imagen de construccion. Medido en
//! este contenedor.
//!
//! rustybuzz **es** HarfBuzz: es su port a Rust, los mismos algoritmos de
//! moldeado y las mismas tablas de OpenType, sin una linea de C. Lo que hay
//! aqui es el adaptador entre su API y la de FerroUI, y son dos metodos.
//!
//! Lo unico con sustancia es el **cluster**. FerroUI numera los clusters en
//! **unidades de codigo UTF-16** del texto que se le paso, y rustybuzz numera
//! por lo que se le meta en el buffer. Por eso aqui no se usa `push_str`, que
//! numeraria por bytes de UTF-8 y desplazaria todo lo que no sea ASCII: se
//! mete caracter a caracter con [`UnicodeBuffer::add`], diciendo el indice
//! UTF-16 de cada uno. Con `push_str` las letras acentuadas se pintarian, y la
//! seleccion y el cursor caerian en el sitio equivocado, que es un fallo mucho
//! peor de encontrar.

use ferroui_base::media::text_formatting::{GlyphInfo, ShapedBuffer, TextShaperOptions};
use ferroui_base::media::{GlyphTypeface, ITextShaperTypeface};
use ferroui_base::platform::ITextShaperImpl;
use ferroui_base::utilities::ReadOnlyMemory;
use ferroui_base::{FerroLocator, Vector};
use std::any::Any;
use std::io::Read;
use std::rc::Rc;

/// Mete el moldeador en el localizador de servicios, que es como FerroUI
/// espera encontrarlo.
pub fn registrar() {
    let moldeador: Rc<dyn ITextShaperImpl> = Rc::new(Moldeador::new());
    FerroLocator::current_mutable()
        .bind::<dyn ITextShaperImpl>()
        .to_constant(moldeador);
}

/// El moldeador.
pub struct Moldeador;

impl Moldeador {
    pub fn new() -> Self {
        Self
    }
}

impl Default for Moldeador {
    fn default() -> Self {
        Self::new()
    }
}

/// Un tipo de letra ya abierto por rustybuzz.
///
/// Los bytes se filtran a proposito (`Box::leak`): `rustybuzz::Face` los toma
/// prestados, y hacer que una estructura se preste a si misma no se puede sin
/// `unsafe` ni una crate mas. Es lo mismo que hace `lunartext` con las suyas y
/// por la misma razon: un programa del escritorio abre sus letras al arrancar
/// y no las suelta nunca, asi que lo que se «pierde» es el fichero de la
/// fuente, una vez.
pub struct TipoDeLetra {
    cara: Option<rustybuzz::Face<'static>>,
}

impl TipoDeLetra {
    fn abrir(glyph_typeface: &GlyphTypeface) -> Self {
        Self {
            cara: Self::leer(glyph_typeface)
                .and_then(|bytes| rustybuzz::Face::from_slice(bytes, 0)),
        }
    }

    /// El fichero de la fuente entero, que es lo que rustybuzz quiere; la
    /// plataforma lo da como flujo.
    fn leer(glyph_typeface: &GlyphTypeface) -> Option<&'static [u8]> {
        let mut flujo = glyph_typeface.platform_typeface().try_get_stream()?;
        let mut bytes = Vec::new();
        flujo.read_to_end(&mut bytes).ok()?;
        Some(Box::leak(bytes.into_boxed_slice()))
    }
}

impl ITextShaperTypeface for TipoDeLetra {
    fn dispose(&self) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl ITextShaperImpl for Moldeador {
    fn shape_text(
        &self,
        text: &ReadOnlyMemory<u16>,
        options: &TextShaperOptions,
    ) -> Rc<ShapedBuffer> {
        let glyph_typeface = options.glyph_typeface();
        let em = options.font_rendering_em_size();
        let nivel = options.bidi_level();
        let span = text.span();

        let vacio = || ShapedBuffer::new(text.clone(), 0, glyph_typeface.clone(), em, nivel);

        if span.is_empty() {
            return vacio();
        }

        // El tipo de letra que el glifo trae ya abierto; si no es el nuestro o
        // rustybuzz no pudo con el fichero, no se moldea nada. Devolver un
        // buffer vacio pinta una linea en blanco; caerse se lleva la ventana.
        let tipo = glyph_typeface.text_shaper_typeface();
        let Some(tipo) = tipo.as_any().downcast_ref::<TipoDeLetra>() else {
            return vacio();
        };
        let Some(cara) = tipo.cara.as_ref() else {
            return vacio();
        };

        let mut buffer = rustybuzz::UnicodeBuffer::new();
        // Caracter a caracter con su indice UTF-16; ver la cabecera.
        let mut indice = 0u32;
        for caracter in char::decode_utf16(span.iter().copied()) {
            let caracter = caracter.unwrap_or(char::REPLACEMENT_CHARACTER);
            buffer.add(caracter, indice);
            indice += caracter.len_utf16() as u32;
        }
        buffer.set_direction(if nivel & 1 != 0 {
            rustybuzz::Direction::RightToLeft
        } else {
            rustybuzz::Direction::LeftToRight
        });
        buffer.guess_segment_properties();

        let moldeado = rustybuzz::shape(cara, &[], buffer);
        let escala = em / f64::from(cara.units_per_em());
        let espaciado = options.letter_spacing();
        let infos = moldeado.glyph_infos();
        let posiciones = moldeado.glyph_positions();

        let resultado =
            ShapedBuffer::new(text.clone(), infos.len(), glyph_typeface.clone(), em, nivel);
        for (i, (info, pos)) in infos.iter().zip(posiciones.iter()).enumerate() {
            resultado.set(
                i,
                GlyphInfo::with_offset(
                    info.glyph_id as u16,
                    info.cluster as i32,
                    f64::from(pos.x_advance) * escala + espaciado,
                    // El desplazamiento es lo que coloca una tilde sobre su
                    // letra; en Y va al reves que en la fuente.
                    Vector::new(
                        f64::from(pos.x_offset) * escala,
                        -f64::from(pos.y_offset) * escala,
                    ),
                ),
            );
        }

        resultado
    }

    fn create_typeface(&self, glyph_typeface: &GlyphTypeface) -> Rc<dyn ITextShaperTypeface> {
        Rc::new(TipoDeLetra::abrir(glyph_typeface))
    }
}
