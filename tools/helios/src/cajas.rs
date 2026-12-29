//! Filas, columnas y rejillas: el modelo dice el orden y taffy hace la cuenta.
//!
//! Lo pidio Moebius el 29-dic: «empezamos con taffy y la completamos segun
//! diga el diseño mediante computo». Un modelo decide bien QUE va encima de
//! que y cuantas teclas hay por fila, y suma mal: hasta aqui escribia cuatro
//! numeros por tecla y Helios se los enderezaba despues ([`crate::teclas`]).
//! Escrito como cajas, esos numeros no existen y no pueden estar mal.
//!
//! **Lo que sale de aqui es la escena de siempre**, una lista de formas con
//! coordenadas: el pintor, los controles, la memoria y los clics no saben que
//! hubo cajas. El arbol se guarda aparte para volver a colocarlo cuando la
//! ventana cambia de tamaño y para enseñarselo al modelo al afinar.

use crate::escena::{self, Elemento, Escena, Tipo, MAX_LADO, MIN_LADO};
use taffy::prelude::*;

/// Las cajas que reparten el sitio entre sus «hijos».
pub const FILA: &str = "fila";
pub const COLUMNA: &str = "columna";
pub const REJILLA: &str = "rejilla";
/// Un dibujo con coordenadas propias que ocupa una casilla como cualquier otra
/// cosa: un reloj de agujas encima de sus botones.
pub const DIBUJO: &str = "dibujo";

/// Las que valen a cualquier altura, en el orden en que se le cuentan al
/// modelo.
pub const CAJAS: [&str; 4] = [COLUMNA, FILA, REJILLA, DIBUJO];
/// Varias paginas en el mismo sitio, con sus titulos encima. Solo arriba del
/// todo, y dentro solo lleva [`PESTANA`].
pub const PESTANAS: &str = "pestanas";
/// Una de esas paginas: una columna con titulo.
pub const PESTANA: &str = "pestana";
pub const MAX_PESTANAS: usize = 6;
/// Las paginas de unas pestañas, una encima de otra. Es de aqui dentro: nadie
/// la escribe.
const PAGINAS: &str = "paginas";

/// Las formas que se ponen dentro de una caja diciendo solo que son: el sitio
/// y el tamaño los pone Helios.
pub const HOJAS: [Tipo; 16] = [
    Tipo::Texto,
    Tipo::Campo,
    Tipo::Boton,
    Tipo::Entrada,
    Tipo::Interruptor,
    Tipo::Casilla,
    Tipo::Deslizador,
    Tipo::Reloj,
    Tipo::Lista,
    Tipo::Juego,
    Tipo::Traza,
    Tipo::Barra,
    Tipo::Grafica,
    Tipo::Formula,
    Tipo::Curva,
    Tipo::Trazo,
];

/// Las formas que se dibujan con coordenadas.
pub const DIBUJOS: [Tipo; 13] = [
    Tipo::Texto,
    Tipo::Rect,
    Tipo::Marco,
    Tipo::Disco,
    Tipo::Anillo,
    Tipo::Linea,
    Tipo::Poligono,
    Tipo::Trazo,
    Tipo::Curva,
    Tipo::Formula,
    Tipo::Barra,
    Tipo::Grafica,
    Tipo::Traza,
];

/// Cuantas cajas caben una dentro de otra, contando la de fuera.
pub const HONDO: usize = 3;

/// Con cuantas teclas es un teclado y no un par de botones.
const TECLADO: usize = 6;

const HUECO: f32 = 10.0;
const MARGEN: f32 = 20.0;
/// El margen de una caja con color, que es una tarjeta: sin el, lo de dentro
/// tocaria su borde.
const MARGEN_TARJETA: f32 = 14.0;
/// Las esquinas de una tarjeta y las de un control, las de WinUI 3
/// (`OverlayCornerRadius` y `ControlCornerRadius`).
const RADIO_TARJETA: f32 = 8.0;
const RADIO: f32 = 4.0;
/// Lo que mide una linea de texto respecto de su letra.
const LINEA: f32 = 1.35;
/// Un texto mas largo que esto se parte en lineas en vez de ensanchar la
/// ventana.
const TEXTO_LARGO: f32 = 460.0;
/// Hasta cuanto se estira la ventana porque el modelo la pidiera mayor.
const ESTIRA: f32 = 1.5;
/// Lo menos que mide una ventana hecha de cajas.
const ANCHO_MINIMO: f32 = 220.0;

/// Si este elemento es una caja.
pub fn es_caja(el: &Elemento) -> bool {
    es_nombre_de_caja(&el.tipo)
}

pub fn es_nombre_de_caja(tipo: &str) -> bool {
    CAJAS.contains(&tipo) || [PESTANAS, PESTANA, PAGINAS].contains(&tipo)
}

