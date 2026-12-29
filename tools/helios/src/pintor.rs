//! Drawing a scene. This is the whole interpreter: a `match` over nine shapes.
//!
//! It is written to be total. Every number in a scene has already been bounded
//! by `Escena::revisar`, and everything here still clamps, so no scene can
//! make this panic, allocate without bound or loop. That is deliberate:
//! `panic = "abort"` is on in release, so a panic in here is not a bad frame,
//! it is the window disappearing — and the scene came from a model, which is
//! to say from nobody who can be asked to test it.
//!
//! Motion is a function of `t` alone. Nothing accumulates between frames, so a
//! dropped frame moves nothing out of step and the same `t` always draws the
//! same picture — which is what lets `--dump` render frame 37 of an animation
//! on a machine with no compositor and get exactly what the screen would show.

use crate::escena::{
    color, Elemento, Escena, Lectura, Serie, Tipo, MAX_MUESTRAS, MAX_TAM, MIN_TAM, TAM,
};
use crate::estado::Estado;
use crate::medidas::Medidas;
use lunarbar::draw::{Canvas, Rgb};

/// What a scene is painted onto.
///
/// Seven calls: everything in this file goes through them, and that is not an
/// accident of the CPU painter but the whole surface Helios needs. It is a
/// trait so that **the same interpreter draws on the card and on the CPU**:
/// one `match` over nine shapes, one set of rules about baselines, sway and
/// rotation, and two things underneath it. A second copy of this file for
/// wgpu would be two interpreters drifting apart, and the one that drifts is
/// the one nobody can check here, where there is no GPU.
///
/// The names and the argument order are [`Canvas`]', so its implementation is
/// seven forwarding lines and no translation layer to get wrong.
pub trait Lienzo {
    /// Fill the whole thing with one colour.
    fn clear(&mut self, c: Rgb);
    /// A string at `px` pixels, `y` being the TOP of the line.
    fn text_px(&mut self, s: &str, x: i32, y: i32, px: i32, c: Rgb);
    /// A rectangle with corners of radius `rad` (0 is a plain one).
    #[allow(clippy::too_many_arguments)]
    fn round_rect_a(&mut self, x: i32, y: i32, w: i32, h: i32, rad: i32, c: Rgb, a: f32);
    /// A filled polygon, closed.
    fn poly(&mut self, pts: &[(f32, f32)], c: Rgb, a: f32);
    /// An open polyline `t` pixels wide.
    fn polyline(&mut self, pts: &[(f32, f32)], t: f32, c: Rgb, a: f32);
    /// A filled circle; `x`,`y` is the top-left of its box, not its centre.
    fn disc(&mut self, x: f32, y: f32, d: f32, c: Rgb, a: f32);
    /// That circle's outline, `t` pixels wide.
    fn anillo(&mut self, x: f32, y: f32, d: f32, t: f32, c: Rgb, a: f32);
}

impl Lienzo for Canvas {
    fn clear(&mut self, c: Rgb) {
        Canvas::clear(self, c);
    }
    fn text_px(&mut self, s: &str, x: i32, y: i32, px: i32, c: Rgb) {
        Canvas::text_px(self, s, x, y, px, c);
    }
    fn round_rect_a(&mut self, x: i32, y: i32, w: i32, h: i32, rad: i32, c: Rgb, a: f32) {
        Canvas::round_rect_a(self, x, y, w, h, rad, c, a);
    }
    fn poly(&mut self, pts: &[(f32, f32)], c: Rgb, a: f32) {
        Canvas::poly(self, pts, c, a);
    }
    fn polyline(&mut self, pts: &[(f32, f32)], t: f32, c: Rgb, a: f32) {
        Canvas::polyline(self, pts, t, c, a);
    }
    fn disc(&mut self, x: f32, y: f32, d: f32, c: Rgb, a: f32) {
        Canvas::disc(self, x, y, d, c, a);
    }
    fn anillo(&mut self, x: f32, y: f32, d: f32, t: f32, c: Rgb, a: f32) {
        Canvas::ring(self, x, y, d, t, c, a);
    }
}

