//! LunarAI en la imagen: su binario, su envoltorio, su entrada de menu y el
//! atajo que abre el cajetin.
//!
//! Fichero propio por lo mismo que [`super::helios`]: `mod.rs` esta en su
//! techo de lineas (`cargo test -p xtask tamano`) y todo lo de una cosa junto
//! vale mas que tres bloques a trescientas lineas unos de otros.
//!
//! LunarAI es el agente del sistema: se le dice lo que se quiere («pon el tema
//! tecno», «el fondo azul oscuro», «por que va lento») y elige de una lista
//! CERRADA de acciones, que es lo que impide que un despiste del modelo se
//! lleve la maquina por delante. Ver `tools/lunarai/src/lib.rs`.
//!
//! Se le habla de tres maneras, y las tres acaban en el mismo binario:
//!   * `lunarai «lo que sea»` en un terminal;
//!   * `lunarai` a secas, que pregunta y vuelve a preguntar — es lo que abre
//!     la entrada de menu;
//!   * el **cajetin de Helios** (`helios --para ...`), que nos lanza con
//!     `--cajetin` y habla por las tuberias. El cajetin es de Helios a
//!     proposito: vive en su binario y nosotros ya dependemos de su crate.
//!
//! Nada de esto hace falta para tener escritorio: sin el binario, la entrada
//! de menu dice que no esta y el resto de la sesion es exactamente igual.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use os_xtask_utils::{dir, CommandExt, Ext};

use crate::PROJECT_DIR;

/// Donde vive la crate.
fn crate_dir() -> PathBuf {
    PROJECT_DIR.join("tools").join("lunarai")
}

/// `tools/lunarai/target/<triple>/release/lunarai`.
pub fn binario(triple: &str) -> PathBuf {
    crate_dir()
        .join("target")
        .join(triple)
        .join("release")
        .join("lunarai")
}

