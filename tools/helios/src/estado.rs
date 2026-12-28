//! What a scene remembers between one press and the next.
//!
//! The scene the model writes is still only data. This is the other half of
//! Moebius' «luego que el programa funcione»: the scene says what each control
//! *does*, out of the closed list in [`Accion`], and this module is the whole
//! of what doing it means. Nothing here compiles, interprets or executes
//! anything the model wrote -- pressing a key appends a character to a string,
//! and the one sum it can ever work out is worked out by `lunarbar::calc`,
//! the same evaluator lunarrun answers with while you type.
//!
//! A scene's state is a handful of named fields, each a short string with the
//! value the scene gave it as its starting point. A `texto` with a `nombre`
//! shows what its field holds; everything else in the scene is drawn exactly
//! as before.

use crate::escena::{paso_de, Accion, Elemento, Escena, Tipo, MAX_CAMPO};

/// One named field of a scene.
#[derive(Clone, Debug, PartialEq)]
pub struct Campo {
    pub nombre: String,
    /// What the scene gave it, which `borra` goes back to.
    pub inicio: String,
    /// What it holds now.
    pub ahora: String,
    /// Whether what it holds was put there by the scene, by `borra` or by
    /// `calcula`, rather than typed into it.
    ///
    /// This is the difference between a calculator and a text box. A display
    /// reading `0`, or reading the result of the last sum, is showing an
    /// ANSWER: the next digit replaces it. A display reading `12+` is being
    /// written: the next digit goes on the end. Without this, every
    /// calculation after the first would start with the previous result glued
    /// to the front of it.
    pub fresco: bool,
}

/// The fields of one scene.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Estado {
    campos: Vec<Campo>,
}

impl Estado {
    /// The state a scene starts in: one field per named `texto`, holding that
    /// element's own text.
    pub fn nueva(es: &Escena) -> Estado {
        Estado {
            campos: es
                .campos()
                .into_iter()
                .map(|(nombre, inicio)| Campo {
                    nombre,
                    ahora: inicio.clone(),
                    inicio,
                    fresco: true,
                })
                .collect(),
        }
    }

    pub fn campos(&self) -> &[Campo] {
        &self.campos
    }

    /// Whether this scene has any field at all.
    pub fn hay(&self) -> bool {
        !self.campos.is_empty()
    }

    /// What the field called `nombre` holds.
    pub fn valor(&self, nombre: &str) -> Option<&str> {
        self.campos
            .iter()
            .find(|c| c.nombre == nombre)
            .map(|c| c.ahora.as_str())
    }

