//! The scene: everything Helios will ever draw, and the only thing it accepts
//! from the model.
//!
//! The model does NOT write a program. It writes a *scene*: a background and a
//! list of shapes, each a plain object with numbers, a colour and at most one
//! canned motion. Helios reads it and draws it with the same `Canvas` the
//! panel uses. Nothing here is compiled, interpreted or executed, so a scene
//! cannot open a file, a socket or a process however it is worded — which is
//! the whole point of not letting a model emit native code.
//!
//! Two consequences shape the types below:
//!
//! - **One flat element, not an enum per shape.** `tipo` is a string and every
//!   other field is optional with a default. An internally tagged enum would
//!   be prettier Rust and a far worse JSON Schema: ollama turns `format` into
//!   a decoding grammar, and a `oneOf` of eight object shapes makes that
//!   grammar big and the first token slow. One object with optional fields is
//!   a grammar the model walks straight through, and [`Escena::revisar`] does
//!   the per-`tipo` checking an enum would have done at parse time.
//! - **Numbers the model writes are never trusted.** Every one of them is
//!   bounded here and clamped again in the painter: a width of 1e9 or a NaN
//!   coordinate is a scene that fails to load, not a frame that allocates a
//!   gigabyte or divides by zero.
//!
//! The measurements a scene can show (`fps`, `ms`, `t`, `cpu`, `mem`) are
//! Helios'. The model names a series; it never supplies a value. A benchmark
//! whose own numbers came from the thing being benchmarked would measure
//! nothing.

use serde::{Deserialize, Serialize};

use crate::draw::Rgb;

/// A scene cannot be larger than this on either side (4K-ish), and no smaller
/// than a window anybody can see.
pub const MAX_LADO: u32 = 4096;
pub const MIN_LADO: u32 = 64;
/// At 60 Hz every element is redrawn 60 times a second; 256 vector shapes is
/// already more than a dial, a graph and a legend ever need.
pub const MAX_ELEMENTOS: usize = 256;
/// Points in one polygon. A 40-tooth gear is 160 points, so this is generous.
pub const MAX_PUNTOS: usize = 256;
/// Samples a graph keeps. One per frame at 60 Hz is ten seconds of history.
pub const MAX_MUESTRAS: u32 = 600;
/// Text, in pixels of cap height.
pub const MIN_TAM: f32 = 6.0;
pub const MAX_TAM: f32 = 256.0;
/// Degrees per second. Ten turns a second is already a blur; more is a scene
/// that only wastes frames.
pub const MAX_GIRO: f32 = 3600.0;

/// The series a scene may bind to. Helios fills them in; the model picks one
/// by name and never writes a number into one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Serie {
    /// Frames per second, as Helios timed them.
    Fps,
    /// Milliseconds the last frame took.
    Ms,
    /// Seconds since the window opened.
    T,
    /// This machine's CPU use, 0..100.
    Cpu,
    /// This machine's memory use, 0..100.
    Mem,
}

impl Serie {
    /// Every series, in the order the schema lists them.
    pub const ALL: &'static [Serie] = &[Serie::Fps, Serie::Ms, Serie::T, Serie::Cpu, Serie::Mem];

    /// The name a scene writes.
    pub fn nombre(self) -> &'static str {
        match self {
            Serie::Fps => "fps",
            Serie::Ms => "ms",
            Serie::T => "t",
            Serie::Cpu => "cpu",
            Serie::Mem => "mem",
        }
    }

    /// The series of that name, or `None` — which is a scene Helios refuses,
    /// not a zero it draws, so that a misspelt series is visible at once
    /// instead of showing a flat line for ever.
    pub fn de(nombre: &str) -> Option<Serie> {
        Serie::ALL.iter().copied().find(|s| s.nombre() == nombre)
    }

    /// What a bar's `maximo` defaults to when the scene leaves it out: the
    /// natural full scale of the series, not a guess.
    pub fn escala(self) -> f32 {
        match self {
            // 240 Hz covers every monitor Eclipse has run on.
            Serie::Fps => 240.0,
            // 50 ms is three frames at 60 Hz: past that the scene is stuttering.
            Serie::Ms => 50.0,
            Serie::T => 60.0,
            Serie::Cpu | Serie::Mem => 100.0,
        }
    }
}

