//! The cache: one scene per word, on disk.
//!
//! The second time a word is typed the window has to open at once. Generation
//! is seconds; reading a file is microseconds, and the scene is deterministic
//! to draw, so a cached scene and a fresh one are the same window. This is the
//! whole reason there is no catalogue of words in the source: the cache fills
//! itself with whatever the person actually writes, and an Eclipse that has
//! been used for a week opens its owner's words instantly and nobody else's.
//!
//! On disk and not in memory because the server is restarted by every session,
//! and a cache that a reboot empties is a cache that is cold exactly when the
//! desktop is being started and tried.

use std::path::{Path, PathBuf};

/// Words kept. Past this the oldest-read go, so the directory cannot grow for
/// ever on a machine that is used for years.
pub const MAX_PALABRAS: usize = 512;

/// **Una cosa cada vez, en los tests que tocan `HELIOS_CACHE`.**
///
/// Cual es el directorio de la cache es una VARIABLE DE ENTORNO, y el entorno
/// es uno por proceso por muchos hilos que corra `cargo test`: un test que la
/// apunta a un sitio suyo y otro que lee la cache a la vez se pisan, y lo que
/// sale es un fallo que no se repite. Por eso esta aqui y no en cada fichero
/// de tests: **con un cerrojo por fichero habria tres cerrojos y ninguna
/// exclusion** entre ellos, que es justo lo que paso con `estimacion` el
/// 28-dic.
///
/// **Un panico dentro no envenena la puerta**: lo que falla es un aserto de un
/// test, y con la puerta envenenada fallarian todos los demas y el fallo de
/// verdad quedaria enterrado.
#[cfg(test)]
pub(crate) fn de_una_en_una() -> std::sync::MutexGuard<'static, ()> {
    static PUERTA: std::sync::Mutex<()> = std::sync::Mutex::new(());
    PUERTA.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where scenes are kept: `$XDG_CACHE_HOME/helios`, else `~/.cache/helios`.
pub fn directorio() -> PathBuf {
    if let Ok(d) = std::env::var("HELIOS_CACHE") {
        return d.into();
    }
    if let Ok(d) = std::env::var("XDG_CACHE_HOME") {
        if !d.is_empty() {
            return Path::new(&d).join("helios");
        }
    }
    let casa = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    Path::new(&casa).join(".cache").join("helios")
}

/// The file a word is kept in.
///
/// The word is NOT the file name. A word is whatever the person typed —
/// spaces, accents, slashes, dots, a leading `-` — and any of those is a path
/// that escapes the directory or a name the filesystem refuses. So the name is
/// the word's digest, and the word itself is stored inside the file. There is
/// no round trip to get wrong and no character to escape.
pub fn fichero(palabra: &str) -> PathBuf {
    directorio().join(format!("{}.json", clave(palabra)))
}

/// A word's key: lower-cased, trimmed, inner whitespace squeezed, then
/// digested.
///
/// The normalising is what makes «  Benchmark » and «benchmark» one entry;
/// Eclipse already has a case- and accent-insensitive matcher in
/// `apps::norm_key`, and this uses it so that the cache agrees with the rest
/// of the desktop about when two words are the same word.
pub fn clave(palabra: &str) -> String {
    use sha2::{Digest, Sha256};
    let norm = lunarbar::apps::norm_key(palabra.trim());
    let norm: String = norm.split_whitespace().collect::<Vec<_>>().join(" ");
    let d = Sha256::digest(norm.as_bytes());
    // 128 bits of a SHA-256 as the name. Not a security boundary — a
    // collision would show the wrong cached scene, which the person fixes by
    // asking again — but at 2^-64 for 512 entries it will not happen.
    d[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// La palabra con la que se guarda una escena compuesta MIRANDO imagenes.
///
/// La cache es por palabra, y **la misma palabra con dos imagenes distintas no
/// es la misma peticion**: pedir «esto» con una captura y luego con otra daria
/// la escena de la primera. La huella de lo que se miro va en la palabra, asi
/// que cada par palabra-imagenes tiene su entrada, y una peticion sin imagenes
/// sigue cayendo en la clave de siempre (toda la cache que ya hay en disco
/// sigue valiendo).
///
/// Se ve en `helios --cache`, y eso es bueno: dice que esa escena salio de
/// mirar algo.
pub fn con_imagenes(palabra: &str, huella: &str) -> String {
    if huella.is_empty() {
        return palabra.to_string();
    }
    format!("{palabra} ⟨{huella}⟩")
}

/// What a cache file holds.
#[derive(serde::Serialize, serde::Deserialize)]
struct Entrada {
    /// The word as it was typed, for `helios --cache` to list and because the
    /// file name cannot be read back into it.
    palabra: String,
    /// The model that composed it. A scene from another model is kept but not
    /// served: a better model is a reason to compose again, and a word whose
    /// cached scene was made by the 1.5B should not pin that for ever.
    modelo: String,
    /// The format it was composed under: `ollama::huella_del_formato()`. An
    /// entry from another format is kept but not served. Missing on an entry
    /// written before this existed, which is exactly the case it is for.
    #[serde(default)]
    formato: String,
    /// The scene, exactly as the model wrote it.
    escena: String,
}

/// The cached scene for a word, if there is one from this model.
pub fn leer(palabra: &str, modelo: &str) -> Option<String> {
    let s = std::fs::read_to_string(fichero(palabra)).ok()?;
    let e: Entrada = serde_json::from_str(&s).ok()?;
    if !crate::ollama::coincide(&e.modelo, modelo) {
        return None;
    }
    if e.formato != crate::ollama::huella_del_formato() {
        return None;
    }
    Some(e.escena)
}

/// Keep a scene for a word. A cache that cannot be written is not an error the
/// person should see: the window still opens, it just opens slowly next time.
pub fn guardar(palabra: &str, modelo: &str, escena: &str) {
    let dir = directorio();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let e = Entrada {
        palabra: palabra.trim().to_string(),
        modelo: modelo.to_string(),
        formato: crate::ollama::huella_del_formato(),
        escena: escena.to_string(),
    };
    let Ok(s) = serde_json::to_string(&e) else {
        return;
    };
    let destino = fichero(palabra);
    // Written beside and renamed: a half-written scene is a word that fails to
    // open for ever, and rename is atomic on every filesystem Eclipse mounts.
    let temporal = destino.with_extension("nuevo");
    if std::fs::write(&temporal, s).is_err() {
        return;
    }
    if std::fs::rename(&temporal, &destino).is_err() {
        let _ = std::fs::remove_file(&temporal);
        return;
    }
    podar(MAX_PALABRAS);
}

/// How many words the cache holds.
pub fn cuantas() -> u32 {
    let Ok(d) = std::fs::read_dir(directorio()) else {
        return 0;
    };
    d.filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .count() as u32
}

/// Every word in the cache, as it was typed.
pub fn palabras() -> Vec<String> {
    let Ok(d) = std::fs::read_dir(directorio()) else {
        return Vec::new();
    };
    let mut v: Vec<String> = d
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<Entrada>(&s).ok())
        .map(|e| e.palabra)
        .collect();
    v.sort();
    v
}

/// Forget one word.
pub fn olvidar(palabra: &str) -> bool {
    std::fs::remove_file(fichero(palabra)).is_ok()
}

/// Keep the cache under `tope` entries, oldest modification first.
fn podar(tope: usize) {
    let Ok(d) = std::fs::read_dir(directorio()) else {
        return;
    };
    let mut fs: Vec<(std::time::SystemTime, PathBuf)> = d
        .filter_map(|e| e.ok())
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
#[path = "cache_tests.rs"]
mod tests;
