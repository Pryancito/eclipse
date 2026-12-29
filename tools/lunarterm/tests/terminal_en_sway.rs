//! **El terminal entero, en una ventana, dentro de un compositor de verdad.**
//!
//! Es el test que dice que LunarTerm funciona: se levanta sway sin pantalla, se
//! abre la ventana con LunUI, se **teclea de verdad** con un teclado virtual
//! del compositor, y lo que se mira es que la orden llego a la pty, que bash la
//! corrio, que la marca OSC 133 cerro el bloque con su codigo de salida y que
//! lo que la ventana pinta lleva la salida dentro.
//!
//! Lo que prueba y ningun otro test prueba: que el camino entero esta unido.
//! Tecla de sway → `wl_keyboard` → kbvm → `teclado::bytes_de_tecla` → pty →
//! bash → marcas → bloques → vista → `TextBlock` → fotograma → compositor.
//!
//! Sin `bash` no corre (ni sin sway), y con `LUNARTERM_EXIGE_BASH=1` su
//! ausencia es un test rojo, como en los demas ficheros de esta crate.

mod comun;

use comun::teclado::TecladoVirtual;
use comun::Sway;
use lunarterm::bloques::Fase;
use lunarterm::motor::{Ajustes, Tamano};
use lunarterm::ventana::{Terminal, Vuelta};
use std::time::{Duration, Instant};

/// Los codigos de evdev de lo que se teclea, que son los de
/// `linux/input-event-codes.h` y los que manda `wl_keyboard.key`.
mod teclas {
    pub const E: u32 = 18;
    pub const C: u32 = 46;
    pub const H: u32 = 35;
    pub const O: u32 = 24;
    pub const L: u32 = 38;
    pub const A: u32 = 30;
    pub const ESPACIO: u32 = 57;
    pub const ENTRAR: u32 = 28;
}

/// Se teclea `echo hola` en la ventana y la ventana acaba enseñando `hola`,
/// con su bloque cerrado en cero.
#[test]
fn lo_que_se_teclea_en_la_ventana_lo_corre_bash_y_sale_en_pantalla() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(30) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El teclado, antes que la ventana: hasta que el compositor no anuncia que
    // hay teclado no hay a quien mandarle las teclas, y las de antes se pierden.
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    Terminal::arrancar_la_aplicacion();
    let guion = guion_de_marcas();
    let mut terminal = Terminal::abrir(
        "LunarTerm",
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

    // **Hay que pintar antes de esperar el foco**: una superficie sin buffer no
    // esta en la pantalla y el compositor no le da el teclado. Es la trampa que
    // costo encontrar en LunUI, y aqui se paga igual.
    esperar(&mut terminal, |t| {
        t.montada().ventana().borrow().tiene_foco_de_teclas()
    });

    // Y a que bash haya sacado su primer indicador, o la orden se teclea sobre
    // un interprete que todavia no lee.
    esperar(&mut terminal, |t| {
        !t.motor().registro().bloques().is_empty()
    });

    for codigo in [
        teclas::E,
        teclas::C,
        teclas::H,
        teclas::O,
        teclas::ESPACIO,
        teclas::H,
        teclas::O,
        teclas::L,
        teclas::A,
        teclas::ENTRAR,
    ] {
        teclado.teclear(codigo);
    }

    // Hasta que un bloque este terminado con su codigo: es la marca `D` de bash
    // la que lo cierra, asi que esto comprueba el camino entero.
    esperar(&mut terminal, |t| {
        t.motor()
            .registro()
            .bloques()
            .iter()
            .any(|b| b.fase == Fase::Terminado && b.codigo == Some(0))
    });

    let bloque = terminal
        .motor()
        .registro()
        .bloques()
        .iter()
        .find(|b| b.fase == Fase::Terminado)
        .cloned()
        .expect("acaba de decir que lo tenia");
    assert!(
        bloque.orden.contains("echo hola"),
        "la orden del bloque: {:?}",
        bloque.orden
    );
    assert_eq!(bloque.codigo, Some(0), "echo no falla");
    assert!(
        bloque.salida.contains("hola"),
        "la salida del bloque: {:?}",
        bloque.salida
    );

    // Y lo que la ventana pinta lleva la salida dentro: es lo que se ve.
    let pintado = terminal.pintado();
    assert!(pintado.contains("hola"), "lo pintado: {pintado:?}");

    // Y lo que el control **enseña**, tambien: entre lo que tocaria pintar y lo
    // que se ha pintado esta `refrescar`, que es donde un terminal se queda con
    // una pantalla vieja sin que nadie se entere.
    let en_pantalla = terminal.en_pantalla().unwrap_or_default();
    assert!(
        en_pantalla.contains("hola"),
        "lo que enseña el control: {en_pantalla:?}"
    );

    // La ventana sigue viva y el fotograma se le puede dar al compositor: un
    // error de protocolo en Wayland cierra la conexion, asi que la prueba de
    // que todo iba bien es que una vuelta mas siga funcionando.
    assert_eq!(terminal.vuelta().expect("sigue viva"), Vuelta::Sigue);
}

/// Deja el guion de las marcas en un fichero temporal y devuelve su ruta.
///
/// Es el mismo `GUION_BASH` que se instalara en `/etc/profile.d`, sin tocar
/// nada de la maquina: lo que prueba el test es el guion de verdad.
fn guion_de_marcas() -> std::path::PathBuf {
    let ruta = std::env::temp_dir().join(format!("lunarterm-rc-{}", std::process::id()));
    std::fs::write(&ruta, lunarterm::interprete::GUION_BASH).expect("el guion de las marcas");
    ruta
}

/// Da vueltas al bucle del terminal hasta que se cumpla lo que se pide.
///
/// Treinta segundos: hay que esperar a sway, a la pty, a bash y al hilo de
/// render, y en una maquina cargada cada uno va a su ritmo.
fn esperar(terminal: &mut Terminal, condicion: impl Fn(&Terminal) -> bool) {
    let empezo = Instant::now();
    while !condicion(terminal) {
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "la condicion no se cumplio"
        );
        assert_eq!(
            terminal.vuelta().expect("la ventana y la pty siguen vivas"),
            Vuelta::Sigue,
            "el terminal se cerro antes de tiempo"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
