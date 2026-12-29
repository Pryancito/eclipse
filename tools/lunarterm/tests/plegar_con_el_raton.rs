//! **Plegar un bloque pulsando en su cabecera**, con un raton de verdad.
//!
//! Es lo ultimo que le faltaba a la idea de Wave: cada orden es un bloque y el
//! bloque **se pliega**. Hasta ahora se plegaba por codigo (`--plegar` y
//! `Vista::alternar`); aqui se pliega como lo va a hacer Moebius, pulsando.
//!
//! Lo que prueba y no prueba ningun otro: que el clic **llega a la ventana con
//! su posicion**, que el terminal lo convierte en el bloque que hay debajo
//! (`ventana::bloque_pulsado`, con la caja que FerroUI mide para esa fila) y
//! que el resumen que queda en su sitio **tambien se pulsa** para desplegarlo.
//! El reparto es nuestro a proposito: dentro de una ventana, ningun control de
//! FerroUI llega a tener el raton encima (ver `bloque_pulsado`).
//!
//! Binario aparte, como los otros tres de ventana: una aplicacion y una
//! plataforma de FerroUI son del proceso.

mod comun;

use comun::raton::RatonVirtual;
use comun::teclado::TecladoVirtual;
use comun::Sway;
use lunarterm::bloques::Fase;
use lunarterm::motor::{Ajustes, Tamano};
use lunarterm::ventana::{Terminal, Vuelta};
use std::time::{Duration, Instant};

/// La pantalla de sway sin pantalla, la que pone el arnes: las extensiones que
/// pide `motion_absolute` son las de ELLA, no las de la ventana.
const PANTALLA: (u32, u32) = (1920, 1080);

/// Los codigos de evdev de lo que se teclea.
mod teclas {
    pub const S: u32 = 31;
    pub const E: u32 = 18;
    pub const Q: u32 = 16;
    pub const ESPACIO: u32 = 57;
    pub const UNO: u32 = 2;
    pub const TRES: u32 = 4;
    pub const ENTRAR: u32 = 28;
}