/// Unas pestañas guardan cual esta abierta bajo su nombre, asi que necesitan
/// uno que no lleve nadie mas, y cada pagina un titulo distinto.
pub fn nombra_las_pestanas(els: &mut [Elemento]) -> Vec<String> {
    let mut cogidos: Vec<String> = hojas(els).into_iter().map(|h| h.nombre).collect();
    let mut dicho = Vec::new();
    for el in els.iter_mut().filter(|el| el.tipo == PESTANAS) {
        let suyo = el.nombre.trim().to_string();
        if suyo.is_empty() || cogidos.contains(&suyo) {
            el.nombre = escena::nombre_libre(PESTANAS, &cogidos);
            dicho.push(format!("some «pestanas» are now called «{}»", el.nombre));
        }
        cogidos.push(el.nombre.clone());
        let mut titulos: Vec<String> = Vec::new();
        for (n, p) in el.hijos.iter_mut().enumerate() {
            let limpio = p.texto.split_whitespace().collect::<Vec<_>>().join(" ");
            p.texto = limpio.chars().take(24).collect();
            if p.texto.is_empty() || titulos.contains(&p.texto) {
                p.texto = format!("{} {}", p.texto, n + 1).trim().to_string();
            }
            titulos.push(p.texto.clone());
        }
    }
    dicho
}

/// Si hay alguna caja que colocar.
pub fn hay(elementos: &[Elemento]) -> bool {
    elementos.iter().any(es_caja)
}

/// Las hojas del arbol en orden, cada una con su numero, para sanearlas como
/// una escena corriente. Las que no dicen su tamaño llevan el que tendrian
/// solas, o se quitarian por no medir nada.
pub fn hojas(arbol: &[Elemento]) -> Vec<Elemento> {
    fn anda(els: &[Elemento], v: &mut Vec<Elemento>) {
        for el in els {
            if es_caja(el) {
                anda(&el.hijos, v);
                continue;
            }
            let mut h = el.clone();
            h.hoja = Some(v.len());
            if con_medida(&h) {
                let (w, a) = natural(&h);
                (h.ancho, h.alto) = (w, a);
            }
            v.push(h);
        }
    }
    let mut v = Vec::new();
    anda(arbol, &mut v);
    v
}

/// El mismo arbol con las hojas ya saneadas: la que se quito se va, y con ella
/// la caja que se quede vacia.
pub fn poda(arbol: Vec<Elemento>, saneadas: &[Elemento]) -> Vec<Elemento> {
    fn anda(els: Vec<Elemento>, sanas: &[Elemento], n: &mut usize) -> Vec<Elemento> {
        els.into_iter()
            .filter_map(|mut el| {
                if es_caja(&el) {
                    el.hijos = anda(std::mem::take(&mut el.hijos), sanas, n);
                    return (!el.hijos.is_empty()).then_some(el);
                }
                let mia = Some(*n);
                *n += 1;
                let mut sana = sanas.iter().find(|s| s.hoja == mia)?.clone();
                // El tamaño que se le puso era para pasar la revision.
                (sana.ancho, sana.alto, sana.hoja) = (el.ancho, el.alto, None);
                Some(sana)
            })
            .collect()
    }
    anda(arbol, saneadas, &mut 0)
}

