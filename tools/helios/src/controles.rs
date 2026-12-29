//! El aspecto de los controles: botones, cajas de escribir, interruptores,
//! casillas, deslizadores, listas que se llenan y pestañas.
//!
//! Lo pidio Moebius el 29-dic: «formas de WinUI con nuestro estilo tecno». Las
//! **formas** son las de WinUI 3, medidas en su codigo (`microsoft-ui-xaml`,
//! `controls/dev/CommonStyles`): esquinas de 4, interruptor de 40x20 con bola
//! de 12 que crece a 14 al pasar por encima, casilla de 20, railes de 4 con
//! bola de 18 y rellenos translucidos que se aclaran al pasar y se apagan al
//! pulsar. Lo **tecno** es nuestro: el acento cian, el filo que se enciende y
//! la letra de la casa. Las letras y los iconos de Microsoft no estan aqui.
//!
//! El modelo solo nombra el control. Ni un pixel de esto lo decide el, y por
//! eso todas las ventanas se parecen.

use crate::escena::{self, Elemento, Escena, Tipo, SI};
use crate::estado::Estado;
use crate::pintor::Lienzo;
use lunarbar::draw::{Rgb, TEXT_ADVANCE, TEXT_BASELINE};

/// El acento del aspecto `tecno` de lunarbar.
const TECNO: Rgb = (0x38, 0xe1, 0xff);
const LETRA: f32 = 16.0;
const RADIO: i32 = 4;
/// Cuanto de «frente» lleva un relleno: quieto, con el raton encima y pulsado.
const RELLENO: [f32; 3] = [0.06, 0.10, 0.03];
const BORDE: f32 = 0.14;
/// Lo que hay a los lados del titulo de una pestaña.
pub const AIRE_DE_TITULO: f32 = 14.0;
/// Media letra mayuscula: lo que se centra es la letra, no su linea.
const MEDIA: f32 = 0.35;

/// Los tres colores con los que se pinta todo.
#[derive(Clone, Copy, Debug)]
pub struct Piel {
    pub fondo: Rgb,
    pub frente: Rgb,
    pub acento: Rgb,
}

impl Piel {
    pub fn de(es: &Escena) -> Piel {
        let fondo = escena::color(&es.fondo).unwrap_or((0x08, 0x0e, 0x1a));
        let frente = escena::color(&es.frente).unwrap_or((0xe6, 0xed, 0xf7));
        Piel {
            fondo,
            frente,
            acento: que_se_vea(TECNO, fondo),
        }
    }

    /// El acento de este control: el suyo si dice color.
    fn suyo(&self, el: &Elemento) -> Rgb {
        escena::color(&el.color).map_or(self.acento, |c| que_se_vea(c, self.fondo))
    }
}

fn que_se_vea(c: Rgb, fondo: Rgb) -> Rgb {
    if escena::contraste(c, fondo) < escena::CONTRASTE {
        escena::hasta_que_se_lea(c, fondo)
    } else {
        c
    }
}

pub fn mezcla(a: Rgb, b: Rgb, k: f32) -> Rgb {
    let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * k).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

fn entre(a: f32, b: f32, k: f32) -> f32 {
    a + (b - a) * k
}

/// El filo de una tarjeta de este color.
pub fn filo_de_tarjeta(tarjeta: Rgb, frente: Rgb) -> Rgb {
    mezcla(tarjeta, frente, 0.10)
}

/// Lo que ocupa el titulo de una pestaña, con su aire.
pub fn ancho_de_titulo(t: &str) -> f32 {
    ancho_de(t, LETRA) + 2.0 * AIRE_DE_TITULO
}

/// Lo que ocupa `t` pintado: cada letra avanza pixeles enteros, y contando los
/// decimales el cursor de una caja se quedaba encima de la ultima.
fn ancho_de(t: &str, px: f32) -> f32 {
    let letra = lunarbar::draw::Canvas::px_advance(px as i32);
    t.chars().count() as f32 * letra as f32
}

/// Donde empieza y donde acaba cada titulo de una tira.
fn titulos(el: &Elemento) -> Vec<(&str, f32, f32)> {
    let pide: f32 = el.titulos().map(ancho_de_titulo).sum();
    let k = (el.ancho / pide.max(1.0)).min(1.0);
    let mut x = el.x;
    el.titulos()
        .map(|t| {
            let w = ancho_de_titulo(t) * k;
            x += w;
            (t, x - w, w)
        })
        .collect()
}

