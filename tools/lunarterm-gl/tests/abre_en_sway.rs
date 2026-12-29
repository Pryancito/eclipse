//! **El terminal abre su ventana dentro de un compositor y corre el programa.**
//!
//! Es el test que dice si este fork sirve para algo en Eclipse, y el que habia
//! que escribir antes que ningun otro: Alacritty **pinta con OpenGL por su
//! cuenta** (GL 3.3 core, por EGL), que es justo lo que no se sabia si la
//! maquina le iba a dar. Aqui no hay GPU, asi que lo que responde es el camino
//! por software de Mesa; en la maquina de Moebius sera NVK por zink, que es lo
//! mismo un escalon mas arriba.
//!
//! Lo que prueba de punta a punta: el binario arranca → se conecta al
//! compositor → levanta un contexto de GL → abre la ventana → **arranca el
//! programa en una pty** y lo que ese programa escribe aparece en un fichero.
//! Si el contexto de GL no saliera, el terminal se iria con un error y el
//! fichero no estaria.
//!
//! No mira pixeles: los de otro cliente no se pueden leer desde aqui. Los
//! pixeles se miraran cuando el terminal sea una ventana nuestra y no un
//! proceso aparte.

mod sway;

use std::time::{Duration, Instant};
use sway::Sway;

/// El binario de este mismo crate, tal como lo deja cargo.
const BINARIO: &str = env!("CARGO_BIN_EXE_lunarterm-gl");

#[test]
fn abre_la_ventana_y_corre_el_programa() {
    if !std::path::Path::new("/bin/sh").exists() {
        return;
    }
    let Some(sway) = Sway::levantar(36) else {
        return;
    };

    let testigo = std::env::temp_dir().join(format!("lunarterm-gl-{}.testigo", std::process::id()));
    let _ = std::fs::remove_file(&testigo);

    // `-e` hace que el terminal corra ESO en la pty y se cierre cuando acabe,
    // que es lo que permite medirlo sin teclado: el programa deja su huella en
    // un fichero y el terminal se va solo.
    let mut hijo = std::process::Command::new(BINARIO)
        .arg("-e")
        .arg("/bin/sh")
        .arg("-c")
        .arg(format!("echo eclipse > {}", testigo.display()))
        .env("XDG_RUNTIME_DIR", sway.directorio())
        .env("WAYLAND_DISPLAY", sway.pantalla())
        // Sin esto intentaria X11 si lo hubiera, y lo que se mide es Wayland.
        .env_remove("DISPLAY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("el binario arranca");

    let empezo = Instant::now();
    let salida = loop {
        if let Some(estado) = hijo.try_wait().expect("se le puede preguntar al hijo") {
            break estado;
        }
        assert!(
            empezo.elapsed() < Duration::from_secs(60),
            "el terminal no acabo: sigue abierto 60 s despues"
        );
        std::thread::sleep(Duration::from_millis(100));
    };

    let error = {
        use std::io::Read;
        let mut texto = String::new();
        if let Some(mut salida) = hijo.stderr.take() {
            let _ = salida.read_to_string(&mut texto);
        }
        texto
    };

    assert!(
        salida.success(),
        "el terminal se fue con {salida:?}; lo que dijo:\n{error}"
    );
    let escrito = std::fs::read_to_string(&testigo).unwrap_or_default();
    let _ = std::fs::remove_file(&testigo);
    assert_eq!(
        escrito.trim(),
        "eclipse",
        "el programa de dentro no llego a escribir; lo que dijo el terminal:\n{error}"
    );
}