/// Lo que le falta a un teclado para servir: su pantalla y su «=».
///
/// El 29-dic gemma4 escribio dieciseis teclas que apuntaban a «display», en
/// cuatro rejillas, sin ningun «display» y sin «=». No hay nada que adivinar:
/// el nombre lo dicen las teclas, y el sitio de una pantalla es encima.
pub fn completa_los_teclados(els: &mut Vec<Elemento>) -> Vec<String> {
    use escena::Accion;
    fn anda<'a>(els: &'a [Elemento], v: &mut Vec<&'a Elemento>) {
        for el in els {
            v.push(el);
            anda(&el.hijos, v);
        }
    }
    /// Una rejilla por fila es una rejilla: separadas, cada una es una tarjeta.
    fn junta(els: &mut Vec<Elemento>) {
        let teclas = |el: &Elemento| {
            el.tipo == REJILLA
                && el.columnas > 1
                && el.hijos.iter().all(|h| h.tipo == Tipo::Boton.nombre())
        };
        let llena = |el: &Elemento| {
            let n: u32 = el.hijos.iter().map(|h| h.ocupa.max(1)).sum();
            n.is_multiple_of(el.columnas)
        };
        let mut n = 1;
        while n < els.len() {
            let (a, b) = (&els[n - 1], &els[n]);
            if teclas(a) && teclas(b) && a.columnas == b.columnas && llena(a) {
                let otra = els.remove(n);
                els[n - 1].hijos.extend(otra.hijos);
            } else {
                n += 1;
            }
        }
        els.iter_mut().for_each(|el| junta(&mut el.hijos));
    }
    fn lleva(el: &Elemento, d: &str) -> bool {
        (el.tipo == Tipo::Boton.nombre() && el.destino.trim() == d)
            || el.hijos.iter().any(|h| lleva(h, d))
    }
    /// La caja mas honda que tiene teclas de `d`, para poner una mas al final.
    fn la_de_las_teclas<'a>(els: &'a mut Vec<Elemento>, d: &str) -> Option<&'a mut Vec<Elemento>> {
        let n = els.iter().rposition(|el| lleva(el, d))?;
        if els[n].hijos.is_empty() {
            return Some(els);
        }
        la_de_las_teclas(&mut els[n].hijos, d)
    }

    junta(els);
    let mut dicho = Vec::new();
    let mut todos = Vec::new();
    anda(els, &mut todos);
    let hay: Vec<&str> = todos.iter().map(|el| el.nombre.trim()).collect();
    let escriben = |d: &str| {
        let suya = |el: &&&Elemento| el.accion() == Some(Accion::Escribe) && el.destino.trim() == d;
        let v = todos.iter().filter(suya);
        v.map(|el| el.valor.trim()).collect::<Vec<_>>()
    };
    let mut destinos: Vec<String> = Vec::new();
    for el in &todos {
        let d = el.destino.trim();
        if !d.is_empty() && !destinos.iter().any(|x| x == d) && escriben(d).len() >= TECLADO {
            destinos.push(d.to_string());
        }
    }
    let mut faltan = Vec::new();
    for d in destinos {
        let v = escriben(&d);
        let cifras = v
            .iter()
            .filter(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_digit());
        let signos = v
            .iter()
            .filter(|v| matches!(**v, "+" | "-" | "−" | "*" | "×" | "/" | "÷"));
        let calcula = todos
            .iter()
            .any(|el| el.accion() == Some(Accion::Calcula) && el.destino.trim() == d);
        let es_calculadora = cifras.count() >= 8 && signos.count() >= 2;
        // La misma mañana otra salio con «=» y sin «+».
        let suma = es_calculadora && !todos.iter().any(|el| el.texto.trim() == "+");
        faltan.push((
            !hay.contains(&d.as_str()),
            suma,
            es_calculadora && !calcula,
            d,
        ));
    }
    for (pantalla, suma, igual, d) in faltan {
        if suma {
            if let Some(v) = la_de_las_teclas(els, &d) {
                let signo =
                    |el: &&Elemento| matches!(el.valor.trim(), "-" | "−" | "/" | "÷" | "*" | "×");
                let antes = v
                    .iter()
                    .position(|el| el.accion() == Some(Accion::Calcula))
                    .unwrap_or(v.len());
                if let Some(otra) = v.iter().find(signo).cloned() {
                    v.insert(
                        antes,
                        Elemento {
                            texto: "+".into(),
                            valor: "+".into(),
                            ..otra
                        },
                    );
                    dicho.push(format!("«{d}» could not add, and now it has a «+»"));
                }
            }
        }
        if igual {
            let tecla = Elemento {
                tipo: Tipo::Boton.nombre().into(),
                texto: "=".into(),
                color: "#38e1ff".into(),
                accion: Accion::Calcula.nombre().into(),
                destino: d.clone(),
                alfa: 1.0,
                ..Default::default()
            };
            if let Some(v) = la_de_las_teclas(els, &d) {
                // La que ya lo pone y hace otra cosa, es esa.
                v.retain(|el| el.texto.trim() != "=");
                v.push(tecla);
                dicho.push(format!("«{d}» had no «calcula» key, so it has one"));
            }
        }
        if pantalla {
            let campo = Elemento {
                tipo: Tipo::Campo.nombre().into(),
                nombre: d.clone(),
                texto: "0".into(),
                alfa: 1.0,
                ..Default::default()
            };
            let n = els.iter().position(|el| lleva(el, &d)).unwrap_or(0);
            // Si las teclas estan en una columna, dentro de ella; y si van
            // sueltas arriba, encima.
            match els.get_mut(n) {
                Some(c) if c.tipo == COLUMNA => {
                    let n = c.hijos.iter().position(|el| lleva(el, &d)).unwrap_or(0);
                    c.hijos.insert(n, campo);
                }
                _ => els.insert(n, campo),
            }
            dicho.push(format!(
                "the keys write in «{d}», which was missing: it is above them"
            ));
        }
    }
    dicho
}

/// Una pantalla va encima de su teclado, y gemma4 la escribio debajo (29-dic):
/// primero la rejilla entera y despues el campo en el que escribe.
///
/// Y es lo que mas se mira: si la letra que le puso es menor que la que Helios
/// le daria, se queda la de Helios. La misma respuesta la pedia de 20, con las
/// teclas a 30.
///
/// Solo si son muchas teclas: un campo con su boton de «añadir» debajo o
/// encima es cosa de quien lo diseña.
pub fn la_pantalla_de_un_teclado(els: &mut Vec<Elemento>) -> Vec<String> {
    fn destinos<'a>(el: &'a Elemento, v: &mut Vec<&'a str>) {
        if el.tipo == Tipo::Boton.nombre() {
            v.push(el.destino.trim());
        }
        el.hijos.iter().for_each(|h| destinos(h, v));
    }
    // El campo, solo o en una caja que no tiene mas que el y sus rotulos.
    fn pantalla(el: &Elemento) -> Option<&str> {
        if !es_caja(el) {
            return (el.tipo == Tipo::Campo.nombre()).then(|| el.nombre.trim());
        }
        let suyo = |h: &Elemento| pantalla(h).is_some() || h.tipo == Tipo::Texto.nombre();
        if el.hijos.iter().all(suyo) {
            el.hijos.iter().find_map(pantalla)
        } else {
            None
        }
    }
    fn agranda(el: &mut Elemento) {
        let suya = natural(&Elemento {
            tam: 0.0,
            alto: 0.0,
            ..el.clone()
        });
        if el.tipo == Tipo::Campo.nombre() && natural(el).1 < suya.1 {
            (el.tam, el.alto) = (0.0, 0.0);
        }
        el.hijos.iter_mut().for_each(agranda);
    }
    fn anda(els: &mut Vec<Elemento>, dicho: &mut Vec<String>) {
        for n in 0..els.len() {
            let Some(campo) = pantalla(&els[n]).map(str::to_string) else {
                continue;
            };
            let teclado = els.iter().position(|el| {
                let mut v = Vec::new();
                destinos(el, &mut v);
                v.iter().filter(|d| **d == campo).count() >= TECLADO
            });
            let Some(a) = teclado else {
                continue;
            };
            agranda(&mut els[n]);
            if a < n {
                dicho.push(format!(
                    "«{campo}» was under its keys and is now above them"
                ));
                let el = els.remove(n);
                els.insert(a, el);
            }
        }
        for el in els {
            if el.tipo == COLUMNA {
                anda(&mut el.hijos, dicho);
            }
        }
    }
    let mut dicho = Vec::new();
    anda(els, &mut dicho);
    dicho
}