    /// What this element shows, when the element is a field: its field's
    /// value, which has taken the place of its own text.
    pub fn muestra<'a>(&'a self, el: &Elemento) -> Option<&'a str> {
        el.es_campo().then(|| self.valor(&el.nombre)).flatten()
    }

    /// `s` with every `{campo}` replaced by what that field holds.
    ///
    /// A field's name is a hole, like a measurement's: that is what the model
    /// plainly expected on 27-dic, when it wrote the display as `{destino}`
    /// and Helios dropped it. A hole that names no field of this scene is
    /// left exactly as it is, for `Medidas::rellena` to answer or to leave.
    pub fn rellena(&self, s: &str) -> String {
        if self.campos.is_empty() || !s.contains('{') {
            return s.to_string();
        }
        let mut out = s.to_string();
        for c in &self.campos {
            let hueco = format!("{{{}}}", c.nombre);
            if out.contains(&hueco) {
                out = out.replace(&hueco, &c.ahora);
            }
        }
        out
    }

    /// Press this element, and say whether anything changed.
    ///
    /// `false` means the frame on screen is still the right one, which is what
    /// keeps a still scene still: a press on nothing, a sum that is not a sum
    /// or a field already at its limit does not cost a repaint.
    pub fn pulsa(&mut self, el: &Elemento) -> bool {
        let Some(a) = el.accion() else {
            return false;
        };
        let Some(c) = self.campos.iter_mut().find(|c| c.nombre == el.destino) else {
            return false;
        };
        match a {
            Accion::Escribe => {
                // A fresh field is showing an answer, not a sum in progress:
                // a digit replaces it, an operator carries on from it.
                let empieza_numero = el
                    .valor
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_digit() || ch == '.' || ch == ',');
                if c.fresco && empieza_numero {
                    c.ahora = el.valor.clone();
                } else {
                    if c.ahora.chars().count() + el.valor.chars().count() > MAX_CAMPO {
                        return false;
                    }
                    c.ahora.push_str(&el.valor);
                }
                c.fresco = false;
                true
            }
            Accion::Borra => {
                let antes = c.ahora.clone();
                c.ahora = c.inicio.clone();
                c.fresco = true;
                antes != c.ahora
            }
            Accion::Retrocede => {
                if c.ahora.is_empty() {
                    return false;
                }
                c.ahora.pop();
                if c.ahora.is_empty() {
                    c.ahora = c.inicio.clone();
                    c.fresco = true;
                } else {
                    c.fresco = false;
                }
                true
            }
            Accion::Suma => {
                // A tally is read as a number, not as a sum: a field holding
                // «12+» is half-written arithmetic and `calcula` is what
                // finishes it. A field that is not a number at all is left
                // alone, for the same reason `calcula` leaves one alone --
                // blanking what somebody typed is worse than doing nothing.
                let (Some(paso), Some(n)) = (paso_de(&el.valor), paso_de(&c.ahora)) else {
                    return false;
                };
                let r = lunarbar::calc::format(n + paso, false);
                if r.chars().count() > MAX_CAMPO {
                    return false;
                }
                let cambio = r != c.ahora;
                c.ahora = r;
                c.fresco = true;
                cambio
            }
            Accion::Alterna => {
                // Off is what the scene started it as, so a list that opens
                // with one task already ticked can be unticked back to it;
                // when the scene started it ON, off is empty, or the two
                // states would be the same one and pressing would do nothing.
                let apagado = if c.inicio == el.valor {
                    String::new()
                } else {
                    c.inicio.clone()
                };
                c.ahora = if c.ahora == el.valor {
                    apagado
                } else {
                    if el.valor.chars().count() > MAX_CAMPO {
                        return false;
                    }
                    el.valor.clone()
                };
                c.fresco = true;
                true
            }
            Accion::Calcula => {
                // The one sum a scene can ask for, worked out by lunarrun's
                // own evaluator. A field that is not an expression is left
                // exactly as it is: a calculator that blanks itself when you
                // mistype has eaten what you typed.
                let Some(v) = lunarbar::calc::eval(&c.ahora) else {
                    return false;
                };
                let r = lunarbar::calc::format(v, false);
                if r.chars().count() > MAX_CAMPO {
                    return false;
                }
                let cambio = r != c.ahora;
                c.ahora = r;
                c.fresco = true;
                cambio
            }
        }
    }
}

/// The box this element covers, in the scene's own pixels: `(x, y, ancho,
/// alto)`.
///
/// `None` for a shape with nothing to hit. The box is where the shape RESTS:
/// `giro` and `vaiven` are not followed, which is why a control is not allowed
/// to carry either (see `Escena::sanear`) -- aiming at a button that is not
/// where it is drawn is worse than a button that stands still.
pub fn caja(el: &Elemento, est: &Estado) -> Option<(f32, f32, f32, f32)> {
    let t = el.clase()?;
    Some(match t {
        Tipo::Boton | Tipo::Rect | Tipo::Marco | Tipo::Barra | Tipo::Grafica => {
            (el.x, el.y, el.ancho, el.alto)
        }
        Tipo::Disco | Tipo::Anillo => (el.x, el.y, el.diametro, el.diametro),
        Tipo::Linea => return None,
        Tipo::Poligono => {
            if el.puntos.is_empty() {
                return None;
            }
            let xs = el.puntos.iter().map(|p| p[0]);
            let ys = el.puntos.iter().map(|p| p[1]);
            let x0 = xs.clone().fold(f32::INFINITY, f32::min);
            let x1 = xs.fold(f32::NEG_INFINITY, f32::max);
            let y0 = ys.clone().fold(f32::INFINITY, f32::min);
            let y1 = ys.fold(f32::NEG_INFINITY, f32::max);
            (x0, y0, x1 - x0, y1 - y0)
        }
        Tipo::Campo => (el.x, el.y, el.ancho, el.alto),
        Tipo::Texto => {
            // «y» is the baseline, as in SVG, so the letters stand above it;
            // a quarter of the cap height below is where the tails go.
            let s = est.muestra(el).unwrap_or(&el.texto);
            let ancho = lunarbar::draw::TEXT_ADVANCE * el.tam * s.chars().count() as f32;
            (el.x, el.y - el.tam, ancho, el.tam * 1.25)
        }
    })
}

