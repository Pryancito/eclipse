//! Un dibujo de lineas y curvas escrito como el `d` de un `<path>` de SVG.
//!
//! Es lo que un modelo sabe dibujar de memoria: un corazon, una hoja o una nube
//! en poligonos son cuarenta puntos inventados, y como camino de SVG son dos
//! curvas que ha visto mil veces. Lo lee y lo mide [`kurbo`]; aqui se coloca en
//! su caja y se parte en los poligonos que el pintor ya sabe pintar.
//!
//! **Un trazo ocupa una caja, como todo lo demas.** El que viene con sus
//! coordenadas se mide una vez y desde entonces es su caja, asi que moverlo,
//! crecer la ventana o señalarlo no tienen que saber que dentro hay curvas.

use crate::cajas;
use crate::escena::{Elemento, Tipo};
use crate::formula::{Caja, Punto};
use kurbo::{Affine, BezPath, PathEl, Shape};

/// Lo mas largo que puede ser uno, y en cuantos puntos se queda.
pub const MAX_CAMINO: usize = 4000;
const MAX_PUNTOS: usize = 900;

/// El camino, o por que no lo es.
pub fn lee(d: &str) -> Result<BezPath, String> {
    if d.chars().count() > MAX_CAMINO {
        return Err(format!("«camino» is longer than {MAX_CAMINO} characters"));
    }
    let b = BezPath::from_svg(d.trim()).map_err(|e| format!("«camino» is not an SVG path: {e}"))?;
    let c = b.bounding_box();
    let grande = [c.x0, c.y0, c.x1, c.y1]
        .iter()
        .any(|v| !v.is_finite() || v.abs() > 1.0e6);
    if grande || c.width().max(c.height()) <= 0.0 {
        return Err("«camino» draws nothing".into());
    }
    Ok(b)
}

/// Lleva un camino con coordenadas propias `dx`, `dy` pixeles.
pub fn mueve(d: &str, dx: f32, dy: f32) -> String {
    match lee(d) {
        Ok(mut b) => {
            b.apply_affine(Affine::translate((dx as f64, dy as f64)));
            b.to_svg()
        }
        Err(_) => d.to_string(),
    }
}

/// Le da su caja a cada trazo que viene con coordenadas, y a cada grafica que
/// va entre las demas cosas de una ventana, sus ejes. Uno que esta en una caja
/// que reparte sitio no tiene coordenadas que valgan: ese llena la suya.
pub fn a_su_sitio(els: &mut [Elemento], suelto: bool) {
    for el in els {
        if cajas::es_caja(el) {
            let suelto = el.tipo == cajas::DIBUJO;
            a_su_sitio(&mut el.hijos, suelto);
            continue;
        }
        match el.clase() {
            Some(Tipo::Trazo) if suelto && el.ancho <= 0.0 && el.alto <= 0.0 => {
                if let Ok(b) = lee(&el.camino) {
                    let c = b.bounding_box();
                    (el.x, el.y) = (c.x0 as f32, c.y0 as f32);
                    // Una linea recta no tiene mas que un lado.
                    el.ancho = c.width().max(0.01) as f32;
                    el.alto = c.height().max(0.01) as f32;
                }
            }
            Some(Tipo::Formula) if !suelto => el.ejes = true,
            _ => {}
        }
    }
}