/// El titulo que hay en `x`.
pub fn titulo_en(el: &Elemento, x: f32) -> Option<&str> {
    let v = titulos(el);
    v.iter()
        .find(|(_, a, w)| x >= *a && x < a + w)
        .map(|(t, _, _)| *t)
}

/// Lo que mide de alto una linea de una lista que se llena.
fn alto_de_linea(el: &Elemento) -> f32 {
    (el.letra() * 2.0).max(28.0)
}

/// Las lineas que caben en una lista que se llena.
pub fn lineas_que_caben(el: &Elemento) -> usize {
    (((el.alto - 8.0) / alto_de_linea(el)).floor().max(1.0)) as usize
}

/// Que linea de una lista que se llena hay en `y`, contando desde la primera
/// que se ve.
pub fn linea_en(el: &Elemento, y: f32) -> Option<usize> {
    let n = ((y - el.y - 4.0) / alto_de_linea(el)).floor();
    (n >= 0.0 && (n as usize) < lineas_que_caben(el)).then_some(n as usize)
}

/// Donde empieza el recorrido de la bola de un deslizador, y cuanto mide.
pub fn rail(el: &Elemento) -> (f32, f32) {
    // El numero va a la derecha, con sitio para el mas largo que pueda poner:
    // de 0 a 4 son una cifra, y por el medio hay un 2.84.
    let paso = (el.maximo - el.minimo) / 100.0;
    let letras = [el.minimo, el.minimo + paso, el.maximo - paso, el.maximo]
        .map(|v| el.en_su_paso(v).chars().count())
        .into_iter()
        .max()
        .unwrap_or(1) as f32;
    let numero = letras * LETRA * TEXT_ADVANCE + 12.0;
    (el.x + 9.0, (el.ancho - 18.0 - numero).max(20.0))
}

/// El valor de un deslizador con el raton en `x`.
pub fn valor_en(el: &Elemento, x: f32) -> String {
    let (x0, w) = rail(el);
    el.en_su_paso(entre(el.minimo, el.maximo, ((x - x0) / w).clamp(0.0, 1.0)))
}

/// Si este elemento es un control de los de aqui.
pub fn es_uno(el: &Elemento) -> bool {
    match el.clase() {
        Some(
            Tipo::Boton
            | Tipo::Entrada
            | Tipo::Interruptor
            | Tipo::Casilla
            | Tipo::Deslizador
            | Tipo::Tira,
        ) => true,
        Some(Tipo::Lista) => el.de.trim().is_empty(),
        _ => false,
    }
}

/// Pinta un control. `n` es su sitio en la escena, que es por donde el estado
/// sabe si el raton esta encima.
pub fn pinta<L: Lienzo + ?Sized>(
    cv: &mut L,
    el: &Elemento,
    n: usize,
    est: &Estado,
    piel: Piel,
    rotulo: &str,
) {
    match el.clase() {
        Some(Tipo::Boton) => boton(cv, el, n, est, piel, rotulo),
        Some(Tipo::Entrada) => entrada(cv, el, n, est, piel),
        Some(Tipo::Interruptor) => interruptor(cv, el, n, est, piel, rotulo),
        Some(Tipo::Casilla) => casilla(cv, el, n, est, piel, rotulo),
        Some(Tipo::Deslizador) => deslizador(cv, el, n, est, piel),
        Some(Tipo::Tira) => tira(cv, el, n, est, piel),
        Some(Tipo::Lista) => lista(cv, el, est, piel),
        _ => {}
    }
}

/// Lo que Helios pone por debajo de un control de LunUI: el halo de lo que esta
/// encendido, que es lo tecno, y la linea sobre la que van las pestañas.
pub fn debajo<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, n: usize, est: &Estado, piel: Piel) {
    let (encima, apretado) = (est.encima(n), est.apretado(n));
    let acento = piel.suyo(el);
    let medio = el.y + el.alto / 2.0;
    let puesto = est.puesto(n, est.valor(&el.nombre) == Some(SI));
    match el.clase() {
        Some(Tipo::Boton) => Caja {
            radio: el.radio.max(0.0) as i32,
            ..Caja::de(el)
        }
        .halo(cv, acento, encima * (1.0 - apretado)),
        Some(Tipo::Entrada) if est.con_foco(&el.nombre) => Caja::de(el).halo(cv, acento, 0.6),
        Some(Tipo::Interruptor) => Caja {
            x: el.x,
            y: medio - 10.0,
            w: 40.0,
            h: 20.0,
            radio: 10,
        }
        .halo(cv, acento, (encima * 0.8).max(puesto * 0.7)),
        Some(Tipo::Casilla) => Caja {
            x: el.x,
            y: medio - 10.0,
            w: 20.0,
            h: 20.0,
            radio: RADIO,
        }
        .halo(cv, acento, encima.max(puesto * 0.6)),
        Some(Tipo::Tira) => {
            let abajo = el.y + el.alto - 0.5;
            let raya = [(el.x, abajo), (el.x + el.ancho, abajo)];
            cv.polyline(&raya, 1.0, piel.frente, BORDE);
        }
        _ => {}
    }
}