/// The element a press at `(x, y)` lands on: the topmost one that covers the
/// point AND answers a press.
///
/// Topmost first, because that is the order they are drawn in and so the order
/// a person sees them stacked. Elements with no action are passed through
/// rather than blocking: a model labels a key by drawing a `texto` on top of
/// the `rect` that carries the action, and a label that swallowed the press
/// would make every key on screen dead.
pub fn pulsado<'a>(es: &'a Escena, est: &Estado, x: f32, y: f32) -> Option<&'a Elemento> {
    es.elementos.iter().rev().find(|el| {
        el.accion().is_some()
            && caja(el, est)
                .is_some_and(|(cx, cy, w, h)| x >= cx && y >= cy && x <= cx + w && y <= cy + h)
    })
}

/// The character an evdev code stands for in a scene that can be pressed.
///
/// `lunarbar::keys::key_char` has the letters, the digits and the space, which
/// is what a search field needs. A scene full of keys needs the rest of what a
/// sum is written with: the keypad, and the operators that are not on it.
///
/// Layout-blind on purpose, like the one it extends: resolving a key properly
/// means libxkbcommon and a keymap fd. The keypad is layout-independent
/// anyway, and the top-row operators are the ones that are the same on the two
/// layouts this image ships with.
pub fn tecla(code: u32) -> Option<char> {
    Some(match code {
        // The keypad, which is where anyone works a calculator from.
        71..=73 => (b'7' + (code - 71) as u8) as char, // KEY_KP7..KEY_KP9
        75..=77 => (b'4' + (code - 75) as u8) as char, // KEY_KP4..KEY_KP6
        79..=81 => (b'1' + (code - 79) as u8) as char, // KEY_KP1..KEY_KP3
        82 => '0',                                     // KEY_KP0
        83 => '.',                                     // KEY_KPDOT
        78 => '+',                                     // KEY_KPPLUS
        74 => '-',                                     // KEY_KPMINUS
        55 => '*',                                     // KEY_KPASTERISK
        98 => '/',                                     // KEY_KPSLASH
        _ => return lunarbar::keys::key_char(code),
    })
}

/// Which control a key press works, if any.
///
/// **The keyboard presses the buttons the scene drew.** Nothing else: a key
/// that matches no control of this scene does nothing. That is deliberate, and
/// it is the same rule as everywhere else in Helios -- the only behaviour
/// there is, is the behaviour the scene declared. A field whose scene has no
/// `calcula` key does not quietly work sums out when Enter is pressed, and a
/// scene that is not a calculator cannot be turned into one from the keyboard.
///
/// - A character key works the `escribe` whose `valor` is that character.
/// - Backspace works a `retrocede`.
/// - Enter, either of them, works a `calcula`.
pub fn tecla_a_control(es: &Escena, code: u32) -> Option<&Elemento> {
    let quiere = |a: Accion| es.elementos.iter().find(|el| el.accion() == Some(a));
    match code {
        lunarbar::keys::KEY_BACKSPACE_WL => quiere(Accion::Retrocede),
        lunarbar::keys::KEY_ENTER_WL | lunarbar::keys::KEY_KPENTER_WL => quiere(Accion::Calcula),
        _ => {
            let ch = tecla(code)?;
            let mut buf = [0u8; 4];
            let s: &str = ch.encode_utf8(&mut buf);
            es.elementos
                .iter()
                .find(|el| el.accion() == Some(Accion::Escribe) && el.valor.eq_ignore_ascii_case(s))
        }
    }
}

#[cfg(test)]
#[path = "estado_tests.rs"]
mod tests;
