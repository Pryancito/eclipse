//! **La lista CERRADA de lo que LunarAI puede hacer.**
//!
//! Esta es la pieza de la que cuelga todo lo demas, y la razon de que un
//! despiste del modelo no pueda romper el sistema: **el modelo no escribe
//! ordenes, elige de esta tabla**. No hay una linea de consola que venga de el
//! ni un nombre de fichero que ponga el; lo que elige es `Accion::Tema`, y la
//! orden que eso se vuelve la escribimos nosotros en [`crate::ajustes`].
//!
//! Es la misma leccion de Helios, aplicada a algo que no dibuja sino que
//! cambia la maquina: lo que el modelo no debe poder hacer, **la gramatica
//! tiene que hacerlo imposible**, porque pedirselo en la instruccion no basta.
//! Ver [[el-esquema-que-se-le-da-a-ollama-es-una-gramatica]]: una tabla que
//! alimenta a la vez el esquema y la instruccion es lo que impide que las dos
//! se separen.
//!
//! ## Los tres niveles
//!
//! Los eligio Moebius el 29-dic:
//!
//! - **[`Nivel::Hace`]** — lo hace y lo dice, con «deshacer» detras: el tema,
//!   el idioma, el teclado, la zona horaria, el volumen, abrir un programa.
//!   Nada de esto se lleva nada por delante, y todo se puede volver a poner
//!   como estaba.
//! - **[`Nivel::Pregunta`]** — pregunta antes: apagar o reiniciar. No hay
//!   deshacer para esto, y por eso no se hace solo.
//! - **El tercero no esta en esta tabla**, que es como se dice «no lo toca»
//!   en un programa: el nucleo, el arranque, las particiones y las
//!   contrasenas no tienen accion, asi que no hay nada que elegir. Un modelo
//!   no puede pedir lo que la gramatica no nombra, y
//!   `ninguna_accion_toca_lo_que_no_se_toca` lo sujeta.

use serde::{Deserialize, Serialize};

/// Que hace falta antes de aplicar una accion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nivel {
    /// Se hace, se dice lo que se hizo, y se puede deshacer.
    Hace,
    /// Se le pregunta a la persona primero.
    Pregunta,
}

/// Los temas que `eclipse-look` acepta, **tal cual los acepta el**.
///
/// Son cinco y no los cuatro de `lunarbar::look::Look`: el guion conoce
/// ademas `gnome` (el tema propio de labwc), que la barra resuelve a su
/// aspecto por defecto. La lista se copia de ahi y no de `Look` para que un
/// tema que el guion sabe poner no quede fuera de lo que se puede pedir.
pub const TEMAS: [&str; 5] = ["eclipse", "tecno", "kde", "win11", "gnome"];

/// Los dos idiomas de la sesion, que son los dos que `eclipse-locale` y
/// `eclipse-kbd` nombran.
pub const IDIOMAS: [&str; 2] = ["es", "us"];

/// Cuantas acciones puede pedir de una vez.
///
/// «pon el fondo oscuro y el teclado en espanol» son dos; una frase que pide
/// seis cosas es una frase que el modelo no ha entendido. El tope va en la
/// gramatica (`maxItems`), asi que no es un ruego: no puede escribir la
/// septima.
pub const MAX_ACCIONES: usize = 4;

