//! Cuadrar un teclado: las teclas en su rejilla y la pantalla encima.
//!
//! Un gemma4 decide bien QUE teclas van y en que fila, y hace mal la cuenta de
//! donde: el 28-dic puso teclas de 80 de alto cada 70 pixeles, y cuatro filas
//! salieron pegadas en una sola columna blanca. Pedirle en la instruccion que
//! la haga bien no la arregla. La colocacion la elige el modelo; la aritmetica
//! la hace Helios.
//!
//! Solo se toca lo que es una rejilla sin ninguna duda: teclas del mismo
//! tamaño, una por hueco. Todo lo demas se queda como lo dibujo.

use crate::escena::{Elemento, Tipo};

/// Con menos teclas no hay una rejilla que reconocer.
const MINIMO: usize = 4;

/// Cuanto puede apartarse el tamaño de una tecla del corriente. Una tecla de
/// doble ancho es una decision, no un error.
const PARECIDAS: f32 = 0.15;

/// Con menos separacion que esta, dos teclas estan pegadas.
const PEGADAS: f32 = 2.0;

/// La separacion entre teclas cuando de las otras no se puede sacar.
const HUECO: f32 = 8.0;

/// Cuadra las teclas y la pantalla de encima. Dice lo que cambio.
pub fn cuadra(elementos: &mut [Elemento]) -> Vec<String> {
    let teclas: Vec<usize> = (0..elementos.len())
        .filter(|&i| {
            let e = &elementos[i];
            e.clase() == Some(Tipo::Boton)
                && [e.x, e.y, e.ancho, e.alto].iter().all(|v| v.is_finite())
                && e.ancho > 0.0
                && e.alto > 0.0
        })
        .collect();
    if teclas.len() < MINIMO {
        return Vec::new();
    }
    let ancho = mediana(teclas.iter().map(|&i| elementos[i].ancho).collect());
    let alto = mediana(teclas.iter().map(|&i| elementos[i].alto).collect());
    let parecida = |v: f32, m: f32| (v - m).abs() <= m * PARECIDAS;
    if !teclas
        .iter()
        .all(|&i| parecida(elementos[i].ancho, ancho) && parecida(elementos[i].alto, alto))
    {
        return Vec::new();
    }
    let (columnas, xs) = lineas(teclas.iter().map(|&i| elementos[i].x).collect(), ancho);
    let (filas, ys) = lineas(teclas.iter().map(|&i| elementos[i].y).collect(), alto);
    // Dos teclas en el mismo hueco: no es una rejilla, o no se sabe cual.
    let mut huecos: Vec<(usize, usize)> = filas.iter().copied().zip(columnas.clone()).collect();
    huecos.sort_unstable();
    huecos.dedup();
    if huecos.len() < teclas.len() || xs.len() < 2 || ys.len() < 2 {
        return Vec::new();
    }
    let (entre_xs, entre_ys) = (hueco(&xs, ancho), hueco(&ys, alto));
    let (xs, ancho, a) = reparte(xs, ancho, entre_xs, entre_ys);
    let (ys, alto, b) = reparte(ys, alto, entre_ys, entre_xs);
    let mut dicho = Vec::new();
    if a || b {
        dicho.push(format!(
            "the keys were on top of each other and are now {}x{}",
            ancho.round(),
            alto.round()
        ));
    }
    for (n, &i) in teclas.iter().enumerate() {
        let e = &mut elementos[i];
        (e.x, e.y) = (xs[columnas[n]], ys[filas[n]]);
        (e.ancho, e.alto) = (ancho, alto);
    }
    // La pantalla que empieza donde las teclas acaba tambien donde ellas.
    let (izq, der) = (xs[0], xs[xs.len() - 1] + ancho);
    let todo = der - izq;
    for e in elementos.iter_mut() {
        let encima = e.clase() == Some(Tipo::Campo) && e.y + e.alto <= ys[0] + 1.0;
        let casi = (e.x - izq).abs() <= todo * 0.05 && (e.ancho - todo).abs() <= todo * 0.25;
        if encima && casi && (e.x != izq || e.ancho != todo) {
            (e.x, e.ancho) = (izq, todo);
            dicho.push(format!("«{}» is now as wide as its keys", e.nombre));
        }
    }
    dicho
}

fn mediana(mut v: Vec<f32>) -> f32 {
    v.sort_by(f32::total_cmp);
    v[v.len() / 2]
}

/// A que fila (o columna) va cada una, y donde empieza cada fila.
///
/// Las que se apartan menos de un cuarto de tecla son la misma: es el pixel de
/// mas de una cuenta mal hecha.
fn lineas(v: Vec<f32>, lado: f32) -> (Vec<usize>, Vec<f32>) {
    let mut orden: Vec<usize> = (0..v.len()).collect();
    orden.sort_by(|&a, &b| v[a].total_cmp(&v[b]));
    let mut cual = vec![0; v.len()];
    let mut grupos: Vec<Vec<f32>> = Vec::new();
    for i in orden {
        match grupos.last_mut() {
            Some(g) if v[i] - g[0] <= lado * 0.25 => g.push(v[i]),
            _ => grupos.push(vec![v[i]]),
        }
        cual[i] = grupos.len() - 1;
    }
    (cual, grupos.into_iter().map(mediana).collect())
}

/// La separacion que hay entre estas lineas, si es una separacion.
fn hueco(lineas: &[f32], lado: f32) -> Option<f32> {
    let h = mediana(lineas.windows(2).map(|w| w[1] - w[0]).collect()) - lado;
    (h >= PEGADAS && h < lado).then_some(h)
}

/// Las lineas de un lado, si se pisan, repartidas **en el sitio que ya
/// ocupaban**: asi no empujan a nada de lo que haya alrededor.
///
/// Pegadas tambien, salvo que lo esten las de los dos lados: un teclado sin
/// separacion ninguna es un estilo, y uno con las filas pegadas y las columnas
/// sueltas es una cuenta mal hecha.
fn reparte(
    v: Vec<f32>,
    lado: f32,
    suyo: Option<f32>,
    del_otro: Option<f32>,
) -> (Vec<f32>, f32, bool) {
    let sitio = v
        .windows(2)
        .map(|w| w[1] - w[0] - lado)
        .fold(f32::INFINITY, f32::min);
    let separa = suyo.or(del_otro);
    if sitio >= PEGADAS || (sitio >= -0.5 && separa.is_none()) {
        return (v, lado, false);
    }
    let hueco = del_otro.or(suyo).unwrap_or(HUECO);
    let n = v.len() as f32;
    let largo = v[v.len() - 1] + lado - v[0];
    let hueco = hueco.min(largo / n * 0.3);
    let nuevo = (largo - hueco * (n - 1.0)) / n;
    let desde = v[0];
    let v = (0..v.len())
        .map(|i| desde + i as f32 * (nuevo + hueco))
        .collect();
    (v, nuevo, true)
}

#[cfg(test)]
#[path = "teclas_tests.rs"]
mod tests;