/// Una caja con las esquinas de WinUI y su filo por fuera.
struct Caja {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radio: i32,
}

impl Caja {
    fn de(el: &Elemento) -> Caja {
        Caja {
            x: el.x,
            y: el.y,
            w: el.ancho,
            h: el.alto,
            radio: RADIO,
        }
    }

    fn llena<L: Lienzo + ?Sized>(&self, cv: &mut L, c: Rgb, a: f32) {
        if a <= 0.0 {
            return;
        }
        let (x, y) = (self.x.round(), self.y.round());
        let (w, h) = ((self.x + self.w).round() - x, (self.y + self.h).round() - y);
        if w >= 1.0 && h >= 1.0 {
            let r = self.radio.min(w as i32 / 2).min(h as i32 / 2).max(0);
            cv.round_rect_a(x as i32, y as i32, w as i32, h as i32, r, c, a);
        }
    }

    fn crecida(&self, d: f32) -> Caja {
        Caja {
            x: self.x - d,
            y: self.y - d,
            w: self.w + 2.0 * d,
            h: self.h + 2.0 * d,
            radio: self.radio + d as i32,
        }
    }

    /// El halo de lo que esta encendido: tres capas que se van apagando.
    fn halo<L: Lienzo + ?Sized>(&self, cv: &mut L, c: Rgb, k: f32) {
        for (d, a) in [(3.0, 0.05), (2.0, 0.08), (1.0, 0.13)] {
            self.crecida(d).llena(cv, c, a * k);
        }
    }

    /// Relleno translucido con filo, sobre lo que haya debajo.
    fn cristal<L: Lienzo + ?Sized>(&self, cv: &mut L, piel: Piel, borde: Rgb, relleno: f32) {
        self.llena(cv, borde, 1.0);
        self.crecida(-1.0).llena(cv, piel.fondo, 1.0);
        self.crecida(-1.0).llena(cv, piel.frente, relleno);
    }
}

fn escribe<L: Lienzo + ?Sized>(cv: &mut L, s: &str, x: f32, medio: f32, px: f32, c: Rgb) {
    let arriba = medio + px * MEDIA - px * TEXT_BASELINE;
    cv.text_px(s, x.round() as i32, arriba.round() as i32, px as i32, c);
}

fn relleno(encima: f32, apretado: f32) -> f32 {
    entre(entre(RELLENO[0], RELLENO[1], encima), RELLENO[2], apretado)
}

fn boton<L: Lienzo + ?Sized>(
    cv: &mut L,
    el: &Elemento,
    n: usize,
    est: &Estado,
    piel: Piel,
    rotulo: &str,
) {
    let (encima, apretado) = (est.encima(n), est.apretado(n));
    let caja = Caja {
        radio: el.radio.max(0.0) as i32,
        ..Caja::de(el)
    };
    let suyo = escena::color(&el.color);
    let a = el.alfa.clamp(0.0, 1.0);
    let letra = match suyo {
        None => {
            caja.halo(cv, piel.acento, encima * (1.0 - apretado));
            let borde = mezcla(
                mezcla(piel.fondo, piel.frente, BORDE),
                piel.acento,
                encima * 0.7,
            );
            caja.cristal(cv, piel, borde, relleno(encima, apretado));
            piel.frente
        }
        Some(c) => {
            // Encendida se aclara y pulsada se apaga, como todo lo demas, y el
            // halo es de su propio color.
            caja.halo(cv, c, encima * (1.0 - apretado));
            let c = mezcla(c, (255, 255, 255), 0.14 * encima);
            let c = mezcla(c, (0, 0, 0), 0.22 * apretado);
            caja.llena(cv, c, a);
            // El filo de luz de arriba, que es lo que la levanta del fondo.
            if apretado < 0.5 && el.alto >= 16.0 {
                let r = (caja.radio as f32).min(el.ancho / 2.0);
                let filo = [(el.x + r, el.y + 0.5), (el.x + el.ancho - r, el.y + 0.5)];
                cv.polyline(&filo, 1.0, (255, 255, 255), 0.22 * a);
            }
            piel.fondo
        }
    };
    let px = crate::pintor::letra_que_cabe(el, rotulo);
    let baja = apretado.round();
    escribe(
        cv,
        rotulo,
        el.x + (el.ancho - ancho_de(rotulo, px)) / 2.0,
        el.y + el.alto / 2.0 + baja,
        px,
        letra,
    );
}

