//! **Los bloques, con bash de verdad y sin tocar la maquina.**
//!
//! Es el test que dice si lo que Moebius ve al abrir el terminal son bloques o
//! un terminal normal. Los otros dos escriben las marcas OSC 133 a mano para
//! medir el pintado; aqui **las emite bash**, porque el terminal le mete su
//! propio fichero de arranque (`interprete::arranque`), y lo que se mira es que
//! el camino entero exista sin que nadie haya instalado nada: ni
//! `/etc/profile.d/`, ni ajustes, ni variables.
//!
//! Lo que se teclea es `false`, que falla: asi se comprueba de una vez la
//! cabecera del bloque (la placa) **y** que el codigo de salida llego, que es
//! la barra de la orden que fallo.

mod sway;

use std::time::{Duration, Instant};
use sway::Sway;
use sway::teclado::TecladoVirtual;

const BINARIO: &str = env!("CARGO_BIN_EXE_lunarterm-gl");
const PANTALLA: &str = "HEADLESS-1";

/// Los codigos de evdev de `false` y del Enter.
const FALSE: [u32; 5] = [33, 30, 38, 31, 18];
const ENTRAR: u32 = 28;

fn cuantos(foto: &(usize, usize, Vec<u8>), color: (u8, u8, u8)) -> usize {
    foto.2.chunks_exact(3).filter(|p| p[0] == color.0 && p[1] == color.1 && p[2] == color.2).count()
}

#[test]
fn bash_emite_las_marcas_sin_que_nadie_instale_nada() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(39) else {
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

    // **Sin `-e`**: lo que arranca es el interprete, que es de lo que va esto.
    // `HOME` apunta a un directorio vacio para no leer el `.bashrc` de esta
    // maquina, que no tiene por que parecerse al suyo.
    let casa = std::env::temp_dir().join(format!("lunarterm-gl-casa-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&casa);
    let mut hijo = std::process::Command::new(BINARIO)
        .env("XDG_RUNTIME_DIR", sway.directorio())
        .env("WAYLAND_DISPLAY", sway.pantalla())
        // Corona por nombre: los colores que busca el test son los suyos, y asi no
        // depende del /etc/eclipse/look de la maquina que lo corre.
        .env("ECLIPSE_LOOK", "corona")
        .env("SHELL", "/bin/bash")
        .env("HOME", &casa)
        .env_remove("DISPLAY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("el binario arranca");

    let placa = lunacolor::corona::PLACA.tupla();
    let peligro = lunacolor::corona::PELIGRO.tupla();

    esperar(&mut hijo, "el compositor ve la ventana", || {
        sway.preguntar("get_tree").contains("\"app_id\": \"lunarterm\"")
    });

    // El indicador de bash ya abre bloque (la marca `A`), asi que la cabecera
    // se pinta **antes de teclear nada**. Si esto no pasa, es que bash no esta
    // emitiendo marcas: el guion no llego.
    esperar(&mut hijo, "bash saca su indicador y se pinta la cabecera", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) > 20_000)
    });

    let mut teclado = TecladoVirtual::nuevo_en("es", sway.directorio(), sway.pantalla())
        .expect("sway sirve el teclado virtual");
    for tecla in FALSE {
        teclado.teclear(tecla);
    }
    teclado.teclear(ENTRAR);

    // Y al acabar `false`, el bloque se cierra con codigo 1: barra de fallo.
    esperar(&mut hijo, "la orden que fallo lleva su barra", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, peligro) > 50)
    });

    let _ = hijo.kill();
    let _ = hijo.wait();
    let _ = std::fs::remove_dir_all(&casa);
}

fn esperar(hijo: &mut std::process::Child, que: &str, mut pasa: impl FnMut() -> bool) {
    let empezo = Instant::now();
    while !pasa() {
        if let Some(estado) = hijo.try_wait().expect("se le puede preguntar al hijo") {
            let mut error = String::new();
            if let Some(mut salida) = hijo.stderr.take() {
                use std::io::Read;
                let _ = salida.read_to_string(&mut error);
            }
            panic!("el terminal se fue con {estado:?} esperando a que {que}; dijo:\n{error}");
        }
        assert!(empezo.elapsed() < Duration::from_secs(90), "no llego a pasar: {que}");
        std::thread::sleep(Duration::from_millis(200));
    }
}