/// Lo que LunarAI puede hacer, y nada mas.
///
/// Los nombres de los campos son los que el modelo escribe, asi que cambiar
/// uno cambia la gramatica: hay un test que compara el esquema con este tipo
/// campo a campo, por lo mismo que lo tiene Helios.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "accion", rename_all = "snake_case")]
pub enum Accion {
    /// El aspecto del escritorio: la paleta de la barra, el tema de las
    /// ventanas **y el fondo de pantalla**, que en Eclipse no es una imagen
    /// sino el dibujo que hace lunarbg, y lo elige el tema (`tecno` pinta la
    /// cara de instrumentos, los demas el fondo cosmico).
    Tema { nombre: String },
    /// **El fondo de escritorio, de un color liso** (`eclipse-fondo`), que es
    /// lo primero que pidio Moebius y lo que hasta ahora no era un ajuste:
    /// el fondo lo dibuja lunarbg por procedimiento y lo elegia el tema. El
    /// color va como `#rrggbb` **y la gramatica no le deja escribir otra
    /// cosa** (`pattern`), asi que no hay ninguna cadena del modelo que llegue
    /// a la orden sin tener exactamente esa forma.
    FondoDeColor { color: String },
    /// El fondo, **una imagen de las que hay en la maquina**: el valor sale
    /// del escaneo de PNG (ver [`crate::fondos`]), como el de `abre` sale del
    /// de `.desktop`, asi que el modelo no puede escribir una ruta.
    FondoDeImagen { imagen: String },
    /// Volver al fondo del tema, que es lo que trae la imagen de Eclipse.
    FondoDelTema,
    /// El idioma de la sesion (`eclipse-locale`).
    Idioma { cual: String },
    /// La distribucion del teclado (`eclipse-kbd`).
    Teclado { cual: String },
    /// La zona horaria, por pais (`ES`, `US`) o por nombre (`Europe/Madrid`).
    ZonaHoraria { cual: String },
    /// El volumen de la salida, de 0 a 100.
    Volumen { por_ciento: u8 },
    /// Silenciar o quitar el silencio.
    Silencio { activa: bool },
    /// Abrir un programa **de los que hay instalados**: el valor sale del
    /// escaneo de `.desktop` de la maquina, asi que la gramatica solo nombra
    /// programas que existen. Ver [`crate::esquema`].
    Abre { programa: String },
    /// «¿Por que va lento?»: no cambia nada. Toma una foto de la maquina y la
    /// explica **en otra pasada, con una gramatica que no tiene acciones**
    /// (ver [`crate::lentitud`]), que es lo que impide que lo que se lee de
    /// /proc pueda disparar nada.
    PorQueVaLento,
    /// Apagar, o reiniciar. El unico del nivel «pregunta antes».
    Apaga { reinicia: bool },
}