/// Se corre `seq 1 3`, se pulsa en la fila de la orden y el bloque se pliega en
/// una linea; se pulsa en esa linea y vuelve a abrirse.
#[test]
fn un_clic_en_la_cabecera_pliega_el_bloque_y_otro_lo_despliega() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(33) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El raton y el teclado, antes que la ventana: hasta que el compositor no
    // anuncia la capacidad no hay a quien mandarle nada.
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    // Y ya puesto encima, como en los tests de LunUI: las extensiones de
    // `motion_absolute` son **las de la pantalla**, no las de la ventana.
    raton.mover_a(960, 540, PANTALLA.0, PANTALLA.1);
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    Terminal::arrancar_la_aplicacion();
    let guion = std::env::temp_dir().join(format!("lunarterm-rc-{}", std::process::id()));
    std::fs::write(&guion, lunarterm::interprete::GUION_BASH).expect("el guion de las marcas");
    let mut terminal = Terminal::abrir(
        "LunarTerm plegando",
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

    esperar(&mut terminal, "la ventana coge el teclado", |t| {
        t.montada().ventana().borrow().tiene_foco_de_teclas()
    });
    esperar(&mut terminal, "bash saca su primer indicador", |t| {
        !t.motor().registro().bloques().is_empty()
    });

    // `seq 1 3`: tres lineas de salida, que es lo que se tiene que esconder.
    for codigo in [
        teclas::S,
        teclas::E,
        teclas::Q,
        teclas::ESPACIO,
        teclas::UNO,
        teclas::ESPACIO,
        teclas::TRES,
        teclas::ENTRAR,
    ] {
        teclado.teclear(codigo);
    }
    esperar(&mut terminal, "el bloque se cierra con su codigo", |t| {
        t.motor()
            .registro()
            .bloques()
            .iter()
            .any(|b| b.fase == Fase::Terminado && b.codigo == Some(0))
    });
    esperar(&mut terminal, "la salida sale en pantalla", |t| {
        t.pintado().contains('3')
    });

    // La fila de la orden es la unica pulsable del bloque, y hay una sola: la
    // ventana la enseña con la placa del tema debajo.
    let fila = terminal
        .en_color()
        .iter()
        .position(|f| f.plegable.is_some())
        .expect("la cabecera del bloque");
    // **Donde esta la fila lo dice FerroUI**, no una division: el alto de una
    // linea sale de la fuente y la ventana que da un compositor de mosaico es
    // la pantalla entera, asi que `alto / filas` da un punto que no esta ni
    // cerca. Se deja correr el bucle hasta que este medida.
    esperar(&mut terminal, "FerroUI mide la cabecera", |t| {
        t.donde_esta_la_fila(fila)
            .is_some_and(|(_, _, an, al)| an > 0.0 && al > 0.0)
    });
    let (x0, y0, ancho_fila, alto_fila) = terminal
        .donde_esta_la_fila(fila)
        .expect("acaba de decir que la tenia");
    // **Mover de verdad y esperar a estar dentro antes de pulsar**: un
    // `motion_absolute` al punto donde el raton ya esta no manda nada, y el
    // clic que va detras tampoco llega.
    // **De la ventana a la pantalla**: `motion_absolute` va en coordenadas de
    // la PANTALLA y las cajas de las filas van en las de la superficie, que no
    // empieza donde empieza la pantalla (sway le pone marco al servidor: aqui
    // salen 2 px a la izquierda y 25 arriba). La diferencia no se puede
    // preguntar, asi que se deduce: el raton esta en un punto conocido de la
    // pantalla, y el terminal dice en que punto de la ventana cayo. Sin esto,
    // el clic en la fila 0 cae en la barra del titulo y el puntero SALE de la
    // ventana.
    esperar(&mut terminal, "el puntero entra en la ventana", |t| {
        t.donde_esta_el_raton().is_some()
    });
    let (rx, ry) = terminal
        .donde_esta_el_raton()
        .expect("acaba de decir que si");
    let desvio = (960.0 - rx, 540.0 - ry);
    let x = (x0 + ancho_fila / 2.0 + desvio.0) as u32;
    let y = (y0 + alto_fila / 2.0 + desvio.1) as u32;

    // **Mover de verdad y esperar a estar dentro antes de pulsar**: un
    // `motion_absolute` al punto donde el raton ya esta no manda nada, y el
    // clic que va detras tampoco llega.
    raton.mover_a(x.max(1), y.max(1), PANTALLA.0, PANTALLA.1);
    esperar(&mut terminal, "el raton llega encima de la cabecera", |t| {
        t.donde_esta_el_raton().is_some_and(|(px, py)| {
            (px - (x0 + ancho_fila / 2.0)).abs() < 2.0 && (py - (y0 + alto_fila / 2.0)).abs() < 2.0
        })
    });

    let plegados_antes = terminal.vista().cuantos_plegados();
    raton.clic();
    esperar(&mut terminal, "el clic pliega el bloque", |t| {
        t.pintado().contains("\u{25b8} ")
    });
    assert_eq!(
        terminal.vista().cuantos_plegados(),
        plegados_antes + 1,
        "un clic, un bloque plegado"
    );
    let plegado = terminal.pintado();
    assert!(
        plegado.contains("seq 1 3") && plegado.contains("lineas"),
        "la linea de resumen: {plegado:?}"
    );

    // Y el resumen tambien se pulsa: es como se despliega.
    raton.clic();
    esperar(&mut terminal, "el segundo clic lo despliega", |t| {
        !t.pintado().contains("▸ ")
    });
    assert_eq!(
        terminal.vista().cuantos_plegados(),
        plegados_antes,
        "y vuelve a estar como estaba"
    );

    assert_eq!(terminal.vuelta().expect("sigue viva"), Vuelta::Sigue);
}

/// Da vueltas al bucle del terminal hasta que se cumpla lo que se pide.
///
/// Noventa segundos: hay que esperar a sway, a la pty, a bash y al hilo de
/// render, y con la maquina cargada cada uno va a su ritmo.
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
