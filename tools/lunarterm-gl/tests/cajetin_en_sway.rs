//! **El cajetin de gemma4 dentro de la ventana**, tecleado de verdad.
//!
//! Lo que prueba, de punta a punta y con el terminal corriendo como el proceso
//! aparte que es: que `Ctrl+Shift+P` **no llega a la pty** sino que abre el
//! cajetin, que mientras se ve las teclas **son suyas y no del programa de
//! dentro**, que la pregunta se va a otro hilo y lo que contesta el modelo
//! aparece pintado, y que al aceptar la propuesta **la orden se ejecuta en la
//! pty**.
//!
//! La orden de aqui es **del segundo nivel**, de las que cambian algo: no se
//! ejecuta sola, **espera el Enter**, y es ese Enter el que la manda con su
//! retorno de carro. Los otros dos niveles se miden en los tests de unidad de
//! `src/cajetin.rs`, donde se ven los bytes: el primero (que se ejecuta solo)
//! tambien de punta a punta, en `barra_en_sway.rs`.
//!
//! El modelo es el ollama de mentira de `tests/sway/ollama.rs`: lo que se mide
//! es el camino, no lo que acierta gemma4. Eso se mide a mano con el modelo de
//! verdad, que cuesta veinte segundos por pregunta.
//!
//! Lo que se mira es **la foto del compositor** y **lo que llega a la pty**: son
//! las dos unicas ventanas que hay a otro proceso. Como aqui no corre ningun
//! interprete con marcas, **no hay ninguna cabecera de bloque**, asi que
//! cualquier pixel de la PLACA es del cajetin.

mod sway;

use std::time::{Duration, Instant};
use sway::Sway;
use sway::ollama::{ollama_de_mentira, troceada};
use sway::teclado::TecladoVirtual;

const BINARIO: &str = env!("CARGO_BIN_EXE_lunarterm-gl");
const PANTALLA: &str = "HEADLESS-1";

/// Los codigos de evdev de lo que se teclea.
mod teclas {
    pub const P: u32 = 25;
    pub const L: u32 = 38;
    pub const S: u32 = 31;
    pub const ENTRAR: u32 = 28;
}

/// La mascara de XKB: Shift es el bit 0 y Control el 2.
const CONTROL_Y_MAYUSCULAS: u32 = (1 << 0) | (1 << 2);

/// La orden que contesta el modelo de mentira. Once bytes, que es lo que lee el
/// `dd` del programa de dentro.
const ORDEN: &str = "touch /tmp/x";

/// Y lo que por eso tiene que llegar a la pty, **cuando se pulse el Enter**.
const EJECUTADA: &str = "touch /tmp/x\r";

fn cuantos(foto: &(usize, usize, Vec<u8>), color: (u8, u8, u8)) -> usize {
    foto.2.chunks_exact(3).filter(|p| p[0] == color.0 && p[1] == color.1 && p[2] == color.2).count()
}

#[test]
fn el_cajetin_pide_una_orden_y_la_deja_escrita_en_la_pty() {
    if !std::path::Path::new("/bin/sh").exists() {
        return;
    }
    let Some(sway) = Sway::levantar(38) else {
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
        r#"{{"orden":"{ORDEN}","que_hace":"crea un fichero vacio en /tmp","riesgo":"ninguno"}}"#
    )));
    let mut teclado = TecladoVirtual::nuevo_en("es", sway.directorio(), sway.pantalla())
        .expect("sway sirve el teclado virtual");

    // El programa de dentro **lee de la pty y deja lo leido en un fichero**:
    // `dd` escribe los bytes que le lleguen sin esperar a un salto de linea,
    // que es justo lo que hace falta aqui, porque la orden se escribe SIN
    // salto. Es la unica forma de ver desde fuera lo que el cajetin tecleo.
    let testigo = std::env::temp_dir().join(format!("lunarterm-gl-cajetin-{}", std::process::id()));
    let _ = std::fs::remove_file(&testigo);
    // **`stty raw` no es un adorno**: una pty nace en modo canonico, o sea que
    // la disciplina de linea del nucleo se guarda lo que llega **hasta que haya
    // un salto de linea**, y la orden se escribe sin salto a proposito. Sin
    // esto no llegaria nunca al programa de dentro. (En el uso de verdad no
    // importa: al otro lado esta bash, que ya pone la pty en crudo para
    // readline y deja la orden escrita en el indicador.)
    let guion = format!(
        "stty raw -echo 2>/dev/null; dd bs=1 count={} of={} 2>/dev/null; sleep 300",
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

    // Hasta que el compositor no tiene la ventana, el teclado virtual teclea
    // para nadie.
    esperar(&mut hijo, "el compositor ve la ventana", || {
        sway.preguntar("get_tree").contains("\"app_id\": \"lunarterm\"")
    });

    // Lo que pinta el cajetin FIJO de debajo del indicador, que esta desde el
    // arranque (ver `barra_en_sway.rs`): es la vara de medir de aqui, porque
    // tambien es placa y hay que descontarlo.
    let fija = cuantos(&sway.foto(PANTALLA).expect("hay foto"), placa);

    // 1. El atajo abre el cajetin, y **no llega a la pty**.
    teclado.modificadores(CONTROL_Y_MAYUSCULAS);
    teclado.teclear(teclas::P);
    teclado.modificadores(0);
    esperar(&mut hijo, "el atajo abre el cajetin", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) > fija + 1_000)
    });
    // Lo que mide el cajetin pidiendo la frase: tres lineas de placa, mas la
    // fila fija. Sirve de vara para lo de despues, que es que **crezca**.
    let pidiendo = cuantos(&sway.foto(PANTALLA).expect("hay foto"), placa);

    // 2. Lo que se escribe es del cajetin: se teclea «ls» y Enter pregunta.
    teclado.teclear(teclas::L);
    teclado.teclear(teclas::S);
    teclado.teclear(teclas::ENTRAR);

    // 3. Lo que contesta el modelo se pinta, y se nota porque **el cajetin crece**: pidiendo la
    //    frase son tres lineas y con la propuesta delante son cuatro (el titulo, la orden, que hace
    //    y como se acepta).
    //
    //    Se mide asi y no contando los pixeles del color del texto porque las
    //    letras van suavizadas: de un rotulo entero salen ochenta pixeles del
    //    color exacto, y eso no distingue un rotulo de otro. El fondo si: es el
    //    mismo color en miles de pixeles.
    esperar(&mut hijo, "el modelo contesta y el cajetin crece con la propuesta", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) > pidiendo + fija / 2)
    });

    // 4. Esta orden cambia algo, asi que **no se ejecuta sola**: nada ha llegado todavia a la pty.
    assert!(
        std::fs::read_to_string(&testigo).unwrap_or_default().is_empty(),
        "lo que cambia algo espera el Enter: a la pty no ha llegado nada"
    );

    //    Y es el Enter el que **la ejecuta**, con su retorno de carro, que es lo
    //    que lee el `dd`.
    teclado.teclear(teclas::ENTRAR);
    esperar(&mut hijo, "el Enter la ejecuta y llega a la pty", || {
        std::fs::read_to_string(&testigo).unwrap_or_default() == EJECUTADA
    });

    // Y el cajetin se cierra al aceptar: la siguiente tecla es del terminal.
    // Queda la fila fija, que no se cierra nunca.
    esperar(&mut hijo, "el cajetin se cierra al aceptar", || {
        sway.foto(PANTALLA).is_some_and(|f| cuantos(&f, placa) < fija + 100)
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
