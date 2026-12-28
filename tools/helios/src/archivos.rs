//! Los archivos que una ventana puede mirar.
//!
//! Lo tercero de la lista de Moebius (28-dic). Una ventana que muestra la lista
//! de la compra que esta en un fichero, o los nombres de una carpeta, hace
//! falta que lea el disco, y **la ruta la escribe el modelo**.
//!
//! **Lo decidio el, 28-dic 02:16: «puede tocar lo que quiera del sistema
//! operativo».** Antes se le habia propuesto una sola carpeta y ese limite ya
//! no esta: una ruta absoluta vale, y una relativa cuelga de la carpeta de
//! Helios (`$HOME/Helios`; `HELIOS_ARCHIVOS` la cambia), que es donde esta lo
//! suyo. **Lo que sigue en pie es que sobrescribir o borrar le pregunta
//! primero**: eso no le quita alcance a nada, y Helios corre como root.
//!
//! Lo que queda aqui, entonces, no es un cerco sino lo que hace falta para que
//! leer un fichero no cueste la ventana: topes de lineas, de ancho y de
//! tamaño, y una linea que se pueda pintar aunque el fichero sea binario.
//! **Nada se ejecuta nunca**: un fichero es lineas de texto o una lista de
//! nombres, y eso se pinta.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Lineas que se leen de un fichero o nombres de una carpeta. Lo que no cabe en
/// una ventana no hace falta leerlo: un fichero de un millon de lineas no puede
/// costar un segundo de pintado ni un giga de memoria.
pub const MAX_LINEAS: usize = 200;

/// Lo mas larga que se deja una linea. Lo de mas alla no se ve en la caja, y un
/// fichero binario es una sola linea larguisima.
pub const MAX_ANCHO: usize = 200;

/// Lo mas grande que se lee de un fichero.
pub const MAX_BYTES: u64 = 256 * 1024;

/// Lo mas larga que puede ser la ruta que escriba el modelo.
pub const MAX_RUTA: usize = 240;

/// La carpeta de Helios: de donde cuelga una ruta que no empieza por `/`.
///
/// **No es un cerco** (ver la cabecera): es donde estan las notas y las listas
/// de Helios, para que una escena pueda decir «notas.txt» y no la ruta entera.
pub fn carpeta() -> PathBuf {
    if let Ok(d) = std::env::var("HELIOS_ARCHIVOS") {
        return d.into();
    }
    let casa = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    Path::new(&casa).join("Helios")
}

/// La ruta que la escena pide, o por que no vale.
///
/// Absoluta, tal cual; relativa, colgando de [`carpeta`]. Lo que se mira es que
/// sea una ruta y no otra cosa: vacia no es ninguna, y un NUL dentro no se le
/// puede pasar al sistema.
pub fn resuelve(de: &str) -> Result<PathBuf, String> {
    let de = de.trim();
    if de.is_empty() {
        return Err("«de» is empty, so it names no file".into());
    }
    if de.chars().count() > MAX_RUTA {
        return Err(format!("«de» is longer than {MAX_RUTA} characters"));
    }
    if de.contains('\0') {
        return Err("«de» has a NUL in it".into());
    }
    let p = Path::new(de);
    Ok(if p.is_absolute() {
        p.to_path_buf()
    } else {
        carpeta().join(p)
    })
}

/// Una linea como se puede pintar: sin controles y sin pasarse de larga.
///
/// Un fichero no tiene por que ser texto, y un binario es una linea
/// larguisima de bytes cualesquiera. Un `\t` se vuelve un espacio y lo demas
/// se quita, porque la caja pinta una linea por linea y nada mas.
pub fn linea_limpia(s: &str) -> String {
    let limpia: String = s
        .chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    limpia.chars().take(MAX_ANCHO).collect()
}