/// The shapes a scene is built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tipo {
    Texto,
    Rect,
    Marco,
    Disco,
    Anillo,
    Linea,
    Poligono,
    Barra,
    Grafica,
}

impl Tipo {
    pub const ALL: &'static [Tipo] = &[
        Tipo::Texto,
        Tipo::Rect,
        Tipo::Marco,
        Tipo::Disco,
        Tipo::Anillo,
        Tipo::Linea,
        Tipo::Poligono,
        Tipo::Barra,
        Tipo::Grafica,
    ];

    pub fn nombre(self) -> &'static str {
        match self {
            Tipo::Texto => "texto",
            Tipo::Rect => "rect",
            Tipo::Marco => "marco",
            Tipo::Disco => "disco",
            Tipo::Anillo => "anillo",
            Tipo::Linea => "linea",
            Tipo::Poligono => "poligono",
            Tipo::Barra => "barra",
            Tipo::Grafica => "grafica",
        }
    }

    pub fn de(nombre: &str) -> Option<Tipo> {
        Tipo::ALL.iter().copied().find(|t| t.nombre() == nombre)
    }
}

fn uno() -> f32 {
    1.0
}

/// One shape of a scene.
///
/// Every field but `tipo` has a default, so the model only writes the ones its
/// shape needs — and a field that belongs to another shape is simply ignored
/// rather than being an error, because a model that adds `radio` to a disc has
/// still described the disc it was asked for.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Elemento {
    /// One of [`Tipo`].
    pub tipo: String,
    /// Top-left corner, in scene pixels, for everything that has one.
    pub x: f32,
    pub y: f32,
    pub ancho: f32,
    pub alto: f32,
    /// `disco`, `anillo`: the diameter, inscribed in a box at (x, y).
    pub diametro: f32,
    /// `linea`: the far end.
    pub x2: f32,
    pub y2: f32,
    /// `linea`, `marco`, `anillo`, `grafica`: stroke width, in pixels.
    pub grosor: f32,
    /// `rect`, `marco`: corner radius, 0 for a square corner.
    pub radio: f32,
    /// `texto`: the string. May carry `{fps}`, `{ms}`, `{t}`, `{cpu}` or
    /// `{mem}`, which Helios replaces with the measurement of that name.
    pub texto: String,
    /// `texto`: cap height in pixels.
    pub tam: f32,
    /// `#rrggbb`. Empty means the scene's foreground.
    pub color: String,
    /// 0..1.
    #[serde(default = "uno")]
    pub alfa: f32,
    /// `poligono`: the corners, in scene pixels.
    pub puntos: Vec<[f32; 2]>,
    /// `barra`, `grafica`: the measurement to show, by name.
    pub serie: String,
    /// `barra`: full scale. 0 takes the series' own.
    pub maximo: f32,
    /// `grafica`: how many samples the trace holds.
    pub muestras: u32,
    /// Degrees per second about `centro`, or 0 to stand still. Applies to
    /// `poligono`, `rect`, `marco`, `linea` and `disco`/`anillo` — the shapes
    /// whose points can be moved; a turning disc looks the same as a still one,
    /// so it is accepted and does nothing.
    pub giro: f32,
    /// What `giro` turns about. Defaults to the shape's own middle.
    pub centro: Option<[f32; 2]>,
    /// Sway along one axis: `x` or `y`. Empty for none.
    pub vaiven: String,
    /// How far the sway reaches, in pixels, either side of where the shape sits.
    pub amplitud: f32,
    /// How long one sway takes, in seconds.
    pub periodo: f32,
}

impl Elemento {
    /// The shape this element is, as a type.
    pub fn clase(&self) -> Option<Tipo> {
        Tipo::de(&self.tipo)
    }