/// La hoja numero `cual`, para retocarla.
pub fn hoja_mut(els: &mut [Elemento], cual: usize) -> Option<&mut Elemento> {
    fn anda<'a>(els: &'a mut [Elemento], quedan: &mut usize) -> Option<&'a mut Elemento> {
        for el in els {
            if es_caja(el) {
                if let Some(h) = anda(&mut el.hijos, quedan) {
                    return Some(h);
                }
            } else if *quedan == 0 {
                return Some(el);
            } else {
                *quedan -= 1;
            }
        }
        None
    }
    anda(els, &mut { cual })
}

/// Cada hoja con el numero que le da [`hojas`].
fn numera(els: &mut [Elemento], n: &mut usize) {
    for el in els {
        if es_caja(el) {
            numera(&mut el.hijos, n);
        } else {
            el.hoja = Some(*n);
            *n += 1;
        }
    }
}

/// Cuantas formas hay de verdad, sin contar las cajas.
pub fn cuantas(els: &[Elemento]) -> usize {
    els.iter()
        .map(|el| if es_caja(el) { cuantas(&el.hijos) } else { 1 })
        .sum()
}

/// El tamaño al que se pinta un arbol.
#[derive(Clone, Copy, Debug)]
pub enum Medida {
    /// El que pide lo de dentro, o el que dijo el modelo si es mayor.
    Suya,
    /// Este justo: una ventana que se ha cambiado de tamaño, o una zona. Lo
    /// que no quepa a su tamaño se coloca al suyo y ya lo encoge quien pinta.
    Esta(u32, u32),
}

/// Coloca el arbol `es` y devuelve la escena con las coordenadas puestas.
pub fn coloca(es: &Escena, medida: Medida) -> Escena {
    let mut arbol = Arbol {
        t: TaffyTree::new(),
    };
    let mut suyos = es.elementos.clone();
    numera(&mut suyos, &mut 0);
    let raiz = arbol.raiz(&suyos);
    let nat = arbol.mide(raiz, None, None);
    let (w, h) = match medida {
        Medida::Suya => {
            let w = estira(es.ancho as f32, nat.0.max(ANCHO_MINIMO));
            let suyo = arbol.mide(raiz, Some(w), None).1;
            // A lo alto solo si hay algo que sepa crecer: estirar un titulo y
            // dos botones deja media ventana vacia.
            let crece = es.elementos.iter().any(|el| crece(el) > 0.0);
            (
                w,
                if crece {
                    estira(es.alto as f32, suyo)
                } else {
                    suyo
                },
            )
        }
        Medida::Esta(w, h) => {
            let w = (w as f32).max(nat.0);
            (w, (h as f32).max(arbol.mide(raiz, Some(w), None).1))
        }
    };
    let lado = |v: f32| v.ceil().clamp(MIN_LADO as f32, MAX_LADO as f32);
    let (w, h) = (lado(w), lado(h));
    arbol.mide(raiz, Some(w), Some(h));
    let mut elementos = Vec::new();
    let fondo = escena::color(&es.fondo).unwrap_or_default();
    let frente = escena::color(&es.frente).unwrap_or_default();
    arbol.aplana(raiz, (0.0, 0.0), (fondo, frente), &mut elementos);
    Escena {
        ancho: w as u32,
        alto: h as u32,
        elementos,
        ..es.clone()
    }
}

/// Lo que pidio el modelo, entre lo que hace falta y no mucho mas: su numero es
/// un deseo, y uno disparatado no puede deformar la ventana.
fn estira(quiso: f32, hace_falta: f32) -> f32 {
    quiso.clamp(hace_falta, hace_falta * ESTIRA)
}

/// Las hojas que tienen caja propia. Un texto la saca de sus letras.
fn con_medida(el: &Elemento) -> bool {
    !matches!(
        el.clase(),
        None | Some(Tipo::Texto | Tipo::Disco | Tipo::Anillo | Tipo::Linea | Tipo::Poligono)
    )
}

