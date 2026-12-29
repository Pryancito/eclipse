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
//! - **One flat element in Rust, one object per shape in the schema.** `tipo`
//!   is a string and every other field has a default, so [`Elemento`] holds
//!   any shape; the schema, on the other hand, is an `anyOf` of one object per
//!   shape, because ollama turns `format` into a decoding grammar and a shared
//!   object with everything optional let the model lose its own fields. See
//!   [`esquema`]. [`Escena::revisar`] does the per-`tipo` checking an enum
//!   would have done at parse time.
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

use lunarbar::draw::Rgb;

/// A scene cannot be larger than this on either side (4K-ish), and no smaller
/// than a window anybody can see.
pub const MAX_LADO: u32 = 4096;
pub const MIN_LADO: u32 = 64;
/// The size of a `texto` that names none.
pub const TAM: f32 = 16.0;
/// At 60 Hz every element is redrawn 60 times a second. Eran 256, que es mas
/// de lo que un dial, una grafica y su leyenda necesitan jamas; **una escena
/// COMPUESTA POR ZONAS las suma**, y doce zonas de noventa y cinco elementos
/// se habrian quedado en un cuarto del diseño con una linea en el log. Lo que
/// acota una generacion suelta no es esto, es `maxItems` del esquema, que sale
/// de lo que cabe en la ventana (`ollama::elementos_que_caben`).
pub const MAX_ELEMENTOS: usize = 1024;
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

/// How long a field's name, or what it holds, may be.
pub const MAX_NOMBRE: usize = 32;
/// How much a field can hold at once. Wide enough for any sum a person types
/// into the calculator the model composes, short enough that no press can grow
/// a scene without bound.
pub const MAX_CAMPO: usize = 64;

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

    /// The three names a scene may write for this series: the reading now,
    /// and the highest and lowest of the window Helios keeps.
    pub fn huecos(self) -> [String; 3] {
        [
            self.nombre().to_string(),
            format!("{}_max", self.nombre()),
            format!("{}_min", self.nombre()),
        ]
    }

    /// What a bar's `maximo` defaults to when the scene leaves it out: the
    /// natural full scale of the series, not a guess.
    /// What one of its numbers MEANS, for the instruction given to the model.
    ///
    /// Without this the model writes the hole into a label of its own
    /// invention: on 27-dic it composed «MEM: {mem} MB» and Helios filled it
    /// with a percentage, so the window said «MEM: 38 MB» on a machine using
    /// 38 % of its RAM. The number was right and the scene lied, which is
    /// worse than a wrong number because nothing about it looks wrong.
    pub fn unidad(self) -> &'static str {
        match self {
            Serie::Fps => "frames per second",
            Serie::Ms => "milliseconds, how long a frame took",
            Serie::T => "seconds since the window opened",
            Serie::Cpu => "PER CENT of the processor in use, 0 to 100",
            Serie::Mem => "PER CENT of the memory in use, 0 to 100 -- NOT megabytes",
        }
    }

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

/// Which of a series' three readings a hole asks for.
///
/// An fps meter wants the highest and the lowest of the run as much as the
/// one of this instant; with only `{fps}` to name, the model wrote it three
/// times and the window said the same number under «Maximo» and «Minimo».
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lectura {
    Ahora,
    Maximo,
    Minimo,
}

/// The series and the reading a `{...}` hole names, or `None` if it names no
/// measurement Helios takes.
pub fn hueco(nombre: &str) -> Option<(Serie, Lectura)> {
    if let Some(s) = Serie::de(nombre) {
        return Some((s, Lectura::Ahora));
    }
    let (raiz, cual) = match nombre.rsplit_once('_') {
        Some((r, "max")) => (r, Lectura::Maximo),
        Some((r, "min")) => (r, Lectura::Minimo),
        _ => return None,
    };
    Serie::de(raiz).map(|s| (s, cual))
}

/// Every hole a scene may write, for the schema and for the instruction.
pub fn huecos_todos() -> Vec<String> {
    Serie::ALL.iter().flat_map(|s| s.huecos()).collect()
}

/// The shapes a scene is built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tipo {
    Texto,
    /// A display: the text that shows what a field holds.
    ///
    /// Same reason as [`Tipo::Boton`], and the same lesson twice in one day.
    /// A field used to be «a `texto` that happens to carry a `nombre`», and
    /// on 27-dic the model wrote the display of its calculator without one --
    /// so the scene had no field, and all seventeen keys «lost their accion»
    /// in a row. With a shape of its own the schema makes «nombre» required,
    /// and the grammar will not let it be forgotten.
    Campo,
    /// A key: a filled box with its label inside it, as one shape.
    ///
    /// Everything it does could be done with a `rect` and a `texto` on top,
    /// and on 27-dic the model did exactly that -- for the box, and then it
    /// did not write the labels at all, so Moebius got sixteen blank keys. A
    /// key whose label is part of it CANNOT come out blank: the schema makes
    /// «texto» required, so the grammar will not let the model leave it out.
    /// It is also half the elements for the same calculator.
    Boton,
    /// A clock that can be started: a display whose value is TIME.
    ///
    /// Moebius' list for Helios opens with «memoria y tiempo», and time was
    /// the half a scene could not reach at all. A field holds what somebody
    /// typed; the seconds a stopwatch counts go up with nobody touching it,
    /// so they are not a `campo` with a number in it. A shape of its own also
    /// means the schema can make «nombre» required, as it does for a display:
    /// a clock with no name would be a clock nothing can start.
    Reloj,
    /// A list: the names in a folder, or the lines of a file.
    ///
    /// **Lo pidio Moebius (28-dic)**: notas y listas que estan en el disco. The
    /// scene says WHICH file in `de` and Helios reads it -- the model never
    /// sees what is inside, it only says where to look.
    Lista,
    /// A game: a board whose RULES Helios brings.
    ///
    /// **Lo pidio Moebius (28-dic)**: «juegos sencillos». And it is the same
    /// decision as the measurements: the scene NAMES a game and the rules are
    /// Helios'. Whose turn it is, what three in a line is, how many mines a
    /// square touches -- none of that is a drawing, and a model writing it
    /// would write it wrong one time in three. The model decides where the
    /// board goes, how big, what colour and what it says around it, which is
    /// what it is good at, and the inside works the same every time.
    Juego,
    /// A trace of the numbers ANOTHER WINDOW is sending.
    ///
    /// **Lo pidio Moebius (28-dic)**: «ventanas que se hablan». A `grafica`
    /// draws a measurement of Helios' own, by name; this draws whatever comes
    /// down a channel. Two shapes and not one flag on `grafica`, so the schema
    /// stays total: a graph cannot come out without its series and a trace
    /// cannot come out without its channel, and the grammar is what makes both
    /// impossible to forget.
    Traza,
    /// A box to WRITE in, with the keyboard.
    ///
    /// Los controles los pidio Moebius el 29-dic, «formas de WinUI con nuestro
    /// estilo tecno»: el modelo nombra el control y Helios pone el aspecto, el
    /// raton y el teclado (ver [`crate::controles`]). Un `campo` es una
    /// pantalla, que solo se llena pulsando teclas dibujadas, y por eso una
    /// lista de la compra salia sin sitio donde escribir.
    Entrada,
    /// A switch: on or off, with its label beside it.
    Interruptor,
    /// A tick box with its label beside it.
    Casilla,
    /// A value between two others, dragged along a rail.
    Deslizador,
    /// The titles of some «pestanas», in a row. Nobody writes one: it is what
    /// [`crate::cajas`] makes of the box when it gives it a place.
    Tira,
    /// A function drawn over its own axes, `sin(x + t)`: the model writes the
    /// formula and Helios works out every point (ver [`crate::formula`]).
    Formula,
    /// A curve given by two formulas, one for each axis, that a point runs
    /// along: hearts, spirals, orbits.
    Curva,
    /// A path, as the `d` of an SVG one (ver [`crate::trazo`]).
    Trazo,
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
        Tipo::Campo,
        Tipo::Boton,
        Tipo::Reloj,
        Tipo::Lista,
        Tipo::Juego,
        Tipo::Traza,
        Tipo::Entrada,
        Tipo::Interruptor,
        Tipo::Casilla,
        Tipo::Deslizador,
        Tipo::Tira,
        Tipo::Formula,
        Tipo::Curva,
        Tipo::Trazo,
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
            Tipo::Campo => "campo",
            Tipo::Boton => "boton",
            Tipo::Reloj => "reloj",
            Tipo::Lista => "lista",
            Tipo::Juego => "juego",
            Tipo::Traza => "traza",
            Tipo::Entrada => "entrada",
            Tipo::Interruptor => "interruptor",
            Tipo::Casilla => "casilla",
            Tipo::Deslizador => "deslizador",
            Tipo::Tira => "tira",
            Tipo::Formula => "formula",
            Tipo::Curva => "curva",
            Tipo::Trazo => "trazo",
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

    /// The fields this shape cannot be drawn without -- the ones
    /// `revisar_elemento` refuses it for -- in the order a person writes them.
    ///
    /// **The order is part of the contract**: see `esquema()`.
    pub fn obligatorios(self) -> &'static [&'static str] {
        match self {
            Tipo::Texto => &["x", "y", "texto"],
            // A display has a SIZE, and it is required for the same reason
            // «texto» is required on a «boton»: on 27-dic the model wrote one
            // without a «tam» and Helios drew the value in the default size,
            // sixteen pixels in the top-left corner of a window 400 across.
            // With a box, the value is drawn as large as fits it, so a
            // display is the size the model drew, not the size it forgot.
            //
            // «texto» is what it STARTS as, which is why it comes after the
            // name: first what the field is called, then what is in it.
            Tipo::Campo => &["x", "y", "ancho", "alto", "nombre", "texto"],
            // «radio» and «color» are required because left optional they are
            // left OUT: on 28-dic a gemma4 told to colour its keys by kind
            // wrote seventeen of them with no colour at all.
            Tipo::Boton => &["x", "y", "ancho", "alto", "texto", "radio", "color"],
            // No «texto»: a clock starts at zero, and what it shows is
            // written by Helios, not chosen by the model.
            Tipo::Reloj => &["x", "y", "ancho", "alto", "nombre"],
            // «de» is NOT required: while it was, a gemma4 asked for a
            // shopping list invented a file that did not exist (29-dic). A
            // list with no file is one that is filled in the window.
            Tipo::Lista => &["x", "y", "ancho", "alto", "nombre"],
            Tipo::Entrada | Tipo::Interruptor | Tipo::Casilla | Tipo::Tira => {
                &["x", "y", "ancho", "alto", "nombre", "texto"]
            }
            Tipo::Deslizador => &["x", "y", "ancho", "alto", "nombre", "minimo", "maximo"],
            // «juego» goes last of the required ones, like «de» on a list:
            // first the box and what it is called, then WHICH game it is. The
            // name is required for the same reason a clock's is -- it is the
            // placeholder the score is written into, and a key that starts
            // another round has to be able to aim at it.
            Tipo::Juego => &["x", "y", "ancho", "alto", "nombre", "juego"],
            // «canal» last, like «serie» on a graph: it is what the box
            // SHOWS, and it is decided after the box.
            Tipo::Traza => &["x", "y", "ancho", "alto", "canal"],
            // The scale is required: worked out from the values, a slider that
            // makes the wave taller would only move the numbers on the side.
            Tipo::Formula => &[
                "x", "y", "ancho", "alto", "formula", "desde", "hasta", "abajo", "arriba",
            ],
            // «grosor» is required on these two because 0 means something: it
            // is how they are filled.
            Tipo::Curva => &[
                "x",
                "y",
                "ancho",
                "alto",
                "formula_x",
                "formula_y",
                "vueltas",
                "grosor",
                "color",
            ],
            Tipo::Trazo => &["camino", "grosor", "color"],
            Tipo::Rect | Tipo::Marco => &["x", "y", "ancho", "alto"],
            Tipo::Disco | Tipo::Anillo => &["x", "y", "diametro"],
            Tipo::Linea => &["x", "y", "x2", "y2"],
            Tipo::Poligono => &["puntos"],
            Tipo::Barra | Tipo::Grafica => &["x", "y", "ancho", "alto", "serie"],
        }
    }

    /// The fields this shape may also use, in the order it may write them.
    /// Each has a sane default, so leaving one out costs nothing.
    pub fn opcionales(self) -> &'static [&'static str] {
        // Every shape ends with the same tail: colour, then the two ways of
        // moving. Putting it last everywhere means the model never has to
        // guess where the common fields went.
        const COLA: &[&str] = &[
            "color", "alfa", "giro", "centro", "vaiven", "amplitud", "periodo",
        ];
        // `concat` would be nicer, but these are `const` slices and this runs
        // once per request; a static table per shape is simpler to read.
        match self {
            Tipo::Texto => &[
                "tam", "color", "alfa", "giro", "centro", "vaiven", "amplitud", "periodo",
            ],
            // No movement at all: a key is to be pressed, and a press lands
            // where the key is drawn.
            Tipo::Boton => &["tam", "alfa"],
            // «canal» on a display is what makes two windows talk: what the
            // field holds goes out on it, and what comes in on it goes into
            // the field. Last, because it is decided after the display is.
            Tipo::Campo => &["tam", "color", "alfa", "canal"],
            Tipo::Reloj | Tipo::Juego | Tipo::Entrada | Tipo::Tira => &["tam", "color", "alfa"],
            Tipo::Lista => &["de", "tam", "color", "alfa"],
            // «valor» is where it starts: «si» on a switch, a number on a
            // slider.
            Tipo::Interruptor | Tipo::Casilla | Tipo::Deslizador => &["valor", "color", "alfa"],
            Tipo::Traza => &["maximo", "muestras", "grosor", "radio", "color", "alfa"],
            Tipo::Formula => &["grosor", "color", "alfa"],
            Tipo::Curva | Tipo::Trazo => {
                &["alfa", "giro", "centro", "vaiven", "amplitud", "periodo"]
            }
            Tipo::Rect => &[
                "radio", "color", "alfa", "giro", "centro", "vaiven", "amplitud", "periodo",
            ],
            Tipo::Marco => &[
                "grosor", "radio", "color", "alfa", "giro", "centro", "vaiven", "amplitud",
                "periodo",
            ],
            Tipo::Disco | Tipo::Poligono => COLA,
            Tipo::Anillo | Tipo::Linea => &[
                "grosor", "color", "alfa", "giro", "centro", "vaiven", "amplitud", "periodo",
            ],
            Tipo::Barra => &[
                "maximo", "radio", "color", "alfa", "giro", "centro", "vaiven", "amplitud",
                "periodo",
            ],
            Tipo::Grafica => &[
                "maximo", "muestras", "grosor", "radio", "color", "alfa", "giro", "centro",
                "vaiven", "amplitud", "periodo",
            ],
        }
    }

    /// The fields that make a shape a control, last of all because they are
    /// the last thing decided about it: what it is called and what pressing it
    /// does.
    ///
    /// A `barra` or a `grafica` is a reading, not a button, and a `linea` is
    /// too thin to hit, so none of the three carries them.
    pub fn control(self) -> &'static [&'static str] {
        // «de» last of all: it is the file a «guarda» writes to, and it is the
        // last thing decided about a key that saves.
        const CONTROL: &[&str] = &["nombre", "accion", "destino", "valor", "de"];
        match self {
            // A «campo» already has its «nombre», and it is read, not pressed.
            Tipo::Barra
            | Tipo::Grafica
            | Tipo::Linea
            | Tipo::Campo
            | Tipo::Reloj
            | Tipo::Lista
            // A game is pressed, but what a press does is the game's own
            // business: there is no «accion» that could describe playing a
            // square, and a «borra» aimed AT it from a key starts another
            // round.
            | Tipo::Juego
            // Una traza es una lectura, como una grafica.
            | Tipo::Traza
            | Tipo::Formula
            | Tipo::Curva
            | Tipo::Trazo
            // Lo que hacen al tocarlos lo pone Helios.
            | Tipo::Entrada
            | Tipo::Interruptor
            | Tipo::Casilla
            | Tipo::Deslizador
            | Tipo::Tira => &[],
            // A key is never a field -- a field is a «texto» -- so it is not
            // offered a «nombre» it could do nothing with.
            Tipo::Boton => &CONTROL[1..],
            _ => CONTROL,
        }
    }

    /// Every field this shape may write, `tipo` first: exactly what its own
    /// object in the schema holds, in its own order.
    pub fn campos(self) -> Vec<&'static str> {
        let mut v = vec!["tipo"];
        v.extend_from_slice(self.obligatorios());
        v.extend_from_slice(self.opcionales());
        v.extend_from_slice(self.control());
        v
    }
}

