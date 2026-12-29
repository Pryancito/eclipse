//! What a window remembers between one time it is open and the next.
//!
//! **The first thing on Moebius' list for Helios (28-dic)**: a tally that went
//! back to zero every time, or a list of tasks whose ticks were gone in the
//! morning, is not something anybody would keep using. The scene itself is
//! already kept -- that is what the cache is for -- and this is the other
//! half: what the fields of that scene hold.
//!
//! Beside the cache and keyed the same way, by the WHOLE chain of steps that
//! made the scene («calculadora | con teclas grandes»), so that a window that
//! was tuned remembers its own values and not the ones from before the change.
//! Nothing here is the model's: the names come from the scene and the values
//! from pressing keys, which is why this is a file of short strings and not
//! anything that gets run.

use crate::estado::Estado;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// How many windows keep their values. Past this the oldest go, like the
/// cache's words, so a machine used for years does not fill with the state of
/// windows nobody opens.
pub const MAX_VENTANAS: usize = 512;

/// `HELIOS_MEMORIA=0` turns it off: every window then opens as the scene
/// describes it, which is what Helios did before today.
pub fn se_guarda() -> bool {
    std::env::var("HELIOS_MEMORIA")
        .map(|v| v != "0")
        .unwrap_or(true)
}

#[derive(Serialize, Deserialize)]
struct Guardado {
    /// The steps, in clear, for anybody reading the directory. The file name
    /// is their digest, as in the cache: a chain of words is not a file name.
    pasos: String,
    campos: Vec<Valor>,
    /// The lists filled in the window, with what is ticked.
    #[serde(default)]
    listas: Vec<Lineas>,
}

#[derive(Serialize, Deserialize)]
struct Lineas {
    nombre: String,
    lineas: Vec<(String, bool)>,
}

#[derive(Serialize, Deserialize)]
struct Valor {
    nombre: String,
    ahora: String,
    /// The seconds a `reloj` had counted. **It comes back STOPPED**: a window
    /// that was shut counted no time, and a stopwatch that carried on while
    /// nobody was looking would be telling the wrong thing on purpose.
    #[serde(default)]
    segundos: f64,
}

fn carpeta() -> PathBuf {
    crate::cache::directorio().join("memoria")
}

fn fichero(pasos: &str) -> PathBuf {
    carpeta().join(format!("{}.json", crate::cache::clave(pasos)))
}

/// Keep what this window's fields hold.
///
/// A window that cannot write is not an error anybody should see: it opens
/// exactly as it always did, it just does not remember.
pub fn guardar(pasos: &str, est: &Estado) {
    if !se_guarda() || !est.hay() {
        return;
    }
    let dir = carpeta();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let g = Guardado {
        pasos: pasos.trim().to_string(),
        campos: est
            .campos()
            .iter()
            .map(|c| Valor {
                nombre: c.nombre.clone(),
                ahora: c.ahora.clone(),
                segundos: c.segundos,
            })
            .collect(),
        listas: est
            .listas()
            .iter()
            .filter(|l| l.propia())
            .map(|l| Lineas {
                nombre: l.nombre.clone(),
                lineas: l
                    .lineas
                    .iter()
                    .cloned()
                    .zip(l.hechas.iter().copied())
                    .collect(),
            })
            .collect(),
    };
    let Ok(s) = serde_json::to_string(&g) else {
        return;
    };
    let destino = fichero(pasos);
    // Written beside and renamed, like a cached scene: a file cut in half is
    // a window that opens wrong for ever, and rename is atomic.
    let temporal = destino.with_extension("nuevo");
    if std::fs::write(&temporal, s).is_err() {
        return;
    }
    if std::fs::rename(&temporal, &destino).is_err() {
        let _ = std::fs::remove_file(&temporal);
        return;
    }
    podar(MAX_VENTANAS);
}

/// Put back into `est` what the same window held last time, and say how many
/// fields came back.
///
/// **Matched by NAME, one by one**, so a scene that was tuned in between keeps
/// the fields it still has and starts the new ones where the scene says. A
/// name that is no longer there is simply left behind.
pub fn cargar(pasos: &str, est: &mut Estado) -> usize {
    if !se_guarda() {
        return 0;
    }
    let Ok(s) = std::fs::read_to_string(fichero(pasos)) else {
        return 0;
    };
    let Ok(g) = serde_json::from_str::<Guardado>(&s) else {
        return 0;
    };
    let mut puestos = 0;
    for v in g.campos {
        if est.restaura(&v.nombre, &v.ahora, v.segundos) {
            puestos += 1;
        }
    }
    for l in g.listas {
        if est.restaura_lista(&l.nombre, l.lineas) {
            puestos += 1;
        }
    }
    puestos
}

/// Drop the least recently touched files past `tope`.
fn podar(tope: usize) {
    let Ok(d) = std::fs::read_dir(carpeta()) else {
        return;
    };
    let mut fs: Vec<(std::time::SystemTime, PathBuf)> = d
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let t = e.metadata().ok()?.modified().ok()?;
            Some((t, e.path()))
        })
        .collect();
    if fs.len() <= tope {
        return;
    }
    fs.sort_by_key(|(t, _)| *t);
    for (_, p) in fs.iter().take(fs.len() - tope) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
#[path = "memoria_tests.rs"]
mod tests;