/// Lo que esta ventana enseña de `de`: los nombres de una carpeta, o las
/// lineas de un fichero.
///
/// Una carpeta sale **ordenada y con una barra detras de lo que es carpeta**,
/// que es como se lee una lista de archivos; lo oculto no sale, igual que en
/// cualquier otro sitio. Un fichero que no se puede leer no es una ventana
/// rota: **devuelve el por que**, y la ventana lo enseña en su caja.
pub fn lineas(de: &str) -> Result<Vec<String>, String> {
    let ruta = resuelve(de)?;
    let md = std::fs::metadata(&ruta).map_err(|e| format!("{de}: {e}"))?;
    if md.is_dir() {
        let mut v: Vec<String> = std::fs::read_dir(&ruta)
            .map_err(|e| format!("{de}: {e}"))?
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with('.') {
                    return None;
                }
                let barra = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                Some(if barra { format!("{n}/") } else { n })
            })
            .map(|n| linea_limpia(&n))
            .collect();
        v.sort();
        v.truncate(MAX_LINEAS);
        return Ok(v);
    }
    // **Solo un fichero de verdad**: una tuberia o un dispositivo miden cero y
    // no se acaban nunca, y leerlos era una ventana colgada para siempre
    // (`/dev/zero`, ademas, toda la memoria de la maquina).
    if !md.is_file() {
        return Err(format!("{de}: it is not a file"));
    }
    let grande = || format!("{de}: it is bigger than {} KiB", MAX_BYTES / 1024);
    if md.len() > MAX_BYTES {
        return Err(grande());
    }
    // Con tope tambien al leer: lo de `/proc` dice que mide cero y no es verdad.
    let mut texto = Vec::new();
    std::fs::File::open(&ruta)
        .and_then(|h| h.take(MAX_BYTES + 1).read_to_end(&mut texto))
        .map_err(|e| format!("{de}: {e}"))?;
    if texto.len() as u64 > MAX_BYTES {
        return Err(grande());
    }
    // De bytes a texto sin fallar: un fichero no tiene por que ser UTF-8, y lo
    // que no lo es se pinta con su rombo en vez de no pintar nada.
    let texto = String::from_utf8_lossy(&texto);
    Ok(texto
        .lines()
        .take(MAX_LINEAS)
        .map(linea_limpia)
        .collect::<Vec<_>>())
}

#[cfg(test)]
#[path = "archivos_tests.rs"]
mod tests;

/// Whether that file is already there.
///
/// Lo que decide si hace falta su permiso: crear uno nuevo no se lleva nada
/// por delante, y sobrescribir si.
pub fn existe(de: &str) -> bool {
    resuelve(de).map(|p| p.exists()).unwrap_or(false)
}

/// Escribir `contenido` en `de`, creando la carpeta que haga falta.
///
/// **Al lado y renombrado**, como todo lo que Helios escribe: un fichero del
/// usuario cortado por la mitad es peor que uno que no se escribio, y el
/// renombrado es atomico. Acaba en salto de linea, porque es un fichero de
/// texto y asi lo espera cualquier otra cosa que lo lea.
pub fn guarda(de: &str, contenido: &str) -> Result<PathBuf, String> {
    let ruta = resuelve(de)?;
    // **Si es un enlace, se escribe donde apunta**: renombrar encima del enlace
    // lo cambiaba por un fichero suelto, y el de verdad se quedaba con lo viejo.
    let ruta = std::fs::canonicalize(&ruta).unwrap_or(ruta);
    if let Some(padre) = ruta.parent() {
        std::fs::create_dir_all(padre).map_err(|e| format!("{}: {e}", padre.display()))?;
    }
    let mut texto = contenido.to_string();
    if !texto.is_empty() && !texto.ends_with('\n') {
        texto.push('\n');
    }
    let temporal = ruta.with_extension("helios-nuevo");
    // Los permisos del que se pisa, y desde ANTES de escribir nada: un fichero
    // que solo leia su dueño no puede salir de aqui abierto a todos, ni un rato.
    let antes = std::fs::metadata(&ruta).ok();
    std::fs::File::create(&temporal)
        .and_then(|mut h| {
            if let Some(m) = antes {
                use std::os::unix::fs::MetadataExt;
                // Helios corre como root y el fichero puede ser de otro. Que no
                // se pueda no impide guardarlo.
                let _ = std::os::unix::fs::fchown(&h, Some(m.uid()), Some(m.gid()));
                h.set_permissions(m.permissions())?;
            }
            h.write_all(texto.as_bytes())
        })
        .map_err(|e| {
            let _ = std::fs::remove_file(&temporal);
            format!("{}: {e}", temporal.display())
        })?;
    if let Err(e) = std::fs::rename(&temporal, &ruta) {
        let _ = std::fs::remove_file(&temporal);
        return Err(format!("{}: {e}", ruta.display()));
    }
    Ok(ruta)
}