/// Las letras de un rotulo, contando un hueco como lo que suele llenarlo.
fn letras(texto: &str) -> f32 {
    let mut n = 0;
    let mut en_hueco = false;
    for c in texto.chars() {
        match c {
            '{' => (en_hueco, n) = (true, n + 6),
            '}' => en_hueco = false,
            _ if !en_hueco => n += 1,
            _ => {}
        }
    }
    n.max(1) as f32
}

/// Lo que una hoja mide por si sola. Lo que diga ella es un minimo.
fn natural(el: &Elemento) -> (f32, f32) {
    let tam = |def: f32| if el.tam > 0.0 { el.letra() } else { def };
    let n = letras(&el.texto) * lunarbar::draw::TEXT_ADVANCE;
    let (w, h): (f32, f32) = match el.clase() {
        Some(Tipo::Boton) => {
            let t = tam(20.0);
            // Entre 0.8 y 0.5, que es lo que el pintor deja al rotulo.
            let h = (t / 0.5).max(40.0);
            ((n * t / 0.8).ceil().max(48.0), h)
        }
        Some(Tipo::Entrada) => (240.0, (tam(16.0) / 0.4).max(36.0)),
        Some(Tipo::Interruptor) => (n * 16.0 + 52.0, 32.0),
        Some(Tipo::Casilla) => (n * 16.0 + 30.0, 32.0),
        Some(Tipo::Deslizador) => (220.0, 32.0),
        Some(Tipo::Tira) => {
            let letras = el.titulos().map(crate::controles::ancho_de_titulo);
            (letras.sum(), 36.0)
        }
        Some(Tipo::Campo) => {
            let t = tam(30.0);
            ((n * t / 0.8).ceil().max(180.0), (t / 0.5).max(56.0))
        }
        Some(Tipo::Reloj) => (220.0, (tam(36.0) / 0.5).max(56.0)),
        Some(Tipo::Lista) => (260.0, tam(16.0) * 14.0),
        Some(Tipo::Juego) => (260.0, 260.0),
        Some(Tipo::Barra) => (200.0, 18.0),
        Some(Tipo::Grafica | Tipo::Traza) => (260.0, 100.0),
        Some(Tipo::Formula) => (360.0, 240.0),
        Some(Tipo::Curva) => (220.0, 220.0),
        // El que ya trae su sitio, que es el de un dibujo, lo conserva.
        Some(Tipo::Trazo) if el.ancho <= 0.0 => (120.0, 120.0),
        _ => (el.ancho, el.alto),
    };
    let suyo = |v: f32, min: f32| {
        if v.is_finite() && v > 0.0 {
            v.clamp(min.min(MAX_LADO as f32), MAX_LADO as f32)
        } else {
            min
        }
    };
    // Una barra fina o una lista pequeña son decisiones: el minimo solo manda
    // en lo que lleva letras.
    match el.clase() {
        Some(Tipo::Boton | Tipo::Campo | Tipo::Reloj) => (suyo(el.ancho, w), suyo(el.alto, h)),
        // Un control es del alto de un control.
        _ if el.es_control() => (suyo(el.ancho, w), h),
        _ => (
            if el.ancho > 0.0 {
                suyo(el.ancho, 1.0)
            } else {
                w
            },
            if el.alto > 0.0 { suyo(el.alto, 1.0) } else { h },
        ),
    }
}

/// Cuanto crece a lo alto cuando sobra sitio.
fn crece(el: &Elemento) -> f32 {
    match el.tipo.as_str() {
        REJILLA => 1.0,
        FILA | COLUMNA | PESTANAS | PESTANA | PAGINAS => {
            el.hijos.iter().map(crece).fold(0.0, f32::max)
        }
        _ => match el.clase() {
            Some(
                Tipo::Lista
                | Tipo::Juego
                | Tipo::Traza
                | Tipo::Grafica
                | Tipo::Formula
                | Tipo::Curva,
            ) => 1.0,
            _ => 0.0,
        },
    }
}

/// Cuantas casillas ocupa cada hijo de una rejilla de `columnas`.
///
/// **La ultima fila se completa**: diecisiete teclas en cuatro columnas dejan
/// una suelta y tres huecos, y lo que hace cualquier teclado es que esa tecla
/// llegue hasta el borde.
fn casillas(hijos: &[Elemento], columnas: usize) -> Vec<usize> {
    let mut v: Vec<usize> = hijos
        .iter()
        .map(|h| (h.ocupa.max(1) as usize).min(columnas))
        .collect();
    let (mut ultima, mut usado) = (0, 0);
    for (i, &s) in v.iter().enumerate() {
        if usado + s > columnas {
            (ultima, usado) = (i, 0);
        }
        usado += s;
    }
    let teclas = |r: &[Elemento]| r.iter().all(|h| h.clase() == Some(Tipo::Boton));
    if ultima > 0 && teclas(&hijos[ultima..]) {
        let n = v.len();
        for k in 0..columnas - usado {
            v[n - 1 - k % (n - ultima)] += 1;
        }
    }
    v
}

/// Lo que hay detras de cada nodo de taffy.
#[derive(Clone)]
struct Nodo {
    el: Elemento,
    /// Lo que mide solo, o la letra de un texto partido en lineas.
    nat: (f32, f32),
}