/// Default stroke width where a scene names none.
const GROSOR: f32 = 2.0;
/// Default samples in a graph where a scene names none.
const MUESTRAS: u32 = 120;

/// Where an element sits this frame: its own position plus its sway.
fn desplazamiento(el: &Elemento, t: f32) -> (f32, f32) {
    if el.vaiven.is_empty() || el.amplitud == 0.0 || el.periodo <= 0.0 {
        return (0.0, 0.0);
    }
    let fase = (t / el.periodo) * std::f32::consts::TAU;
    let d = el.amplitud * fase.sin();
    if el.vaiven == "x" {
        (d, 0.0)
    } else {
        (0.0, d)
    }
}

/// The point a shape turns about: what the scene said, or the middle of the
/// shape's own box.
fn centro(el: &Elemento, t: Tipo) -> (f32, f32) {
    if let Some(c) = el.centro {
        return (c[0], c[1]);
    }
    match t {
        Tipo::Disco | Tipo::Anillo => (el.x + el.diametro / 2.0, el.y + el.diametro / 2.0),
        Tipo::Linea => ((el.x + el.x2) / 2.0, (el.y + el.y2) / 2.0),
        Tipo::Poligono => {
            if el.puntos.is_empty() {
                (el.x, el.y)
            } else {
                let n = el.puntos.len() as f32;
                let sx: f32 = el.puntos.iter().map(|p| p[0]).sum();
                let sy: f32 = el.puntos.iter().map(|p| p[1]).sum();
                (sx / n, sy / n)
            }
        }
        _ => (el.x + el.ancho / 2.0, el.y + el.alto / 2.0),
    }
}

/// Turn `pts` about `(cx, cy)` by `grados`.
fn girar(pts: &mut [(f32, f32)], cx: f32, cy: f32, grados: f32) {
    if grados == 0.0 {
        return;
    }
    let (s, c) = grados.to_radians().sin_cos();
    for p in pts.iter_mut() {
        let (dx, dy) = (p.0 - cx, p.1 - cy);
        *p = (cx + dx * c - dy * s, cy + dx * s + dy * c);
    }
}

/// How much of the size in pixels a capital letter actually fills. Used to
/// centre a key's label on its cap height, which is what the eye reads as the
/// middle of the writing.
const ALTURA_MAYUSCULA: f32 = 0.7;

/// The size text inside a box is drawn at: the largest that fits it with a
/// margin, and never more than the scene asked for.
///
/// The size that FITS always wins, even against a size the model wrote: a
/// label that spills out of its key, or a display that runs off its own box,
/// is worse than one drawn a little smaller than asked.
fn tam_que_cabe(pedido: f32, ancho: f32, alto: f32, letras: f32) -> f32 {
    let por_alto = alto * 0.5;
    let por_ancho = (ancho * 0.8) / (letras * lunarbar::draw::TEXT_ADVANCE);
    let cabe = por_alto.min(por_ancho).clamp(MIN_TAM, MAX_TAM);
    if pedido != 0.0 {
        return pedido.clamp(MIN_TAM, MAX_TAM).min(cabe);
    }
    cabe
}

/// La letra con la que se pinta el rotulo de este boton.
pub(crate) fn letra_de_un_boton(el: &Elemento) -> f32 {
    let n = el.texto.chars().count().max(1) as f32;
    tam_que_cabe(el.tam, el.ancho, el.alto, n)
}

/// The four corners of a rectangle, as a polygon — so a turning rectangle is
/// the same code path as a turning polygon instead of a second one.
fn esquinas(x: f32, y: f32, w: f32, h: f32) -> Vec<(f32, f32)> {
    vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
}