    /// Which series this element reads, if any.
    pub fn serie(&self) -> Option<Serie> {
        Serie::de(&self.serie)
    }
}

fn fondo_por_defecto() -> String {
    "#080e1a".into()
}

fn frente_por_defecto() -> String {
    "#e6edf7".into()
}

/// A whole scene: one window's worth of drawing.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Escena {
    /// The window's title. The word that was typed is NOT assumed to be it:
    /// the model names its own scene.
    pub titulo: String,
    pub ancho: u32,
    pub alto: u32,
    /// `#rrggbb` behind everything.
    #[serde(default = "fondo_por_defecto")]
    pub fondo: String,
    /// `#rrggbb` for any element that names no colour of its own.
    #[serde(default = "frente_por_defecto")]
    pub frente: String,
    pub elementos: Vec<Elemento>,
}

impl Escena {
    /// Parse one scene from the model's answer.
    ///
    /// `deny_unknown_fields` is deliberate: a field Helios does not know is a
    /// model that has invented a shape or a property, and silently dropping it
    /// would draw a scene that is not the one it described. Better to refuse
    /// and ask again — which is what the caller does.
    pub fn leer(json: &str) -> Result<Escena, String> {
        let e: Escena = serde_json::from_str(json).map_err(|e| e.to_string())?;
        e.revisar()?;
        Ok(e)
    }

    /// Parse one scene, keeping whatever of it can be drawn.
    ///
    /// This is what the server uses, and `leer` is what the strict path and
    /// the tests use. The difference is the whole lesson of the «calculadora»
    /// that Moebius typed: the model composed a scene of a dozen shapes, got
    /// ONE of them wrong -- a rectangle with no width -- and Helios refused
    /// the lot and drew nothing. A window missing one rectangle is a window;
    /// no window at all is a failure.
    ///
    /// So: the scene's own size is clamped rather than refused, a colour that
    /// is not a colour falls back to the default, and an element that cannot
    /// be drawn is dropped. Only a scene with nothing left is refused. What
    /// was changed comes back as a list, which the server logs and sends to
    /// the model when it asks again -- so being forgiving on screen does not
    /// mean being quiet about it.
    pub fn leer_tolerante(json: &str) -> Result<(Escena, Vec<String>), String> {
        let mut e: Escena = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let arreglos = e.sanear();
        e.revisar()?;
        Ok((e, arreglos))
    }

    /// Make the scene drawable, and say what that took.
    pub fn sanear(&mut self) -> Vec<String> {
        let mut dicho = Vec::new();
        if self.titulo.trim().is_empty() {
            self.titulo = "Helios".into();
            dicho.push("it had no «titulo»".into());
        }
        if self.titulo.chars().count() > 120 {
            self.titulo = self.titulo.chars().take(120).collect();
            dicho.push("its «titulo» was cut to 120 characters".into());
        }
        for (campo, v) in [("ancho", &mut self.ancho), ("alto", &mut self.alto)] {
            if !(MIN_LADO..=MAX_LADO).contains(v) {
                let antes = *v;
                *v = (*v).clamp(MIN_LADO, MAX_LADO);
                dicho.push(format!("«{campo}» was {antes} and is now {}", *v));
            }
        }
        for (campo, v, def) in [
            ("fondo", &mut self.fondo, fondo_por_defecto()),
            ("frente", &mut self.frente, frente_por_defecto()),
        ] {
            if color(v).is_none() {
                dicho.push(format!("«{campo}» «{v}» is not #rrggbb"));
                *v = def;
            }
        }
        if self.elementos.len() > MAX_ELEMENTOS {
            dicho.push(format!(
                "it had {} elements and keeps the first {MAX_ELEMENTOS}",
                self.elementos.len()
            ));
            self.elementos.truncate(MAX_ELEMENTOS);
        }
        let mut i = 0;
        self.elementos.retain(|el| {
            let n = i;
            i += 1;
            match revisar_elemento(el) {
                Ok(()) => true,
                Err(e) => {
                    dicho.push(format!("element {n} («{}») was dropped: {e}", el.tipo));
                    false
                }
            }
        });
        dicho
    }

