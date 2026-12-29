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
        // El `sleep` es para que la ventana siga ahi cuando se le pregunte al
        // compositor como se llama: con el `echo` a secas se cierra antes.
        .arg(format!("echo eclipse > {}; sleep 30", testigo.display()))
        .env("XDG_RUNTIME_DIR", sway.directorio())
        .env("WAYLAND_DISPLAY", sway.pantalla())
        // Sin esto intentaria X11 si lo hubiera, y lo que se mide es Wayland.
        .env_remove("DISPLAY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("el binario arranca");

    // Lo que se espera es la huella del programa de dentro: si el contexto de
    // GL no hubiera salido, el terminal se habria ido con un error y esto no
    // llegaria nunca.
    let empezo = Instant::now();
    loop {
        if std::fs::read_to_string(&testigo).unwrap_or_default().trim() == "eclipse" {
            break;
        }
        if let Some(estado) = hijo.try_wait().expect("se le puede preguntar al hijo") {
            let mut error = String::new();
            if let Some(mut salida) = hijo.stderr.take() {
                use std::io::Read;
                let _ = salida.read_to_string(&mut error);
            }
            panic!("el terminal se fue con {estado:?} sin correr nada; lo que dijo:\n{error}");
        }
        assert!(
            empezo.elapsed() < Duration::from_secs(60),
            "no llego a pasar: el programa de dentro escribe su fichero"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Y con la ventana abierta, lo que el compositor dice que es: el `app_id`
    // es por donde labwc la empareja con su `.desktop` y con su icono, asi que
    // tiene que ser el del fichero y no el rotulo con mayuscula.
    //
    // Se pregunta en bucle y no una sola vez: **el programa de dentro escribe
    // su fichero antes de que la ventana este en el arbol** (el terminal
    // arranca la pty y mapea la superficie a la vez), asi que con una sola
    // pregunta el test gana o pierde la carrera segun lo cargada que este la
    // maquina. El plazo no comprueba nada; solo evita acusar al cambio.
    let empezo = Instant::now();
    let arbol = loop {
        let arbol = sway.preguntar("get_tree");
        if arbol.contains("\"app_id\": \"lunarterm\"") {
            break arbol;
        }
        if empezo.elapsed() >= Duration::from_secs(30) {
            break arbol;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = hijo.kill();
    let _ = hijo.wait();
    let _ = std::fs::remove_file(&testigo);
    assert!(
        arbol.contains("\"app_id\": \"lunarterm\""),
        "el compositor no ve el app_id de Eclipse en el arbol:\n{arbol}"
    );
    assert!(
        arbol.contains("\"name\": \"LunarTerm\""),
        "el compositor no ve el titulo de Eclipse en el arbol"
    );
}
