//! **Dos ventanas hablándose de verdad**, por el disco y no por un simulacro:
//! el estado de una publica, el de la otra escucha, y lo que hay en medio es
//! el mismo fichero que habrá en la máquina de Moebius.
//!
//! Está en `tests/` y no dentro de la lib a propósito: lo que prueba es que
//! **dos estados que no se conocen** acaban diciendo lo mismo, y eso no es un
//! test de ninguno de los dos.

use helios::escena::{Elemento, Escena};
use helios::estado::Estado;

fn escena(canal: &str, con_traza: bool) -> Escena {
    let mut elementos = vec![Elemento {
        tipo: "campo".into(),
        x: 0.0,
        y: 0.0,
        ancho: 200.0,
        alto: 40.0,
        nombre: "n".into(),
        texto: "0".into(),
        canal: canal.into(),
        alfa: 1.0,
        ..Default::default()
    }];
    if con_traza {
        elementos.push(Elemento {
            tipo: "traza".into(),
            x: 0.0,
            y: 50.0,
            ancho: 200.0,
            alto: 100.0,
            canal: canal.into(),
            alfa: 1.0,
            ..Default::default()
        });
    }
    Escena {
        titulo: "c".into(),
        ancho: 200,
        alto: 160,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos,
    }
}

#[test]
fn lo_que_dice_una_ventana_le_llega_a_la_otra() {
    let d = std::env::temp_dir().join(format!("helios-dos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    // SAFETY: este fichero de tests tiene un solo test, así que nadie más de
    // este proceso mira esta variable.
    unsafe { std::env::set_var("HELIOS_CANALES", &d) };

    let a = escena("cuenta", false);
    let b = escena("cuenta", true);
    let mut uno = Estado::nueva(&a);
    let mut otra = Estado::nueva(&b);

    // Recién abiertas, ninguna dice nada: una ventana no pisa lo que haya en
    // el canal hasta que alguien la usa.
    assert!(uno.por_publicar().is_empty());
    assert!(!otra.escucha_los_canales());

    // En la primera se escriben tres números.
    let tecla = |v: &str| Elemento {
        tipo: "boton".into(),
        accion: "escribe".into(),
        destino: "n".into(),
        valor: v.into(),
        ..Default::default()
    };
    for v in ["1", " ", "5", " ", "2"] {
        uno.pulsa(&tecla(v));
    }
    // Lo que tiene que decir, se dice: eso lo hace la ventana, no el estado.
    for (canal, texto) in uno.por_publicar() {
        helios::canal::publica(&canal, &texto).unwrap();
        uno.publicado(&canal, &texto);
    }

    // Y a la otra le llega, sin que nadie las haya presentado.
    assert!(otra.escucha_los_canales());
    assert_eq!(otra.rellena("{n}"), "1 5 2");
    assert_eq!(otra.canal("cuenta"), Some("1 5 2"));
    // Lo que llega no se vuelve a publicar: si no, las dos se estarían
    // rebotando el mismo texto para siempre.
    assert!(otra.por_publicar().is_empty());
    // Y sin nada nuevo, escuchar no cambia nada ni cuesta una lectura.
    assert!(!otra.escucha_los_canales());

    // Una tercera ventana que abre AHORA se encuentra lo que ya se dijo.
    let mut tarde = Estado::nueva(&escena("cuenta", true));
    assert!(tarde.escucha_los_canales());
    assert_eq!(tarde.rellena("{n}"), "1 5 2");

    let _ = std::fs::remove_dir_all(&d);
}
