//! **La rejilla sigue a la ventana, y bash se entera.**
//!
//! Lo que prueba, de punta a punta y dentro de un compositor de verdad: la
//! ventana mide lo que mide → se mide **una letra ya puesta** → eso da filas y
//! columnas → `Term::resize` y, lo que de verdad importa, el `TIOCSWINSZ` de la
//! pty → bash recibe su `SIGWINCH` y **su `$COLUMNS` cambia**.
//!
//! El ultimo paso es el unico que cierra el camino. Que la rejilla de dentro
//! diga 158 columnas no sirve de nada si el programa que dibuja sigue creyendo
//! que tiene 80: eso es exactamente lo que se veia antes de esta tanda, con
//! `vim` y `htop` pintando para una pantalla que no era la que habia.
//!
//! Aqui no hay nadie que arrastre el borde de una ventana, asi que la ventana
//! se cambia **cambiando la medida de la salida** por el IPC de sway: como es
//! un compositor de mosaico, la ventana la sigue.
//!
//! Binario aparte, como los otros tres tests de ventana: una aplicacion y una
//! plataforma de FerroUI son del proceso.

mod comun;

use comun::Sway;
use lunarterm::motor::{Ajustes, Tamano};
use lunarterm::ventana::{Terminal, Vuelta};
use std::time::{Duration, Instant};

/// La medida de la salida al arrancar, la que pone la configuracion del arnes.
const ANCHA: (u32, u32) = (1920, 1080);
/// Y a la que se cambia a mitad del test. Mas estrecha y mas baja, para que
/// cambien las dos cosas.
const ESTRECHA: (u32, u32) = (1280, 720);

/// Da vueltas al bucle hasta que `condicion` se cumpla, y si no dice **que**
/// esperaba: una espera agotada con un mensaje generico no señala a nada.
fn esperar(
    terminal: &mut Terminal,
    que: &str,
    mut condicion: impl FnMut(&mut Terminal) -> bool,
) -> bool {
    let empezo = Instant::now();
    while empezo.elapsed() < Duration::from_secs(90) {
        match terminal.vuelta().expect("la vuelta del bucle") {
            Vuelta::Sigue => {}
            otra => panic!("la ventana se fue ({otra:?}) esperando: {que}"),
        }
        if condicion(terminal) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    false
}

/// Lo que bash contesta a un `echo`, buscado entre las lineas de la pantalla:
/// la linea que es **solo** un numero. El eco de la propia orden no lo es.
fn numero_en_pantalla(terminal: &Terminal) -> Option<usize> {
    terminal
        .pintado()
        .lines()
        .filter_map(|l| l.trim().parse::<usize>().ok())
        .next_back()
}

#[test]
fn la_rejilla_sigue_a_la_ventana_y_bash_se_entera() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(34) else {
        return;
    };
    sway.apuntar_el_entorno();

    Terminal::arrancar_la_aplicacion();

    // Con `-i`, que es como corre un terminal de verdad: hace falta para que
    // bash tenga `$COLUMNS` puesta y la vuelva a calcular con cada `SIGWINCH`.
    let mut terminal = Terminal::abrir(
        "rejilla",
        Ajustes {
            interprete: Some(("/bin/bash".into(), vec!["-i".into()])),
            // Se pide una rejilla pequeña **a proposito**: lo que se mira es
            // que la ventana la agrande, asi que si no pasara nada el test
            // tendria 24x80 y se caeria.
            tamano: Tamano::nuevo(24, 80),
            ..Ajustes::default()
        },
    )
    .expect("la ventana abre");

    // 1. La ventana es la pantalla entera (sway es de mosaico), asi que la
    //    rejilla tiene que salir mucho mas ancha que las 80 columnas pedidas.
    assert!(
        esperar(&mut terminal, "la rejilla se reparte con la ventana", |t| {
            t.motor().tamano().columnas > 100
        }),
        "no llego a pasar: la rejilla se reparte con la ventana"
    );
    let ancha = terminal.motor().tamano();
    let celda = terminal
        .medida_de_la_celda()
        .expect("la letra ya esta medida");

    // Y la cuenta cuadra con lo que mide la ventana de verdad, no con un 9x18
    // inventado: a lo sumo una columna de diferencia por el redondeo.
    let columnas_de_la_ventana = (f64::from(ANCHA.0) / celda.ancho).floor() as usize;
    assert!(
        ancha.columnas.abs_diff(columnas_de_la_ventana) <= 1,
        "la rejilla dice {} columnas y en la ventana caben {columnas_de_la_ventana}",
        ancha.columnas
    );

    // 2. Y bash tiene esa misma anchura: aqui es donde se ve que el
    //    `TIOCSWINSZ` llego, y no solo la rejilla de dentro.
    terminal
        .escribir_en_la_pty(b"echo $COLUMNS\n")
        .expect("se le puede escribir a la pty");
    assert!(
        esperar(&mut terminal, "bash dice la anchura de la ventana", |t| {
            numero_en_pantalla(t) == Some(ancha.columnas)
        }),
        "no llego a pasar: bash dice la anchura de la ventana (dijo {:?}, la rejilla tiene {})",
        numero_en_pantalla(&terminal),
        ancha.columnas
    );

    // 3. Se encoge la salida, y con ella la ventana.
    assert!(
        sway.ordenar(&format!(
            "output HEADLESS-1 mode {}x{}",
            ESTRECHA.0, ESTRECHA.1
        )),
        "sway acepta que se le cambie la medida de la salida"
    );
    assert!(
        esperar(&mut terminal, "la rejilla encoge con la ventana", |t| {
            t.motor().tamano().columnas < ancha.columnas
        }),
        "no llego a pasar: la rejilla encoge con la ventana"
    );
    let estrecha = terminal.motor().tamano();
    assert!(
        estrecha.filas < ancha.filas,
        "la ventana es mas baja y la rejilla tiene las mismas filas ({})",
        estrecha.filas
    );

    // 4. Y bash se entera **otra vez**: esto es lo que prueba que cada cambio
    //    manda su `SIGWINCH`, no solo el primero.
    terminal
        .escribir_en_la_pty(b"echo $COLUMNS\n")
        .expect("se le puede escribir a la pty");
    assert!(
        esperar(&mut terminal, "bash dice la anchura nueva", |t| {
            numero_en_pantalla(t) == Some(estrecha.columnas)
        }),
        "no llego a pasar: bash dice la anchura nueva (dijo {:?}, la rejilla tiene {})",
        numero_en_pantalla(&terminal),
        estrecha.columnas
    );
}