/// Los trozos del camino dentro de `caja`, con su proporcion y centrado, y si
/// cada uno se cierra.
pub fn puntos(d: &str, caja: Caja) -> Vec<(Vec<Punto>, bool)> {
    let Ok(b) = lee(d) else { return Vec::new() };
    let c = b.bounding_box();
    let (w, h) = ((caja.2 - caja.0) as f64, (caja.3 - caja.1) as f64);
    let k = (w / c.width().max(1e-9)).min(h / c.height().max(1e-9));
    let en = |p: kurbo::Point| {
        (
            ((caja.0 + caja.2) as f64 / 2.0 + (p.x - (c.x0 + c.x1) / 2.0) * k) as f32,
            ((caja.1 + caja.3) as f64 / 2.0 + (p.y - (c.y0 + c.y1) / 2.0) * k) as f32,
        )
    };
    let mut v: Vec<(Vec<Punto>, bool)> = Vec::new();
    let mut total = 0;
    // Una cuarta de pixel ya en su tamaño: mas fino no se ve.
    kurbo::flatten(&b, 0.25 / k.max(1e-6), |e| {
        total += 1;
        if total > MAX_PUNTOS {
            return;
        }
        match e {
            PathEl::MoveTo(p) => v.push((vec![en(p)], false)),
            PathEl::LineTo(p) => {
                if let Some((u, cerrado)) = v.last_mut() {
                    if *cerrado {
                        // Se sigue desde donde empezo el que se cerro.
                        let de = u[0];
                        v.push((vec![de, en(p)], false));
                    } else {
                        u.push(en(p));
                    }
                }
            }
            PathEl::ClosePath => {
                if let Some(u) = v.last_mut() {
                    u.1 = true;
                }
            }
            _ => {}
        }
    });
    v.retain(|(u, _)| u.len() > 1);
    v
}

/// Los poligonos que rellenan esos trozos, **con sus agujeros**.
///
/// El pintor rellena un contorno cada vez, asi que un aro saldria tapado. Un
/// trozo que esta dentro de otro es un agujero suyo (y el que esta dentro del
/// agujero, otra vez relleno, que es la regla par-impar), y se une a el por el
/// puente mas corto: el contorno pasa dos veces por ese puente y no se ve.
pub fn relleno(trozos: Vec<Vec<Punto>>) -> Vec<Vec<Punto>> {
    let v: Vec<Vec<Punto>> = trozos
        .into_iter()
        .map(|mut p| {
            p.dedup();
            while p.len() > 1 && p.first() == p.last() {
                p.pop();
            }
            p
        })
        .filter(|p| p.len() > 2)
        .collect();
    let hondo = |i: usize| {
        (0..v.len())
            .filter(|j| *j != i && dentro(v[i][0], &v[*j]))
            .collect::<Vec<_>>()
    };
    let fuera: Vec<Vec<usize>> = (0..v.len()).map(hondo).collect();
    (0..v.len())
        .filter(|i| fuera[*i].len().is_multiple_of(2))
        .map(|i| {
            let mut p = v[i].clone();
            for (j, de) in fuera.iter().enumerate() {
                if de.len() == fuera[i].len() + 1 && de.contains(&i) {
                    p = une(p, v[j].clone());
                }
            }
            p
        })
        .collect()
}

fn area(p: &[Punto]) -> f32 {
    (0..p.len())
        .map(|i| {
            let (a, b) = (p[i], p[(i + 1) % p.len()]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum()
}

fn dentro(p: Punto, pol: &[Punto]) -> bool {
    let mut si = false;
    for i in 0..pol.len() {
        let (a, b) = (pol[i], pol[(i + 1) % pol.len()]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            si = !si;
        }
    }
    si
}

/// El contorno `p` con el agujero `h` abierto, en sentido contrario.
fn une(p: Vec<Punto>, mut h: Vec<Punto>) -> Vec<Punto> {
    if (area(&p) > 0.0) == (area(&h) > 0.0) {
        h.reverse();
    }
    let lejos = |a: Punto, b: Punto| (a.0 - b.0).powi(2) + (a.1 - b.1).powi(2);
    let mut mejor = (0, 0, f32::MAX);
    for (i, a) in p.iter().enumerate() {
        for (j, b) in h.iter().enumerate() {
            let d = lejos(*a, *b);
            if d < mejor.2 {
                mejor = (i, j, d);
            }
        }
    }
    let (i, j, _) = mejor;
    let mut v = p[..=i].to_vec();
    v.extend(h[j..].iter().chain(&h[..=j]));
    v.extend(&p[i..]);
    v
}

#[cfg(test)]
#[path = "trazo_tests.rs"]
mod tests;
