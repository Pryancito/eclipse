//! **El cajetin fijo de debajo del indicador**, tecleado de verdad.
//!
//! Lo que pidio Moebius: «un cajetin de texto debajo del prompt para poder dar
//! ordenes a la IA». Esto mide, de punta a punta y con el terminal corriendo
//! como el proceso aparte que es:
//!
//! 1. que **esta desde el arranque**, sin pulsar nada;
//! 2. que `Ctrl+Mayus+I` le pasa el foco y **lo que se teclea no llega a la pty**;
//! 3. que Enter le lleva la frase al modelo y lo que contesta se pinta;
//! 4. que lo que **solo mira se ejecuta solo**, sin que nadie pulse nada: a la pty llega la orden
//!    **con su retorno de carro**, que es lo unico que distingue enseñarla de ejecutarla;
//! 5. y que cuando un programa se queda la pantalla entera **el cajetin se va y le devuelve su
//!    fila**.
//!
//! Lo 2 no hace falta medirlo aparte: el programa de dentro lee de la pty los
//! bytes justos de la orden, asi que si lo tecleado en el cajetin se colara,
//! el fichero testigo empezaria por «ls» y lo 4 no se cumpliria nunca.
//!
//! El modelo es el ollama de mentira de `tests/sway/ollama.rs`: lo que se mide
//! es el camino, no lo que acierta gemma4.

mod sway;

use std::time::{Duration, Instant};
use sway::Sway;
use sway::ollama::{ollama_de_mentira, troceada};
use sway::teclado::TecladoVirtual;

const BINARIO: &str = env!("CARGO_BIN_EXE_lunarterm-gl");
const PANTALLA: &str = "HEADLESS-1";

/// Los codigos de evdev de lo que se teclea.
mod teclas {
    pub const I: u32 = 23;
    pub const L: u32 = 38;
    pub const S: u32 = 31;
    pub const ENTRAR: u32 = 28;
}

/// La mascara de XKB: Shift es el bit 0 y Control el 2.
const CONTROL_Y_MAYUSCULAS: u32 = (1 << 0) | (1 << 2);

/// La orden que contesta el modelo de mentira. **Es del primer nivel**: solo
/// mira, asi que `permiso::de_la_orden` deja que se ejecute sola.
const ORDEN: &str = "ls -la /tmp";

/// Y lo que por eso tiene que llegar a la pty: la orden **y el retorno**.
const EJECUTADA: &str = "ls -la /tmp\r";

fn cuantos(foto: &(usize, usize, Vec<u8>), color: (u8, u8, u8)) -> usize {
    foto.2.chunks_exact(3).filter(|p| p[0] == color.0 && p[1] == color.1 && p[2] == color.2).count()
}