/// The number in a `suma`'s `valor`, or `None` if it is not one.
///
/// A plain decimal, nothing else: a step is `1`, `-1` or `0.5`, and anything
/// that needs working out is what `calcula` is for. A comma is read as a
/// decimal point, because that is how the step gets written in Spanish.
pub fn paso_de(valor: &str) -> Option<f64> {
    let v: f64 = valor.trim().replace(',', ".").parse().ok()?;
    v.is_finite().then_some(v)
}

/// What pressing an element does.
///
/// A CLOSED list, like the shapes: the model names one of these and Helios
/// runs it. Nothing the model writes is ever compiled, interpreted or
/// executed -- a scene that can be pressed is still only data, and this is the
/// whole of what a press can do.
///
/// Every action works on one named field, `destino`, which is the `nombre` of
/// a `texto` in the same scene. That `texto` shows what the field holds
/// instead of its own `texto`, which is the field's starting value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Accion {
    /// Append `valor` to the field.
    Escribe,
    /// Put the field back to the value the scene gave it.
    Borra,
    /// Drop the field's last character; emptied, it goes back to its start.
    Retrocede,
    /// Read the field as arithmetic and replace it with the result.
    Calcula,
    /// Read the field as a number, add `valor` to it, and leave the sum there.
    ///
    /// A counter is the smallest thing a window can remember, and it was out
    /// of reach: `escribe` only ever appends, so «+1» on a tally of 9 made
    /// «91». `valor` carries the step, and it may be negative.
    Suma,
    /// Turn `valor` on the field on and off.
    ///
    /// What a tick box is: the field holds `valor` or it holds nothing, and
    /// pressing changes which. One line per task and a key beside it is a
    /// list that can be worked, which `escribe` could only ever fill in.
    Alterna,
    /// Start the clock in `destino`, or stop it if it is running.
    ///
    /// The one action whose field goes on changing with nobody pressing
    /// anything, which is what makes it time rather than memory.
    Cuenta,
    /// Read the `lista` called `destino` again.
    ///
    /// A file changes with nobody touching the window, and a window showing
    /// what a folder held an hour ago is a window that lies. Rereading on a
    /// timer would be a window polling the disk for ever; a key says when.
    Relee,
    /// Write what the field `destino` holds into the file `de`.
    ///
    /// **Sobrescribir pregunta primero** (ver `crate::archivos`): crear un
    /// fichero nuevo no se lleva nada por delante, y pisar uno que ya esta si.
    /// Quien pregunta es la ventana, no esto.
    Guarda,
    /// Put what an `entrada` holds at the end of the `lista` in `destino`, and
    /// empty the `entrada` for the next one.
    Anade,
    /// Take the ticked lines off the `lista` in `destino`.
    Quita,
}

impl Accion {
    pub const ALL: [Accion; 11] = [
        Accion::Escribe,
        Accion::Borra,
        Accion::Retrocede,
        Accion::Calcula,
        Accion::Suma,
        Accion::Alterna,
        Accion::Cuenta,
        Accion::Relee,
        Accion::Guarda,
        Accion::Anade,
        Accion::Quita,
    ];

    pub fn nombre(self) -> &'static str {
        match self {
            Accion::Escribe => "escribe",
            Accion::Borra => "borra",
            Accion::Retrocede => "retrocede",
            Accion::Calcula => "calcula",
            Accion::Suma => "suma",
            Accion::Alterna => "alterna",
            Accion::Cuenta => "cuenta",
            Accion::Relee => "relee",
            Accion::Guarda => "guarda",
            Accion::Anade => "anade",
            Accion::Quita => "quita",
        }
    }

    pub fn de(nombre: &str) -> Option<Accion> {
        Accion::ALL.into_iter().find(|a| a.nombre() == nombre)
    }

    /// Las que apuntan a una lista y no a un campo.
    pub fn es_de_lista(self) -> bool {
        matches!(self, Accion::Relee | Accion::Anade | Accion::Quita)
    }

    /// What it does, for the instruction the model is given.
    pub fn que_hace(self) -> &'static str {
        match self {
            Accion::Escribe => "adds «valor» to the end of «destino»",
            Accion::Borra => "puts «destino» back to what it started as",
            Accion::Retrocede => "takes one character off the end of «destino»",
            Accion::Calcula => "works out the sum in «destino» and leaves the result there",
            Accion::Suma => {
                "adds the number in «valor» to the number in «destino» («valor» may be \
                 negative, like «-1»), which is how a counter counts; a «+» key that \
                 goes into a sum is an «escribe»"
            }
            Accion::Alterna => {
                "turns «valor» on «destino» on and off, which is how a tick box ticks"
            }
            Accion::Cuenta => {
                "starts the «reloj» called «destino», or stops it if it is already running"
            }
            Accion::Relee => "reads the «lista» called «destino» again, in case the file changed",
            Accion::Guarda => {
                "writes what the field «destino» holds into the file «de» (overwriting one \
                 that is already there asks first)"
            }
            Accion::Anade => {
                "puts what is written in the «entrada» named in «valor» at the end of the \
                 «lista» called «destino», and empties the «entrada»"
            }
            Accion::Quita => "takes the ticked lines off the «lista» called «destino»",
        }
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
    /// Names this element, so an «accion» can aim at it. On a `texto` it also
    /// makes it a FIELD: it shows what the field holds, and its own `texto` is
    /// what the field starts out as.
    pub nombre: String,
    /// One of [`Accion`]. Empty for a shape that does nothing when pressed.
    pub accion: String,
    /// The `nombre` of the field the action works on.
    pub destino: String,
    /// What `escribe` adds. A number is taken as what it says.
    #[serde(deserialize_with = "lo_que_diga")]
    pub valor: String,
    /// `lista`: which file or folder it shows, absolute or hanging off
    /// Helios' own folder (see `crate::archivos`).
    #[serde(default)]
    pub de: String,
    /// `juego`: which game, by name (see `crate::juego::Cual`).
    #[serde(default)]
    pub juego: String,
    /// `campo`, `traza`: the channel this element talks on (see
    /// `crate::canal`). Empty for an element that talks to nobody.
    #[serde(default)]
    pub canal: String,
    /// `rejilla`: how many cells a row has. See [`crate::cajas`].
    #[serde(skip_serializing_if = "es_cero")]
    pub columnas: u32,
    /// Inside a `rejilla`, how many cells this takes; inside a `fila`, its
    /// share of the width.
    #[serde(skip_serializing_if = "es_cero")]
    pub ocupa: u32,
    /// `fila`, `columna`, `rejilla`: pixels between one child and the next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hueco: Option<f32>,
    /// `fila`, `columna`, `rejilla`: pixels around the children.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margen: Option<f32>,
    /// `deslizador`: the value at its left end; `maximo` is the right one.
    #[serde(skip_serializing_if = "es_nada")]
    pub minimo: f32,
    /// `formula`: what is drawn, a function of «x» and «t». Several go apart
    /// with «;».
    #[serde(skip_serializing_if = "String::is_empty")]
    pub formula: String,
    /// `formula`: the values of «x» at the left and at the right of the box,
    /// and those of the function at the bottom and at the top.
    #[serde(skip_serializing_if = "es_nada")]
    pub desde: f32,
    #[serde(skip_serializing_if = "es_nada")]
    pub hasta: f32,
    #[serde(skip_serializing_if = "es_nada")]
    pub abajo: f32,
    #[serde(skip_serializing_if = "es_nada")]
    pub arriba: f32,
    /// `curva`: where the point is, in «u» and «t», and how many turns of 2π
    /// «u» gives.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub formula_x: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub formula_y: String,
    #[serde(skip_serializing_if = "es_nada")]
    pub vueltas: f32,
    /// `trazo`: the `d` of an SVG path.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub camino: String,
    /// `formula`: whether it has its axes drawn. Written by [`crate::trazo`],
    /// never by the model: one among the things of a window is a graph, and one
    /// in a drawing is part of the drawing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ejes: bool,
    /// Which page this belongs to: the `nombre` of some «pestanas» and the
    /// title of the one it is in. Empty for what is always in view. Written by
    /// [`crate::cajas`], never by the model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pagina: Vec<String>,
    /// What a box holds, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hijos: Vec<Elemento>,
    /// Which leaf of the tree this was before it was given a place. Only while
    /// the scene is in memory: it is how a click on the window finds what the
    /// model wrote.
    #[serde(skip)]
    pub hoja: Option<usize>,
}

/// Una cadena, venga como cadena o como numero: ver [`campo_de`].
fn lo_que_diga<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => s,
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => (if b { SI } else { NO }).into(),
        v => v.to_string(),
    })
}

fn es_cero(n: &u32) -> bool {
    *n == 0
}

fn es_nada(n: &f32) -> bool {
    *n == 0.0
}

/// Lo que guarda un interruptor encendido, y lo que guarda apagado. Es lo que
/// pone su hueco en un texto.
pub const SI: &str = "si";
pub const NO: &str = "no";

impl Elemento {
    /// The shape this element is, as a type.
    pub fn clase(&self) -> Option<Tipo> {
        Tipo::de(&self.tipo)
    }

    /// The size this `texto` is drawn at. **One that names none still has
    /// one**, and what measures the scene has to know it: counted as zero, a
    /// title with no «tam» took up nothing and the canvas was cut around it.
    pub fn letra(&self) -> f32 {
        if self.tam == 0.0 {
            TAM
        } else {
            self.tam.clamp(MIN_TAM, MAX_TAM)
        }
    }

    /// Which series this element reads, if any.
    pub fn serie(&self) -> Option<Serie> {
        Serie::de(&self.serie)
    }

    /// What pressing this element does, if anything.
    pub fn accion(&self) -> Option<Accion> {
        Accion::de(&self.accion)
    }

