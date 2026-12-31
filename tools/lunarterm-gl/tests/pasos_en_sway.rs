//! **La investigacion de varios pasos, andando sola dentro del compositor.**
//!
//! Es lo que pidio Moebius: «que la IA trabaje en varios pasos», que lea el
//! resultado de una orden y **decida la siguiente con lo que vio**. Esto lo mide
//! de punta a punta, con el terminal corriendo como el proceso aparte que es y
//! con **bash de verdad emitiendo las marcas**, que es de donde sale la salida
//! de cada paso.
//!
//! Lo que de verdad prueba que el lazo anda no es una foto: es **la segunda
//! pregunta que le llega al modelo**, que tiene que traer dentro lo que saco la
//! orden del primer paso. Por eso el ollama de mentira de aqui contesta por
//! turnos y guarda lo que se le pregunto.
//!
//! Y de paso mide lo que no se ve en un test de unidad: que entre un paso y el
//! siguiente **nadie toca una tecla**. Si lo del paso siguiente se mirara al
//! atender eventos y no en el pintado, el lazo se quedaria parado ahi.

mod sway;

use std::time::{Duration, Instant};
use sway::Sway;
use sway::ollama::{ollama_por_turnos, troceada};
use sway::teclado::TecladoVirtual;

const BINARIO: &str = env!("CARGO_BIN_EXE_lunarterm-gl");
const PANTALLA: &str = "HEADLESS-1";

/// Los codigos de evdev de lo que se teclea.
mod teclas {
    pub const A: u32 = 30;
    pub const X: u32 = 45;
    pub const ENTRAR: u32 = 28;
}

/// La mascara de XKB: Shift es el bit 0 y Control el 2.
const CONTROL_Y_MAYUSCULAS: u32 = (1 << 0) | (1 << 2);

/// Lo que dice el fichero que mira el primer paso. Sale de la maquina, asi que
/// encontrarlo dentro de la segunda pregunta solo puede ser porque **el paso se
/// ejecuto y su salida se leyo**.
const SENA: &str = "PASO-UNO-LEIDO";

fn cuantos(foto: &(usize, usize, Vec<u8>), color: (u8, u8, u8)) -> usize {
    foto.2.chunks_exact(3).filter(|p| p[0] == color.0 && p[1] == color.1 && p[2] == color.2).count()
}

#[test]
fn la_ia_da_un_paso_lee_lo_que_saco_y_da_el_siguiente() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(42) else {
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

    // El fichero que mira el primer paso. `cat` **solo mira**, asi que el paso
    // se ejecuta solo: es el primero de los tres niveles.
    let fichero = std::env::temp_dir().join(format!("lunarterm-gl-pasos-{}", std::process::id()));
    std::fs::write(&fichero, format!("{SENA}\n")).expect("se puede escribir el fichero del paso");
    let orden = format!("cat {}", fichero.display());

    let (direccion, peticiones) = ollama_por_turnos(vec![
        // Primer paso: una orden que mira el fichero.
        troceada(&format!(r#"{{"orden":"{orden}","que_hace":"mirar el fichero del servicio"}}"#)),
        // Segundo: con lo que saco, ya lo sabe.
        troceada(&format!(r#"{{"ya_lo_se":"lo que falla esta en {SENA}"}}"#)),
    ]);

    // `HOME` a un directorio vacio: el `.bashrc` de esta maquina no tiene por
    // que parecerse al suyo. **Sin `-e`**: lo que arranca es el interprete con
    // las marcas, que es de donde sale la salida de cada paso.
    let casa = std::env::temp_dir().join(format!("lunarterm-gl-casa-pasos-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&casa);
    let mut hijo = std::process::Command::new(BINARIO)
        .env("XDG_RUNTIME_DIR", sway.directorio())
        .env("WAYLAND_DISPLAY", sway.pantalla())
        .env("ECLIPSE_LOOK", "corona")
        .env("HELIOS_OLLAMA", &direccion)
        .env("SHELL", "/bin/bash")
        .env("HOME", &casa)
        .env_remove("DISPLAY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("el binario arranca");

    let placa = lunacolor::corona::PLACA.tupla();

    esperar(&mut hijo, "el compositor ve la ventana", || {
        sway.preguntar("get_tree").contains("\"app_id\": \"lunarterm\"")
    });
    esperar(&mut hijo, "bash saca su indicador y se pinta la cabecera", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) > 20_000)
    });

    // `Ctrl+Mayus+A` abre el cajetin de averiguar, se escribe que y Enter.
    let mut teclado = TecladoVirtual::nuevo_en("es", sway.directorio(), sway.pantalla())
        .expect("sway sirve el teclado virtual");
    teclado.modificadores(CONTROL_Y_MAYUSCULAS);
    teclado.teclear(teclas::A);
    teclado.modificadores(0);
    teclado.teclear(teclas::X);
    teclado.teclear(teclas::ENTRAR);

    // **Y a partir de aqui no se toca ninguna tecla mas.** El paso se ejecuta
    // solo, bash cierra su bloque, el terminal lee lo que saco y pregunta el
    // paso siguiente: la segunda peticion trae dentro la salida del primero.
    esperar(&mut hijo, "llega la pregunta del paso siguiente", || {
        peticiones.lock().unwrap().len() >= 2
    });
    let segunda = peticiones.lock().unwrap()[1].clone();
    assert!(
        segunda.contains(SENA),
        "la pregunta del paso siguiente tiene que traer lo que saco el primero:\n{segunda}"
    );
    assert!(segunda.contains("Paso 1."), "y decir de que paso sale:\n{segunda}");
    assert!(segunda.contains("ya_lo_se"), "y ahi si se le deja concluir:\n{segunda}");

    // Y la primera **no** le deja concluir: sin haber mirado nada, concluir es
    // lo barato.
    let primera = peticiones.lock().unwrap()[0].clone();
    assert!(!primera.contains("ya_lo_se"), "en el primer paso no se concluye:\n{primera}");

    let _ = hijo.kill();
    let _ = hijo.wait();
    let _ = std::fs::remove_dir_all(&casa);
    let _ = std::fs::remove_file(&fichero);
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
        if empezo.elapsed() >= Duration::from_secs(90) {
            let _ = hijo.kill();
            let _ = hijo.wait();
            let mut error = String::new();
            if let Some(mut salida) = hijo.stderr.take() {
                use std::io::Read;
                let _ = salida.read_to_string(&mut error);
            }
            panic!(
                "no llego a pasar: {que}; el terminal dijo:
{error}"
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