struct Arbol {
    t: TaffyTree<Nodo>,
}

impl Arbol {
    fn raiz(&mut self, els: &[Elemento]) -> NodeId {
        // Lo de arriba va siempre en una columna: una sola caja la llena.
        let todo = Elemento {
            tipo: COLUMNA.into(),
            margen: Some(match els {
                // Una caja sola que dice su margen dice el de la ventana.
                [una] if una.margen.is_some() && una.color.is_empty() => 0.0,
                _ => MARGEN,
            }),
            hijos: els.to_vec(),
            ..Elemento::default()
        };
        self.nodo(&todo, None)
    }

    /// `en` es la caja que lo lleva, con las casillas que le tocan.
    fn nodo(&mut self, el: &Elemento, en: Option<(&Elemento, usize)>) -> NodeId {
        if el.tipo == PESTANAS {
            // Los titulos encima y las paginas debajo, todas en el mismo sitio.
            let titulos: Vec<&str> = el.hijos.iter().map(|p| p.texto.as_str()).collect();
            let tira = Elemento {
                tipo: Tipo::Tira.nombre().into(),
                nombre: el.nombre.clone(),
                texto: titulos.join("\n"),
                alfa: 1.0,
                ..Elemento::default()
            };
            let paginas = Elemento {
                tipo: PAGINAS.into(),
                nombre: el.nombre.clone(),
                hijos: el.hijos.clone(),
                ..Elemento::default()
            };
            let todo = Elemento {
                tipo: COLUMNA.into(),
                hijos: vec![tira, paginas],
                hueco: Some(MARGEN_TARJETA),
                ..Elemento::default()
            };
            return self.nodo(&todo, en);
        }
        let mut s = Style::default();
        let dentro_de = en.map_or(COLUMNA, |(c, _)| c.tipo.as_str());
        let casillas_mias = en.map_or(1, |(_, n)| n);
        match dentro_de {
            FILA => {
                let solo_textos =
                    en.is_some_and(|(c, _)| c.hijos.iter().all(|h| h.clase() == Some(Tipo::Texto)));
                let texto = el.clase() == Some(Tipo::Texto);
                // Un rotulo ocupa lo suyo y lo de al lado se reparte el resto.
                // Y al lado de una caja de escribir, un boton tambien: el sitio
                // es para lo que se escribe.
                let con_entrada = en.is_some_and(|(c, _)| {
                    c.hijos
                        .iter()
                        .any(|h| matches!(h.clase(), Some(Tipo::Entrada | Tipo::Deslizador)))
                });
                let boton = el.clase() == Some(Tipo::Boton);
                s.flex_grow = if (texto && !solo_textos) || (boton && con_entrada) {
                    0.0
                } else {
                    el.ocupa.max(1) as f32
                };
                if s.flex_grow > 0.0 {
                    s.flex_basis = length(0.0);
                }
                if texto {
                    s.align_self = Some(AlignSelf::CENTER);
                }
            }
            REJILLA => {
                s.grid_column = Line {
                    start: span(casillas_mias as u16),
                    end: auto(),
                };
            }
            PAGINAS => {
                s.grid_column = line(1);
                s.grid_row = line(1);
            }
            _ => s.flex_grow = crece(el),
        }
        if !es_caja(el) || el.tipo == DIBUJO {
            let nat = if el.tipo == DIBUJO {
                let c = caja_de(&el.hijos);
                (c.2 - c.0, c.3 - c.1)
            } else if con_medida(el) {
                natural(el)
            } else if el.clase() == Some(Tipo::Texto) {
                let n = letras(&el.texto) * lunarbar::draw::TEXT_ADVANCE;
                ((n * el.letra()).ceil(), (el.letra() * LINEA).ceil())
            } else {
                let c = caja_de(std::slice::from_ref(el));
                (c.2 - c.0, c.3 - c.1)
            };
            if !se_parte(el) {
                s.min_size = Size {
                    width: length(nat.0),
                    height: length(nat.1),
                };
            }
            let nodo = Nodo {
                el: el.clone(),
                nat,
            };
            return self.t.new_leaf_with_context(s, nodo).expect("una hoja");
        }
        let hueco = el.hueco.unwrap_or(HUECO).clamp(0.0, 200.0);
        let margen = el
            .margen
            .unwrap_or(if el.color.is_empty() {
                0.0
            } else {
                MARGEN_TARJETA
            })
            .clamp(0.0, 200.0);
        s.gap = Size {
            width: length(hueco),
            height: length(hueco),
        };
        s.padding = Rect {
            left: length(margen),
            right: length(margen),
            top: length(margen),
            bottom: length(margen),
        };
        let mut suyas = vec![1; el.hijos.len()];
        match el.tipo.as_str() {
            REJILLA => {
                let n = el.hijos.len().max(1);
                let columnas = match el.columnas as usize {
                    0 => (n as f32).sqrt().ceil() as usize,
                    c => c.min(n),
                };
                suyas = casillas(&el.hijos, columnas);
                s.display = Display::Grid;
                s.grid_template_columns = vec![fr(1.0); columnas];
                s.grid_auto_rows = vec![fr(1.0)];
            }
            PAGINAS => {
                s.display = Display::Grid;
                s.grid_template_columns = vec![fr(1.0)];
                s.grid_template_rows = vec![fr(1.0)];
            }
            tipo => {
                s.display = Display::Flex;
                s.flex_direction = if tipo == FILA {
                    FlexDirection::Row
                } else {
                    FlexDirection::Column
                };
            }
        }
        let hijos: Vec<NodeId> = el
            .hijos
            .iter()
            .zip(&suyas)
            .map(|(h, &n)| self.nodo(h, Some((el, n))))
            .collect();
        let id = self.t.new_with_children(s, &hijos).expect("una caja");
        let nodo = Nodo {
            el: el.clone(),
            nat: (0.0, 0.0),
        };
        self.t.set_node_context(id, Some(nodo)).expect("existe");
        id
    }