/// Draw one whole frame of `es` at time `t`, with `m` supplying every number
/// and `est` whatever its fields now hold.
///
/// `est` is why a scene can be pressed at all: a named `texto` shows its
/// field's value instead of its own text, and everything else is drawn exactly
/// as it was written. A scene with no fields is drawn the same whatever `est`
/// holds, so `Estado::default()` is the honest argument for one.
pub fn pintar<L: Lienzo + ?Sized>(cv: &mut L, es: &Escena, m: &Medidas, est: &Estado) {
    let fondo = color(&es.fondo).unwrap_or((0x08, 0x0e, 0x1a));
    let frente = color(&es.frente).unwrap_or((0xe6, 0xed, 0xf7));
    cv.clear(fondo);
    let t = m.t();
    for el in &es.elementos {
        let Some(clase) = el.clase() else { continue };
        let c = color(&el.color).unwrap_or(frente);
        let a = el.alfa.clamp(0.0, 1.0);
        let (dx, dy) = desplazamiento(el, t);
        let giro = el.giro * t;
        let (cx, cy) = centro(el, clase);
        let (cx, cy) = (cx + dx, cy + dy);
        match clase {
            Tipo::Campo | Tipo::Reloj => {
                // A display: the value, as large as its box allows and
                // AGAINST ITS RIGHT EDGE, which is where a number is read
                // from in anything that counts.
                let s = m.rellena(&est.rellena(est.muestra(el).unwrap_or(&el.texto)));
                let n = s.chars().count().max(1) as f32;
                let px = tam_que_cabe(el.tam, el.ancho, el.alto, n);
                let ancho = px * lunarbar::draw::TEXT_ADVANCE * n;
                // Una caja muy ancha no pide mas margen: el numero se iria de
                // la vertical de las teclas de debajo.
                let margen = (el.ancho * 0.05).min(16.0);
                let x = el.x + dx + (el.ancho - margen - ancho).max(0.0);
                let base = el.y + dy + el.alto / 2.0 + px * ALTURA_MAYUSCULA / 2.0;
                cv.text_px(
                    &s,
                    x as i32,
                    (base - px * lunarbar::draw::TEXT_BASELINE) as i32,
                    px as i32,
                    c,
                );
            }
            Tipo::Lista => {
                // Una lista: una linea por linea, de arriba abajo y pegada al
                // borde izquierdo, que es como se lee una lista de nombres.
                // Lo que no cabe en la caja NO se pinta: media linea cortada
                // por el borde de abajo se lee como un fallo de dibujo.
                let (lineas, queja) = est
                    .ensena(&el.nombre)
                    .map(|(l, q)| (l.to_vec(), q.map(|s| s.to_string())))
                    .unwrap_or_default();
                let px = if el.tam == 0.0 {
                    TAM
                } else {
                    el.tam.clamp(MIN_TAM, MAX_TAM)
                };
                let salto = px * 1.4;
                let margen = px * 0.3;
                // Una queja ocupa el sitio de las lineas: es lo unico que hay
                // que decir, y decirlo es mejor que una caja vacia.
                let v: Vec<String> = match &queja {
                    Some(q) => vec![q.clone()],
                    None => lineas,
                };
                let caben = ((el.alto - margen) / salto).floor().max(0.0) as usize;
                for (i, l) in v.iter().take(caben).enumerate() {
                    let y = el.y + dy + margen + salto * i as f32 + px;
                    cv.text_px(
                        l,
                        (el.x + dx + margen) as i32,
                        (y - px * lunarbar::draw::TEXT_BASELINE) as i32,
                        px as i32,
                        c,
                    );
                }
            }
            Tipo::Juego => {
                pinta_el_tablero(cv, el, est, dx, dy, c, a);
            }
            Tipo::Texto => {
                let px = if el.tam == 0.0 {
                    TAM
                } else {
                    el.tam.clamp(MIN_TAM, MAX_TAM)
                };
                let s = m.rellena(&est.rellena(est.muestra(el).unwrap_or(&el.texto)));
                // **«y» is the BASELINE of the text, not the top of it**, the
                // way SVG means it in a `<text>`. Every other shape takes
                // «y» as its top edge, which is also what SVG means in a
                // `<rect>`, so the two together are the convention the model
                // already has: it places text inside a box by writing the
                // baseline, and gets it right without being asked.
                //
                // Taking it as the top is what put every key's label on the
                // bottom edge of its key in the calculator of 27-dic: the
                // label was drawn a whole «tam» lower than the model meant.
                let arriba = (el.y + dy) - px * lunarbar::draw::TEXT_BASELINE;
                cv.text_px(&s, (el.x + dx) as i32, arriba as i32, px as i32, c);
            }
            Tipo::Boton => {
                // One shape, so a key cannot come out without its label.
                // Filled in its own colour, and the label in the scene's
                // BACKGROUND colour: a key is a hole in the background with
                // the writing showing through, and that way the label is
                // legible on any colour the model picks without it having to
                // choose two that go together.
                let x = el.x + dx;
                let y = el.y + dy;
                cv.round_rect_a(
                    x as i32,
                    y as i32,
                    el.ancho as i32,
                    el.alto as i32,
                    el.radio.max(0.0) as i32,
                    c,
                    a,
                );
                let s = m.rellena(&est.rellena(&el.texto));
                let n = s.chars().count().max(1) as f32;
                let px = tam_que_cabe(el.tam, el.ancho, el.alto, n);
                let ancho = px * lunarbar::draw::TEXT_ADVANCE * n;
                // The cap height is what the eye centres on, not the line.
                let base = y + el.alto / 2.0 + px * ALTURA_MAYUSCULA / 2.0;
                cv.text_px(
                    &s,
                    (x + (el.ancho - ancho) / 2.0) as i32,
                    (base - px * lunarbar::draw::TEXT_BASELINE) as i32,
                    px as i32,
                    fondo,
                );
            }
            Tipo::Rect => {
                if giro == 0.0 && el.radio > 0.0 {
                    // The rounded case keeps the rounded-rect path: turning it
                    // would mean rotating four arcs, and a rounded plate is
                    // never what a scene spins.
                    cv.round_rect_a(
                        (el.x + dx) as i32,
                        (el.y + dy) as i32,
                        el.ancho as i32,
                        el.alto as i32,
                        el.radio as i32,
                        c,
                        a,
                    );
                } else {
                    let mut p = esquinas(el.x + dx, el.y + dy, el.ancho, el.alto);
                    girar(&mut p, cx, cy, giro);
                    cv.poly(&p, c, a);
                }
            }
            Tipo::Marco => {
                let g = if el.grosor == 0.0 { GROSOR } else { el.grosor };
                let mut p = esquinas(el.x + dx, el.y + dy, el.ancho, el.alto);
                girar(&mut p, cx, cy, giro);
                p.push(p[0]);
                cv.polyline(&p, g, c, a);
            }
            Tipo::Disco => cv.disc(el.x + dx, el.y + dy, el.diametro, c, a),
            Tipo::Anillo => {
                let g = if el.grosor == 0.0 { GROSOR } else { el.grosor };
                cv.anillo(el.x + dx, el.y + dy, el.diametro, g, c, a);
            }
            Tipo::Linea => {
                let g = if el.grosor == 0.0 { GROSOR } else { el.grosor };
                let mut p = vec![(el.x + dx, el.y + dy), (el.x2 + dx, el.y2 + dy)];
                girar(&mut p, cx, cy, giro);
                cv.polyline(&p, g, c, a);
            }
            Tipo::Poligono => {
                let mut p: Vec<(f32, f32)> =
                    el.puntos.iter().map(|q| (q[0] + dx, q[1] + dy)).collect();
                girar(&mut p, cx, cy, giro);
                cv.poly(&p, c, a);
            }
            Tipo::Barra => barra(cv, el, m, &Tinta { c, a, d: (dx, dy) }, fondo),
            Tipo::Grafica => grafica(cv, el, m, &Tinta { c, a, d: (dx, dy) }),
            Tipo::Traza => traza(cv, el, est, &Tinta { c, a, d: (dx, dy) }),
        }
    }
}

