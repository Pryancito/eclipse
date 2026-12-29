//! Las imagenes que se pueden poner de fondo: **las que hay en la maquina**.
//!
//! Es el segundo campo del catalogo cuyos valores no estan en el codigo, y por
//! la misma razon que `abre` (ver [`crate::programas`]): una RUTA escrita por
//! el modelo es una ruta inventada. Un modelo al que se le deja escribir
//! `imagen:/home/.../loquesea.png` escribe una ruta que suena bien y no
//! existe, y lo que la persona ve es un fondo que no cambia. Aqui la
//! gramatica solo nombra **las imagenes que el escaneo encontro**, asi que o
//! nombra una que existe o no nombra ninguna.
//!
//! Y si no hay ninguna, la accion `fondo_de_imagen` **no entra en la
//! gramatica**: no se puede poner de fondo lo que no hay. Las otras dos
//! (`fondo_de_color` y `fondo_del_tema`) no dependen de la maquina y siempre
//! estan.
//!
//! **PNG y nada mas**, que es lo que lunarbg sabe descodificar
//! (`tools/lunarbg/src/fondo.rs`): ofrecer un JPEG seria ofrecer un fondo que
//! al aplicarse dice «de momento solo se entiende PNG».

use std::path::{Path, PathBuf};

/// Cuantas imagenes caben en la gramatica.
///
/// Cada nombre son fichas de ventana, igual que un programa. Una carpeta de
/// fotos puede tener cientos; se quedan las primeras por orden de carpeta y
/// de nombre, que es un orden estable (lo que lee el escaneo no lo es).
pub const MAX_IMAGENES: usize = 40;

/// Las carpetas del usuario donde se busca, relativas a `$HOME`.
///
/// Las dos grafias de «imagenes» porque la sesion puede estar en castellano o
/// en ingles (`eclipse-locale`), y las carpetas de una maquina llevan el
/// nombre del idioma en que se creo.
pub const CARPETAS_DEL_USUARIO: [&str; 3] = ["Pictures", "Imagenes", "Im\u{e1}genes"];

/// Y las del sistema, que son las que trae la imagen de Eclipse.
pub const CARPETAS_DEL_SISTEMA: [&str; 2] = ["/usr/share/backgrounds", "/usr/share/wallpapers"];

/// Nombre y ruta de cada imagen que se puede poner de fondo.
///
/// El nombre es el del fichero sin la extension: es lo que la persona diria
/// («pon de fondo montana»), no `montana.png`.
pub fn instaladas() -> Vec<(String, PathBuf)> {
    let mut carpetas: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        for c in CARPETAS_DEL_USUARIO {
            carpetas.push(Path::new(&home).join(c));
        }
    }
    for c in CARPETAS_DEL_SISTEMA {
        carpetas.push(PathBuf::from(c));
    }
    de(carpetas.iter().flat_map(|c| pngs_de(c)).collect())
}

/// Los PNG de una carpeta, ordenados por nombre.
///
/// Sin recorrer hacia abajo: una carpeta de fotos con subcarpetas es un arbol
/// entero, y lo que se busca aqui es «lo que la persona tiene a mano».
fn pngs_de(carpeta: &Path) -> Vec<(String, PathBuf)> {
    let Ok(leidas) = std::fs::read_dir(carpeta) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = leidas
        .flatten()
        .map(|e| e.path())
        .filter(|p| es_png(p) && p.is_file())
        .filter_map(|p| nombre_de(&p).map(|n| (n, p)))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Si la ruta acaba en `.png`, escrito como este escrito.
pub fn es_png(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

/// El nombre con el que se nombra una imagen: el fichero sin extension.
///
/// Un fichero oculto no tiene nombre que valga: de `.png` a secas, `file_stem`
/// devuelve `.png` entero (para el sistema el punto no empieza una extension),
/// y «pon de fondo .png» no lo dice nadie.
pub fn nombre_de(p: &Path) -> Option<String> {
    let n = p.file_stem()?.to_str()?.trim();
    (!n.is_empty() && !n.starts_with('.')).then(|| n.to_string())
}

/// Lo mismo, ya escaneado: sin repetidos, sin rutas raras y acotado.
///
/// Separado del escaneo porque es lo unico que se puede probar sin un arbol de
/// ficheros, igual que en [`crate::programas`].
pub fn de(crudas: Vec<(String, PathBuf)>) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for (nombre, ruta) in crudas {
        let nombre = nombre.trim().to_string();
        // Una ruta que no es absoluta no se puede guardar en el ajuste: el
        // guion la rechaza, y lunarbg tambien. Mejor no ofrecerla.
        if nombre.is_empty() || !ruta.is_absolute() {
            continue;
        }
        // **Dos imagenes con el mismo nombre harian una gramatica ambigua**,
        // igual que dos programas: gana la primera, que es la de la carpeta
        // que se mira antes (las del usuario antes que las del sistema).
        if out.iter().any(|(n, _)| n == &nombre) {
            continue;
        }
        out.push((nombre, ruta));
        if out.len() >= MAX_IMAGENES {
            break;
        }
    }
    out
}

/// Solo los nombres, que es lo que entra en la gramatica.
pub fn nombres(imgs: &[(String, PathBuf)]) -> Vec<String> {
    imgs.iter().map(|(n, _)| n.clone()).collect()
}

/// La ruta de la imagen que se llama `nombre`, en esta maquina.
pub fn ruta_de(nombre: &str) -> Option<PathBuf> {
    ruta_en(&instaladas(), nombre)
}

/// La ruta de `nombre` en una tabla dada.
pub fn ruta_en(imgs: &[(String, PathBuf)], nombre: &str) -> Option<PathBuf> {
    imgs.iter()
        .find(|(n, _)| n == nombre)
        .map(|(_, r)| r.clone())
}

#[cfg(test)]
#[path = "fondos_tests.rs"]
mod tests;