    /// Coloca con este tamaño, o con el que pida lo de dentro.
    fn mide(&mut self, raiz: NodeId, w: Option<f32>, h: Option<f32>) -> (f32, f32) {
        let lado = |v: Option<f32>| v.map_or(auto(), length);
        let mut s = self.t.style(raiz).expect("la raiz").clone();
        s.size = Size {
            width: lado(w),
            height: lado(h),
        };
        self.t.set_style(raiz, s).expect("la raiz");
        self.t
            .compute_layout_with_measure(raiz, Size::MAX_CONTENT, |entra, _, nodo, estilo| {
                taffy::compute_leaf_layout(
                    entra,
                    estilo,
                    |_, _| 0.0,
                    |sabido, hay| {
                        let Some(n) = nodo else { return Size::ZERO };
                        mide_hoja(n, sabido, hay)
                    },
                )
            })
            .expect("taffy coloca");
        let l = self.t.layout(raiz).expect("colocado");
        (l.size.width, l.size.height)
    }

    /// Las formas de este nodo, con su sitio en la ventana.
    fn aplana(
        &self,
        id: NodeId,
        en: (f32, f32),
        (fondo, frente): (lunarbar::draw::Rgb, lunarbar::draw::Rgb),
        v: &mut Vec<Elemento>,
    ) {
        let l = self.t.layout(id).expect("colocado");
        let (x, y) = (en.0 + l.location.x, en.1 + l.location.y);
        let (w, h) = (l.size.width, l.size.height);
        let Some(Nodo { el, .. }) = self.t.get_node_context(id) else {
            return;
        };
        if el.tipo == DIBUJO
            || (!es_caja(el) && el.x2 + el.diametro + el.puntos.len() as f32 != 0.0)
        {
            // En el centro de su casilla, sin estirarlo: un circulo es un
            // circulo.
            let suyos = if el.tipo == DIBUJO {
                el.hijos.clone()
            } else {
                vec![el.clone()]
            };
            let c = caja_de(&suyos);
            let dx = x + (w - (c.2 - c.0)) / 2.0 - c.0;
            let dy = y + (h - (c.3 - c.1)) / 2.0 - c.1;
            for mut s in suyos {
                s.mueve(dx, dy);
                v.push(s);
            }
            return;
        }
        if es_caja(el) {
            let mut fondo = fondo;
            if let Some(c) = escena::color(&el.color) {
                fondo = c;
                // El filo de un pixel de una tarjeta de WinUI: la misma forma
                // debajo, un poco mas clara.
                let filo = crate::controles::filo_de_tarjeta(c, frente);
                let forma = Elemento {
                    tipo: Tipo::Rect.nombre().into(),
                    color: el.color.clone(),
                    radio: if el.radio > 0.0 {
                        el.radio
                    } else {
                        RADIO_TARJETA
                    },
                    alfa: 1.0,
                    x,
                    y,
                    ancho: w,
                    alto: h,
                    ..Elemento::default()
                };
                v.push(Elemento {
                    color: format!("#{:02x}{:02x}{:02x}", filo.0, filo.1, filo.2),
                    ..forma.clone()
                });
                v.push(Elemento {
                    x: x + 1.0,
                    y: y + 1.0,
                    ancho: (w - 2.0).max(1.0),
                    alto: (h - 2.0).max(1.0),
                    radio: (forma.radio - 1.0).max(0.0),
                    ..forma
                });
            }
            let de_aqui = v.len();
            for (n, hijo) in self.t.children(id).expect("sus hijos").iter().enumerate() {
                let suyos = v.len();
                self.aplana(*hijo, (x, y), (fondo, frente), v);
                if el.tipo == PAGINAS {
                    for s in &mut v[suyos..] {
                        s.pagina = vec![el.nombre.clone(), el.hijos[n].texto.clone()];
                    }
                }
            }
            iguala_los_rotulos(&mut v[de_aqui..]);
            return;
        }
        let mut el = el.clone();
        (el.x, el.y, el.ancho, el.alto) = (x, y, w, h);
        match el.clase() {
            Some(Tipo::Boton) if el.radio == 0.0 => el.radio = RADIO,
            Some(Tipo::Boton) => el.radio = el.radio.min(h / 2.0),
            Some(Tipo::Texto) => {
                que_se_lea_sobre(&mut el, fondo, frente);
                (el.ancho, el.alto) = (0.0, 0.0);
                let tam = el.letra();
                let alto = tam * LINEA;
                let lineas = if se_parte(&el) {
                    en_lineas(&el.texto, w, tam)
                } else {
                    vec![el.texto.clone()]
                };
                let arriba = y + (h - alto * lineas.len() as f32).max(0.0) / 2.0;
                for (i, linea) in lineas.into_iter().enumerate() {
                    let mut una = el.clone();
                    una.texto = linea;
                    una.y = (arriba + alto * i as f32 + alto / 2.0 + tam * 0.35).round();
                    v.push(una);
                }
                return;
            }
            Some(Tipo::Juego) => {}
            _ if el.es_control() => {}
            _ => que_se_lea_sobre(&mut el, fondo, frente),
        }
        v.push(el);
    }
}