/// How full a bar is: the series over its full scale, clamped.
fn fraccion(el: &Elemento, m: &Medidas, s: Serie) -> f32 {
    (m.valor(s) / tope(el, m, s)).clamp(0.0, 1.0)
}

/// The full scale of a bar or a graph.
///
/// The scene's own `maximo` when it gave one. Otherwise the series' natural
/// scale, RAISED to the highest reading of the run if that is higher: Helios
/// draws as fast as it can and asks nothing of the monitor (Moebius asked for
/// it that way), so a window on his machine reads 1120 fps where the natural
/// scale is 240, and a bar pinned at full tells nobody anything. Growing to
/// fit keeps it a measurement instead of an ornament.
pub fn tope(el: &Elemento, m: &Medidas, s: Serie) -> f32 {
    if el.maximo > 0.0 {
        return el.maximo;
    }
    let visto = m.extremo(s, Lectura::Maximo);
    s.escala().max(visto)
}

/// What a shape is drawn with this frame: its colour, its alpha, and where it
/// has swayed to. Together rather than as four arguments: `barra` wanted eight
/// and the pair is what the other shapes pass around anyway.
struct Tinta {
    c: (u8, u8, u8),
    a: f32,
    d: (f32, f32),
}

fn barra<L: Lienzo + ?Sized>(
    cv: &mut L,
    el: &Elemento,
    m: &Medidas,
    t: &Tinta,
    fondo: (u8, u8, u8),
) {
    let (c, a, (dx, dy)) = (t.c, t.a, t.d);
    let Some(s) = el.serie() else { return };
    let (x, y) = ((el.x + dx) as i32, (el.y + dy) as i32);
    let (w, h) = (el.ancho as i32, el.alto as i32);
    let f = fraccion(el, m, s);
    // The well is the background lifted a little, so the empty part of the bar
    // reads as part of the bar and not as a hole in the scene.
    let well = (
        fondo.0.saturating_add(0x12),
        fondo.1.saturating_add(0x14),
        fondo.2.saturating_add(0x1c),
    );
    cv.round_rect_a(x, y, w, h, el.radio as i32, well, a);
    // Horizontal or vertical by shape, not by a field: a bar taller than it is
    // wide is a column, and asking the model to also say so is one more thing
    // for it to get wrong.
    if w >= h {
        let lleno = ((w as f32) * f) as i32;
        if lleno > 0 {
            cv.round_rect_a(x, y, lleno, h, el.radio as i32, c, a);
        }
    } else {
        let lleno = ((h as f32) * f) as i32;
        if lleno > 0 {
            cv.round_rect_a(x, y + (h - lleno), w, lleno, el.radio as i32, c, a);
        }
    }
}