    /// Every bound this type's fields cannot express.
    ///
    /// Returns the FIRST problem, named with the element's index, because that
    /// string is what goes back to the model when Helios asks again: "element
    /// 3: unknown tipo «engranaje»" is a correction it can act on, and a bare
    /// "invalid scene" is not.
    pub fn revisar(&self) -> Result<(), String> {
        if self.titulo.trim().is_empty() {
            return Err("the scene has no «titulo»".into());
        }
        if self.titulo.chars().count() > 120 {
            return Err("«titulo» is longer than 120 characters".into());
        }
        for (campo, v) in [("ancho", self.ancho), ("alto", self.alto)] {
            if !(MIN_LADO..=MAX_LADO).contains(&v) {
                return Err(format!("«{campo}» is {v}, outside {MIN_LADO}..{MAX_LADO}"));
            }
        }
        color(&self.fondo).ok_or_else(|| format!("«fondo» «{}» is not #rrggbb", self.fondo))?;
        color(&self.frente).ok_or_else(|| format!("«frente» «{}» is not #rrggbb", self.frente))?;
        if self.elementos.is_empty() {
            return Err("the scene has no elements".into());
        }
        if self.elementos.len() > MAX_ELEMENTOS {
            return Err(format!(
                "the scene has {} elements, more than {MAX_ELEMENTOS}",
                self.elementos.len()
            ));
        }
        for (i, el) in self.elementos.iter().enumerate() {
            revisar_elemento(el).map_err(|e| format!("element {i}: {e}"))?;
        }
        Ok(())
    }

    /// Whether anything in the scene moves. A still scene is drawn once and
    /// then only on resize, which is the difference between a dial that idles
    /// at 0% CPU and one that burns a core to show the same picture.
    pub fn animada(&self) -> bool {
        self.elementos.iter().any(|el| {
            el.giro != 0.0
                || (!el.vaiven.is_empty() && el.amplitud != 0.0)
                || el.serie().is_some()
                || texto_con_medidas(&el.texto)
        })
    }
}

/// Whether a string has a `{serie}` hole in it.
pub fn texto_con_medidas(s: &str) -> bool {
    Serie::ALL
        .iter()
        .any(|se| s.contains(&format!("{{{}}}", se.nombre())))
}

fn finito(campo: &str, v: f32) -> Result<(), String> {
    if !v.is_finite() {
        return Err(format!("«{campo}» is not a finite number"));
    }
    // Coordinates are allowed off-canvas (a shape may enter from outside), but
    // not by a distance that no longer means anything.
    if v.abs() > 1.0e6 {
        return Err(format!("«{campo}» is {v}, out of all proportion"));
    }
    Ok(())
}

fn positivo(campo: &str, v: f32) -> Result<(), String> {
    finito(campo, v)?;
    if v <= 0.0 {
        return Err(format!("«{campo}» is {v}, which draws nothing"));
    }
    Ok(())
}

