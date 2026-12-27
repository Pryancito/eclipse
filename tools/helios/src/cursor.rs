//! El puntero, dibujado por el propio Helios.
//!
//! **Dentro de labwc no hace falta**: Helios es un cliente más y labwc pinta
//! el puntero por encima de su ventana, así que `heliosc` anidado no dibuja
//! ninguno a propósito. **En la sesión no hay nadie detrás**: sin esto, el
//! ratón mueve el foco y pulsa botones, y en la pantalla no se ve nada. Un
//! escritorio en el que el ratón es invisible no es usable, aunque funcione.
//!
//! La flecha se dibuja a mano, sin tema de cursores ni ficheros: un tema es
//! otra cosa que instalar en la imagen, y lo que hace falta es que se vea
//! dónde está el ratón.

/// La flecha, fila a fila. `X` es el contorno, `O` el relleno, `.` nada.
///
/// **El contorno no es un adorno**: el relleno blanco sobre un fondo claro
/// desaparece, y la escena la elige el modelo, así que el fondo puede ser
/// cualquier color.
pub const FORMA: [&str; 17] = [
    "X...........",
    "XX..........",
    "XOX.........",
    "XOOX........",
    "XOOOX.......",
    "XOOOOX......",
    "XOOOOOX.....",
    "XOOOOOOX....",
    "XOOOOOOOX...",
    "XOOOOOOOOX..",
    "XOOOOOXXXXX.",
    "XOOXOOX.....",
    "XOX.XOOX....",
    "XX..XOOX....",
    "X....XOOX...",
    ".....XOOX...",
    "......XX....",
];

/// Cuántos píxeles mide cada celda de la forma, según el alto de la pantalla.
///
/// A 1080 son dos: una flecha de 12x17 píxeles en una pantalla de 1080 se
/// pierde. No se pasa de cuatro, que ya es un cursor de 48 píxeles de alto.
pub fn escala(alto: u32) -> i32 {
    ((alto / 540).max(1) as i32).min(4)
}

/// Pinta la flecha en ARGB8888, con su punta en `(x, y)`.
///
/// La punta es la esquina de arriba a la izquierda, que es donde la pone
/// cualquier escritorio: el punto caliente de una flecha es su punta, no su
/// centro. Lo que caiga fuera de la pantalla **se recorta**, porque el ratón
/// llega hasta el borde y ahí la flecha asoma por el otro lado o se sale.
pub fn pinta(destino: &mut [u8], ancho: u32, alto: u32, x: f64, y: f64) {
    let esc = escala(alto);
    let (x0, y0) = (x.round() as i64, y.round() as i64);
    for (fila, linea) in FORMA.iter().enumerate() {
        for (col, c) in linea.chars().enumerate() {
            let color: [u8; 4] = match c {
                'X' => [0, 0, 0, 255],
                'O' => [255, 255, 255, 255],
                _ => continue,
            };
            for dy in 0..esc as i64 {
                for dx in 0..esc as i64 {
                    let px = x0 + col as i64 * esc as i64 + dx;
                    let py = y0 + fila as i64 * esc as i64 + dy;
                    if px < 0 || py < 0 || px >= ancho as i64 || py >= alto as i64 {
                        continue;
                    }
                    let p = ((py * ancho as i64 + px) * 4) as usize;
                    if p + 4 <= destino.len() {
                        destino[p..p + 4].copy_from_slice(&color);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "cursor_tests.rs"]
mod tests;