    /// Mover este elemento `dx`, `dy` pixeles.
    ///
    /// **Todo lo que es una coordenada se mueve, y nada mas.** Un `ancho`, un
    /// `grosor` o un `radio` son medidas, no sitios: moverlos estiraria la
    /// forma en vez de llevarla. `centro` tambien es un sitio, y un giro
    /// alrededor de un punto que no se movio sacaria la forma de su zona.
    pub fn mueve(&mut self, dx: f32, dy: f32) {
        // Un trazo sin caja todavia lleva el sitio dentro.
        if self.clase() == Some(Tipo::Trazo) && self.ancho <= 0.0 {
            self.camino = crate::trazo::mueve(&self.camino, dx, dy);
        } else {
            self.x += dx;
            self.y += dy;
        }
        // `x2`/`y2` solo son un sitio en una linea; en lo demas son cero y
        // moverlos los convertiria en un punto que nadie puso.
        if self.clase() == Some(Tipo::Linea) {
            self.x2 += dx;
            self.y2 += dy;
        }
        for p in &mut self.puntos {
            p[0] += dx;
            p[1] += dy;
        }
        if let Some(c) = &mut self.centro {
            c[0] += dx;
            c[1] += dy;
        }
    }

    /// El rectangulo que ocupa este elemento quieto, o `None` si no dibuja
    /// nada que tenga sitio.
    pub fn caja(&self) -> Option<(f32, f32, f32, f32)> {
        let medio = self.grosor.max(0.0) / 2.0;
        match self.clase()? {
            // La «y» de un texto es su LINEA BASE, como en SVG: sube `tam` y
            // baja lo que cuelgan la «g» y la «p».
            Tipo::Texto => {
                let tam = self.letra();
                let ancho = self.texto.chars().count() as f32 * tam * lunarbar::draw::TEXT_ADVANCE;
                Some((self.x, self.y - tam, self.x + ancho, self.y + tam * 0.25))
            }
            Tipo::Campo
            | Tipo::Reloj
            | Tipo::Lista
            | Tipo::Juego
            | Tipo::Traza
            | Tipo::Entrada
            | Tipo::Interruptor
            | Tipo::Casilla
            | Tipo::Deslizador
            | Tipo::Tira
            | Tipo::Boton
            | Tipo::Formula
            | Tipo::Curva
            | Tipo::Trazo
            | Tipo::Rect
            | Tipo::Barra
            | Tipo::Grafica => Some((self.x, self.y, self.x + self.ancho, self.y + self.alto)),
            // Un trazo se pinta CENTRADO en su linea, asi que asoma medio
            // grosor por fuera.
            Tipo::Marco => Some((
                self.x - medio,
                self.y - medio,
                self.x + self.ancho + medio,
                self.y + self.alto + medio,
            )),
            Tipo::Disco => Some((
                self.x,
                self.y,
                self.x + self.diametro,
                self.y + self.diametro,
            )),
            Tipo::Anillo => Some((
                self.x - medio,
                self.y - medio,
                self.x + self.diametro + medio,
                self.y + self.diametro + medio,
            )),
            Tipo::Linea => Some((
                self.x.min(self.x2) - medio,
                self.y.min(self.y2) - medio,
                self.x.max(self.x2) + medio,
                self.y.max(self.y2) + medio,
            )),
            Tipo::Poligono => {
                let p = self.puntos.first()?;
                let mut c = (p[0], p[1], p[0], p[1]);
                for q in &self.puntos {
                    c = (c.0.min(q[0]), c.1.min(q[1]), c.2.max(q[0]), c.3.max(q[1]));
                }
                Some(c)
            }
        }
    }

    /// Whether this element is a field: a `campo`, or a `texto` that carries a
    /// `nombre`, which is what a field was before `campo` existed and what
    /// every scene already in the cache still uses.
    pub fn es_campo(&self) -> bool {
        match self.clase() {
            Some(Tipo::Campo) | Some(Tipo::Reloj) => true,
            Some(Tipo::Texto) => !self.nombre.is_empty(),
            _ => self.es_control(),
        }
    }

    /// Si es uno de los controles que se tocan solos, sin «accion».
    pub fn es_control(&self) -> bool {
        matches!(
            self.clase(),
            Some(Tipo::Entrada | Tipo::Interruptor | Tipo::Casilla | Tipo::Deslizador | Tipo::Tira)
        )
    }

    /// Lo que un campo guarda al abrir la ventana.
    pub fn inicio(&self) -> String {
        match self.clase() {
            // Su «texto» es la pista gris de cuando esta vacia.
            Some(Tipo::Entrada) => String::new(),
            Some(Tipo::Interruptor | Tipo::Casilla) => {
                let v = self.valor.trim().to_lowercase();
                let no = ["", NO, "0", "off", "false", "apagado"].contains(&v.as_str());
                if no { NO } else { SI }.into()
            }
            Some(Tipo::Deslizador) => {
                let v = paso_de(&self.valor).unwrap_or(f64::from(self.minimo));
                self.en_su_paso(v as f32)
            }
            Some(Tipo::Tira) => self.titulos().next().unwrap_or("").to_string(),
            _ => self.texto.clone(),
        }
    }

    /// Los titulos de una tira de pestañas.
    pub fn titulos(&self) -> impl Iterator<Item = &str> {
        self.texto.split('\n')
    }