fn grafica<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, m: &Medidas, t: &Tinta) {
    let (c, a, (dx, dy)) = (t.c, t.a, t.d);
    let Some(s) = el.serie() else { return };
    let n = if el.muestras == 0 {
        MUESTRAS
    } else {
        el.muestras.min(MAX_MUESTRAS)
    } as usize;
    let datos = m.historia(s, n);
    if datos.len() < 2 {
        return;
    }
    let (x, y) = (el.x + dx, el.y + dy);
    let (w, h) = (el.ancho.max(1.0), el.alto.max(1.0));
    // The trace is scaled to the biggest sample on screen, with the series'
    // own full scale as the floor, so a quiet graph does not amplify noise
    // into a mountain range and a busy one is not clipped.
    let techo = datos
        .iter()
        .copied()
        .fold(0.0f32, f32::max)
        .max(if el.maximo > 0.0 {
            el.maximo
        } else {
            s.escala()
        })
        .max(1.0e-3);
    let paso = w / (datos.len() - 1).max(1) as f32;
    let pts: Vec<(f32, f32)> = datos
        .iter()
        .enumerate()
        .map(|(i, v)| (x + paso * i as f32, y + h - (v / techo).clamp(0.0, 1.0) * h))
        .collect();
    let g = if el.grosor == 0.0 { GROSOR } else { el.grosor };
    cv.polyline(&pts, g, c, a);
}

