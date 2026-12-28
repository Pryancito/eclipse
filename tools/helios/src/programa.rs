//! Guardar una ventana como **programa del menu de Eclipse**.
//!
//! Lo segundo de la lista de Moebius (28-dic). Una escena que salio bien se
//! vuelve a abrir hoy escribiendo la misma palabra: eso pasa por el cajetin y
//! por la cache, que es rapido, pero no esta en el menu con los demas
//! programas ni se puede lanzar desde la barra. Un `.desktop` en la carpeta de
//! aplicaciones del usuario lo arregla entero, **sin tocar nada mas**: el menu
//! de labwc y el lanzador de lunarbar leen la especificacion de
//! freedesktop.org, asi que un fichero nuevo ahi sale solo.
//!
//! **El programa lleva su escena consigo**, en un fichero suyo al que apunta el
//! `Exec`, y no la busca en la cache: la cache se vacia por antigüedad y
//! caduca entera cada vez que Helios cambia de formato o de modelo, y entonces
//! abrir un programa del menu era volver a pedirselo a la IA, y lo que salia
//! era otra cosa. La cadena de pasos va detras, que es con lo que la ventana se
//! acuerda de lo suyo y con lo que se afina.

use std::path::{Path, PathBuf};

/// Lo mas largo que puede ser el nombre de un programa en el menu.
pub const MAX_NOMBRE: usize = 120;

/// Donde van los `.desktop` del usuario: `$XDG_DATA_HOME/applications`, y si
/// no, `~/.local/share/applications`, que es lo que dice la especificacion de
/// directorios base y lo que lee `lunarbar::apps`.
pub fn carpeta() -> PathBuf {
    if let Ok(d) = std::env::var("HELIOS_PROGRAMAS") {
        return d.into();
    }
    if let Ok(d) = std::env::var("XDG_DATA_HOME") {
        if !d.is_empty() {
            return Path::new(&d).join("applications");
        }
    }
    let casa = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    Path::new(&casa)
        .join(".local")
        .join("share")
        .join("applications")
}

/// El fichero de un programa guardado.
///
/// El nombre es la huella de la cadena, como en la cache y por lo mismo: una
/// palabra es lo que la persona escribio —espacios, acentos, barras, un punto
/// delante— y cualquiera de esas cosas es un nombre que el sistema de ficheros
/// rechaza o una ruta que se sale de la carpeta. El `helios-` delante es para
/// que se vea de quien son.
pub fn fichero(pasos: &str) -> PathBuf {
    carpeta().join(format!("helios-{}.desktop", crate::cache::clave(pasos)))
}

/// Donde se guardan las escenas de los programas: `$XDG_DATA_HOME/helios`.
///
/// No en la carpeta de los `.desktop`, que la recorren el menu y el lanzador;
/// y no en la cache, que es justo lo que se borra.
pub fn carpeta_de_escenas() -> PathBuf {
    if let Ok(d) = std::env::var("HELIOS_PROGRAMAS") {
        return Path::new(&d).join("helios");
    }
    let apps = carpeta();
    apps.parent().unwrap_or(&apps).join("helios")
}

