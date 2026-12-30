//! **Los bloques se ven: la cabecera de una orden va sobre la placa del tema.**
//!
//! Lo que cierra el camino son **los pixeles del compositor**, no lo que diga
//! una estructura: que `cabeceras::franjas` conteste bien no sirve de nada si
//! el color no llega al dibujo, y eso ya paso una vez en el otro lunarterm (una
//! brocha que no se colgaba del arbol). Aqui los pixeles de otro cliente no se
//! pueden leer desde el programa, asi que la foto la hace el compositor:
//! `grim -t ppm` sobre la salida sin pantalla de sway.
//!
//! El camino que recorre, entero: el programa de dentro escupe las marcas OSC
//! 133 por la pty → `PtyMarcada` las saca del rio y le pregunta a la rejilla
//! por que fila va el cursor → `Registro` apunta el bloque → `cabeceras`
//! traduce su fila absoluta a fila de pantalla → `Display::draw` tiñe el fondo
//! de esa fila → OpenGL lo pinta → el compositor lo tiene.
//!
//! Binario de test aparte, con su propio numero de sway: cada test que levanta
//! un compositor quiere el suyo.

mod sway;

use std::time::{Duration, Instant};
use sway::Sway;

const BINARIO: &str = env!("CARGO_BIN_EXE_lunarterm-gl");

/// La salida sin pantalla que levanta el arnes.
const PANTALLA: &str = "HEADLESS-1";

/// Cuantos pixeles de un color hay en la foto.
fn cuantos(foto: &(usize, usize, Vec<u8>), color: (u8, u8, u8)) -> usize {
    foto.2.chunks_exact(3).filter(|p| p[0] == color.0 && p[1] == color.1 && p[2] == color.2).count()
}

#[test]
fn la_cabecera_del_bloque_se_pinta_y_el_fallo_lleva_su_barra() {
    if !std::path::Path::new("/bin/sh").exists() {
        return;
    }
    let Some(sway) = Sway::levantar(37) else {
        return;
    };
    if std::process::Command::new("grim")
        .arg("-h")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_err()
    {
        assert!(
            std::env::var("LUNUI_EXIGE_COMPOSITOR").is_err(),
            "LUNUI_EXIGE_COMPOSITOR esta puesta y no hay grim instalado"
        );
        return;
    }

    // Las marcas las escribe el propio programa de dentro, no bash: lo que se
    // mide aqui es el PINTADO, y el guion de bash tiene sus tests en el otro
    // lunarterm. `D;1` para que el bloque sea uno que fallo y lleve barra.
    //
    // La orden se escribe en la segunda linea (hay un `echo` antes) para que la
    // cabecera NO sea la fila de arriba del todo: una franja en la fila 0 se
    // confundiria con cualquier cosa que pinte el compositor en el borde.
    let guion = concat!(
        "printf 'arriba\\r\\n';",
        "printf '\\033]133;A\\033\\\\';",
        "printf '$ ';",
        "printf '\\033]133;B\\033\\\\';",
        "printf 'ls /no-existe\\r\\n';",
        "printf '\\033]133;C\\033\\\\';",
        "printf 'No such file or directory\\r\\n';",
        "printf '\\033]133;D;1\\033\\\\';",
        "sleep 300",
    );
    let mut hijo = std::process::Command::new(BINARIO)
        .args(["-e", "/bin/sh", "-c", guion])
        .env("XDG_RUNTIME_DIR", sway.directorio())
        .env("WAYLAND_DISPLAY", sway.pantalla())
        // Corona por nombre: los colores que busca el test son los suyos, y asi no
        // depende del /etc/eclipse/look de la maquina que lo corre.
        .env("ECLIPSE_LOOK", "corona")
        .env_remove("DISPLAY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("el binario arranca");

    let placa = lunacolor::corona::PLACA.tupla();
    let peligro = lunacolor::corona::PELIGRO.tupla();
    let empezo = Instant::now();
    loop {
        if let Some(estado) = hijo.try_wait().expect("se le puede preguntar al hijo") {
            let mut error = String::new();
            if let Some(mut salida) = hijo.stderr.take() {
                use std::io::Read;
                let _ = salida.read_to_string(&mut error);
            }
            panic!("el terminal se fue con {estado:?}; lo que dijo:\n{error}");
        }
        let Some(foto) = sway.foto(PANTALLA) else {
            eprintln!("grim no dio foto");
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        {
            let de_placa = cuantos(&foto, placa);
            let de_peligro = cuantos(&foto, peligro);
            // Una fila entera de celdas de placa son miles de pixeles; el
            // umbral solo descarta que un pixel suelto cuele por casualidad.
            // **Una franja es una fila ENTERA**: 1920 de ancho por el alto de
            // una celda son decenas de miles de pixeles, asi que el umbral
            // distingue la cabecera de borde a borde de una teñida solo donde
            // hay letras, que es lo que salia antes de rellenar las celdas
            // vacias (1410 pixeles, medido). La barra es una celda sola.
            if de_placa > 20_000 && de_peligro > 50 {
                break;
            }
        }
        if empezo.elapsed() >= Duration::from_secs(90) {
            // Lo que se enseña al fallar sale de una foto nueva, y es `None`
            // cuando no hubo foto: «0 pixeles» y «no hay foto» no son lo mismo
            // y la cura de cada uno es otra.
            let ultima =
                sway.foto(PANTALLA).map(|foto| (cuantos(&foto, placa), cuantos(&foto, peligro)));
            panic!(
                "no llego a pasar: la cabecera se pinta sobre la placa y el fallo lleva barra \
                 (ultima foto, en pixeles de placa y de peligro: {ultima:?})"
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let _ = hijo.kill();
    let _ = hijo.wait();
}
