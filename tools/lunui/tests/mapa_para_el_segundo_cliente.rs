//! **La segunda ventana que se abre tambien escribe.**
//!
//! El fallo que prueba, que se vio en LunarTerm y valia para todo el
//! escritorio: el primer programa que se abria escribia, y los de despues
//! salian con su indicador y **se tragaban las teclas en silencio**.
//!
//! La causa no estaba en el foco ni en el compositor, sino en como se leia el
//! mapa del teclado. El `wl_keyboard.keymap` llega como un descriptor de
//! fichero, y pasar un descriptor por el socket **lo duplica**: la copia
//! comparte la posicion de lectura con la del compositor y con la de todos los
//! demas clientes. Asi que el primero que lo leyera con `read` dejaba el cursor
//! al final y el siguiente se encontraba el fichero agotado; sin mapa no se
//! sabe que tecla es cual, y lo unico honesto que puede hacer el cliente es
//! callarse. Leyendo con `pread`, que no mira ni mueve el cursor, le llega
//! entero a todo el mundo.
//!
//! Medido antes de arreglarlo, con tres clientes seguidos en este mismo sway:
//! el primero leia los 65 745 bytes del mapa y el segundo y el tercero
//! contestaban «failed to fill whole buffer»; con `pread`, los tres enteros.
//!
//! Por eso el test abre **dos** ventanas y teclea en la segunda. Con una sola
//! no se ve nada: el fallo es justo el de no ser el primero.

mod comun;

use comun::teclado::TecladoVirtual;
use comun::Sway;
use lunui::plataforma::Tecla;
use lunui::ventana::Ventana;
use std::time::{Duration, Instant};

/// Da vueltas a la cola de la ventana hasta que `condicion` se cumpla.
fn esperar(ventana: &mut Ventana, que: &str, mut condicion: impl FnMut(&mut Ventana) -> bool) {
    let empezo = Instant::now();
    while !condicion(ventana) {
        assert!(
            empezo.elapsed() < Duration::from_secs(20),
            "no llego a pasar: {que}"
        );
        ventana.bombear(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Abre una ventana y la deja pintada, que es lo que hace falta para que el
/// compositor le de el teclado: **una superficie sin buffer no recibe teclas**.
fn ventana_pintada(titulo: &str) -> Ventana {
    let mut ventana = Ventana::abrir(titulo, 320, 240).expect("sway acepta la ventana");
    ventana
        .pintar(|lienzo, _, _| lienzo.fill(0))
        .expect("el primer fotograma");
    ventana
}

/// Lo tecleado llega a la **segunda** ventana del proceso, con su letra.
#[test]
fn el_segundo_cliente_tambien_tiene_mapa() {
    let Some(sway) = Sway::levantar(15) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El teclado, antes que las ventanas: hasta que el compositor no anuncia la
    // capacidad no hay a quien mandarle las teclas.
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    // La primera ventana es la que antes se llevaba el mapa entero. Se queda
    // abierta a proposito: lo que se mide es ser el segundo, no ser el unico.
    let mut primera = ventana_pintada("lunui-primera");
    esperar(&mut primera, "el foco de teclas de la primera", |v| {
        v.tiene_foco_de_teclas()
    });

    // Y la segunda, que en sway se lleva el foco por ser la ultima en abrirse.
    let mut segunda = ventana_pintada("lunui-segunda");
    esperar(&mut segunda, "el foco de teclas de la segunda", |v| {
        v.tiene_foco_de_teclas()
    });

    // 39 es `KEY_SEMICOLON`: la tecla que en un teclado español lleva la `ñ`.
    // Es la letra que **no se puede adivinar** por el codigo de la tecla, asi
    // que si sale es que el mapa llego de verdad.
    teclado.teclear(39);

    let empezo = Instant::now();
    let mut escrito = String::new();
    while escrito.is_empty() {
        for tecla in segunda.eventos_de_teclas() {
            if let Tecla::Pulsa { texto: Some(t), .. } = tecla {
                escrito.push_str(&t);
            }
        }
        assert!(
            empezo.elapsed() < Duration::from_secs(20),
            "no llego a pasar: la segunda ventana recibe la tecla con su letra"
        );
        segunda.bombear(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(escrito, "ñ", "lo que escribio la segunda ventana");
}