/// El nombre con el que sale en el menu: el titulo que el modelo le puso a la
/// escena, y si no vale, la cadena de pasos tal cual se escribio.
///
/// El titulo lo escribe el modelo, asi que se sanea: una sola linea y sin
/// pasarse de largo. **Nada de eso lo ejecuta nadie** —es el rotulo de una
/// fila de menu—, pero un salto de linea ahi parte el fichero en dos y la
/// segunda mitad seria una clave inventada.
pub fn nombre_de(pasos: &str, titulo: &str) -> String {
    let limpio = |s: &str| -> String {
        s.chars()
            // Un control se vuelve un espacio, no se quita: quitarlo pega las
            // dos palabras que separaba.
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let t = limpio(titulo);
    let n = if t.is_empty() { limpio(pasos) } else { t };
    n.chars().take(MAX_NOMBRE).collect()
}

/// Una cadena como UN argumento para `/bin/sh`, que es quien acaba ejecutando
/// el `Exec` de un `.desktop` (`lunarbar::proc::spawn_detached`).
///
/// **Comillas simples**, porque dentro de ellas el shell no interpreta nada, y
/// la cadena de pasos lleva `|` de separador: sin comillas, eso es una
/// TUBERIA. Una comilla simple dentro se cierra, va entre comillas dobles y se
/// vuelve a abrir. **Con dobles y no con una barra**: el valor de una clave de
/// `.desktop` dobla las barras, y un lector que no las deshaga (el de lunarbar
/// no lo hacia) deja la comilla abierta y el resto de la orden suelta.
pub fn entrecomillado(s: &str) -> String {
    format!("'{}'", s.replace('\'', r#"'"'"'"#))
}

/// Un valor de una clave de `.desktop`, escapado como manda la especificacion:
/// `\` dobla, y el salto de linea y el tabulador van por su nombre.
pub fn escapado(s: &str) -> String {
    s.replace('\\', r"\\")
        .replace('\n', r"\n")
        .replace('\t', r"\t")
        .replace('\r', r"\r")
}

/// El `.desktop` entero.
///
/// `NoDisplay` no se pone y `Type=Application` si, que es lo que hace que
/// salga; `Terminal=false` porque la ventana es de Wayland; y **ningun
/// `Icon=`**: un nombre de icono que no esta en el tema deja la fila sin
/// icono, igual que si no se dice nada, y no hay icono de Helios que poner.
pub fn texto(nombre: &str, pasos: &str, exe: &Path, escena: &Path, imagenes: &[String]) -> String {
    let mut orden = format!(
        "{} --ventana {} --pasos {}",
        exe.display(),
        entrecomillado(&escena.to_string_lossy()),
        entrecomillado(pasos.trim())
    );
    // Las imagenes de las que salio, para que afinarla desde el menu no sea a
    // ciegas. Abrirla no las lee, asi que si un dia faltan se abre igual.
    for i in imagenes {
        orden.push_str(" --imagen ");
        orden.push_str(&entrecomillado(i));
    }
    // Un `%` en un `Exec` es un codigo de campo, y se escribe doblado.
    let orden = orden.replace('%', "%%");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={}\n\
         Comment=Helios: {}\n\
         Exec={}\n\
         Terminal=false\n\
         Categories=Utility;\n",
        escapado(nombre),
        escapado(&nombre_de(pasos, "")),
        escapado(&orden),
    )
}

/// Guardar esta ventana como programa, y decir en que fichero quedo.
///
/// Que ya hubiera uno con la misma cadena no es un error: es la misma ventana,
/// y se reescribe. El `Exec` puede haber cambiado de sitio (un `helios`
/// compilado a mano y luego instalado), y entonces el de antes ya no abriria
/// nada.
pub fn guardar(
    pasos: &str,
    titulo: &str,
    exe: &Path,
    json: &str,
    imagenes: &[String],
) -> Result<PathBuf, String> {
    let pasos = pasos.trim();
    if pasos.is_empty() {
        return Err("a window with no words behind it cannot be saved".into());
    }
    let dir = carpeta();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // La escena antes que la fila: una fila de menu sin escena no abre nada.
    let suya = carpeta_de_escenas();
    std::fs::create_dir_all(&suya).map_err(|e| format!("{}: {e}", suya.display()))?;
    let suya = suya.join(format!("{}.json", crate::cache::clave(pasos)));
    de_una_vez(&suya, json)?;
    let destino = fichero(pasos);
    let nombre = nombre_de(pasos, titulo);
    // Al lado y renombrado, como una escena de la cache: medio `.desktop` es
    // una fila de menu que no abre nada, y el renombrado es atomico.
    de_una_vez(&destino, &texto(&nombre, pasos, exe, &suya, imagenes))?;
    Ok(destino)
}

/// Escribir al lado y renombrar.
fn de_una_vez(destino: &Path, que: &str) -> Result<(), String> {
    let temporal = destino.with_extension("nuevo");
    std::fs::write(&temporal, que).map_err(|e| format!("{}: {e}", temporal.display()))?;
    std::fs::rename(&temporal, destino).map_err(|e| {
        let _ = std::fs::remove_file(&temporal);
        format!("{}: {e}", destino.display())
    })
}

#[cfg(test)]
#[path = "programa_tests.rs"]
mod tests;