fn entrada<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, n: usize, est: &Estado, piel: Piel) {
    let caja = Caja::de(el);
    let acento = piel.suyo(el);
    let foco = est.con_foco(&el.nombre);
    let encima = est.encima(n);
    let gris = mezcla(piel.fondo, piel.frente, BORDE);
    if foco {
        caja.halo(cv, acento, 0.6);
    }
    caja.cristal(
        cv,
        piel,
        gris,
        if foco { 0.02 } else { relleno(encima, 0.0) },
    );
    // El filo de abajo es lo que dice que aqui se escribe, y escribiendo va
    // doble y del color del acento.
    let (grueso, c) = if foco {
        (2.0, acento)
    } else {
        (1.0, mezcla(piel.fondo, piel.frente, 0.55))
    };
    let y = el.y + el.alto - grueso / 2.0;
    cv.polyline(
        &[(el.x + 2.0, y), (el.x + el.ancho - 2.0, y)],
        grueso,
        c,
        1.0,
    );

    let px = if el.tam > 0.0 { el.letra() } else { LETRA }.min(el.alto * 0.6);
    let (x, medio) = (el.x + 11.0, el.y + el.alto / 2.0);
    let caben = ((el.ancho - 24.0) / ancho_de("0", px).max(1.0))
        .floor()
        .max(1.0) as usize;
    let dice = est.valor(&el.nombre).unwrap_or("");
    let largo = dice.chars().count();
    // Se ve el final, que es donde se esta escribiendo.
    let visto: String = dice.chars().skip(largo.saturating_sub(caben)).collect();
    if visto.is_empty() {
        let pista: String = el.texto.chars().take(caben).collect();
        escribe(
            cv,
            &pista,
            x,
            medio,
            px,
            mezcla(piel.fondo, piel.frente, 0.55),
        );
    } else {
        escribe(cv, &visto, x, medio, px, piel.frente);
    }
    if foco && est.cursor_a_la_vista() {
        let cx = x + ancho_de(&visto, px) + 1.0;
        cv.polyline(
            &[(cx, medio - px * 0.6), (cx, medio + px * 0.6)],
            1.5,
            acento,
            1.0,
        );
    }
}

/// El interruptor: una pildora de 40x20 con la bola a un lado o al otro.
fn interruptor<L: Lienzo + ?Sized>(
    cv: &mut L,
    el: &Elemento,
    n: usize,
    est: &Estado,
    piel: Piel,
    rotulo: &str,
) {
    let acento = piel.suyo(el);
    let (encima, apretado) = (est.encima(n), est.apretado(n));
    let puesto = est.puesto(n, est.valor(&el.nombre) == Some(SI));
    let medio = el.y + el.alto / 2.0;
    let pildora = Caja {
        x: el.x,
        y: medio - 10.0,
        w: 40.0,
        h: 20.0,
        radio: 10,
    };
    pildora.halo(cv, acento, (encima * 0.8).max(puesto * 0.7));
    let filo = mezcla(mezcla(piel.fondo, piel.frente, 0.55), acento, puesto);
    pildora.llena(cv, filo, 1.0);
    let dentro = pildora.crecida(-1.0);
    let hueco = mezcla(piel.fondo, piel.frente, relleno(encima, apretado));
    dentro.llena(cv, mezcla(hueco, acento, puesto), 1.0);
    // La bola crece con el raton encima y se alarga al pulsar.
    let alto = entre(entre(12.0, 14.0, encima), 14.0, apretado);
    let ancho = entre(alto, 17.0, apretado);
    let cx = entre(el.x + 10.0, el.x + 30.0, puesto);
    let bola = Caja {
        x: (cx - ancho / 2.0).clamp(el.x + 3.0, el.x + 37.0 - ancho),
        y: medio - alto / 2.0,
        w: ancho,
        h: alto,
        radio: 7,
    };
    let c = mezcla(mezcla(piel.fondo, piel.frente, 0.75), piel.fondo, puesto);
    bola.llena(cv, c, 1.0);
    escribe(cv, rotulo, el.x + 52.0, medio, LETRA, piel.frente);
}