#[test]
fn el_cajetin_fijo_le_pide_una_orden_al_modelo_y_la_deja_escrita_en_la_pty() {
    if !std::path::Path::new("/bin/sh").exists() {
        return;
    }
    let Some(sway) = Sway::levantar(40) else {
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

    let donde = ollama_de_mentira(troceada(&format!(
        r#"{{"orden":"{ORDEN}","que_hace":"lista lo que hay en /tmp","riesgo":"ninguno"}}"#
    )));
    let mut teclado = TecladoVirtual::nuevo_en("es", sway.directorio(), sway.pantalla())
        .expect("sway sirve el teclado virtual");

    // El programa de dentro lee de la pty los bytes justos de la orden y los
    // deja en un fichero, y **despues se queda la pantalla entera** (`1049h`,
    // que es lo que hacen `vim` y `htop` al abrirse): asi lo ultimo que se mide
    // es que el cajetin se va y devuelve su fila.
    //
    // `stty raw` no es un adorno: una pty nace en modo canonico y la orden se
    // escribe SIN salto de linea a proposito, asi que sin esto no llegaria.
    let testigo = std::env::temp_dir().join(format!("lunarterm-gl-barra-{}", std::process::id()));
    let _ = std::fs::remove_file(&testigo);
    let guion = format!(
        "stty raw -echo 2>/dev/null; dd bs=1 count={} of={} 2>/dev/null; printf '\\033[?1049h'; \
         sleep 300",
        EJECUTADA.len(),
        testigo.display()
    );

    let mut hijo = std::process::Command::new(BINARIO)
        .args(["-e", "/bin/sh", "-c", &guion])
        .env("XDG_RUNTIME_DIR", sway.directorio())
        .env("WAYLAND_DISPLAY", sway.pantalla())
        // Corona por nombre: los colores que busca el test son los suyos, y asi no
        // depende del /etc/eclipse/look de la maquina que lo corre.
        .env("ECLIPSE_LOOK", "corona")
        .env("HELIOS_OLLAMA", &donde)
        .env_remove("DISPLAY")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("el binario arranca");

    let placa = lunacolor::corona::PLACA.tupla();

    esperar(&mut hijo, "el compositor ve la ventana", || {
        sway.preguntar("get_tree").contains("\"app_id\": \"lunarterm\"")
    });

    // 1. **Esta desde el arranque**, sin pulsar nada: una fila entera de placa al pie de la
    //    ventana. Aqui dentro no corre ningun interprete con marcas, asi que no hay cabeceras de
    //    bloque y toda la placa es suya.
    esperar(&mut hijo, "el cajetin se pinta al arrancar", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) > 1_000)
    });
    let fila = cuantos(&sway.foto(PANTALLA).expect("hay foto"), placa);

    // 2 y 3. El atajo le pasa el foco, «ls» se queda en el cajetin y Enter le
    //    lleva la frase al modelo. Lo que contesta se nota porque **crece**: la
    //    propuesta son cuatro lineas mas encima de la fila fija.
    //
    //    Se mide asi y no contando los pixeles del color del texto porque las
    //    letras van suavizadas: de un rotulo entero salen ochenta pixeles del
    //    color exacto. El fondo no: es el mismo color en miles de pixeles.
    let acento = lunacolor::corona::ACENTO.tupla();
    assert!(
        cuantos(&sway.foto(PANTALLA).expect("hay foto"), acento) < 50,
        "sin el foco no hay cursor en el cajetin"
    );
    teclado.modificadores(CONTROL_Y_MAYUSCULAS);
    teclado.teclear(teclas::I);
    teclado.modificadores(0);
    // El cursor del cajetin, del color del acento: es **lo unico que prueba que
    // un cambio de dentro del cajetin llega a la pantalla**, porque su fila esta
    // fuera de la rejilla y no la daña ninguna celda.
    esperar(&mut hijo, "el atajo le pasa el foco y sale su cursor", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, acento) > 50)
    });
    teclado.teclear(teclas::L);
    teclado.teclear(teclas::S);
    teclado.teclear(teclas::ENTRAR);
    esperar(&mut hijo, "el modelo contesta y la propuesta se pinta", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) > fila + fila / 2)
    });

    // 4. Y como esa orden **solo mira**, se ejecuta sola: a la pty llega con su retorno de carro y
    //    sin que nadie pulse nada, que es lo que lee el `dd`. Si lo tecleado antes («ls») se
    //    hubiera colado a la pty, el fichero empezaria por ahi y esto no se cumpliria nunca.
    esperar(&mut hijo, "lo que solo mira se ejecuta solo y llega a la pty", || {
        std::fs::read_to_string(&testigo).unwrap_or_default() == EJECUTADA
    });
    // Y el Enter de ahora solo cierra el cajetin: ya no tiene nada que aceptar.
    teclado.teclear(teclas::ENTRAR);

    // 5. Y con el programa de dentro quedandose la pantalla entera, el cajetin se va: sin esto,
    //    `vim` dibujaria su ultima linea debajo de un cajetin.
    esperar(&mut hijo, "el cajetin devuelve su fila a la pantalla completa", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) < 100)
    });

    let _ = hijo.kill();
    let _ = hijo.wait();
    let _ = std::fs::remove_file(&testigo);
}

/// Espera a que algo pase, diciendo a que se esperaba si no pasa.
///
/// Mira tambien si el terminal se murio por el camino: si no, un fallo suyo se
/// enseña como «se agoto la espera», que es la cura equivocada.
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