impl Accion {
    /// El nombre con el que el modelo la nombra.
    pub fn nombre(&self) -> &'static str {
        match self {
            Accion::Tema { .. } => "tema",
            Accion::FondoDeColor { .. } => "fondo_de_color",
            Accion::FondoDeImagen { .. } => "fondo_de_imagen",
            Accion::FondoDelTema => "fondo_del_tema",
            Accion::Idioma { .. } => "idioma",
            Accion::Teclado { .. } => "teclado",
            Accion::ZonaHoraria { .. } => "zona_horaria",
            Accion::Volumen { .. } => "volumen",
            Accion::Silencio { .. } => "silencio",
            Accion::Abre { .. } => "abre",
            Accion::PorQueVaLento => "por_que_va_lento",
            Accion::Apaga { .. } => "apaga",
        }
    }

    /// Que hace falta antes de aplicarla.
    pub fn nivel(&self) -> Nivel {
        match self {
            Accion::Apaga { .. } => Nivel::Pregunta,
            _ => Nivel::Hace,
        }
    }

    /// Si cambia algo de la maquina.
    ///
    /// `por_que_va_lento` y `abre` no cambian ningun ajuste: el primero solo
    /// lee, y el segundo arranca un programa, que la persona cierra. Lo que
    /// distingue a los demas es que **tenian un valor antes**, y ese valor es
    /// lo que se guarda para deshacer.
    pub fn cambia_un_ajuste(&self) -> bool {
        matches!(
            self,
            Accion::Tema { .. }
                | Accion::FondoDeColor { .. }
                | Accion::FondoDeImagen { .. }
                | Accion::FondoDelTema
                | Accion::Idioma { .. }
                | Accion::Teclado { .. }
                | Accion::ZonaHoraria { .. }
                | Accion::Volumen { .. }
                | Accion::Silencio { .. }
        )
    }

    /// Lo que se le ensena a la persona: que se ha entendido que hay que
    /// hacer, antes de hacerlo.
    ///
    /// En las dos lenguas, porque esto es lo que se imprime y la sesion puede
    /// estar en cualquiera de las dos.
    pub fn dicho(&self, lang: eclipse_i18n::Lang) -> String {
        let es = lang == eclipse_i18n::Lang::Es;
        match self {
            Accion::Tema { nombre } => match es {
                true => format!("poner el tema «{nombre}»"),
                false => format!("set the «{nombre}» look"),
            },
            Accion::FondoDeColor { color } => match es {
                true => format!("poner el fondo de color «{color}»"),
                false => format!("set the background to «{color}»"),
            },
            Accion::FondoDeImagen { imagen } => match es {
                true => format!("poner «{imagen}» de fondo"),
                false => format!("set «{imagen}» as the background"),
            },
            Accion::FondoDelTema => match es {
                true => "volver al fondo del tema".into(),
                false => "go back to the look's own background".into(),
            },
            Accion::Idioma { cual } => match es {
                true => format!("poner la sesion en «{cual}»"),
                false => format!("set the session language to «{cual}»"),
            },
            Accion::Teclado { cual } => match es {
                true => format!("poner el teclado en «{cual}»"),
                false => format!("set the keyboard to «{cual}»"),
            },
            Accion::ZonaHoraria { cual } => match es {
                true => format!("poner la hora de «{cual}»"),
                false => format!("set the timezone to «{cual}»"),
            },
            Accion::Volumen { por_ciento } => match es {
                true => format!("poner el volumen al {por_ciento} %"),
                false => format!("set the volume to {por_ciento} %"),
            },
            Accion::Silencio { activa: true } => match es {
                true => "silenciar el sonido".into(),
                false => "mute the sound".into(),
            },
            Accion::Silencio { activa: false } => match es {
                true => "quitar el silencio".into(),
                false => "unmute the sound".into(),
            },
            Accion::Abre { programa } => match es {
                true => format!("abrir «{programa}»"),
                false => format!("open «{programa}»"),
            },
            Accion::PorQueVaLento => match es {
                true => "mirar por que va lento".into(),
                false => "look at why it is slow".into(),
            },
            Accion::Apaga { reinicia: true } => match es {
                true => "REINICIAR la maquina".into(),
                false => "REBOOT the machine".into(),
            },
            Accion::Apaga { reinicia: false } => match es {
                true => "APAGAR la maquina".into(),
                false => "SHUT the machine DOWN".into(),
            },
        }
    }

    /// **Lo que la maquina dice que hay ahora**, en una frase.
    ///
    /// No es [`Accion::dicho`] del reves: `dicho` dice lo que se va a hacer
    /// («poner el volumen al 50 %») y esto dice como esta la cosa («el volumen
    /// esta al 75 %»). Hace falta porque despues de cambiar un ajuste se
    /// vuelve a leer, y si no cambio hay que poder decir en que se quedo.
    pub fn estado(&self, lang: eclipse_i18n::Lang) -> String {
        let es = lang == eclipse_i18n::Lang::Es;
        match self {
            Accion::Tema { nombre } => match es {
                true => format!("el tema es «{nombre}»"),
                false => format!("the look is «{nombre}»"),
            },
            Accion::FondoDeColor { color } => match es {
                true => format!("el fondo es del color «{color}»"),
                false => format!("the background is «{color}»"),
            },
            Accion::FondoDeImagen { imagen } => match es {
                true => format!("el fondo es «{imagen}»"),
                false => format!("the background is «{imagen}»"),
            },
            Accion::FondoDelTema => match es {
                true => "el fondo es el del tema".into(),
                false => "the background is the look's own".into(),
            },
            Accion::Idioma { cual } => match es {
                true => format!("la sesion esta en «{cual}»"),
                false => format!("the session is in «{cual}»"),
            },
            Accion::Teclado { cual } => match es {
                true => format!("el teclado esta en «{cual}»"),
                false => format!("the keyboard is in «{cual}»"),
            },
            Accion::ZonaHoraria { cual } => match es {
                true => format!("la hora es la de «{cual}»"),
                false => format!("the timezone is «{cual}»"),
            },
            Accion::Volumen { por_ciento } => match es {
                true => format!("el volumen esta al {por_ciento} %"),
                false => format!("the volume is at {por_ciento} %"),
            },
            Accion::Silencio { activa: true } => match es {
                true => "el sonido esta silenciado".into(),
                false => "the sound is muted".into(),
            },
            Accion::Silencio { activa: false } => match es {
                true => "el sonido no esta silenciado".into(),
                false => "the sound is not muted".into(),
            },
            // Las tres que no son un ajuste no tienen estado que leer.
            Accion::Abre { .. } | Accion::PorQueVaLento | Accion::Apaga { .. } => String::new(),
        }
    }

    /// Si el valor que trae es uno de los que la lista permite.
    ///
    /// La gramatica ya lo impide, **y aun asi se comprueba aqui**: una escena
    /// cacheada, un `heliosd` viejo o un dia en que ollama no aplique el
    /// `format` dejarian pasar un valor que no esta en la lista, y lo que hay
    /// detras de esto es una orden que cambia la maquina. El esquema es la
    /// primera puerta, no la unica.
    pub fn valor_valido(&self) -> Result<(), String> {
        match self {
            Accion::Tema { nombre } if !TEMAS.contains(&nombre.as_str()) => Err(format!(
                "«{nombre}» no es un tema; hay {}",
                TEMAS.join(", ")
            )),
            Accion::Idioma { cual } | Accion::Teclado { cual }
                if !IDIOMAS.contains(&cual.as_str()) =>
            {
                Err(format!("«{cual}» no es un idioma; hay es, us"))
            }
            // Una zona horaria es `ES`, `US` o `Area/Ciudad`: lo que no puede
            // ser es nada que vaya a parar a una orden sin ser un nombre.
            Accion::ZonaHoraria { cual } if !zona_valida(cual) => {
                Err(format!("«{cual}» no parece una zona horaria"))
            }
            Accion::Volumen { por_ciento } if *por_ciento > 100 => {
                Err(format!("el volumen va de 0 a 100, no {por_ciento}"))
            }
            Accion::FondoDeColor { color } if !color_valido(color) => {
                Err(format!("«{color}» no es un color; se escriben «#rrggbb»"))
            }
            Accion::FondoDeImagen { imagen } if imagen.trim().is_empty() => {
                Err("no dijo que imagen poner de fondo".into())
            }
            Accion::Abre { programa } if programa.trim().is_empty() => {
                Err("no dijo que programa abrir".into())
            }
            _ => Ok(()),
        }
    }
}

/// Si `s` es un color escrito como `#rrggbb`.
///
/// La gramatica ya lo impone con un `pattern`, y aun asi se comprueba: es el
/// mismo cinturon de siempre, porque detras hay una orden y el esquema es la
/// primera puerta, no la unica. Lo que esto deja fuera no es «un color feo»,
/// es cualquier cosa que no sea seis digitos hexadecimales.
pub fn color_valido(s: &str) -> bool {
    let Some(h) = s.strip_prefix('#') else {
        return false;
    };
    h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit())
}

/// Si `s` tiene la forma de una zona horaria: letras, digitos, `_`, `-`, `+`
/// y como mucho una barra.
///
/// No es una validacion de cortesia: ese nombre acaba siendo el argumento de
/// `eclipse-tz`, y lo que esto deja fuera son los espacios, las comillas y los
/// `;` — todo aquello con lo que una cadena deja de ser un nombre y empieza a
/// ser otra orden. La orden se lanza sin interprete (ver [`crate::ajustes`]),
/// asi que esto es el segundo cinturon, no el unico.
pub fn zona_valida(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.matches('/').count() <= 1
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-+/".contains(c))
}

#[cfg(test)]
#[path = "catalogo_tests.rs"]
mod tests;
