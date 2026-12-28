//! **Los canales: por donde se hablan dos ventanas.**
//!
//! Lo octavo de la lista de Moebius (28-dic): «ventanas que se hablan».
//!
//! Hasta aqui cada ventana de Helios era un mundo cerrado: su escena, sus
//! campos y nada mas. Lo que no se podia hacer era que lo que una guarda lo
//! vea otra -- que la calculadora mande su resultado a la hoja de notas, o que
//! una ventana escriba una lista de numeros y otra la dibuje.
//!
//! **Un canal es un nombre y un texto**, y nada mas que eso. Una ventana dice
//! «lo que guarda este campo sale por el canal "cuenta"» y otra dice «este
//! campo (o esta lista, o esta grafica) escucha el canal "cuenta"». Ni una
//! ventana conoce a la otra, ni hay que arrancarlas en un orden: **las dos
//! conocen un nombre**, que es lo unico que el modelo tiene que acertar.
//!
//! ## Por que un fichero y no un socket
//!
//! Porque **las ventanas no se conocen**. Un socket exige que una sea el
//! servidor y la otra la encuentre, y un demonio mas para repartir seria un
//! tercer proceso que puede estar caido justo cuando se abre la ventana. Un
//! fichero por canal en `$XDG_RUNTIME_DIR` (que es tmpfs: esto no toca el
//! disco) lo resuelve entero: el que publica escribe, el que escucha lee, el
//! orden da igual, lo ultimo publicado sigue ahi para quien abra despues, y al
//! reiniciar la sesion no queda nada. Es lo mismo que ya hace una escena que
//! crece por zonas, y por el mismo motivo.
//!
//! **Se escribe por `rename`**, que es atomico: sin eso, el que escucha puede
//! leer justo a la mitad de una escritura y enseñar medio texto.

use std::io::Write;
use std::path::PathBuf;

/// Lo mas largo que puede ser el nombre de un canal.
pub const MAX_NOMBRE: usize = 64;

/// Lo mas largo que viaja por un canal. Un canal lleva lo que un campo guarda
/// o unas cuantas lineas, no un fichero: `archivos` es para eso.
pub const MAX_TEXTO: usize = 16 * 1024;

/// La carpeta de los canales. `$XDG_RUNTIME_DIR`, que es tmpfs y se vacia al
/// cerrar la sesion, como el socket de `heliosd`.
pub fn carpeta() -> PathBuf {
    if let Ok(d) = std::env::var("HELIOS_CANALES") {
        return d.into();
    }
    let run = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(run).join("helios-canales")
}

/// El nombre de un canal, saneado, o `None` si no es un nombre.
///
/// **Es un nombre de fichero, asi que no puede ser una ruta**: un canal
/// llamado `../../etc/passwd` escribiria donde no debe, y el nombre lo escribe
/// el modelo. Letras, numeros, `-` y `_`, que es lo que el modelo escribe de
/// todos modos, y lo demas se queda fuera.
pub fn nombre_de(canal: &str) -> Option<String> {
    let n: String = canal
        .trim()
        .chars()
        .map(|c| if c == ' ' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_NOMBRE)
        .collect::<String>()
        .to_ascii_lowercase();
    (!n.is_empty()).then_some(n)
}

/// La ruta del fichero de un canal.
pub fn fichero(canal: &str) -> Option<PathBuf> {
    Some(carpeta().join(nombre_de(canal)?))
}

/// **Publicar en un canal.** Dice si se pudo.
///
/// Por fichero temporal y `rename`, que es atomico dentro de la misma carpeta:
/// el que escucha lee el texto entero de antes o el texto entero de ahora, y
/// nunca la mitad de uno.
pub fn publica(canal: &str, texto: &str) -> Result<(), String> {
    let Some(f) = fichero(canal) else {
        return Err("a channel needs a name".into());
    };
    let dir = carpeta();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let texto: String = texto.chars().take(MAX_TEXTO).collect();
    // El pid en el nombre del temporal: dos ventanas publicando a la vez en el
    // mismo canal no se pisan el fichero a medio escribir, y la ultima en
    // renombrar gana, que es lo que tiene que pasar.
    let tmp = dir.join(format!(
        ".{}.{}",
        f.file_name().and_then(|n| n.to_str()).unwrap_or("canal"),
        std::process::id()
    ));
    let escrito = (|| -> std::io::Result<()> {
        let mut h = std::fs::File::create(&tmp)?;
        h.write_all(texto.as_bytes())?;
        h.sync_all()
    })();
    if let Err(e) = escrito {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    std::fs::rename(&tmp, &f).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", f.display())
    })
}

/// **Lo que hay ahora en un canal**, o `None` si nadie ha publicado todavia.
///
/// Un canal vacio no es un fallo y no se dice en ningun sitio: es una ventana
/// que se abrio antes que la que habla, y en cuanto esa publique, llega.
pub fn lee(canal: &str) -> Option<String> {
    let f = fichero(canal)?;
    let t = std::fs::read_to_string(f).ok()?;
    Some(t.chars().take(MAX_TEXTO).collect())
}

/// Cuando se publico por ultima vez en un canal.
///
/// Es por donde la ventana se entera de que algo cambio sin leer el fichero en
/// cada cuadro, igual que hace con la escena que va creciendo.
pub fn cuando(canal: &str) -> Option<std::time::SystemTime> {
    let f = fichero(canal)?;
    std::fs::metadata(f).ok()?.modified().ok()
}

#[cfg(test)]
#[path = "canal_tests.rs"]
mod tests;