fn revisar_elemento(el: &Elemento) -> Result<(), String> {
    let Some(t) = el.clase() else {
        let lista: Vec<&str> = Tipo::ALL.iter().map(|t| t.nombre()).collect();
        return Err(format!(
            "unknown «tipo» «{}»; it has to be one of {}",
            el.tipo,
            lista.join(", ")
        ));
    };
    for (campo, v) in [
        ("x", el.x),
        ("y", el.y),
        ("x2", el.x2),
        ("y2", el.y2),
        ("alfa", el.alfa),
        ("giro", el.giro),
        ("amplitud", el.amplitud),
        ("periodo", el.periodo),
    ] {
        finito(campo, v)?;
    }
    if !(0.0..=1.0).contains(&el.alfa) {
        return Err(format!("«alfa» is {}, outside 0..1", el.alfa));
    }
    if el.giro.abs() > MAX_GIRO {
        return Err(format!("«giro» is {}, more than {MAX_GIRO} deg/s", el.giro));
    }
    if !el.color.is_empty() && color(&el.color).is_none() {
        return Err(format!("«color» «{}» is not #rrggbb", el.color));
    }
    if !el.vaiven.is_empty() {
        if el.vaiven != "x" && el.vaiven != "y" {
            return Err(format!(
                "«vaiven» is «{}»; it has to be «x» or «y»",
                el.vaiven
            ));
        }
        positivo("amplitud", el.amplitud)?;
        positivo("periodo", el.periodo)?;
        if el.periodo > 3600.0 {
            return Err(format!(
                "«periodo» is {} s, longer than an hour",
                el.periodo
            ));
        }
    }
    if let Some(c) = el.centro {
        finito("centro[0]", c[0])?;
        finito("centro[1]", c[1])?;
    }
    match t {
        Tipo::Texto => {
            if el.texto.is_empty() {
                return Err("«texto» is empty".into());
            }
            if el.texto.chars().count() > 240 {
                return Err("«texto» is longer than 240 characters".into());
            }
            if el.tam != 0.0 && !(MIN_TAM..=MAX_TAM).contains(&el.tam) {
                return Err(format!("«tam» is {}, outside {MIN_TAM}..{MAX_TAM}", el.tam));
            }
            huecos_conocidos(&el.texto)?;
        }
        Tipo::Rect | Tipo::Marco | Tipo::Barra | Tipo::Grafica => {
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            finito("radio", el.radio)?;
            if el.radio < 0.0 {
                return Err(format!("«radio» is {}", el.radio));
            }
            if matches!(t, Tipo::Marco | Tipo::Grafica) && el.grosor != 0.0 {
                positivo("grosor", el.grosor)?;
            }
            if matches!(t, Tipo::Barra | Tipo::Grafica) {
                let Some(s) = el.serie() else {
                    let lista: Vec<&str> = Serie::ALL.iter().map(|s| s.nombre()).collect();
                    return Err(format!(
                        "«serie» «{}» is not a measurement Helios takes; it has to be one of {}",
                        el.serie,
                        lista.join(", ")
                    ));
                };
                if el.maximo != 0.0 {
                    positivo("maximo", el.maximo)?;
                }
                let _ = s;
            }
            if t == Tipo::Grafica && el.muestras > MAX_MUESTRAS {
                return Err(format!(
                    "«muestras» is {}, more than {MAX_MUESTRAS}",
                    el.muestras
                ));
            }
        }
        Tipo::Disco | Tipo::Anillo => {
            positivo("diametro", el.diametro)?;
            if t == Tipo::Anillo && el.grosor != 0.0 {
                positivo("grosor", el.grosor)?;
            }
        }
        Tipo::Linea => {
            if el.grosor != 0.0 {
                positivo("grosor", el.grosor)?;
            }
            if (el.x, el.y) == (el.x2, el.y2) {
                return Err("the two ends of the «linea» are the same point".into());
            }
        }
        Tipo::Poligono => {
            if el.puntos.len() < 3 {
                return Err(format!(
                    "a «poligono» of {} points has no area; it needs 3 or more",
                    el.puntos.len()
                ));
            }
            if el.puntos.len() > MAX_PUNTOS {
                return Err(format!(
                    "the «poligono» has {} points, more than {MAX_PUNTOS}",
                    el.puntos.len()
                ));
            }
            for (i, p) in el.puntos.iter().enumerate() {
                finito(&format!("puntos[{i}][0]"), p[0])?;
                finito(&format!("puntos[{i}][1]"), p[1])?;
            }
        }
    }
    Ok(())
}

