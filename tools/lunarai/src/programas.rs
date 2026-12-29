//! Los programas que se pueden abrir: **los que hay**, y ninguno mas.
//!
//! Es el unico campo del catalogo cuyos valores no estan escritos en el
//! codigo, y por eso es el que mejor ensena de que va la lista cerrada: la
//! gramatica se construye con lo que el escaneo de `.desktop` encuentra en ESTA
//! maquina, asi que el modelo no puede nombrar un programa que no esta
//! instalado, ni una ruta, ni una orden. Si no hay ningun `.desktop`, `abre`
//! no aparece en la gramatica y no se puede pedir.
//!
//! El escaneo es el del panel (`lunarbar::apps`), el mismo que llena el menu
//! de aplicaciones: lo que LunarAI puede abrir es exactamente lo que la
//! persona puede abrir con el raton.

/// Cuantos programas caben en la gramatica.
///
/// Cada nombre son fichas de la ventana de contexto, y un menu de Eclipse con
/// Firefox dentro son unas decenas de entradas. El tope esta para que una
/// maquina con un arbol de `.desktop` enorme no se coma la ventana entera; se
/// quedan los primeros por orden de menu, que es el orden en que la persona
/// los ve.
pub const MAX_PROGRAMAS: usize = 60;

/// El terminal con el que se envuelve un `Terminal=true`, que es el de
/// Eclipse.
const TERMINAL: &str = "eclipse-terminal";

/// Nombre y orden de cada programa instalado.
pub fn instalados() -> Vec<(String, String)> {
    de(lunarbar::apps::scan_apps(TERMINAL)
        .into_iter()
        .map(|a| (a.name, a.exec))
        .collect())
}

/// Lo mismo, ya escaneado: limpio de entradas sin nombre o sin orden, sin
/// repetidos y acotado.
///
/// Separado del escaneo porque es lo unico que se puede probar: `scan_apps`
/// necesita un arbol de ficheros y tres variables de entorno.
pub fn de(crudos: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (nombre, orden) in crudos {
        let nombre = nombre.trim().to_string();
        if nombre.is_empty() || orden.trim().is_empty() {
            continue;
        }
        // **Dos entradas con el mismo nombre harian una gramatica ambigua**:
        // el modelo escribiria el nombre y no habria forma de saber cual de
        // las dos pidio. Gana la primera, que es la que el menu ensena antes.
        if out.iter().any(|(n, _)| n == &nombre) {
            continue;
        }
        out.push((nombre, orden.trim().to_string()));
        if out.len() >= MAX_PROGRAMAS {
            break;
        }
    }
    out
}

/// Solo los nombres, que es lo que entra en la gramatica.
pub fn nombres(progs: &[(String, String)]) -> Vec<String> {
    progs.iter().map(|(n, _)| n.clone()).collect()
}

/// La orden que abre el programa que se llama `nombre`.
///
/// **El modelo no escribe esta cadena**: escribe el nombre, y la orden sale de
/// la tabla que leyo el escaneo. Esa es la diferencia entre elegir de una
/// lista y dictar una linea de consola.
pub fn orden_de(nombre: &str) -> Option<String> {
    orden_en(&instalados(), nombre)
}

/// La orden de `nombre` en una tabla dada.
pub fn orden_en(progs: &[(String, String)], nombre: &str) -> Option<String> {
    progs
        .iter()
        .find(|(n, _)| n == nombre)
        .map(|(_, cmd)| cmd.clone())
}

#[cfg(test)]
#[path = "programas_tests.rs"]
mod tests;
