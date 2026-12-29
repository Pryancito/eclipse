//! **El cajetin de gemma4 dentro de la ventana**, tecleado de verdad.
//!
//! Lo que prueba, y que no prueba ningun otro test: que el atajo
//! `Ctrl+Shift+P` **no llega a la pty** sino que abre el cajetin, que mientras
//! el cajetin se ve las teclas **son suyas y no de bash**, que la pregunta se
//! va por un canal a otro hilo (la ventana sigue dando vueltas mientras el
//! modelo piensa), y que al aceptar la propuesta lo unico que pasa es que **la
//! orden queda escrita en el indicador, sin ejecutarse**.
//!
//! El modelo es el ollama de mentira de `tests/comun/ollama.rs`: lo que se mide
//! aqui es el camino, no lo que acierta gemma4. Eso se mide a mano con el
//! modelo de verdad, que cuesta veinte segundos por pregunta.
//!
//! Binario aparte, como los otros dos de ventana: una aplicacion y una
//! plataforma de FerroUI son del proceso.

mod comun;

use comun::ollama::{config, ollama_de_mentira, troceada};
use comun::teclado::TecladoVirtual;
use comun::Sway;
use lunarterm::cajetin::Estado;
use lunarterm::motor::{Ajustes, Tamano};
use lunarterm::ventana::{Terminal, Vuelta};
use std::time::{Duration, Instant};

/// Los codigos de evdev de lo que se teclea.
mod teclas {
    pub const P: u32 = 25;
    pub const L: u32 = 38;
    pub const S: u32 = 31;
    pub const ENTRAR: u32 = 28;
}

/// La mascara de XKB: Shift es el bit 0 y Control el 2.
const CONTROL_Y_MAYUSCULAS: u32 = (1 << 0) | (1 << 2);

/// `Ctrl+Shift+P`, se escribe «ls», Enter, y la orden que propone el modelo
/// acaba **escrita en el indicador de bash**, sin ejecutarse.
#[test]
fn el_cajetin_pide_una_orden_y_la_deja_escrita_sin_ejecutarla() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(32) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El modelo de mentira, que contesta una orden y nada mas.
    let (donde, hilo) = ollama_de_mentira(troceada(
        r#"{"orden":"ls -la /tmp","que_hace":"lista lo que hay en /tmp","riesgo":"ninguno"}"#,
    ));

    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    Terminal::arrancar_la_aplicacion();
    let guion = std::env::temp_dir().join(format!("lunarterm-rc-{}", std::process::id()));
    std::fs::write(&guion, lunarterm::interprete::GUION_BASH).expect("el guion de las marcas");
    let mut terminal = Terminal::abrir(
        "LunarTerm con gemma4",
        Ajustes {
            interprete: Some((
                "/bin/bash".into(),
                vec![
                    "--rcfile".into(),
                    guion.to_string_lossy().into_owned(),
                    "-i".into(),
                ],
            )),
            tamano: Tamano::nuevo(24, 80),
            ..Default::default()
        },
    )
    .expect("sway acepta la ventana y la pty arranca");
    terminal.ajustar_ollama(config(&donde));

    // Pintar antes de esperar el foco: una superficie sin buffer no esta en la
    // pantalla y el compositor no le da el teclado.
    esperar(&mut terminal, "la ventana coge el teclado", |t| {
        t.montada().ventana().borrow().tiene_foco_de_teclas()
    });
    esperar(&mut terminal, "bash saca su primer indicador", |t| {
        !t.motor().registro().bloques().is_empty()
    });
    let pantalla_antes = terminal.pintado();

    // 1. El atajo abre el cajetin, y **no llega a la pty**.
    teclado.modificadores(CONTROL_Y_MAYUSCULAS);
    teclado.teclear(teclas::P);
    teclado.modificadores(0);
    esperar(&mut terminal, "el atajo abre el cajetin", |t| {
        matches!(t.cajetin().estado(), Estado::Escribiendo(_))
    });
    assert!(
        terminal.cajetin_en_pantalla().contains("gemma4"),
        "el cajetin enseña: {:?}",
        terminal.cajetin_en_pantalla()
    );

    // 2. Lo que se escribe es del cajetin, no del indicador de bash.
    teclado.teclear(teclas::L);
    teclado.teclear(teclas::S);
    esperar(
        &mut terminal,
        "lo tecleado llega al cajetin",
        |t| matches!(t.cajetin().estado(), Estado::Escribiendo(f) if f == "ls"),
    );
    assert_eq!(
        terminal.pintado(),
        pantalla_antes,
        "la pantalla del terminal no se tiene que haber movido: las teclas eran del cajetin"
    );

    // 3. Enter pregunta, en otro hilo, y la ventana sigue viva mientras tanto.
    teclado.teclear(teclas::ENTRAR);
    esperar(&mut terminal, "el modelo contesta", |t| {
        matches!(t.cajetin().estado(), Estado::Contesto(_))
    });
    let visto = terminal.cajetin_en_pantalla();
    assert!(
        visto.contains("ls -la /tmp"),
        "el cajetin enseña: {visto:?}"
    );
    assert!(
        visto.contains("no la ejecuta"),
        "y tiene que decir que Enter solo la escribe: {visto:?}"
    );

    // 4. Y aceptarla **escribe la orden en el indicador**: aparece en la
    //    pantalla del terminal (es el eco de readline) y NO se ejecuta, que es
    //    lo mismo que decir que no se cierra ningun bloque nuevo.
    let bloques_antes = terminal.motor().registro().bloques().len();
    teclado.teclear(teclas::ENTRAR);
    // Se espera a lo primero que pase: que la orden salga escrita (el eco de
    // readline) **o que se cierre un bloque nuevo**, que seria haberla
    // ejecutado. Asi lo segundo se dice con su nombre en vez de agotar la
    // espera: una orden ejecutada desplaza la pantalla y el eco se va con ella.
    esperar(
        &mut terminal,
        "la orden queda escrita en el indicador",
        |t| {
            t.pintado().contains("ls -la /tmp")
                || t.motor().registro().bloques().len() != bloques_antes
        },
    );
    assert!(
        !terminal.cajetin().se_ve(),
        "el cajetin suelta las teclas: la siguiente es de Moebius"
    );
    assert_eq!(
        terminal.motor().registro().bloques().len(),
        bloques_antes,
        "la orden esta escrita, no ejecutada: ningun bloque nuevo"
    );

    // Y lo que recibio el modelo lleva la gramatica dentro, que es lo unico que
    // le impide contestar otra cosa.
    let peticion = hilo.join().expect("el ollama de mentira");
    assert!(peticion.contains("format"), "la peticion: {peticion:?}");

    assert_eq!(terminal.vuelta().expect("sigue viva"), Vuelta::Sigue);
}

/// Da vueltas al bucle del terminal hasta que se cumpla lo que se pide.
///
/// Noventa segundos: hay que esperar a sway, a la pty, a bash, al hilo de
/// render y al hilo del modelo, y con la maquina cargada cada uno va a su
/// ritmo. Y cada vuelta es la del terminal de verdad, asi que esto tambien
/// comprueba que **la ventana sigue viva mientras el modelo piensa**.
fn esperar(terminal: &mut Terminal, que: &str, condicion: impl Fn(&Terminal) -> bool) {
    let empezo = Instant::now();
    while !condicion(terminal) {
        assert!(
            empezo.elapsed() < Duration::from_secs(90),
            "no llego a pasar: {que}"
        );
        assert_eq!(
            terminal.vuelta().expect("la ventana y la pty siguen vivas"),
            Vuelta::Sigue,
            "el terminal se cerro antes de tiempo"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