/// Every `{...}` in a string has to be a series Helios takes.
///
/// A `{fsp}` typo would otherwise be drawn literally and read as a rendering
/// bug for ever; this makes it a scene the model is asked to fix.
fn huecos_conocidos(s: &str) -> Result<(), String> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            let Some(fin) = s[i + 1..].find('}') else {
                return Err("«texto» has a «{» that is never closed".into());
            };
            let nombre = &s[i + 1..i + 1 + fin];
            if Serie::de(nombre).is_none() {
                let lista: Vec<&str> = Serie::ALL.iter().map(|s| s.nombre()).collect();
                return Err(format!(
                    "«texto» asks for «{{{nombre}}}», which Helios does not measure; it has {}",
                    lista.join(", ")
                ));
            }
            i += fin + 2;
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// `#rrggbb` to a colour. Nothing else is a colour: no names, no `#rgb`, no
/// `rgba()`. One spelling is one thing for the schema to teach the model and
/// one thing for this to parse.
pub fn color(s: &str) -> Option<Rgb> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some((
        ((v >> 16) & 0xff) as u8,
        ((v >> 8) & 0xff) as u8,
        (v & 0xff) as u8,
    ))
}

/// The JSON Schema that goes in ollama's `format`, so the model's answer is a
/// scene by construction instead of JSON that has to be apologised for.
///
/// It is built here, from [`Tipo`] and [`Serie`], and not written out as a
/// string: a shape added to the painter and forgotten in the schema is a shape
/// the model is never told about, and the test below is what keeps the two in
/// step.
pub fn esquema() -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let tipos: Vec<&str> = Tipo::ALL.iter().map(|t| t.nombre()).collect();
    let series: Vec<&str> = Serie::ALL.iter().map(|s| s.nombre()).collect();
    let num = || json!({ "type": "number" });
    let col = || json!({ "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" });
    let par = || json!({ "type": "array", "minItems": 2, "maxItems": 2, "items": num() });

    // Built field by field rather than as one literal: `serde_json::json!` is
    // recursive at compile time and a schema this nested blows the macro's
    // recursion limit, which is a build error and not something a reader of
    // the schema would ever guess at.
    let mut el: Map<String, Value> = Map::new();
    el.insert("tipo".into(), json!({ "type": "string", "enum": tipos }));
    for campo in [
        "x", "y", "x2", "y2", "ancho", "alto", "diametro", "grosor", "radio", "tam", "maximo",
        "amplitud", "periodo",
    ] {
        el.insert(campo.into(), num());
    }
    el.insert(
        "alfa".into(),
        json!({ "type": "number", "minimum": 0, "maximum": 1 }),
    );
    el.insert("texto".into(), json!({ "type": "string" }));
    el.insert("color".into(), col());
    el.insert(
        "puntos".into(),
        json!({ "type": "array", "maxItems": MAX_PUNTOS, "items": par() }),
    );
    el.insert("serie".into(), json!({ "type": "string", "enum": series }));
    el.insert(
        "muestras".into(),
        json!({ "type": "integer", "minimum": 0, "maximum": MAX_MUESTRAS }),
    );
    el.insert(
        "giro".into(),
        json!({ "type": "number", "minimum": -MAX_GIRO, "maximum": MAX_GIRO }),
    );
    el.insert("centro".into(), par());
    el.insert(
        "vaiven".into(),
        json!({ "type": "string", "enum": ["x", "y"] }),
    );

    let lado = || json!({ "type": "integer", "minimum": MIN_LADO, "maximum": MAX_LADO });
    let mut raiz: Map<String, Value> = Map::new();
    raiz.insert("titulo".into(), json!({ "type": "string" }));
    raiz.insert("ancho".into(), lado());
    raiz.insert("alto".into(), lado());
    raiz.insert("fondo".into(), col());
    raiz.insert("frente".into(), col());
    raiz.insert(
        "elementos".into(),
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": MAX_ELEMENTOS,
            "items": {
                "type": "object",
                "required": ["tipo"],
                "additionalProperties": false,
                "properties": Value::Object(el)
            }
        }),
    );
    json!({
        "type": "object",
        "required": ["titulo", "ancho", "alto", "elementos"],
        "additionalProperties": false,
        "properties": Value::Object(raiz)
    })
}

#[cfg(test)]
#[path = "escena_tests.rs"]
mod tests;
