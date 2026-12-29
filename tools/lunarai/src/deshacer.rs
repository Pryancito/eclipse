//! **Deshacer**: el diario de lo que habia antes.
//!
//! Lo pidio Moebius que hubiera: lo que LunarAI hace solo, se tiene que poder
//! volver a poner como estaba. El mecanismo es el mas simple que hay y a
//! proposito: **lo que se guarda es la MISMA accion con el valor de antes**,
//! asi que deshacer no es una operacion inversa escrita aparte sino volver a
//! pasar por el mismo camino. Un segundo mecanismo que solo corre cuando
//! alguien deshace es un segundo mecanismo que se estropea sin que nadie se
//! entere.
//!
//! El diario es un fichero de lineas JSON, la ultima la mas reciente, en
//! `$XDG_STATE_HOME/lunar/lunarai/deshacer` — la misma carpeta donde lunarbar
//! guarda el volumen y la salida de sonido elegidos. Lineas y no un JSON
//! entero porque anadir es una escritura al final y porque un fichero cortado
//! a la mitad pierde una linea y no el diario.
//!
//! No todo entra: `abre`, `apaga` y `por_que_va_lento` no tenian un valor
//! antes. El diario dice lo que se puede volver atras, y lo que no esta en el
//! no se puede, que es lo que hay que decirle a la persona.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalogo::Accion;

/// Cuantos pasos se recuerdan.
///
/// Suficiente para una sesion de pruebas y acotado para que el fichero no
/// crezca sin fin. Al pasarse se tiran los mas viejos, que son los que ya
/// nadie va a deshacer.
pub const MAX_PASOS: usize = 64;

/// Un paso del diario.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Paso {
    /// Lo que se hizo, para decirlo.
    pub hecho: Accion,
    /// **La accion que lo deshace**: la misma, con el valor de antes.
    pub antes: Accion,
    /// Cuando, en segundos desde la epoca. Para ensenarlo, no para ordenar:
    /// el orden es el del fichero.
    pub cuando: u64,
}

/// Donde vive el diario.
pub fn ruta() -> Option<PathBuf> {
    Some(carpeta()?.join("deshacer"))
}

/// `$XDG_STATE_HOME/lunar/lunarai`, o `~/.local/state/lunar/lunarai`.
///
/// La misma raiz que usa lunarbar para lo suyo (`lunar/volume`), para que lo
/// que guarda el escritorio este en un sitio y no en dos.
pub fn carpeta() -> Option<PathBuf> {
    carpeta_de(
        std::env::var("XDG_STATE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// Lo mismo, con los dos valores dados.
///
/// Separado del entorno porque es la unica forma de probar la precedencia sin
/// tocar las variables del proceso, y `cargo test` corre en paralelo: un test
/// que cambia `HOME` se lo cambia a los demas.
pub fn carpeta_de(state: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let base = match state {
        Some(s) if !s.is_empty() => PathBuf::from(s),
        // Sin `XDG_STATE_HOME`, la ruta que dice la convencion. Y sin HOME no
        // hay donde: se dice, en vez de escribir en el directorio actual.
        _ => PathBuf::from(home.filter(|h| !h.is_empty())?).join(".local/state"),
    };
    Some(base.join("lunar").join("lunarai"))
}

/// Anadir un paso.
pub fn apunta(paso: &Paso) -> Result<(), String> {
    let p = ruta().ok_or("no se sabe donde guardar el diario (sin HOME)")?;
    apunta_en(&p, paso)
}

/// Lo mismo, en una ruta dada. Es la que prueban los tests.
pub fn apunta_en(p: &Path, paso: &Paso) -> Result<(), String> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("no se pudo crear {dir:?}: {e}"))?;
    }
    let mut pasos = lee_en(p);
    pasos.push(paso.clone());
    // Los mas viejos se van. `saturating_sub` y no una resta porque con el
    // tope justo esto es cero y no un panico.
    let sobran = pasos.len().saturating_sub(MAX_PASOS);
    escribe_en(p, &pasos[sobran..])
}

/// Los pasos del diario, el mas reciente el ultimo.
pub fn lee() -> Vec<Paso> {
    ruta().map(|p| lee_en(&p)).unwrap_or_default()
}

/// Lo mismo, de una ruta dada.
///
/// **Una linea que no se entiende se salta**, no tira el diario: puede ser de
/// una version anterior del catalogo (una accion que ya no existe), y perder
/// por eso los otros sesenta pasos seria cambiar un paso que no se puede
/// deshacer por todos.
pub fn lee_en(p: &Path) -> Vec<Paso> {
    let Ok(texto) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    texto
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Paso>(l).ok())
        .collect()
}

/// Dejar el diario con estos pasos y nada mas.
pub fn escribe_en(p: &Path, pasos: &[Paso]) -> Result<(), String> {
    let mut texto = String::new();
    for paso in pasos {
        let l = serde_json::to_string(paso).map_err(|e| format!("no se pudo escribir: {e}"))?;
        texto.push_str(&l);
        texto.push('\n');
    }
    // A un temporal y luego `rename`, que es atomico en el mismo sistema de
    // ficheros: un corte de corriente a mitad deja el diario de antes entero
    // en vez de medio diario.
    let tmp = p.with_extension("tmp");
    let mut f =
        std::fs::File::create(&tmp).map_err(|e| format!("no se pudo crear {tmp:?}: {e}"))?;
    f.write_all(texto.as_bytes())
        .map_err(|e| format!("no se pudo escribir {tmp:?}: {e}"))?;
    f.sync_all()
        .map_err(|e| format!("no se pudo cerrar {tmp:?}: {e}"))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("no se pudo mover a {p:?}: {e}"))
}

/// Sacar el ultimo paso del diario y devolverlo.
pub fn saca_el_ultimo_en(p: &Path) -> Result<Option<Paso>, String> {
    let mut pasos = lee_en(p);
    let Some(ultimo) = pasos.pop() else {
        return Ok(None);
    };
    // **Se quita ANTES de aplicarlo.** Si se quitara despues y la orden
    // fallara a medias, el paso se quedaria en el diario y el siguiente
    // «deshazlo» volveria a intentar lo mismo para siempre.
    escribe_en(p, &pasos)?;
    Ok(Some(ultimo))
}

/// Ahora, en segundos desde la epoca.
pub fn ahora() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "deshacer_tests.rs"]
mod tests;