/// La fuente mas nueva de la que sale LunarAI.
///
/// La suya **y la de Helios**, que a su vez cuenta la de lunarbar: el cliente
/// de ollama, el escaneo de `.desktop` y la lectura de /proc vienen de ahi, y
/// sin esta linea una imagen recien hecha podria llevar un LunarAI construido
/// contra el ollama de anteayer.
pub fn fuente_mtime() -> Option<SystemTime> {
    [
        super::newest_mtime_under(&crate_dir().join("src")),
        fs::metadata(crate_dir().join("Cargo.toml"))
            .ok()
            .and_then(|m| m.modified().ok()),
        super::helios::fuente_mtime(),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// Si el binario esta construido y es mas nuevo que las fuentes.
pub fn al_dia(triple: &str) -> bool {
    let Some(src) = fuente_mtime() else {
        return binario(triple).is_file();
    };
    fs::metadata(binario(triple))
        .and_then(|m| m.modified())
        .is_ok_and(|m| m >= src)
}

/// Construir LunarAI, si hace falta, y copiarlo a la imagen.
///
/// Una sola funcion porque `mod.rs` esta en su techo: por dentro son las dos
/// mitades de siempre, y las dos son best-effort. Lo que falta es un aviso y
/// una entrada de menu que lo dice, nunca una construccion que falla.
pub fn construye_e_instala(bin: &Path, triple: &str, env: &[(String, String)]) {
    if !al_dia(triple) {
        construye(triple, env);
    }
    install(bin, triple);
}

/// `cargo build --release --bin lunarai --target <triple>`.
///
/// Estatico y musl como el resto de las herramientas: LunarAI no pinta nada
/// (quien pinta el cajetin es Helios), asi que no tiene la division de triples
/// que tiene el.
pub fn construye(triple: &str, env: &[(String, String)]) {
    println!("Compiling lunarai (Rust, {triple})...");
    let mut cargo = Ext::new("cargo");
    cargo
        .current_dir(crate_dir())
        .arg("build")
        .arg("--release")
        .arg("--bin")
        .arg("lunarai")
        .arg("--target")
        .arg(triple);
    for (k, v) in env {
        cargo.env(k, v);
    }
    if !cargo.status().success() {
        eprintln!("warning: lunarai not built; its menu entry will say so");
    }
}

/// Copiar el binario a la imagen.
pub fn install(bin: &Path, triple: &str) {
    let origen = binario(triple);
    if !origen.is_file() {
        eprintln!("warning: lunarai not built; the desktop will have no agent");
        return;
    }
    let _ = dir::rm(bin.join("lunarai"));
    if let Err(e) = fs::copy(&origen, bin.join("lunarai")) {
        eprintln!("warning: lunarai could not be installed: {e}");
    }
}

/// El envoltorio y la entrada de menu, que es lo que el escritorio instala.
///
/// Las dos juntas y no dos llamadas porque `mod.rs` y `desktop.rs` estan los
/// dos cerca de su techo de lineas, y porque no tiene sentido tener una sin
/// la otra: la entrada apunta al envoltorio.
pub fn instala_en_el_escritorio(rootfs: &Path) {
    let localbin = rootfs.join("usr/local/bin");
    let _ = fs::create_dir_all(&localbin);
    write_wrapper(&localbin);
    write_desktop_entry(rootfs);
}

/// `/usr/local/bin/eclipse-lunarai`: lo que abren el menu y el atajo.
///
/// Un envoltorio y no el binario, como `eclipse-security` con lunarhunter:
/// es una ruta FIJA que existe siempre, aunque la imagen se haya construido
/// sin LunarAI, y ahi un binario que falta es una frase que se lee en vez de
/// una ventana que se abre y se cierra sin decir nada.
///
/// Abre un terminal porque LunarAI contesta escribiendo: el cajetin de Helios
/// es la otra forma, y esa la lanza el atajo con `--cajetin`.
pub fn write_wrapper(localbin: &Path) {
    let envoltorio = localbin.join("eclipse-lunarai");
    fs::write(
        &envoltorio,
        b"#!/bin/sh\n\
          # Eclipse OS: LunarAI, el agente del sistema. Dile lo que quieres\n\
          # (\"pon el tema tecno\", \"por que va lento\") y lo hace.\n\
          # Ver tools/lunarai/src/lib.rs.\n\
          if ! command -v lunarai >/dev/null 2>&1; then\n\
          \x20 exec /usr/local/bin/eclipse-terminal sh -c \\\n\
          \x20   \"echo 'lunarai no esta instalado en esta imagen'; echo; echo '[enter]'; read _\"\n\
          fi\n\
          # Sin argumentos pregunta y vuelve a preguntar, que es lo que quiere\n\
          # quien lo abre desde el menu; con ellos hace eso y sale.\n\
          exec /usr/local/bin/eclipse-terminal lunarai \"$@\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&envoltorio, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// La entrada de menu.
pub fn write_desktop_entry(rootfs: &Path) {
    let dir = rootfs.join("root/.local/share/applications");
    let _ = fs::create_dir_all(&dir);
    fs::write(
        dir.join("lunarai.desktop"),
        "[Desktop Entry]\n\
         Version=1.0\n\
         Type=Application\n\
         Name=LunarAI\n\
         GenericName=Asistente del sistema\n\
         Comment=Dile lo que quieres del escritorio y lo hace: tema, fondo, \
         volumen, idioma, abrir programas\n\
         Exec=/usr/local/bin/eclipse-lunarai\n\
         TryExec=/usr/local/bin/eclipse-lunarai\n\
         Terminal=false\n\
         Icon=preferences-desktop\n\
         Categories=System;Settings;Utility;\n\
         Keywords=lunarai;ia;ai;asistente;agente;ajustes;fondo;tema;\n\
         StartupNotify=false\n",
    )
    .unwrap();
}

#[cfg(test)]
#[path = "lunarai_tests.rs"]
mod tests;