    /// Un valor de este deslizador, dentro de sus dos extremos y en numeros
    /// redondos: de uno en uno si hay sitio, y si no en centesimas del total.
    pub fn en_su_paso(&self, v: f32) -> String {
        let largo = self.maximo - self.minimo;
        let paso = if largo >= 10.0 { 1.0 } else { largo / 100.0 };
        let v = v.clamp(self.minimo, self.maximo.max(self.minimo));
        let v = self.minimo + ((v - self.minimo) / paso.max(f32::MIN_POSITIVE)).round() * paso;
        let v = format!("{v:.2}");
        v.trim_end_matches('0').trim_end_matches('.').to_string()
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
    /// El tamaño del lienzo. **Con `default`** porque el modelo los escribe
    /// los ULTIMOS (son el resumen de lo que dibujo), asi que son lo primero
    /// que falta cuando una respuesta se corta: sin esto, una escena rescatada
    /// no se podria ni leer. `sanear` los mide a partir de lo dibujado.
    #[serde(default)]
    pub ancho: u32,
    #[serde(default)]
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

    /// Quitar los «texto» que repiten el rotulo de un boton que esta debajo.
    ///
    /// **Un `boton` YA PINTA su rotulo dentro.** El modelo escribe de todas
    /// formas un «texto» delante de cada tecla con la misma palabra y en el
    /// mismo sitio, porque asi se hace con un rectangulo pelado: en la foto de
    /// Moebius del 27-dic, casi cada tecla de la calculadora cientifica iba
    /// por duplicado. **Son el doble de elementos y el doble de fichas por la
    /// misma escena**, y es lo que la hizo pasarse de la ventana.
    ///
    /// Se quita solo lo que es seguro: mismo texto, y el punto del texto
    /// dentro del boton. Un rotulo que dice otra cosa, o que esta al lado y no
    /// encima, se queda: pintar de menos es peor que pintar dos veces.
    fn quita_los_rotulos_repetidos(&mut self) -> Vec<String> {
        let botones: Vec<(f32, f32, f32, f32, String)> = self
            .elementos
            .iter()
            .filter(|e| e.clase() == Some(Tipo::Boton))
            .map(|e| (e.x, e.y, e.ancho, e.alto, e.texto.trim().to_string()))
            .collect();
        if botones.is_empty() {
            return Vec::new();
        }
        let antes = self.elementos.len();
        self.elementos.retain(|e| {
            if e.clase() != Some(Tipo::Texto) || !e.nombre.is_empty() {
                return true;
            }
            let suyo = e.texto.trim();
            !botones.iter().any(|(bx, by, bw, bh, bt)| {
                bt == suyo
                    && e.x >= *bx
                    && e.x <= bx + bw
                    && e.y >= *by
                    && e.y <= by + bh + e.tam.max(0.0)
            })
        });
        let fuera = antes - self.elementos.len();
        if fuera == 0 {
            return Vec::new();
        }
        vec![format!(
            "{fuera} labels repeated what a «boton» under them already draws"
        )]
    }

    /// Make the scene drawable, and say what that took.
    /// **Esta escena con UN elemento cambiado**, el que se señalo.
    ///
    /// Lo pidio Moebius el 28-dic: arreglar señalando. El modelo escribe un
    /// elemento suelto (ver [`esquema_de_un_elemento`]) y quien junta la escena
    /// es Helios, no el modelo: los demas elementos no pasan por sus manos, asi
    /// que **no pueden moverse**. Es lo mismo que hace `plano::junta` con las
    /// zonas.
    ///
    /// Se sanea y se revisa lo que sale, porque un elemento valido puede dejar
    /// una escena que no lo sea (un control que apunte a un campo que acaba de
    /// dejar de existir), y entonces se devuelve el fallo: quien llama se queda
    /// con la escena de antes, que es lo que estaba en pantalla.
    pub fn retocada(&self, cual: usize, nuevo: Elemento) -> Result<(Escena, Vec<String>), String> {
        if cual >= self.elementos.len() {
            return Err(format!(
                "element {cual} does not exist: the scene has {}",
                self.elementos.len()
            ));
        }
        let mut es = self.clone();
        // **Cambiar una cosa no le cambia el nombre**: es por donde la buscan
        // las teclas, los huecos y la memoria, y el modelo, que solo ve el
        // elemento que se le pide, lo traduce o lo olvida.
        let mut nuevo = nuevo;
        let viejo = &self.elementos[cual];
        if !viejo.nombre.is_empty() && nuevo.clase() == viejo.clase() {
            nuevo.nombre.clone_from(&viejo.nombre);
        }
        es.elementos[cual] = nuevo;
        let dicho = es.sanear();
        es.revisar()?;
        // Sanear salva lo que puede quitando lo que no: aqui lo que no se toco
        // tiene que seguir entero, o lo que se pierde es la calculadora por
        // cambiarle el color a su pantalla.
        let entera = es.elementos.len() == self.elementos.len()
            && (self.elementos.iter().zip(&es.elementos).enumerate())
                .all(|(i, (a, b))| i == cual || (a.accion == b.accion && a.destino == b.destino));
        if !entera {
            return Err("the change breaks other parts of the scene".into());
        }
        Ok((es, dicho))
    }

    /// Lo mismo cuando la escena son cajas: `cual` es la hoja, y lo que
    /// vuelve es el JSON de la escena con sus cajas, para poder seguir
    /// cambiandola.
    pub fn retocada_en_su_caja(&self, cual: usize, mut nuevo: Elemento) -> Result<String, String> {
        let mut es = self.clone();
        let vieja = crate::cajas::hoja_mut(&mut es.elementos, cual)
            .ok_or_else(|| format!("there is no part {cual}"))?;
        if !vieja.nombre.is_empty() && nuevo.clase() == vieja.clase() {
            nuevo.nombre.clone_from(&vieja.nombre);
        }
        *vieja = nuevo;
        let json = serde_json::to_string(&es).map_err(|e| e.to_string())?;
        Escena::leer_tolerante(&json)?;
        // Lo que no se toco tiene que seguir entero, como en [`Self::retocada`].
        let hace = |els: &[Elemento]| -> Vec<(String, String)> {
            crate::cajas::hojas(els)
                .into_iter()
                .map(|h| (h.accion, h.destino))
                .collect()
        };
        let (antes, ahora) = (
            hace(&self.elementos),
            hace(&Escena::arbol(&json).map_or_else(Vec::new, |a| a.elementos)),
        );
        let entera = antes.len() == ahora.len()
            && (antes.iter().zip(&ahora).enumerate()).all(|(i, (a, b))| i == cual || a == b);
        if !entera {
            return Err("the change breaks other parts of the scene".into());
        }
        Ok(json)
    }

    pub fn sanear(&mut self) -> Vec<String> {
        if !crate::cajas::hay(&self.elementos) {
            crate::trazo::a_su_sitio(&mut self.elementos, true);
            return self.sanea(true);
        }
        let (arbol, dicho) = self.sanea_el_arbol();
        *self = crate::cajas::coloca(&arbol, crate::cajas::Medida::Suya);
        dicho
    }

    /// Una escena de cajas, saneada **y todavia sin colocar**: es lo que se le
    /// vuelve a enseñar al modelo y lo que se coloca otra vez cuando la
    /// ventana cambia de tamaño. `None` si no tiene cajas.
    pub fn arbol(json: &str) -> Option<Escena> {
        let mut es: Escena = serde_json::from_str(json).ok()?;
        crate::cajas::hay(&es.elementos).then(|| es.sanea_el_arbol().0)
    }

    /// Las hojas se sanean como una escena corriente **antes** de colocar: una
    /// tecla repetida que se quitara despues dejaria su hueco en la rejilla.
    fn sanea_el_arbol(&mut self) -> (Escena, Vec<String>) {
        let mut arbol = std::mem::take(&mut self.elementos);
        crate::trazo::a_su_sitio(&mut arbol, false);
        let mut subida = crate::cajas::completa_los_teclados(&mut arbol);
        subida.extend(crate::cajas::la_pantalla_de_un_teclado(&mut arbol));
        subida.extend(crate::cajas::nombra_las_pestanas(&mut arbol));
        self.elementos = crate::cajas::hojas(&arbol);
        let mut dicho = self.sanea(false);
        dicho.extend(subida);
        let elementos = crate::cajas::poda(arbol, &self.elementos);
        let es = Escena {
            elementos,
            ..self.clone()
        };
        (es, dicho)
    }

    /// `sueltos` es si las formas traen sus coordenadas: las de un arbol no
    /// las tienen todavia y no hay nada que cuadrarles.
    fn sanea(&mut self, sueltos: bool) -> Vec<String> {
        let mut dicho = Vec::new();
        if self.titulo.trim().is_empty() {
            self.titulo = "Helios".into();
            dicho.push("it had no «titulo»".into());
        }
        if self.titulo.chars().count() > 120 {
            self.titulo = self.titulo.chars().take(120).collect();
            dicho.push("its «titulo» was cut to 120 characters".into());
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
        dicho.extend(self.que_se_lea());
        if self.elementos.len() > MAX_ELEMENTOS {
            dicho.push(format!(
                "it had {} elements and keeps the first {MAX_ELEMENTOS}",
                self.elementos.len()
            ));
            self.elementos.truncate(MAX_ELEMENTOS);
        }
        if sueltos {
            dicho.extend(self.quita_los_rotulos_repetidos());
        }
        // Un nombre es lo que se compara para encontrar las cosas, asi que sin
        // los espacios de alrededor.
        for el in &mut self.elementos {
            for s in [&mut el.nombre, &mut el.destino] {
                if s.trim().len() != s.len() {
                    *s = s.trim().to_string();
                }
            }
        }
        dicho.extend(self.nombres_sin_repetir());
        dicho.extend(crate::formula::ata_a_su_entrada(&mut self.elementos));
        dicho.extend(self.listas_que_se_llenan());
        dicho.extend(self.la_tecla_de_sumar());
        dicho.extend(self.teclas_repetidas());
        // **Hasta que no se caiga nada mas.** Un elemento que se quita puede
        // ser el campo al que apuntaban las teclas o el hueco de un rotulo, y
        // mirarlo una sola vez dejaba una escena que `revisar` rechazaba
        // ENTERA: por una pantalla mal hecha se perdia toda la calculadora.
        loop {
            let antes = self.elementos.len();
            self.ata_los_nombres(&mut dicho);
            let suyos = self.nombres();
            let mut i = 0;
            self.elementos.retain(|el| {
                let n = i;
                i += 1;
                match revisar_elemento(el, &suyos) {
                    Ok(()) => true,
                    Err(e) => {
                        dicho.push(format!("element {n} («{}») was dropped: {e}", el.tipo));
                        false
                    }
                }
            });
            if self.elementos.len() == antes {
                break;
            }
        }
        if !sueltos {
            return dicho;
        }
        dicho.extend(crate::teclas::cuadra(&mut self.elementos));
        // La «y» de un texto es su linea base, y el modelo la usa a veces como
        // si fuera la de arriba: un titulo en y=10 salia cortado por la mitad.
        for (n, el) in self.elementos.iter_mut().enumerate() {
            let tam = el.letra();
            if el.clase() == Some(Tipo::Texto)
                && el.giro == 0.0
                && el.vaiven.is_empty()
                && el.y >= 0.0
                && el.y < tam * 0.75
            {
                el.y = tam;
                dicho.push(format!(
                    "element {n} («texto») was cut off by the top and is now at {tam}"
                ));
            }
        }
        // Y lo ultimo, con los elementos ya saneados: el lienzo es del tamaño
        // de lo que hay dentro.
        dicho.extend(self.ajusta_el_lienzo());
        dicho
    }

    /// La escena en JSON con lo que cada elemento DICE, sin los campos que
    /// estan a su valor de siempre: es para volver a enseñarsela al modelo, y
    /// cada campo vacio son fichas suyas.
    pub fn en_corto(&self) -> serde_json::Result<String> {
        let vacio = serde_json::to_value(serde_json::from_str::<Elemento>("{}")?)?;
        let mut todo = serde_json::to_value(self)?;
        // Las de dentro de una caja no tienen sitio: un «x» suyo seria un cero
        // que el modelo creeria que significa algo.
        fn corta(els: &mut serde_json::Value, vacio: &serde_json::Value, sitio: bool) {
            let Some(els) = els.as_array_mut() else {
                return;
            };
            for el in els.iter_mut().filter_map(|e| e.as_object_mut()) {
                let tipo = el.get("tipo").and_then(|t| t.as_str()).unwrap_or("");
                let caja = crate::cajas::es_nombre_de_caja(tipo);
                let dentro = tipo == crate::cajas::DIBUJO;
                *el = std::mem::take(el)
                    .into_iter()
                    .filter(|(k, v)| {
                        k == "tipo"
                            || (sitio && !caja && matches!(k.as_str(), "x" | "y"))
                            || vacio.get(k) != Some(v)
                    })
                    .collect();
                if let Some(h) = el.get_mut("hijos") {
                    corta(h, vacio, dentro);
                }
            }
        }
        if let Some(els) = todo.get_mut("elementos") {
            corta(els, &vacio, !crate::cajas::hay(&self.elementos));
        }
        serde_json::to_string(&todo)
    }

    /// La primera tecla de esta escena que `otra` no tiene, por lo que HACE:
    /// el sitio, el color y el rotulo pueden cambiar.
    pub fn tecla_que_falta_en(&self, otra: &Escena) -> Option<&Elemento> {
        let hace = |el: &Elemento| (el.accion.clone(), signo(&el.valor), el.de.clone());
        self.elementos
            .iter()
            .find(|el| el.accion().is_some() && !otra.elementos.iter().any(|o| hace(o) == hace(el)))
    }

    /// Una lista a la que se le añade o se le quita es de la ventana, no de un
    /// fichero: el que dijera se pisaria al releerlo, y casi siempre es uno que
    /// el modelo se ha inventado.
    fn listas_que_se_llenan(&mut self) -> Vec<String> {
        let llenan: Vec<String> = (self.elementos.iter())
            .filter(|el| matches!(el.accion(), Some(Accion::Anade | Accion::Quita)))
            .map(|el| el.destino.trim().to_string())
            .collect();
        let mut dicho = Vec::new();
        let una = self
            .elementos
            .iter()
            .filter(|el| el.clase() == Some(Tipo::Lista));
        let sola = una.count() == 1 && !llenan.is_empty();
        for el in &mut self.elementos {
            if el.clase() == Some(Tipo::Lista)
                && !el.de.is_empty()
                && (sola || llenan.contains(&el.nombre))
            {
                dicho.push(format!(
                    "«{}» is filled in the window, so it does not read «{}»",
                    el.nombre, el.de
                ));
                el.de.clear();
            }
        }
        // Y sin fichero no hay nada que releer: esa tecla no haria nada.
        let propias: Vec<String> = (self.elementos.iter())
            .filter(|el| el.clase() == Some(Tipo::Lista) && el.de.trim().is_empty())
            .map(|el| el.nombre.clone())
            .collect();
        self.elementos
            .retain(|el| el.accion() != Some(Accion::Relee) || !propias.contains(&el.destino));
        dicho
    }

    /// Dos teclas que ponen lo mismo y hacen lo mismo son una de mas.
    ///
    /// Gemma4, 28-dic: una calculadora de 16 teclas que seguia con otras nueve
    /// a la derecha, todas repetidas; y otra con dos «+» y ningun «*». Por eso,
    /// antes de quitar un signo repetido se mira si falta alguno de los
    /// cuatro, o la coma de los decimales: si falta, es ese.
    fn teclas_repetidas(&mut self) -> Vec<String> {
        const SIGNOS: [&str; 5] = ["+", "-", "*", "/", "."];
        let que_es = |el: &Elemento| {
            (el.clase() == Some(Tipo::Boton) && el.accion().is_some()).then(|| {
                (
                    signo(&el.texto),
                    el.accion.clone(),
                    el.destino.trim().to_string(),
                    signo(&el.valor),
                    // Dos «guarda» en dos ficheros no son la misma tecla.
                    el.de.clone(),
                )
            })
        };
        let mut dicho = Vec::new();
        let mut vistas = Vec::new();
        let mut sobran = Vec::new();
        for n in 0..self.elementos.len() {
            let Some(esta) = que_es(&self.elementos[n]) else {
                continue;
            };
            if !vistas.contains(&esta) {
                vistas.push(esta);
                continue;
            }
            let escribe = |el: &Elemento, s: &str| {
                el.accion() == Some(Accion::Escribe)
                    && el.destino.trim() == esta.2
                    && signo(&el.valor) == s
            };
            // Solo en lo que se calcula: en otra ventana un signo es un signo.
            let calcula = self
                .elementos
                .iter()
                .any(|el| el.accion() == Some(Accion::Calcula) && el.destino.trim() == esta.2);
            let falta = SIGNOS
                .into_iter()
                .find(|s| {
                    // La coma, solo hasta aqui: en un teclado escrito dos veces
                    // la que falta en el primero esta en el segundo, y la suya
                    // sobrara despues como todas las demas.
                    let hasta = if *s == "." { n } else { self.elementos.len() };
                    !self.elementos[..hasta].iter().any(|el| escribe(el, s))
                })
                // Sin el cero no es un teclado de numeros al que le falte.
                .filter(|s| *s != "." || self.elementos.iter().any(|el| escribe(el, "0")));
            match falta {
                Some(s) if calcula && SIGNOS.contains(&esta.0.as_str()) => {
                    dicho.push(format!(
                        "element {n} was a second «{}» and nothing wrote «{s}», so it is that",
                        esta.0
                    ));
                    // La coma es una tecla de escribir numeros, y va del color
                    // de los numeros y no del de las cuentas.
                    let cifra = (s == ".").then(|| {
                        self.elementos
                            .iter()
                            .find(|el| (0..10).any(|c| escribe(el, &c.to_string())))
                            .map(|el| el.color.clone())
                    });
                    let el = &mut self.elementos[n];
                    el.texto = s.into();
                    el.valor = s.into();
                    if let Some(Some(c)) = cifra {
                        el.color = c;
                    }
                    vistas.extend(que_es(&self.elementos[n]));
                }
                _ => {
                    dicho.push(format!("element {n} («{}») was there twice", esta.0));
                    sobran.push(n);
                }
            }
        }
        for n in sobran.into_iter().rev() {
            self.elementos.remove(n);
        }
        dicho
    }

    /// Una «suma» que no lleva un numero es la tecla «+» de una calculadora.
    ///
    /// «suma» es para contar, y al añadirla el modelo empezo a usarla en las
    /// teclas de operar, que es lo que dice su nombre: medido con gemma4 el
    /// 28-dic, las cuatro (`+ - * /`) se quitaban por no traer un numero y
    /// quedaba una calculadora que no opera.
    ///
    /// Y con numero tambien, si va rotulada con un signo y la escena tiene un
    /// «=»: `+`, `-` y `/` llegaron con «1», «-1» y «1», y una division que
    /// suma uno es peor que una que no esta.
    fn la_tecla_de_sumar(&mut self) -> Vec<String> {
        let mut dicho = Vec::new();
        let se_calculan: Vec<String> = self
            .elementos
            .iter()
            .filter(|el| el.accion() == Some(Accion::Calcula))
            .map(|el| el.destino.trim().to_string())
            .collect();
        for (n, el) in self.elementos.iter_mut().enumerate() {
            // Un titulo que no hace nada al pulsarlo sigue siendo un titulo: se
            // le quita la accion vacia y no se va el entero.
            if el.clase() == Some(Tipo::Texto)
                && el.valor.is_empty()
                && matches!(el.accion(), Some(Accion::Escribe | Accion::Alterna))
            {
                el.accion.clear();
                el.destino.clear();
                dicho.push(format!(
                    "element {n} («texto») does nothing when pressed, so it is only a text"
                ));
                continue;
            }
            let rotulo = el.texto.trim();
            if el.accion() == Some(Accion::Suma)
                && matches!(rotulo, "+" | "-" | "−" | "*" | "×" | "/" | "÷")
                && se_calculan.iter().any(|d| d == el.destino.trim())
            {
                el.valor = rotulo.to_string();
            }
            if el.accion() != Some(Accion::Suma) || paso_de(&el.valor).is_some() {
                continue;
            }
            // Lo que escribe es su «valor», o su rotulo si no lo trae.
            if el.valor.trim().is_empty() {
                el.valor = el.texto.trim().to_string();
            }
            // Solo signos: una palabra en un contador no es una tecla de operar,
            // y esa se quita diciendolo.
            let signos = !el.valor.is_empty() && !el.valor.chars().any(char::is_alphanumeric);
            if signos {
                el.accion = Accion::Escribe.nombre().into();
                dicho.push(format!(
                    "element {n} adds «{}», which is not a number, so it writes it",
                    el.valor
                ));
            }
        }
        dicho
    }

    /// Que lo escrito se distinga de lo que tiene detras.
    ///
    /// Solo donde se sabe seguro que hay detras: «frente» va sobre «fondo», y
    /// el rotulo de una tecla se pinta en «fondo» sobre el color de la tecla.
    /// Un gemma4 compone a menudo una calculadora `#444444` sobre `#222222`,
    /// bien colocada y sin que se lea un numero.
    fn que_se_lea(&mut self) -> Vec<String> {
        let mut dicho = Vec::new();
        let Some(fondo) = color(&self.fondo) else {
            return dicho;
        };
        let arregla = |v: &mut String| {
            let c = color(v)?;
            (contraste(c, fondo) < CONTRASTE).then(|| {
                let (r, g, b) = hasta_que_se_lea(c, fondo);
                let era = std::mem::replace(v, format!("#{r:02x}{g:02x}{b:02x}"));
                format!("«{era}» could not be told from the background and is now «{v}»")
            })
        };
        dicho.extend(arregla(&mut self.frente));
        for el in &mut self.elementos {
            if el.clase() == Some(Tipo::Boton) {
                dicho.extend(arregla(&mut el.color));
            }
        }
        dicho
    }

    /// Los nombres que un hueco puede nombrar: los campos y los tableros.
    fn nombres(&self) -> Vec<String> {
        let mut v: Vec<String> = self.campos().into_iter().map(|(n, _)| n).collect();
        v.extend(self.juegos());
        v
    }

    /// Dos cosas con el mismo nombre: la segunda se queda con otro.
    ///
    /// Antes eso tiraba la escena entera, y es facil de hacer: dos relojes que
    /// se llaman «reloj». Un «texto» repetido es otra cosa, el mismo dato
    /// enseñado dos veces, asi que pasa a enseñar el del primero.
    fn nombres_sin_repetir(&mut self) -> Vec<String> {
        let mut dicho = Vec::new();
        let nombra = |el: &Elemento| {
            !el.nombre.is_empty()
                && (el.es_campo() || matches!(el.clase(), Some(Tipo::Lista) | Some(Tipo::Juego)))
        };
        // Los de todos, y no solo los ya vistos: el nombre nuevo no puede ser
        // el que otro lleva mas abajo.
        let mut todos: Vec<String> = (self.elementos.iter())
            .filter(|el| nombra(el))
            .map(|el| el.nombre.clone())
            .collect();
        let mut vistos: Vec<String> = Vec::new();
        for (n, el) in self.elementos.iter_mut().enumerate() {
            if !nombra(el) {
                continue;
            }
            if !vistos.contains(&el.nombre) {
                vistos.push(el.nombre.clone());
                continue;
            }
            if el.clase() == Some(Tipo::Texto) {
                el.texto = format!("{{{}}}", el.nombre);
                dicho.push(format!(
                    "element {n} repeats the name «{}», so it shows what that one holds",
                    el.nombre
                ));
                el.nombre.clear();
                continue;
            }
            let otro = nombre_libre(&el.nombre, &todos);
            dicho.push(format!(
                "element {n} repeats the name «{}» and is now «{otro}»",
                el.nombre
            ));
            el.nombre.clone_from(&otro);
            todos.push(otro.clone());
            vistos.push(otro);
        }
        dicho
    }

    /// Que cada tecla apunte a algo y cada hueco nombre algo de esta escena.
    fn ata_los_nombres(&mut self, dicho: &mut Vec<String>) {
        // Los nombres de los tableros: son huecos (el marcador) y destino
        // valido de un «borra» (otra partida). **Van en la lista de nombres
        // desde el principio**, o la red de abajo le quitaria a un texto el
        // «{tablero}» que el modelo puso bien y el elemento se iria entero al
        // revisarlo.
        let juegos: Vec<String> = self.juegos();
        // The controls, before anything is dropped: an action that aims at no
        // field is the one mistake a model makes here that costs the whole
        // calculator, and when the scene has ONE field there is nothing to
        // guess -- so it is filled in rather than thrown away.
        let suyos: Vec<String> = self
            .elementos
            .iter()
            .filter(|el| el.es_campo())
            .map(|el| el.nombre.clone())
            .collect();
        // **The display that forgot to say it was one.** A key that aims at a
        // field this scene has not got is usually not a wrong key: it is a
        // scene whose display was written as a plain «texto», with the hole
        // it meant to show and no «nombre». That is what the model did on
        // 27-dic with the whole calculator, twice. `campo` is the real fix --
        // its «nombre» is required, so it cannot be left out -- and this is
        // the net under it, for the scenes that still come the old way.
        //
        // The candidate has to be a «texto» that is saying nothing on its
        // own: empty, or nothing but one hole that names neither a
        // measurement nor a field. A label with words in it is a label.
        // Los nombres de las listas, que son destinos validos para un «relee» y
        // para nada mas: sin esto, la red de abajo apuntaria ese «relee» al
        // campo de texto de la escena, que no es una lista.
        let listas: Vec<String> = self
            .elementos
            .iter()
            .filter(|el| el.clase() == Some(Tipo::Lista))
            .map(|el| el.nombre.trim().to_string())
            .collect();
        let mut suyos = suyos;
        suyos.extend(juegos.iter().cloned());
        let destinos: Vec<String> = self
            .elementos
            .iter()
            // Un «relee» apunta a una lista, no a una pantalla que falte.
            .filter(|el| el.accion().is_some_and(|a| !a.es_de_lista()))
            .map(|el| el.destino.trim().to_string())
            .filter(|d| !d.is_empty() && !suyos.contains(d) && !listas.contains(d))
            .fold(Vec::new(), |mut v, d| {
                if !v.contains(&d) {
                    v.push(d);
                }
                v
            });
        for d in destinos {
            let hueco_suelto = |t: &str| {
                let t = t.trim();
                t.is_empty()
                    || (t.starts_with('{')
                        && t.ends_with('}')
                        && t.matches('{').count() == 1
                        && sin_huecos_desconocidos(t, &suyos).trim().is_empty())
            };
            let Some((n, el)) = self.elementos.iter_mut().enumerate().find(|(_, el)| {
                el.clase() == Some(Tipo::Texto) && el.nombre.is_empty() && hueco_suelto(&el.texto)
            }) else {
                continue;
            };
            dicho.push(format!(
                "element {n} («texto») is the display the keys aim at, so it is now the \
                 field «{d}»"
            ));
            el.nombre = d.clone();
            el.texto.clear();
            suyos.push(d);
        }

        // A hole that is neither a measurement nor a field used to drop the
        // whole element, and on 27-dic that cost Moebius the entire
        // calculator in one go: the model wrote «{destino}» into the display,
        // the display was dropped, and with it went the field -- so all
        // sixteen keys then «lost their accion» and the window came up blank
        // and dead. ONE bad hole must not do that. The hole is taken out and
        // the rest of the text kept.
        for (n, el) in self.elementos.iter_mut().enumerate() {
            // Todo lo que lleva letras, la pantalla y el reloj tambien: un hueco
            // malo ahi se llevaba el campo, y con el todas las teclas.
            if !matches!(
                el.clase(),
                Some(Tipo::Texto) | Some(Tipo::Boton) | Some(Tipo::Campo) | Some(Tipo::Reloj)
            ) {
                continue;
            }
            let limpio = sin_huecos_desconocidos(&el.texto, &suyos);
            if limpio != el.texto {
                dicho.push(format!(
                    "element {n} asked for a hole that is not one, and now reads «{limpio}»"
                ));
                el.texto = limpio;
            }
        }
        for (n, el) in self.elementos.iter_mut().enumerate() {
            if el.accion.is_empty() {
                continue;
            }
            if el.giro != 0.0 || !el.vaiven.is_empty() {
                dicho.push(format!(
                    "element {n} («{}») is a control, so it stopped moving",
                    el.tipo
                ));
                el.giro = 0.0;
                el.vaiven.clear();
            }
            if let Some(a) = el.accion().filter(|a| a.es_de_lista()) {
                // Con una lista sola no hay nada que adivinar.
                if a != Accion::Relee
                    && listas.len() == 1
                    && !listas.contains(&el.destino.trim().to_string())
                {
                    dicho.push(format!(
                        "element {n} aimed its «accion» at «{}» and now aims at «{}»",
                        el.destino, listas[0]
                    ));
                    el.destino.clone_from(&listas[0]);
                }
                // Un «relee» que no apunta a ninguna lista no tiene a donde
                // apuntar: lo que se quita es la accion, no el elemento, igual
                // que con un hueco desconocido.
                if !listas.contains(&el.destino.trim().to_string()) {
                    dicho.push(format!(
                        "element {n} wanted to {} «{}», which is no «lista» of this \
                         scene, so it does nothing now",
                        if a == Accion::Relee {
                            "reread"
                        } else {
                            "change"
                        },
                        el.destino
                    ));
                    el.accion.clear();
                    el.destino.clear();
                }
                continue;
            }
            // Un «borra» que apunta a un tablero esta bien puesto: es «otra
            // partida».
            // Y el que apunta a una lista la vacia.
            let suyo = el.destino.trim().to_string();
            if el.accion() == Some(Accion::Borra)
                && (juegos.contains(&suyo) || listas.contains(&suyo))
            {
                continue;
            }
            // Reapuntar al unico campo de la escena vale cuando hay UNO; los
            // tableros no cuentan, que no son campos: lo unico que se les puede
            // decir es «borra», y eso ya se miro arriba.
            let mut suyos: Vec<&String> = suyos.iter().filter(|n| !juegos.contains(n)).collect();
            if !suyos.contains(&&el.destino) {
                // Y un «borra» sin nada que borrar, con un tablero, es «otra».
                if suyos.is_empty() && el.accion() == Some(Accion::Borra) {
                    suyos = juegos.iter().collect();
                }
                if suyos.len() == 1 {
                    dicho.push(format!(
                        "element {n} aimed its «accion» at «{}» and now aims at «{}»",
                        el.destino, suyos[0]
                    ));
                    el.destino.clone_from(suyos[0]);
                } else {
                    dicho.push(format!(
                        "element {n} («{}») lost its «accion»: «{}» is not a field of this scene",
                        el.tipo, el.destino
                    ));
                    el.accion.clear();
                }
            }
        }
    }

    /// El rectangulo que ocupa todo lo que la escena dibuja, en pixeles de
    /// escena: `(x0, y0, x1, y1)`.
    ///
    /// Incluye por donde PASA lo que se mueve, no solo donde esta quieto: una
    /// forma con `vaiven` o `giro` que cabe en su sitio puede no caber medio
    /// segundo despues, y la ventana ya no cambia de tamaño.
    pub fn caja(&self) -> Option<(f32, f32, f32, f32)> {
        let mut caja: Option<(f32, f32, f32, f32)> = None;
        for el in &self.elementos {
            let Some((mut x0, mut y0, mut x1, mut y1)) = el.caja() else {
                continue;
            };
            if el.vaiven == "x" {
                x0 -= el.amplitud.abs();
                x1 += el.amplitud.abs();
            } else if el.vaiven == "y" {
                y0 -= el.amplitud.abs();
                y1 += el.amplitud.abs();
            }
            if el.giro != 0.0 {
                // Lo que gira barre el circulo que pasa por su esquina mas
                // lejana del centro de giro.
                let (cx, cy) = match el.centro {
                    Some([cx, cy]) => (cx, cy),
                    None => ((x0 + x1) / 2.0, (y0 + y1) / 2.0),
                };
                let r = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
                    .iter()
                    .map(|(x, y)| ((x - cx).powi(2) + (y - cy).powi(2)).sqrt())
                    .fold(0.0f32, f32::max);
                x0 = cx - r;
                x1 = cx + r;
                y0 = cy - r;
                y1 = cy + r;
            }
            caja = Some(match caja {
                None => (x0, y0, x1, y1),
                Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
            });
        }
        caja
    }

    /// Dejar el lienzo del tamaño de lo que hay dentro.
    ///
    /// **Lo pidio Moebius el 27-dic**: «al hacer programas mas complejos no
    /// caben dentro de la ventana o el tamaño de la misma es incorrecto». El
    /// modelo escribe `ancho` y `alto` DESPUES de los elementos (el esquema es
    /// una gramatica y ordena las claves), asi que ya puede contarlos; esto es
    /// la red de debajo, por si no los cuenta bien.
    ///
    /// El aire que el modelo dejo arriba y a la izquierda se CONSERVA como
    /// margen: una escena que empieza en (20,20) sigue teniendo sus 20 px al
    /// otro lado. Lo que se sale por la izquierda o por arriba no mueve nada,
    /// porque mover los elementos cambiaria los clics y las acciones.
    pub fn ajusta_el_lienzo(&mut self) -> Vec<String> {
        let caja = self.caja();
        let mut dicho = Vec::new();
        for (campo, lados, v) in [
            ("ancho", caja.map(|c| (c.2, c.0)), &mut self.ancho),
            ("alto", caja.map(|c| (c.3, c.1)), &mut self.alto),
        ] {
            // **Primero dentro de lo posible**: las dos reglas de abajo dejan el
            // lienzo como esta, y uno de 5000 tiraba la escena entera.
            let era = *v;
            *v = era.clamp(MIN_LADO, MAX_LADO);
            // Sin nada dibujable que medir, lo unico que se puede hacer con el
            // tamaño es que este dentro de lo posible.
            let quiere = match lados {
                Some((borde, margen)) if (borde + margen.max(0.0)).is_finite() => {
                    (borde + margen.max(0.0)).ceil() as i64
                }
                _ => *v as i64,
            };
            let quiere = quiere.clamp(MIN_LADO as i64, MAX_LADO as i64) as u32;
            // Dos pixeles no son una ventana mal medida, y cada nota de estas
            // va al log y vuelve al modelo.
            let igual = quiere == *v || (lados.is_some() && quiere.abs_diff(*v) <= 2);
            // **ENCOGER SOLO CUANDO SOBRA LA MITAD.** Lo vio Moebius el
            // 28-dic, dos veces en la misma foto: pidio «hazla un poco mas
            // grande», el modelo subio el lienzo de 530 a 585 y esto se lo
            // bajo a 520, porque lo dibujado medi­a menos; y cuando una zona de
            // un plano no se pudo componer, el lienzo se encogio al tamaño de
            // lo que quedaba y la revision recompuso DENTRO de eso, en una
            // ventana de 300x120 con el teclado apretado.
            //
            // Un lienzo mas grande que el dibujo es MARGEN, y el margen lo
            // eligio quien compuso. Crecer si hace falta, siempre: una escena
            // que no cabe se ve cortada. Encoger, solo si sobra tanto que es un
            // error de medida y no una intencion.
            let margen = quiere < *v && quiere.saturating_mul(2) > *v;
            if !igual && !margen {
                *v = quiere;
            }
            if *v != era {
                dicho.push(format!("«{campo}» was {era} and is now {}", *v));
            }
        }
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
        let mut nombres: Vec<String> = self.campos().into_iter().map(|(n, _)| n).collect();
        // **El nombre de un `juego` tambien es un hueco**: es por donde se
        // enseña como va la partida (de quien es el turno, las minas que
        // quedan, quien gano), y un marcador es texto, asi que su sitio es un
        // `{tablero}` en un texto de al lado y no otra forma mas.
        let juegos: Vec<String> = self.juegos();
        nombres.extend(juegos.iter().cloned());
        for (i, el) in self.elementos.iter().enumerate() {
            revisar_elemento(el, &nombres).map_err(|e| format!("element {i}: {e}"))?;
        }
        // The half of the control checks that one element cannot see: a
        // «destino» has to be a field this scene actually has, and two fields
        // cannot share a name, or a press would write to whichever came first.
        let suyos = self.campos();
        for (i, (n, _)) in suyos.iter().enumerate() {
            if suyos[..i].iter().any(|(otro, _)| otro == n) {
                return Err(format!("two fields are called «{n}»"));
            }
        }
        // Una «lista» tambien se nombra, y un «relee» apunta a ella: el
        // destino de una accion es un campo O una lista de esta escena, y dos
        // cosas no pueden llamarse igual, o una tecla escribiria en la
        // primera que apareciera.
        let listas: Vec<String> = self
            .elementos
            .iter()
            .filter(|el| el.clase() == Some(Tipo::Lista))
            .map(|el| el.nombre.trim().to_string())
            .collect();
        for (i, n) in listas.iter().enumerate() {
            if listas[..i].contains(n) || suyos.iter().any(|(otro, _)| otro == n) {
                return Err(format!("two things are called «{n}»"));
            }
        }
        for (i, n) in juegos.iter().enumerate() {
            if juegos[..i].contains(n)
                || listas.contains(n)
                || suyos.iter().any(|(otro, _)| otro == n)
            {
                return Err(format!("two things are called «{n}»"));
            }
        }
        for (i, el) in self.elementos.iter().enumerate() {
            let Some(a) = el.accion() else { continue };
            let hay = if a.es_de_lista() {
                listas.contains(&el.destino)
            } else {
                suyos.iter().any(|(n, _)| *n == el.destino)
                    // Un «borra» puede apuntar a un tablero: es «otra
                    // partida», el unico boton que un juego acabado necesita.
                    // Y a una lista de la ventana, que es vaciarla.
                    || (a == Accion::Borra
                        && (juegos.contains(&el.destino) || listas.contains(&el.destino)))
            };
            if !hay {
                return Err(format!(
                    "element {i}: «{}» is not {} of this scene",
                    el.destino,
                    match a {
                        _ if a.es_de_lista() => "a «lista»",
                        Accion::Borra => "a field, a «lista» or a «juego»",
                        _ => "a field",
                    }
                ));
            }
        }
        Ok(())
    }

    /// The fields of this scene: the named `texto`s, in the order they are
    /// drawn, each with what it starts out holding.
    pub fn campos(&self) -> Vec<(String, String)> {
        self.elementos
            .iter()
            .filter(|el| el.es_campo())
            .map(|el| (el.nombre.clone(), el.inicio()))
            .collect()
    }

    /// Los nombres de los tableros de esta escena, recortados.
    pub fn juegos(&self) -> Vec<String> {
        self.elementos
            .iter()
            .filter(|el| el.clase() == Some(Tipo::Juego))
            .map(|el| el.nombre.trim().to_string())
            .collect()
    }

    /// Whether anything in this scene answers a press.
    pub fn se_puede_pulsar(&self) -> bool {
        // Un tablero no lleva «accion» y se pulsa: ver `estado::pulsado`.
        self.elementos
            .iter()
            .any(|el| el.accion().is_some() || el.clase() == Some(Tipo::Juego) || el.es_control())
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

    /// Lo mismo, contando las formulas: que una lleve la hora puede depender de
    /// lo que haya escrito en un campo.
    pub fn animada_con(&self, est: &crate::estado::Estado) -> bool {
        self.animada() || crate::formula::se_mueve(self, est)
    }
}

/// Whether a string has a `{serie}` hole in it.
pub fn texto_con_medidas(s: &str) -> bool {
    // Los tres huecos de cada medida: con solo el primero, un medidor que
    // enseñase nada mas que `{fps_max}` se quedaria clavado en su primer cuadro.
    Serie::ALL.iter().any(|se| {
        let n = se.nombre();
        ["", "_max", "_min"]
            .iter()
            .any(|cola| s.contains(&format!("{{{n}{cola}}}")))
    })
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

fn revisar_elemento(el: &Elemento, campos: &[String]) -> Result<(), String> {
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
    for (campo, v, tope) in [
        ("nombre", &el.nombre, MAX_NOMBRE),
        ("destino", &el.destino, MAX_NOMBRE),
        ("valor", &el.valor, MAX_CAMPO),
    ] {
        if v.chars().count() > tope {
            return Err(format!("«{campo}» is longer than {tope} characters"));
        }
    }
    if !el.nombre.is_empty() && el.nombre.trim().is_empty() {
        return Err("«nombre» is only spaces".into());
    }
    if !el.accion.is_empty() {
        let Some(a) = el.accion() else {
            let lista: Vec<&str> = Accion::ALL.iter().map(|a| a.nombre()).collect();
            return Err(format!(
                "unknown «accion» «{}»; it has to be one of {}",
                el.accion,
                lista.join(", ")
            ));
        };
        if t.control().is_empty() {
            return Err(format!(
                "a «{}» cannot be pressed, so it takes no «accion»",
                t.nombre()
            ));
        }
        if el.destino.trim().is_empty() {
            return Err("an «accion» needs the «destino» it works on".into());
        }
        if a == Accion::Escribe && el.valor.is_empty() {
            return Err("«escribe» with no «valor» would add nothing".into());
        }
        if a == Accion::Guarda {
            crate::archivos::resuelve(&el.de)?;
        }
        if a == Accion::Alterna && el.valor.is_empty() {
            return Err("«alterna» with no «valor» would turn nothing on".into());
        }
        // A step that is not a number is a key that could never do anything:
        // it is worth refusing here, where the reason can be said, rather
        // than leaving a counter that quietly ignores every press.
        if a == Accion::Suma && paso_de(&el.valor).is_none() {
            return Err(format!(
                "«suma» needs a number in «valor», and «{}» is not one",
                el.valor
            ));
        }
        // A press is aimed at where the shape is DRAWN, and nothing follows a
        // shape that is moving: see `estado::caja`.
        if el.giro != 0.0 || !el.vaiven.is_empty() {
            return Err("a control cannot carry «giro» or «vaiven»".into());
        }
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
        Tipo::Texto | Tipo::Campo | Tipo::Reloj | Tipo::Boton => {
            if (t == Tipo::Campo || t == Tipo::Reloj) && el.nombre.trim().is_empty() {
                return Err(format!(
                    "a «{}» is a field, so it needs a «nombre»",
                    t.nombre()
                ));
            }
            // A FIELD may start empty -- a display with nothing in it yet is
            // a display -- but a plain «texto» with no text draws nothing and
            // a key with no label is a blank square.
            if el.texto.is_empty() && !el.es_campo() {
                return Err("«texto» is empty".into());
            }
            if el.texto.chars().count() > 240 {
                return Err("«texto» is longer than 240 characters".into());
            }
            if el.tam != 0.0 && !(MIN_TAM..=MAX_TAM).contains(&el.tam) {
                return Err(format!("«tam» is {}, outside {MIN_TAM}..{MAX_TAM}", el.tam));
            }
            huecos_conocidos(&el.texto, campos)?;
            if !el.canal.is_empty() && crate::canal::nombre_de(&el.canal).is_none() {
                return Err(format!("«canal» «{}» is not a name", el.canal));
            }
            if t == Tipo::Campo || t == Tipo::Reloj || t == Tipo::Boton {
                positivo("ancho", el.ancho)?;
                positivo("alto", el.alto)?;
                finito("radio", el.radio)?;
                if el.radio < 0.0 {
                    return Err(format!("«radio» is {}", el.radio));
                }
            }
        }
        Tipo::Traza => {
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if crate::canal::nombre_de(&el.canal).is_none() {
                return Err("a «traza» needs a «canal» to listen on".into());
            }
            // Las mismas medidas que una «grafica», que es lo que es.
            finito("radio", el.radio)?;
            if el.radio < 0.0 {
                return Err(format!("«radio» is {}", el.radio));
            }
            for (campo, v) in [("grosor", el.grosor), ("maximo", el.maximo)] {
                if v != 0.0 {
                    positivo(campo, v)?;
                }
            }
            if el.muestras > MAX_MUESTRAS {
                return Err(format!(
                    "«muestras» is {}, more than {MAX_MUESTRAS}",
                    el.muestras
                ));
            }
        }
        Tipo::Juego => {
            if el.nombre.trim().is_empty() {
                return Err("a «juego» needs a «nombre», so its score has a placeholder".into());
            }
            if crate::juego::Cual::de(&el.juego).is_none() {
                let hay: Vec<&str> = crate::juego::Cual::ALL.iter().map(|j| j.nombre()).collect();
                return Err(format!(
                    "«juego» is «{}»; Helios knows the rules of {}",
                    el.juego,
                    hay.join(", ")
                ));
            }
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if el.tam != 0.0 && !(MIN_TAM..=MAX_TAM).contains(&el.tam) {
                return Err(format!("«tam» is {}, outside {MIN_TAM}..{MAX_TAM}", el.tam));
            }
        }
        Tipo::Lista => {
            if el.nombre.trim().is_empty() {
                return Err("a «lista» needs a «nombre», so a key can refresh it".into());
            }
            if !el.de.trim().is_empty() {
                crate::archivos::resuelve(&el.de)?;
            }
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if el.tam != 0.0 && !(MIN_TAM..=MAX_TAM).contains(&el.tam) {
                return Err(format!("«tam» is {}, outside {MIN_TAM}..{MAX_TAM}", el.tam));
            }
        }
        Tipo::Entrada | Tipo::Interruptor | Tipo::Casilla | Tipo::Deslizador | Tipo::Tira => {
            if el.nombre.trim().is_empty() {
                return Err(format!(
                    "a «{}» needs a «nombre» to keep its value under",
                    t.nombre()
                ));
            }
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if el.texto.chars().count() > 240 {
                return Err("«texto» is longer than 240 characters".into());
            }
            if t == Tipo::Deslizador {
                finito("minimo", el.minimo)?;
                finito("maximo", el.maximo)?;
                if el.maximo <= el.minimo {
                    return Err(format!(
                        "a «deslizador» from {} to {} has nowhere to go",
                        el.minimo, el.maximo
                    ));
                }
            }
        }
        // Que la formula no se entienda NO la quita: lo dice la grafica, en su
        // sitio, que es donde se esta escribiendo (ver `formula::rotas`).
        Tipo::Formula => {
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if el.formula.trim().is_empty() {
                return Err("«formula» is empty".into());
            }
            for (campo, v) in [
                ("desde", el.desde),
                ("hasta", el.hasta),
                ("abajo", el.abajo),
                ("arriba", el.arriba),
            ] {
                finito(campo, v)?;
            }
            if el.hasta <= el.desde || el.arriba <= el.abajo {
                return Err(format!(
                    "a «formula» from {} to {} and from {} to {} has no size",
                    el.desde, el.hasta, el.abajo, el.arriba
                ));
            }
            if el.grosor != 0.0 {
                positivo("grosor", el.grosor)?;
            }
        }
        Tipo::Curva => {
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if el.formula_x.trim().is_empty() || el.formula_y.trim().is_empty() {
                return Err("a «curva» needs «formula_x» and «formula_y»".into());
            }
            if el.grosor != 0.0 {
                positivo("grosor", el.grosor)?;
            }
            finito("vueltas", el.vueltas)?;
        }
        Tipo::Trazo => {
            crate::trazo::lee(&el.camino)?;
            positivo("ancho", el.ancho)?;
            positivo("alto", el.alto)?;
            if el.grosor != 0.0 {
                positivo("grosor", el.grosor)?;
            }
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
/// Every `{hueco}` in `s` is either a measurement or the name of a field of
/// this scene.
///
/// **A field's name is a hole.** `{pantalla}` in any text is what the field
/// called «pantalla» holds, which is what the model of 27-dic plainly
/// expected when it wrote `{destino}` into the display and lost the whole
/// calculator with it.
/// `s` with every hole that is neither a measurement nor a field taken out,
/// braces and all.
///
/// Taking it out rather than leaving it written is deliberate: a display
/// reading «{destino}» is a window that looks broken, and the text around it
/// is usually the part the model meant.
fn sin_huecos_desconocidos(s: &str, campos: &[String]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut resto = s;
    while let Some(i) = resto.find('{') {
        let Some(fin) = resto[i + 1..].find('}') else {
            // Never closed: nothing after it is a hole, and the brace alone
            // is a text `revisar` would refuse.
            out.push_str(&resto.replace('{', ""));
            return out;
        };
        let nombre = &resto[i + 1..i + 1 + fin];
        out.push_str(&resto[..i]);
        if hueco(nombre).is_some() || campos.iter().any(|c| c == nombre) {
            out.push_str(&resto[i..i + fin + 2]);
        }
        resto = &resto[i + fin + 2..];
    }
    out.push_str(resto);
    out
}

/// Un nombre que no este ya cogido, a partir de `nombre`.
pub fn nombre_libre(nombre: &str, cogidos: &[String]) -> String {
    let corto: String = nombre.chars().take(MAX_NOMBRE - 4).collect();
    (2..)
        .map(|i| format!("{corto}-{i}"))
        .find(|n| !cogidos.contains(n))
        .unwrap_or_default()
}

fn huecos_conocidos(s: &str, campos: &[String]) -> Result<(), String> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            let Some(fin) = s[i + 1..].find('}') else {
                return Err("«texto» has a «{» that is never closed".into());
            };
            let nombre = &s[i + 1..i + 1 + fin];
            if hueco(nombre).is_none() && !campos.iter().any(|c| c == nombre) {
                return Err(format!(
                    "«texto» asks for «{{{nombre}}}», which is neither a field of this scene \
                     nor something Helios measures; it has {}",
                    huecos_todos().join(", ")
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

/// El contraste minimo entre lo escrito y su fondo: el que pide la WCAG 2.1
/// (1.4.3) para letra grande, que es la de una ventana de Helios.
pub(crate) const CONTRASTE: f32 = 3.0;

/// El contraste de dos colores, de 1 (iguales) a 21 (negro y blanco), como lo
/// define la WCAG 2.1.
pub(crate) fn contraste(a: Rgb, b: Rgb) -> f32 {
    let luz = |(r, g, b): Rgb| {
        let c = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * c(r) + 0.7152 * c(g) + 0.0722 * c(b)
    };
    let (a, b) = (luz(a), luz(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Un signo de operar, escrito siempre igual.
fn signo(v: &str) -> String {
    match v.trim() {
        "×" => "*",
        "÷" => "/",
        "−" => "-",
        otro => otro,
    }
    .to_string()
}

/// `c` aclarado u oscurecido, lo justo para leerse sobre `fondo`: el tono que
/// eligio el modelo se conserva.
pub(crate) fn hasta_que_se_lea(c: Rgb, fondo: Rgb) -> Rgb {
    let (blanco, negro) = ((255, 255, 255), (0, 0, 0));
    let hacia: Rgb = if contraste(blanco, fondo) >= contraste(negro, fondo) {
        blanco
    } else {
        negro
    };
    // Un color vivo se queda en lo justo, o el rojo acaba en rosa; un gris no
    // tiene tono que perder y puede leerse bien.
    let vivo = c.0.max(c.1).max(c.2) - c.0.min(c.1).min(c.2) > 60;
    let basta = if vivo { CONTRASTE } else { CONTRASTE * 1.5 };
    for paso in 1..20u8 {
        let k = f32::from(paso) / 20.0;
        let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * k).round() as u8;
        let v = (m(c.0, hacia.0), m(c.1, hacia.1), m(c.2, hacia.2));
        if contraste(v, fondo) >= basta {
            return v;
        }
    }
    hacia
}

/// The JSON Schema that goes in ollama's `format`, so the model's answer is a
/// scene by construction instead of JSON that has to be apologised for.
///
/// It is built here, from [`Tipo`] and [`Serie`], and not written out as a
/// string: a shape added to the painter and forgotten in the schema is a shape
/// the model is never told about, and the test below is what keeps the two in
/// step.
/// The leaf schema of one element field, by name.
///
/// One table, so the schema of a field cannot differ between the shapes that
/// share it.
fn campo(nombre: &str) -> serde_json::Value {
    use serde_json::json;
    let num = || json!({ "type": "number" });
    let col = || json!({ "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" });
    let par = || json!({ "type": "array", "minItems": 2, "maxItems": 2, "items": num() });
    let series: Vec<&str> = Serie::ALL.iter().map(|s| s.nombre()).collect();
    match nombre {
        "texto" => json!({ "type": "string" }),
        "tam" => json!({ "type": "number", "minimum": MIN_TAM, "maximum": MAX_TAM }),
        "color" => col(),
        "alfa" => json!({ "type": "number", "minimum": 0, "maximum": 1 }),
        "puntos" => {
            json!({ "type": "array", "minItems": 3, "maxItems": MAX_PUNTOS, "items": par() })
        }
        "serie" => json!({ "type": "string", "enum": series }),
        "columnas" | "ocupa" => json!({ "type": "integer", "minimum": 1, "maximum": 12 }),
        "muestras" => json!({ "type": "integer", "minimum": 0, "maximum": MAX_MUESTRAS }),
        "giro" => json!({ "type": "number", "minimum": -MAX_GIRO, "maximum": MAX_GIRO }),
        "centro" => par(),
        "vaiven" => json!({ "type": "string", "enum": ["x", "y"] }),
        "valor" => json!({ "type": ["string", "number"] }),
        "nombre" | "destino" => json!({ "type": "string" }),
        "de" => json!({ "type": "string", "maxLength": crate::archivos::MAX_RUTA }),
        "formula" | "formula_x" | "formula_y" => {
            json!({ "type": "string", "maxLength": crate::formula::MAX_FORMULA })
        }
        "camino" => json!({ "type": "string", "maxLength": 1200 }),
        "vueltas" => {
            json!({ "type": "integer", "minimum": 1, "maximum": crate::formula::MAX_VUELTAS })
        }
        "canal" => json!({ "type": "string", "maxLength": crate::canal::MAX_NOMBRE }),
        "juego" => {
            let juegos: Vec<&str> = crate::juego::Cual::ALL.iter().map(|j| j.nombre()).collect();
            json!({ "type": "string", "enum": juegos })
        }
        "accion" => {
            let acciones: Vec<&str> = Accion::ALL.iter().map(|a| a.nombre()).collect();
            json!({ "type": "string", "enum": acciones })
        }
        // x, y, x2, y2, ancho, alto, diametro, grosor, radio, maximo,
        // amplitud, periodo.
        _ => num(),
    }
}

/// The JSON Schema ollama is given as `format`, which is to say the grammar
/// the model is decoded under: it cannot write anything this does not allow.
///
/// **One object per shape, `tipo` first, and every field a shape needs
/// `required`.** That is not tidiness, it is the whole point, and it was
/// bought dearly on 27-dic:
///
/// ollama hands the schema to llama-server, whose `json-schema-to-grammar`
/// (`_build_object_rule`) writes the required properties first, in the order
/// the schema lists them, then the optional ones, also in that order, each
/// skippable but **never reorderable**. So the order of `properties` is the
/// order the model must write its keys in.
///
/// The first schema had every field optional on one shared object, and built
/// it in a `serde_json::Map`, which is a `BTreeMap`: the keys came out
/// alphabetical. After `"tipo": "rect"` the model's next legal keys were
/// `alfa, alto, amplitud, ancho, ... x, x2, y, y2`. It wrote `x` and `y`
/// first, the order anyone writes them in, and by then `alto` and `ancho`
/// were behind it and unreachable. Moebius' scene came back as
/// `{"tipo":"rect","x":0,"y":0,"y2":400}` -- the 400 was the height, parked
/// in the only slot the grammar had left. Every element was undrawable, and
/// no amount of telling the model what to write could have helped: it was not
/// allowed to.
///
/// Hence also `serde_json`'s `preserve_order` in `Cargo.toml`. Without it
/// this function's insertions are sorted again behind its back.
/// Lo que se pueda salvar de una escena que se corto a mitad.
///
/// **Lo que se corta es siempre el final**, porque el modelo escribe de
/// principio a fin: lo que hay hasta el ultimo elemento ENTERO es una escena
/// buena a la que le faltan formas. Se cierra el array y el objeto, y el
/// tamaño lo mide `sanear`, que ya sabe hacerlo.
///
/// Devuelve `None` si no hay ni un elemento completo: ahi no hay escena que
/// rescatar, solo un principio.
///
/// Lo cazo la foto de Moebius del 27-dic: una calculadora cientifica entera
/// que acababa en `{"tipo": "boton", "x": 685, "y` y de la que no se dibujo
/// nada.
pub fn recorta_truncada(bruto: &str) -> Option<String> {
    // Lo que hay abierto, para cerrarlo en orden: una caja puede tener otras
    // dentro, y el corte cae en la mas honda.
    let mut abiertos: Vec<char> = Vec::new();
    let mut en_cadena = false;
    let mut escapado = false;
    // El final del ultimo elemento entero (un objeto que se cerro DENTRO de un
    // array) y lo que quedaba abierto entonces.
    let mut ultimo = None;
    for (i, c) in bruto.char_indices() {
        if en_cadena {
            if escapado {
                escapado = false;
            } else if c == '\\' {
                escapado = true;
            } else if c == '"' {
                en_cadena = false;
            }
            continue;
        }
        match c {
            '"' => en_cadena = true,
            '{' => abiertos.push('}'),
            '[' => abiertos.push(']'),
            '}' | ']' => {
                abiertos.pop();
                if c == '}' && abiertos.last() == Some(&']') {
                    ultimo = Some((i + c.len_utf8(), abiertos.clone()));
                }
            }
            _ => {}
        }
    }
    let (corte, abiertos) = ultimo?;
    let cierres: String = abiertos.iter().rev().collect();
    Some(format!("{}{cierres}", &bruto[..corte]))
}

/// El esquema con el tope de elementos que QUEPA en la ventana del modelo.
///
/// **El esquema es la gramatica de decodificacion**, asi que `maxItems` no es
/// un consejo: al llegar al tope el modelo no puede escribir otro elemento y
/// tiene que cerrar el array y poner `ancho` y `alto`. Es decir, **una escena
/// completa en vez de una cortada a mitad**.
///
/// Lo cazo una foto de Moebius del 27-dic: «calculadora» le salio una
/// cientifica de 100 y pico elementos que se quedo en
/// `{"tipo": "boton", "x": 685, "y` y no se pudo leer. El tope de siempre eran
/// [`MAX_ELEMENTOS`], que caben en el formato pero no en la ventana.
/// Lo que el modelo escribe cuando **no sabe** componer lo que se le pidio.
///
/// Lo pidio Moebius el 28-dic: «habria alguna forma de poder saber si la IA es
/// incapaz de generar un diseño (no sabe)».
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Rendicion {
    /// Que es lo que no sabe, dicho por el, y va a la pantalla tal cual.
    pub no_se: String,
    /// **POR QUE no sabe**, de una lista cerrada. Lo pidio Moebius el 28-dic:
    /// «ante un "no se" quiero saber porque».
    ///
    /// De una lista y no en prosa porque **la cura de cada una es distinta**, y
    /// una frase libre hay que leerla para saber cual es; ademas el esquema es
    /// la gramatica, asi que un `enum` le obliga a elegir una de verdad.
    #[serde(default)]
    pub porque: Porque,
    /// Lo que le haria falta para saber, en una frase suya.
    #[serde(default)]
    pub necesito: String,
}

/// De donde sale un «no se».
///
/// Cuatro sitios, y cada uno se arregla de otra manera: **la lista es util
/// porque es corta**. Una quinta categoria de cajon desastre haria que todas
/// cayeran ahi.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Porque {
    /// No entiende que es la palabra. Lo arregla una frase tuya o una imagen.
    #[default]
    NoEntiendoLaPalabra,
    /// Sabe lo que es, pero es demasiado para componerlo. Lo arregla partirlo,
    /// que es lo que Helios ya intenta con las zonas.
    DemasiadoGrande,
    /// Pide algo que una escena de Helios no puede hacer (sonar, ir a la red,
    /// abrir un fichero). **No lo haria ningun modelo**: falta la pieza.
    FaltaUnaPiezaEnHelios,
    /// Sabe lo que es y lo que haria falta, y no se ve capaz. Solo lo arregla
    /// otro modelo.
    NoDoyMas,
}

impl Porque {
    /// Los valores tal como van en el esquema, que es el orden en que se
    /// listan: de lo que se arregla mas facil a lo que menos.
    pub const ALL: [Porque; 4] = [
        Porque::NoEntiendoLaPalabra,
        Porque::DemasiadoGrande,
        Porque::FaltaUnaPiezaEnHelios,
        Porque::NoDoyMas,
    ];

    /// Como se escribe en el JSON.
    pub fn nombre(self) -> &'static str {
        match self {
            Porque::NoEntiendoLaPalabra => "no_entiendo_la_palabra",
            Porque::DemasiadoGrande => "demasiado_grande",
            Porque::FaltaUnaPiezaEnHelios => "falta_una_pieza_en_helios",
            Porque::NoDoyMas => "no_doy_mas",
        }
    }
}

/// Lo que hay que escribir para que una rendicion cuente como tal.
///
/// Un «no se» de tres letras no dice nada que se pueda hacer; se le pide una
/// frase, y una mas corta que esto se trata como que no se rindio.
pub const MINIMO_DEL_NO_SE: usize = 12;

/// La gramatica con la que se le pide una escena: **o la escena, o un «no se»**.
///
/// Lo de fondo, y la razon de que esto haga falta: `format` **es la gramatica
/// de decodificacion**, asi que un modelo al que solo se le permite escribir
/// escenas **no puede decir que no sabe aunque quiera**. Lo que sale entonces
/// no es una negativa, es un rectangulo con la palabra escrita encima: lo unico
/// que la gramatica le dejaba escribir. Abrirle esta puerta es lo unico que
/// ataca la causa.
///
/// Las dos variantes se distinguen **en su primera clave** (`titulo` contra
/// `no_se`), que es donde la gramatica fija cual de las dos se esta
/// escribiendo; la escena va primera porque es lo normal.
pub fn esquema_o_no_se(tope: usize) -> serde_json::Value {
    serde_json::json!({
        "anyOf": [
            esquema_de(tope),
            no_se_schema()
        ]
    })
}

/// La alternativa del «no se» en una gramatica, con su porque.
///
/// **El orden importa, porque es la gramatica**: primero QUE no sabe, luego de
/// cual de los cuatro sitios viene, y al final que le haria falta. Clasificar
/// despues de explicar sale mejor que al reves, y lo que necesita es lo ultimo
/// porque sale de las dos cosas anteriores.
pub fn no_se_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "required": ["no_se", "porque", "necesito"],
        "additionalProperties": false,
        "properties": {
            "no_se": { "type": "string" },
            "porque": {
                "type": "string",
                "enum": Porque::ALL.iter().map(|p| p.nombre()).collect::<Vec<_>>()
            },
            "necesito": { "type": "string" }
        }
    })
}

/// Lee una rendicion, si lo que contesto es una y no una escena.
///
/// Se mira ANTES que la escena: lo que el modelo escribio es una cosa o la
/// otra, y leer un «no se» como escena daria «no se pudo leer la escena», que
/// es justo lo contrario de lo que se acaba de conseguir que diga.
pub fn lee_no_se(bruto: &str) -> Option<Rendicion> {
    let r: Rendicion = serde_json::from_str(bruto.trim()).ok()?;
    // Una frase de verdad, no un «no se» pelado: lo que se enseña en pantalla
    // tiene que decir QUE es lo que no sabe.
    (r.no_se.trim().chars().count() >= MINIMO_DEL_NO_SE).then_some(r)
}

/// Las nueve formas, cada una con sus campos, como alternativas de una
/// gramatica.
///
/// Es lo que va dentro de `elementos` en [`esquema_de`] **y, solo, el esquema
/// con el que se le pide UN elemento** para retocar el que se señalo: ver
/// [`esquema_de_un_elemento`].
fn formas(cuales: &[Tipo]) -> Vec<serde_json::Value> {
    cuales
        .iter()
        .filter(|t| **t != Tipo::Tira)
        .map(|t| {
            let sobran = [t.opcionales(), t.control()].concat();
            objeto(t.nombre(), t.obligatorios(), &sobran, None)
        })
        .collect()
}

/// El campo `c` de una forma `tipo`, cuando no es igual en todas.
///
/// **Donde el modelo quiere escribir un numero, la gramatica tiene que dejarle.**
/// Con «valor» siempre entre comillas, el 29-dic gemma4 fue a poner el de un
/// deslizador, `0`, y no podia: abrio unas comillas que no queria, metio en
/// ellas el final de la ventana (`"></tipo>},{ "`) y la grafica que venia
/// detras no llego a existir.
fn campo_de(tipo: &str, c: &str) -> serde_json::Value {
    let es = |t: Tipo| tipo == t.nombre();
    match c {
        "valor" if es(Tipo::Deslizador) => serde_json::json!({ "type": "number" }),
        "valor" if es(Tipo::Interruptor) || es(Tipo::Casilla) => {
            serde_json::json!({ "type": "string", "enum": [SI, NO] })
        }
        _ => campo(c),
    }
}

/// Un objeto de la gramatica: su «tipo», lo que no puede faltar y lo que si.
///
/// One value in «tipo», so the grammar settles which shape this is on the very
/// first key and the rest of the object is that shape's alone.
fn objeto(
    tipo: &str,
    obligatorios: &[&str],
    opcionales: &[&str],
    hijos: Option<serde_json::Value>,
) -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let mut props: Map<String, Value> = Map::new();
    props.insert("tipo".into(), json!({ "type": "string", "enum": [tipo] }));
    for c in obligatorios {
        props.insert((*c).into(), campo_de(tipo, c));
    }
    let mut req: Vec<&str> = vec!["tipo"];
    req.extend_from_slice(obligatorios);
    // Lo que lleva dentro va detras de lo suyo y delante de lo que puede
    // faltar: la gramatica escribe antes lo obligatorio.
    if let Some(h) = hijos {
        props.insert("hijos".into(), h);
        req.push("hijos");
    }
    for c in opcionales {
        props.insert((*c).into(), campo_de(tipo, c));
    }
    json!({
        "type": "object",
        "required": req,
        "additionalProperties": false,
        "properties": Value::Object(props)
    })
}

/// Lo que una hoja puede decir dentro de una caja: lo suyo **menos el sitio y
/// el movimiento**, que ahi los pone Helios. El tamaño queda como opcion y es
/// un minimo.
pub fn campos_de_hoja(t: Tipo) -> (Vec<&'static str>, Vec<&'static str>) {
    let ya_no = [
        "x", "y", "ancho", "alto", "radio", "giro", "centro", "vaiven", "amplitud", "periodo",
    ];
    let queda = |v: &[&'static str]| -> Vec<&'static str> {
        v.iter().copied().filter(|c| !ya_no.contains(c)).collect()
    };
    let mut sobran = queda(t.opcionales());
    sobran.extend(queda(t.control()));
    if t != Tipo::Texto {
        sobran.extend(["ancho", "alto"]);
    }
    sobran.push("ocupa");
    (queda(t.obligatorios()), sobran)
}

fn hojas_de_caja() -> Vec<serde_json::Value> {
    crate::cajas::HOJAS
        .iter()
        .map(|&t| {
            let (faltar_no, sobran) = campos_de_hoja(t);
            objeto(t.nombre(), &faltar_no, &sobran, None)
        })
        .collect()
}

/// Lo que se puede decir de una caja, por su nombre.
pub fn campos_de_caja(tipo: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match tipo {
        crate::cajas::REJILLA => (
            &["columnas"],
            &["color", "radio", "hueco", "margen", "ocupa"],
        ),
        crate::cajas::DIBUJO => (&[], &["ocupa"]),
        crate::cajas::PESTANAS => (&["nombre"], &[]),
        crate::cajas::PESTANA => (&["texto"], &["hueco"]),
        _ => (&[], &["color", "radio", "hueco", "margen", "ocupa"]),
    }
}

/// Las cajas, con `hondo` niveles de cajas dentro. Escritas una dentro de otra
/// y no con una referencia a si mismas: asi acaban, y la gramatica con ellas.
fn cajas(hondo: usize, tope: usize) -> Vec<serde_json::Value> {
    let mut dentro = hojas_de_caja();
    if hondo > 1 {
        dentro.extend(cajas(hondo - 1, tope));
    }
    let lista = |de: Vec<serde_json::Value>, menos: usize| {
        serde_json::json!({
            "type": "array", "minItems": menos, "maxItems": tope, "items": { "anyOf": de }
        })
    };
    crate::cajas::CAJAS
        .iter()
        .map(|&c| {
            let hijos = if c == crate::cajas::DIBUJO {
                formas(&crate::cajas::DIBUJOS)
            } else {
                dentro.clone()
            };
            // **Una fila de uno no es una fila.** El 29-dic gemma4 metio la
            // pantalla de una calculadora sola en una, cerro la fila, y con
            // ella la columna y la escena: sin una tecla.
            let menos = match c {
                crate::cajas::FILA | crate::cajas::REJILLA => 2,
                _ => 1,
            };
            let (no, si) = campos_de_caja(c);
            objeto(c, no, si, Some(lista(hijos, menos)))
        })
        .collect()
}

/// Las cajas que pueden ir arriba del todo: las de siempre y las pestañas, que
/// reparten la ventana entera y dentro de otra caja no harian mas que liar.
fn cajas_de_arriba(tope: usize) -> Vec<serde_json::Value> {
    let hondo = crate::cajas::HONDO;
    let mut v = cajas(hondo, tope);
    let mut dentro = hojas_de_caja();
    dentro.extend(cajas(hondo - 1, tope));
    let (no, si) = campos_de_caja(crate::cajas::PESTANA);
    let hojas = serde_json::json!({
        "type": "array", "minItems": 1, "maxItems": tope, "items": { "anyOf": dentro }
    });
    let una = objeto(crate::cajas::PESTANA, no, si, Some(hojas));
    let (no, si) = campos_de_caja(crate::cajas::PESTANAS);
    let todas = serde_json::json!({
        "type": "array", "minItems": 2, "maxItems": crate::cajas::MAX_PESTANAS, "items": una
    });
    v.push(objeto(crate::cajas::PESTANAS, no, si, Some(todas)));
    v
}

/// **La gramatica con la que se le pide UN SOLO elemento**, el que se señalo.
///
/// Lo pidio Moebius el 28-dic: arreglar señalando, «pinchas un boton y dices
/// "este, mas grande"». Lo que lo hace posible de verdad **no es la
/// instruccion, es esto**: el esquema es la gramatica de decodificacion, asi
/// que con un elemento por toda gramatica el modelo **no puede** tocar los
/// demas aunque quiera, ni volver a componer la escena entera. Pedirselo por
/// las buenas y recibir una escena nueva es lo que pasaria si esto fuera un
/// ruego.
///
/// Y de paso es lo mas barato que hay: un elemento son unas 45 fichas, contra
/// las dos mil de una escena.
pub fn esquema_de_un_elemento() -> serde_json::Value {
    serde_json::json!({ "anyOf": formas(Tipo::ALL) })
}

/// El de una hoja de una caja, que es lo que se escribe al retocar una.
pub fn esquema_de_una_hoja() -> serde_json::Value {
    serde_json::json!({ "anyOf": hojas_de_caja() })
}

/// La gramatica de una escena nueva: **o cajas, o un dibujo**.
///
/// Se distinguen en el primer «tipo», y no se mezclan arriba del todo: un
/// dibujo con coordenadas al lado de unas cajas que todavia no tienen sitio
/// caeria encima de ellas. Para eso esta «dibujo», que es una caja mas. Los
/// controles SOLO existen dentro de una caja, asi que un teclado no se puede
/// escribir con coordenadas aunque el modelo quiera.
pub fn esquema_de(tope: usize) -> serde_json::Value {
    let tope = tope.clamp(1, MAX_ELEMENTOS);
    escena_con(serde_json::json!({
        "anyOf": [
            {
                "type": "array", "minItems": 1, "maxItems": tope,
                "items": { "anyOf": cajas_de_arriba(tope) }
            },
            {
                "type": "array", "minItems": 1, "maxItems": tope,
                "items": { "anyOf": formas(&crate::cajas::DIBUJOS) }
            }
        ]
    }))
}

/// La de una escena que YA esta escrita con coordenadas, controles incluidos:
/// una de varias zonas juntas, que se afina como esta.
pub fn esquema_suelto(tope: usize) -> serde_json::Value {
    escena_con(serde_json::json!({
        "type": "array",
        "minItems": 1,
        "maxItems": tope.clamp(1, MAX_ELEMENTOS),
        "items": { "anyOf": formas(Tipo::ALL) }
    }))
}

fn escena_con(elementos: serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Map, Value};

    let lado = || json!({ "type": "integer", "minimum": MIN_LADO, "maximum": MAX_LADO });
    let col = || json!({ "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" });
    // **EL TAMAÑO VA AL FINAL, DESPUES DE LOS ELEMENTOS.** El esquema es la
    // gramatica de decodificacion y ordena las claves, asi que con el tamaño
    // delante el modelo tenia que decir cuanto mide la ventana ANTES de haber
    // escrito lo que va dentro: un numero adivinado. Lo pidio Moebius el
    // 27-dic -- «no caben dentro de la ventana o el tamaño de la misma es
    // incorrecto» -- y esto es lo que le deja CONTARLO.
    let mut raiz: Map<String, Value> = Map::new();
    raiz.insert("titulo".into(), json!({ "type": "string" }));
    raiz.insert("fondo".into(), col());
    raiz.insert("frente".into(), col());
    raiz.insert("elementos".into(), elementos);
    raiz.insert("ancho".into(), lado());
    raiz.insert("alto".into(), lado());
    json!({
        "type": "object",
        "required": ["titulo", "fondo", "frente", "elementos", "ancho", "alto"],
        "additionalProperties": false,
        "properties": Value::Object(raiz)
    })
}

/// El esquema con el tope del formato, para quien no sabe de ventanas.
pub fn esquema() -> serde_json::Value {
    esquema_de(MAX_ELEMENTOS)
}

#[cfg(test)]
#[path = "escena_tests.rs"]
mod tests;
