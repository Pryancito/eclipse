//! LunarTerm en la imagen: su binario, su entrada de menu y el aviso de las
//! librerias de letra que necesita para arrancar.
//!
//! Fichero propio por lo mismo que [`super::helios`] y [`super::lunarai`]:
//! `mod.rs` esta en su techo de lineas (`cargo test -p xtask tamano`).
//!
//! LunarTerm es el terminal de Eclipse: un fork de la aplicacion de Alacritty
//! (`tools/lunarterm-gl`, Apache-2.0) con la paleta del escritorio, **los
//! bloques** — cada orden con su cabecera, y una barra en el margen si fallo —
//! y **gemma4 dentro** (`Ctrl+Shift+E` explica el ultimo fallo,
//! `Ctrl+Shift+P` propone una orden, que se escribe en el indicador y la
//! ejecuta quien esta delante).
//!
//! Dos cosas que NO hace este modulo, las dos a proposito:
//!
//!   * **No toca el terminal por defecto.** `eclipse-terminal` sigue abriendo
//!     foot, que es lo que pidio Moebius hasta que el diga lo contrario; lo
//!     que hay es su entrada de menu y la variable `ECLIPSE_TERMINAL`, que
//!     cambia la preferencia sin reconstruir nada (ver
//!     `desktop::write_terminal_wrapper`).
//!   * **No instala el guion de `/etc/profile.d`.** El terminal le escribe a
//!     bash su propio fichero de marcas al arrancarlo
//!     (`lunarterm_gl::interprete::arranque`), asi que los bloques salen solos
//!     tambien en una maquina donde el terminal se compilo a mano. Tener
//!     ademas una copia del guion aqui seria tener dos sitios donde se
//!     escribe lo mismo y uno de los dos se quedaria viejo.
//!
//! Nada de esto hace falta para tener escritorio: sin el binario, la entrada
//! de menu no se instala (`TryExec`) y la sesion es exactamente igual.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use os_xtask_utils::{dir, CommandExt, Ext};

use crate::PROJECT_DIR;

/// Donde vive la crate.
fn crate_dir() -> PathBuf {
    PROJECT_DIR.join("tools").join("lunarterm-gl")
}

/// El nombre con el que se instala y por el que lo nombra su `.desktop`.
///
/// El binario de la crate se llama `lunarterm-gl` (el otro LunarTerm, el de
/// la ventana de LunUI, sigue existiendo mientras este no lo sustituya), pero
/// en la imagen va uno solo y **el `app_id` con el que se presenta al
/// compositor es `lunarterm`**: labwc empareja la ventana con su icono y con
/// su entrada de menu por ese nombre, asi que el `.desktop` tiene que
/// llamarse igual.
pub const NOMBRE: &str = "lunarterm";