/// **Una traza**: los numeros que manda otra ventana por un canal.
///
/// Lo mismo que una `grafica` dibuja de una medida de Helios, esto lo dibuja
/// de lo que llega por el canal. Son dos formas y no una bandera en `grafica`
/// porque asi el esquema sigue siendo total: una grafica no puede salir sin su
/// serie ni una traza sin su canal, y la gramatica es lo que hace imposible
/// olvidar cualquiera de las dos.
///
/// **Lo que llega es texto, y lo que no es un numero no cuenta**: un canal lo
/// llena otra ventana, o sea en ultimo termino una persona escribiendo, asi
/// que una coma, una palabra o una linea en blanco por medio no pueden dejar
/// la traza en blanco.
fn traza<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, est: &Estado, t: &Tinta) {
    let (c, a, (dx, dy)) = (t.c, t.a, t.d);
    let n = if el.muestras == 0 {
        MAX_MUESTRAS
    } else {
        el.muestras.min(MAX_MUESTRAS)
    } as usize;
    let datos = numeros(est.canal(&el.canal).unwrap_or_default(), n);
    if datos.len() < 2 {
        return;
    }
    let (x, y) = (el.x + dx, el.y + dy);
    let (w, h) = (el.ancho.max(1.0), el.alto.max(1.0));
    // La escala la ponen los propios numeros, de su minimo a su maximo: una
    // traza no tiene una «escala natural» como la tiene una medida, y clavarla
    // en cero dejaria plana una lista de numeros grandes y parecidos.
    // Con un «maximo» escrito en la escena, la escala es de cero a ese numero,
    // como en una barra; sin el, la ponen los propios numeros.
    let (lo, hi) = if el.maximo > 0.0 {
        (0.0, el.maximo)
    } else {
        (
            datos.iter().copied().fold(f32::INFINITY, f32::min),
            datos.iter().copied().fold(f32::NEG_INFINITY, f32::max),
        )
    };
    let rango = (hi - lo).max(1.0e-3);
    let alto_de = |v: f32| ((v - lo) / rango).clamp(0.0, 1.0);
    let paso = w / (datos.len() - 1).max(1) as f32;
    let pts: Vec<(f32, f32)> = datos
        .iter()
        .enumerate()
        .map(|(i, v)| (x + paso * i as f32, y + h - alto_de(*v) * h))
        .collect();
    let g = if el.grosor == 0.0 { GROSOR } else { el.grosor };
    cv.polyline(&pts, g, c, a);
}