/// Un texto que se puede partir en lineas: uno con huecos cambia de largo al
/// llenarse, y uno con nombre es un campo.
fn se_parte(el: &Elemento) -> bool {
    el.clase() == Some(Tipo::Texto) && el.nombre.is_empty() && !el.texto.contains('{')
}

fn mide_hoja(n: &Nodo, sabido: Size<Option<f32>>, hay: Size<AvailableSpace>) -> Size<f32> {
    if !se_parte(&n.el) {
        return Size {
            width: sabido.width.unwrap_or(n.nat.0),
            height: sabido.height.unwrap_or(n.nat.1),
        };
    }
    let tam = n.el.letra();
    let palabra =
        n.el.texto
            .split_whitespace()
            .map(|p| p.chars().count())
            .max()
            .unwrap_or(1) as f32
            * tam
            * lunarbar::draw::TEXT_ADVANCE;
    let ancho = sabido.width.unwrap_or(match hay.width {
        AvailableSpace::Definite(w) => n.nat.0.min(w).max(palabra),
        AvailableSpace::MinContent => palabra,
        AvailableSpace::MaxContent => n.nat.0.min(TEXTO_LARGO.max(palabra)),
    });
    let lineas = en_lineas(&n.el.texto, ancho, tam).len() as f32;
    Size {
        width: ancho.ceil(),
        height: sabido.height.unwrap_or((lineas * tam * LINEA).ceil()),
    }
}

/// `texto` en lineas que caben en `ancho`, sin partir palabras.
fn en_lineas(texto: &str, ancho: f32, tam: f32) -> Vec<String> {
    // Un pixel de aire: el ancho viene redondeado de taffy.
    let caben = (((ancho + 1.0) / (tam * lunarbar::draw::TEXT_ADVANCE)) as usize).max(1);
    let mut v: Vec<String> = vec![String::new()];
    for palabra in texto.split_whitespace() {
        let ultima = v.last_mut().expect("siempre hay una");
        let largo = ultima.chars().count();
        if largo > 0 && largo + 1 + palabra.chars().count() > caben {
            v.push(palabra.to_string());
        } else {
            if largo > 0 {
                ultima.push(' ');
            }
            ultima.push_str(palabra);
        }
    }
    v
}

/// Lo que ocupan estas formas, por sus coordenadas.
fn caja_de(els: &[Elemento]) -> (f32, f32, f32, f32) {
    let es = Escena {
        titulo: String::new(),
        ancho: 0,
        alto: 0,
        fondo: String::new(),
        frente: String::new(),
        elementos: els.to_vec(),
    };
    es.caja().unwrap_or((0.0, 0.0, 1.0, 1.0))
}

/// Un texto sobre una tarjeta se lee contra la tarjeta y no contra el fondo de
/// la ventana, que es contra lo que lo miro el saneado.
fn que_se_lea_sobre(el: &mut Elemento, fondo: lunarbar::draw::Rgb, frente: lunarbar::draw::Rgb) {
    let suyo = escena::color(&el.color).unwrap_or(frente);
    if escena::contraste(suyo, fondo) < escena::CONTRASTE {
        let (r, g, b) = escena::hasta_que_se_lea(suyo, fondo);
        el.color = format!("#{r:02x}{g:02x}{b:02x}");
    }
}

/// Las teclas de una misma caja llevan la letra del mismo tamaño: cada una con
/// la que le cabe, un «AC» sale mas pequeño que el «1» de al lado.
fn iguala_los_rotulos(els: &mut [Elemento]) {
    let suya = |el: &Elemento| crate::pintor::letra_de_un_boton(el);
    let teclas = || {
        els.iter()
            .filter(|el| el.clase() == Some(Tipo::Boton) && el.tam == 0.0)
    };
    let Some(menor) = teclas().map(suya).reduce(f32::min) else {
        return;
    };
    // Sin crecer con la ventana hasta parecer un cartel, y una palabra va del
    // tamaño del resto de las palabras de la ventana: grande es una tecla.
    let palabra = teclas().any(|el| el.texto.chars().count() > 3);
    let menor = menor.min(if palabra { 17.0 } else { 34.0 });
    for el in els {
        if el.clase() == Some(Tipo::Boton) && el.tam == 0.0 {
            el.tam = menor;
        }
    }
}

#[cfg(test)]
#[path = "cajas_tests.rs"]
mod tests;