/// **NO es un musl estatico, y no es una preferencia de empaquetado.**
///
/// `crossfont`, que es con lo que el terminal mide y rasteriza la letra,
/// enlaza FreeType y fontconfig, que son C: con el destino musl `pkg-config`
/// se niega en seco («has not been configured to support cross-compilation»)
/// y la construccion se cae en `yeslogic-fontconfig-sys`. Misma frontera que
/// el cliente de Helios, que por otra razon (`dlopen`) tampoco puede ser
/// estatico. Las dos librerias ya estan en la imagen: las trae foot, que es
/// el terminal que ya venia.
///
/// Solo para la arquitectura que ES esta maquina: enlazar un binario glibc
/// dinamico para otra pide un cruce de glibc, y el cruce de musl que se baja
/// el arbol no lo es. En cualquier otra no se instala nada y el escritorio se
/// queda con foot, que es lo que tenia.
pub fn triple(arch: &str) -> Option<&'static str> {
    if arch != std::env::consts::ARCH {
        return None;
    }
    match arch {
        "x86_64" => Some("x86_64-unknown-linux-gnu"),
        "aarch64" => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

/// `tools/lunarterm-gl/target/<triple>/release/lunarterm-gl`.
pub fn binario(triple: &str) -> PathBuf {
    crate_dir()
        .join("target")
        .join(triple)
        .join("release")
        .join("lunarterm-gl")
}

/// La fuente mas nueva de la que sale el terminal.
///
/// La suya **y la de Helios**: el cajetin de gemma4 habla con ollama por el
/// cliente de Helios (`helios::ollama`), asi que sin esta linea una imagen
/// recien hecha podria llevar un LunarTerm construido contra el cliente de
/// anteayer. Es la misma razon que en [`super::lunarai::fuente_mtime`].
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

/// Construir LunarTerm, si hace falta, y copiarlo a la imagen.
///
/// Best-effort como el resto: lo que falta es un aviso y un escritorio con
/// foot, nunca una construccion que falla.
pub fn construye_e_instala(bin: &Path, arch: &str) {
    let Some(triple) = triple(arch) else {
        return;
    };
    if !al_dia(triple) {
        construye(triple);
    }
    install(bin, triple);
}

/// `cargo build --release --target <triple gnu>`.
///
/// Sin el entorno del cruce de musl a proposito: aqui se construye para la
/// maquina que es, con su propio `cc`, y meterle el enlazador del cruce seria
/// pedirle que enlace glibc con el linker de musl.
pub fn construye(triple: &str) {
    println!("Compiling lunarterm (Rust, {triple})...");
    let ok = Ext::new("cargo")
        .current_dir(crate_dir())
        .arg("build")
        .arg("--release")
        .arg("--target")
        .arg(triple)
        .status()
        .success();
    if !ok {
        eprintln!("warning: lunarterm not built; the desktop keeps foot as its terminal");
    }
}

/// Copiar el binario a la imagen, con el nombre del `app_id`.
pub fn install(bin: &Path, triple: &str) {
    let origen = binario(triple);
    if !origen.is_file() {
        eprintln!("warning: lunarterm not built; the desktop keeps foot as its terminal");
        return;
    }
    let _ = dir::rm(bin.join(NOMBRE));
    if let Err(e) = fs::copy(&origen, bin.join(NOMBRE)) {
        eprintln!("warning: lunarterm could not be installed: {e}");
    }
}

/// La entrada de menu y la comprobacion de las librerias de letra.
pub fn instala_en_el_escritorio(rootfs: &Path) {
    write_desktop_entry(rootfs);
    avisa_si_faltan_las_letras(rootfs);
}

/// La entrada de menu.
///
/// `TryExec` y no un envoltorio que diga «no esta instalado»: lo que aqui
/// falta es un terminal, y sin terminal no hay donde leer la frase. Con
/// `TryExec` la entrada sencillamente no sale y queda la de foot.
pub fn write_desktop_entry(rootfs: &Path) {
    let dir = rootfs.join("root/.local/share/applications");
    let _ = fs::create_dir_all(&dir);
    fs::write(
        dir.join(format!("{NOMBRE}.desktop")),
        "[Desktop Entry]\n\
         Version=1.0\n\
         Type=Application\n\
         Name=LunarTerm\n\
         GenericName=Terminal\n\
         Comment=El terminal de Eclipse: cada orden en su bloque, y gemma4 \
         dentro para explicar un fallo o proponer una orden\n\
         Exec=/usr/local/bin/lunarterm\n\
         TryExec=/usr/local/bin/lunarterm\n\
         Terminal=false\n\
         Icon=utilities-terminal\n\
         StartupWMClass=lunarterm\n\
         Categories=System;TerminalEmulator;Utility;\n\
         Keywords=terminal;consola;shell;lunarterm;ia;ai;\n\
         StartupNotify=false\n",
    )
    .unwrap();
}

/// Las librerias que el binario necesita para arrancar, y que no son suyas.
///
/// Un musl estatico se lleva todo dentro; este no. Si faltan, el terminal no
/// abre y lo unico que se ve es una ventana que no llega a aparecer, asi que
/// el sitio donde eso se tiene que leer es **la construccion de la imagen**,
/// que es la que sabe que hay dentro.
const LETRAS: [&str; 2] = ["libfontconfig.so", "libfreetype.so"];

/// Avisar si la imagen no lleva FreeType y fontconfig.
///
/// Las trae foot con su cierre de dependencias, asi que en una imagen de
/// escritorio normal estan; esto es para la que se construya sin el.
fn avisa_si_faltan_las_letras(rootfs: &Path) {
    for lib in LETRAS {
        if !hay_libreria(rootfs, lib) {
            eprintln!(
                "warning: {lib}* is not in the image; lunarterm will not start \
                 (it links FreeType and fontconfig through crossfont)"
            );
        }
    }
}

/// Si alguna version de esa libreria esta en los sitios donde la imagen las
/// deja.
fn hay_libreria(rootfs: &Path, lib: &str) -> bool {
    ["usr/lib", "usr/lib/x86_64-linux-gnu", "usr/lib64", "lib"]
        .into_iter()
        .filter_map(|d| fs::read_dir(rootfs.join(d)).ok())
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(lib))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Instalar en una raiz propia y devolverla.
    fn instalado(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-lunarterm-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        instala_en_el_escritorio(&dir);
        dir
    }

    /// Leer la entrada de menu de esa raiz.
    fn entrada(dir: &Path) -> String {
        fs::read_to_string(dir.join("root/.local/share/applications/lunarterm.desktop"))
            .expect("la entrada de menu")
    }

    /// El `.desktop` tiene que llamarse como el `app_id` y nombrar la ruta
    /// donde se copia el binario, o labwc no empareja la ventana con su icono
    /// ni con su entrada y el clic no hace nada.
    #[test]
    fn la_entrada_se_llama_como_el_app_id_y_apunta_al_binario() {
        let dir = instalado("menu");
        let texto = entrada(&dir);
        assert!(texto.contains("StartupWMClass=lunarterm"), "{texto}");
        // Con el salto de linea detras, porque la ruta es el nombre EXACTO
        // con el que `install` copia el binario: `lunarterm-gl`, que es como
        // se llama dentro de la crate, seria un clic muerto en la imagen y
        // `contains` sin el salto lo daria por bueno.
        assert!(
            texto.contains("\nExec=/usr/local/bin/lunarterm\n"),
            "{texto}"
        );
        // `TryExec` es lo que hace que la entrada desaparezca en una imagen
        // construida sin el terminal, en vez de ser un clic muerto.
        assert!(
            texto.contains("TryExec=/usr/local/bin/lunarterm\n"),
            "{texto}"
        );
        // Y esa ruta es la que `install` escribe de verdad.
        assert_eq!(NOMBRE, "lunarterm");
        // Y ES el terminal: con `Terminal=true` el escritorio lo abriria
        // dentro de otro.
        assert!(texto.contains("Terminal=false"), "{texto}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// El aviso de las librerias mira donde la imagen las deja de verdad, y
    /// **con su version detras**: `libfreetype.so.6.18.1` es lo que hay en una
    /// imagen, no `libfreetype.so`.
    #[test]
    fn las_librerias_de_letra_se_buscan_con_su_version_detras() {
        let dir = instalado("letras");
        let lib = dir.join("usr/lib/x86_64-linux-gnu");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("libfreetype.so.6.18.1"), b"").unwrap();
        assert!(hay_libreria(&dir, "libfreetype.so"));
        assert!(!hay_libreria(&dir, "libfontconfig.so"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Y en otra arquitectura no se construye nada: no hay cruce de glibc, y
    /// con el destino musl la construccion se cae en fontconfig.
    #[test]
    fn solo_se_construye_para_la_arquitectura_de_esta_maquina() {
        assert_eq!(triple("una-que-no-existe"), None);
        assert_eq!(
            triple(std::env::consts::ARCH).is_some(),
            matches!(std::env::consts::ARCH, "x86_64" | "aarch64")
        );
        // Y el binario se busca donde `cargo` lo deja para ese triple.
        let t = triple("x86_64").unwrap_or("x86_64-unknown-linux-gnu");
        assert!(binario(t).ends_with("target/x86_64-unknown-linux-gnu/release/lunarterm-gl"));
    }
}