fn casilla<L: Lienzo + ?Sized>(
    cv: &mut L,
    el: &Elemento,
    n: usize,
    est: &Estado,
    piel: Piel,
    rotulo: &str,
) {
    let puesto = est.puesto(n, est.valor(&el.nombre) == Some(SI));
    let medio = el.y + el.alto / 2.0;
    marca(
        cv,
        (el.x, medio),
        (est.encima(n), est.apretado(n), puesto),
        piel,
        piel.suyo(el),
    );
    escribe(cv, rotulo, el.x + 30.0, medio, LETRA, piel.frente);
}

/// El cuadrado de 20 de una casilla, con su marca.
fn marca<L: Lienzo + ?Sized>(
    cv: &mut L,
    (x, medio): (f32, f32),
    (encima, apretado, puesto): (f32, f32, f32),
    piel: Piel,
    acento: Rgb,
) {
    let caja = Caja {
        x,
        y: medio - 10.0,
        w: 20.0,
        h: 20.0,
        radio: RADIO,
    };
    caja.halo(cv, acento, encima.max(puesto * 0.6));
    let filo = mezcla(piel.fondo, piel.frente, 0.55);
    caja.llena(cv, mezcla(filo, acento, puesto.max(encima * 0.6)), 1.0);
    let hueco = mezcla(piel.fondo, piel.frente, relleno(encima, apretado));
    caja.crecida(-1.0)
        .llena(cv, mezcla(hueco, acento, puesto), 1.0);
    if puesto > 0.05 {
        let p = [
            (x + 5.0, medio + 0.5),
            (x + 8.5, medio + 4.0),
            (x + 15.0, medio - 4.0),
        ];
        // Se dibuja de izquierda a derecha segun se enciende.
        let mut v = vec![p[0]];
        let k = (puesto * 2.0).min(1.0);
        v.push((entre(p[0].0, p[1].0, k), entre(p[0].1, p[1].1, k)));
        if puesto > 0.5 {
            let k = puesto * 2.0 - 1.0;
            v.push((entre(p[1].0, p[2].0, k), entre(p[1].1, p[2].1, k)));
        }
        cv.polyline(&v, 2.0, piel.fondo, 1.0);
    }
}

fn deslizador<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, n: usize, est: &Estado, piel: Piel) {
    let acento = piel.suyo(el);
    let (encima, apretado) = (est.encima(n), est.apretado(n));
    let dice = est.valor(&el.nombre).unwrap_or("");
    let v = escena::paso_de(dice).map_or(el.minimo, |v| v as f32);
    let (x0, w) = rail(el);
    let largo = (el.maximo - el.minimo).max(f32::MIN_POSITIVE);
    let k = ((v - el.minimo) / largo).clamp(0.0, 1.0);
    let medio = el.y + el.alto / 2.0;
    let todo = Caja {
        x: x0 - 9.0,
        y: medio - 2.0,
        w: w + 18.0,
        h: 4.0,
        radio: 2,
    };
    todo.llena(cv, mezcla(piel.fondo, piel.frente, 0.45), 1.0);
    let cx = x0 + w * k;
    let lleno = Caja {
        w: cx - todo.x,
        ..todo
    };
    lleno.halo(cv, acento, 0.5 + encima * 0.5);
    lleno.llena(cv, acento, 1.0);
    // La bola: un disco de 18 del color de un control y su centro de acento,
    // que crece al pasar y encoge al pulsar.
    let disco = |cv: &mut L, d: f32, c: Rgb, a: f32| {
        cv.disc(cx - d / 2.0, medio - d / 2.0, d, c, a);
    };
    disco(cv, 24.0, acento, 0.16 * encima);
    disco(cv, 18.0, mezcla(piel.fondo, piel.frente, 0.35), 1.0);
    disco(cv, 16.0, mezcla(piel.fondo, piel.frente, 0.12), 1.0);
    disco(
        cv,
        entre(entre(10.0, 12.0, encima), 8.0, apretado),
        acento,
        1.0,
    );
    escribe(
        cv,
        dice,
        el.x + el.ancho - ancho_de(dice, LETRA),
        medio,
        LETRA,
        piel.frente,
    );
}