/// Los numeros que hay en un texto, hasta `tope`, **de los ultimos**.
///
/// De los ultimos porque una traza enseña lo que esta pasando: con una lista
/// mas larga que la ventana, lo que sobra es el principio.
fn numeros(s: &str, tope: usize) -> Vec<f32> {
    let v: Vec<f32> = s
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e'))
        .filter_map(|t| t.parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .collect();
    let desde = v.len().saturating_sub(tope.max(2));
    v[desde..].to_vec()
}

#[cfg(test)]
#[path = "pintor_tests.rs"]
mod tests;

/// **Un tablero**: la rejilla, lo que hay en cada casilla y nada mas.
///
/// El marcador NO se pinta aqui: va en un `{tablero}` de un texto de al lado,
/// que es donde el modelo quiera ponerlo. Un tablero dibuja casillas.
///
/// Las piezas son discos y rayas, no letras: una «X» y una «O» de la fuente se
/// leen igual de bien, pero a tamaño de casilla salen con el hueco de la linea
/// base encima y debajo, y centrarlas seria medir la fuente. Un aspa de dos
/// trazos y un anillo caen clavados en el centro de su casilla a cualquier
/// tamaño.
#[allow(clippy::too_many_arguments)]
fn pinta_el_tablero<L: Lienzo + ?Sized>(
    cv: &mut L,
    el: &Elemento,
    est: &Estado,
    dx: f32,
    dy: f32,
    c: Rgb,
    a: f32,
) {
    let x0 = el.x + dx;
    let y0 = el.y + dy;
    // Sin partida no hay tablero: un `helios` viejo contra un `heliosd` que
    // nombra un juego que este no conoce. Se pinta el marco y se deja asi, que
    // es lo mismo que hace una lista que no se pudo leer.
    let Some(p) = est.partida(&el.nombre) else {
        cv.round_rect_a(
            x0 as i32,
            y0 as i32,
            el.ancho as i32,
            el.alto as i32,
            0,
            c,
            a * 0.25,
        );
        return;
    };
    // La rejilla la reparte `juego::rejilla`, que es la MISMA cuenta que decide
    // en que casilla se pulso: con una copia aqui, el tablero se pintaria en un
    // sitio y se jugaria en otro.
    let (ox, oy, paso) = crate::juego::rejilla(p.columnas(), p.filas(), el.ancho, el.alto);
    let (x0, y0) = (x0 + ox, y0 + oy);
    let hueco = (paso * 0.08).max(1.0);
    for f in 0..p.filas() {
        for col in 0..p.columnas() {
            let cx = x0 + paso * col as f32;
            let cy = y0 + paso * f as f32;
            let lado = paso - hueco;
            let casilla = p.casilla(col, f);
            // La casilla tapada se pinta LLENA y la destapada vacia, que es al
            // reves de lo que parece: lo tapado es lo que sobresale.
            let llena = matches!(casilla, crate::juego::Casilla::Tapada);
            if llena {
                cv.round_rect_a(
                    cx as i32,
                    cy as i32,
                    lado as i32,
                    lado as i32,
                    (paso * 0.12) as i32,
                    c,
                    a,
                );
            } else {
                cv.round_rect_a(
                    cx as i32,
                    cy as i32,
                    lado as i32,
                    lado as i32,
                    (paso * 0.12) as i32,
                    c,
                    a * 0.18,
                );
            }
            let margen = lado * 0.22;
            let (ix, iy, il) = (cx + margen, cy + margen, lado - margen * 2.0);
            match casilla {
                crate::juego::Casilla::Vacia | crate::juego::Casilla::Tapada => {}
                crate::juego::Casilla::Ficha('O') => {
                    cv.anillo(ix, iy, il, (il * 0.16).max(1.0), c, a);
                }
                crate::juego::Casilla::Ficha(_) => {
                    let t = (il * 0.16).max(1.0);
                    cv.polyline(&[(ix, iy), (ix + il, iy + il)], t, c, a);
                    cv.polyline(&[(ix + il, iy), (ix, iy + il)], t, c, a);
                }
                crate::juego::Casilla::Mina => {
                    cv.disc(ix, iy, il, c, a);
                }
                crate::juego::Casilla::Vecinas(0) => {}
                crate::juego::Casilla::Vecinas(n) => {
                    // El numero va DENTRO de la casilla destapada, asi que en
                    // el color de la escena y no en el del fondo: lo que
                    // sobresale aqui es lo tapado.
                    let px = lado * 0.62;
                    let ancho = px * lunarbar::draw::TEXT_ADVANCE;
                    let base = cy + lado / 2.0 + px * ALTURA_MAYUSCULA / 2.0;
                    cv.text_px(
                        &n.to_string(),
                        (cx + (lado - ancho) / 2.0) as i32,
                        (base - px * lunarbar::draw::TEXT_BASELINE) as i32,
                        px as i32,
                        c,
                    );
                }
            }
        }
    }
}