fn tira<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, n: usize, est: &Estado, piel: Piel) {
    let acento = piel.suyo(el);
    let abierta = est.valor(&el.nombre).unwrap_or("");
    let medio = el.y + el.alto / 2.0;
    let abajo = el.y + el.alto - 0.5;
    cv.polyline(
        &[(el.x, abajo), (el.x + el.ancho, abajo)],
        1.0,
        piel.frente,
        BORDE,
    );
    let bajo_el_raton = est.raton().and_then(|(x, _)| titulo_en(el, x));
    for (t, x, w) in titulos(el) {
        let esta = t == abierta;
        let encima = if bajo_el_raton == Some(t) {
            est.encima(n)
        } else {
            0.0
        };
        let caja = Caja {
            x: x + 2.0,
            y: el.y + 2.0,
            w: w - 4.0,
            h: el.alto - 6.0,
            radio: RADIO,
        };
        caja.llena(
            cv,
            piel.frente,
            if esta { 0.08 } else { 0.0 } + 0.06 * encima,
        );
        let c = if esta {
            piel.frente
        } else {
            mezcla(piel.fondo, piel.frente, entre(0.65, 1.0, encima))
        };
        let px = LETRA.min((w - 8.0) / (t.chars().count().max(1) as f32 * TEXT_ADVANCE));
        let tx = x + (w - ancho_de(t, px)) / 2.0;
        escribe(cv, t, tx, medio - 1.0, px.max(6.0), c);
        if esta {
            let raya = Caja {
                x: x + w / 2.0 - 12.0,
                y: abajo - 2.5,
                w: 24.0,
                h: 3.0,
                radio: 1,
            };
            raya.halo(cv, acento, 1.0);
            raya.llena(cv, acento, 1.0);
        }
    }
}

/// Una lista que se llena: cada linea con su casilla.
fn lista<L: Lienzo + ?Sized>(cv: &mut L, el: &Elemento, est: &Estado, piel: Piel) {
    let acento = piel.suyo(el);
    let gris = mezcla(piel.fondo, piel.frente, BORDE);
    Caja::de(el).cristal(cv, piel, gris, 0.03);
    let Some(l) = est.lista(&el.nombre) else {
        return;
    };
    let px = el.letra();
    let alto = alto_de_linea(el);
    let caben = lineas_que_caben(el);
    let letras = ((el.ancho - 52.0) / (px * TEXT_ADVANCE)).floor().max(1.0) as usize;
    let raton = est
        .raton()
        .filter(|(x, _)| *x >= el.x && *x <= el.x + el.ancho)
        .and_then(|(_, y)| linea_en(el, y));
    for (i, linea) in l.lineas.iter().skip(l.desde).take(caben).enumerate() {
        let y = el.y + 4.0 + alto * i as f32;
        let encima = f32::from(raton == Some(i));
        Caja {
            x: el.x + 4.0,
            y: y + 1.0,
            w: el.ancho - 8.0,
            h: alto - 2.0,
            radio: RADIO,
        }
        .llena(cv, piel.frente, 0.06 * encima);
        let hecha = l.hechas.get(l.desde + i) == Some(&true);
        marca(
            cv,
            (el.x + 12.0, y + alto / 2.0),
            (encima, 0.0, f32::from(hecha)),
            piel,
            acento,
        );
        let mut s: String = linea.chars().take(letras).collect();
        if linea.chars().count() > letras {
            s.pop();
            s.push('…');
        }
        let c = if hecha {
            mezcla(piel.fondo, piel.frente, 0.5)
        } else {
            piel.frente
        };
        let (x, medio) = (el.x + 42.0, y + alto / 2.0);
        escribe(cv, &s, x, medio, px, c);
        if hecha {
            cv.polyline(&[(x, medio), (x + ancho_de(&s, px), medio)], 1.0, c, 1.0);
        }
    }
    // Cuanto hay por encima y por debajo, si no cabe.
    let total = l.lineas.len();
    if total > caben {
        let h = (el.alto - 8.0) * caben as f32 / total as f32;
        let y = el.y + 4.0 + (el.alto - 8.0) * l.desde as f32 / total as f32;
        Caja {
            x: el.x + el.ancho - 6.0,
            y,
            w: 3.0,
            h,
            radio: 1,
        }
        .llena(cv, piel.frente, 0.45);
    }
}

#[cfg(test)]
#[path = "controles_tests.rs"]
mod tests;
