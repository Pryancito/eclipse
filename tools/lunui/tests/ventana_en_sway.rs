//! **Una ventana de verdad dentro de sway**: que la abra, que la decore el
//! servidor, que la pinte y que escriba.
//!
//! Lo que esto comprueba no es que nuestras llamadas esten bien escritas, sino
//! que **un compositor de verdad las acepta**: sway sirve `xdg-shell` y
//! `zxdg_decoration_manager_v1`, que son los dos protocolos de los que vive
//! [`lunui::ventana`]. Un simulacro de servidor diria que si a cualquier cosa.
//!
//! Va aparte de los tests del panel porque cada fichero de test es un binario
//! y porque estos tocan el entorno del proceso (`WAYLAND_DISPLAY`), asi que
//! corren en serie.

mod comun;

use comun::raton::{apuntar_en_la_ventana, RatonVirtual};
use comun::teclado::TecladoVirtual;
use comun::Sway;
use lunui::plataforma::{Boton, Puntero, Tecla};
use lunui::ventana::{Marco, Ventana};
use std::time::{Duration, Instant};

/// Sway acepta la ventana, la configura y dice cuanto mide.
#[test]
fn sway_abre_la_ventana_y_la_configura() {
    let Some(sway) = Sway::levantar(10) else {
        return;
    };
    sway.apuntar_el_entorno();

    let ventana = Ventana::abrir("lunui-test", 800, 600).expect("sway acepta la ventana");

    let (ancho, alto) = ventana.medida();
    assert!(ancho > 0 && alto > 0, "la ventana mide {ancho}x{alto}");
    // Sway es un compositor **de mosaico**: a una ventana sola le da la
    // pantalla entera (1920x1080 menos nada), asi que lo que vuelve NO es lo
    // que se pidio, y eso es justo lo que hay que aguantar. Lo que importa es
    // que la medida es la que el compositor dijo y no la que nos inventamos.
    assert!(
        ancho >= 64 && alto >= 64,
        "una ventana nunca baja del minimo: {ancho}x{alto}"
    );
    assert!(!ventana.cerrada(), "nadie ha pedido cerrarla");
}

/// El marco lo pinta **el servidor**: es lo que Eclipse quiere, y sway sirve el
/// protocolo que hace falta.
#[test]
fn el_marco_lo_pinta_el_servidor() {
    let Some(sway) = Sway::levantar(11) else {
        return;
    };
    sway.apuntar_el_entorno();

    let ventana = Ventana::abrir("lunui-test", 400, 300).expect("sway acepta la ventana");
    assert_eq!(
        ventana.marco(),
        Marco::DelServidor,
        "sway sirve zxdg_decoration_manager_v1, asi que el marco es suyo"
    );
}

/// La ventana se pinta: el buffer de memoria compartida llega al compositor.
#[test]
fn la_ventana_se_pinta() {
    let Some(sway) = Sway::levantar(12) else {
        return;
    };
    sway.apuntar_el_entorno();

    let mut ventana = Ventana::abrir("lunui-test", 320, 240).expect("sway acepta la ventana");
    let (ancho, alto) = ventana.medida();

    let mut pintados = 0usize;
    ventana
        .pintar(|lienzo, a, b| {
            assert_eq!(
                (a, b),
                (ancho, alto),
                "el buffer mide lo que dijo la medida"
            );
            // BGRA premultiplicado: un naranja opaco de Eclipse.
            for pixel in lienzo.as_chunks_mut::<4>().0 {
                *pixel = [0x12, 0x7a, 0xd9, 0xff];
            }
            pintados = lienzo.len() / 4;
        })
        .expect("el buffer se reserva y se entrega");
    assert_eq!(pintados, (ancho * alto) as usize);

    // Y una segunda vez, que es la que usa el pool ya reservado en vez de pedir
    // memoria otra vez: es el camino de todos los fotogramas menos el primero.
    ventana
        .pintar(|lienzo, _, _| lienzo.fill(0))
        .expect("el segundo fotograma reusa el pool");
    ventana.bombear(false).expect("la conexion sigue viva");
}

/// Lo que se teclea llega a la ventana, con la ñ, **y solo despues del foco**.
#[test]
fn lo_que_se_teclea_llega_a_la_ventana() {
    let Some(sway) = Sway::levantar(13) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El teclado, antes que la ventana: hasta que el compositor no anuncia que
    // hay teclado no hay a quien mandarle las teclas.
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");
    let mut ventana = Ventana::abrir("lunui-test", 640, 480).expect("sway acepta la ventana");

    // **Hay que pintar antes de esperar el foco.** Una superficie sin buffer
    // no esta mapeada, y a lo que no esta en la pantalla el compositor no le da
    // el teclado: la espera se agotaba aqui sin ningun error que mirar.
    ventana
        .pintar(|lienzo, _, _| lienzo.fill(0))
        .expect("el primer fotograma");

    // Una ventana no pide el teclado en exclusiva como un cajetin: lo recibe
    // porque tiene el foco. Hay que esperar a que el compositor lo diga.
    esperar(&mut ventana, "el foco de teclas de la ventana", |v| {
        v.tiene_foco_de_teclas()
    });
    assert!(ventana.tiene_teclado(), "y con su mapa leido");
    // El `Foco(true)` tiene que haber salido tambien como evento, que es por
    // donde se entera quien pinta.
    let foco = ventana.eventos_de_teclas();
    assert!(
        foco.contains(&Tecla::Foco(true)),
        "el foco de teclas se cuenta como evento: {foco:?}"
    );

    // 39 es `KEY_SEMICOLON`: la tecla que en un teclado español lleva la `ñ`.
    // Es la letra que adivinar la tecla por su codigo **no puede dar**.
    teclado.teclear(39);
    esperar(&mut ventana, "el foco de teclas de la ventana", |v| {
        v.tiene_foco_de_teclas()
    });
    let eventos = esperar_teclas(&mut ventana);

    let escrito: String = eventos
        .iter()
        .filter_map(|tecla| match tecla {
            Tecla::Pulsa { texto, .. } => texto.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(escrito, "ñ", "lo tecleado: {eventos:?}");
    // Y la suelta tambien llega, que es lo que un atajo necesita para saber que
    // la tecla ya no esta pulsada.
    assert!(
        eventos.iter().any(|t| matches!(t, Tecla::Suelta { .. })),
        "falta la suelta: {eventos:?}"
    );
}

/// Un clic del raton llega a la ventana, con su boton y su posicion.
///
/// Para un terminal esto no es un adorno: seleccionar con el raton y plegar un
/// bloque pulsando su resumen son las dos cosas que se hacen con el.
#[test]
fn un_clic_llega_a_la_ventana() {
    let Some(sway) = Sway::levantar(14) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El raton, antes que la ventana, por lo mismo que el teclado: hasta que el
    // compositor no anuncia la capacidad no hay objeto al que mandar el clic.
    // Y **ya puesto encima**: sway anuncia la capacidad de puntero cuando hay
    // raton, y un cliente que aparece despues de un clic no lo recibe. En un
    // escritorio el raton ya esta ahi; aqui hay que ponerlo antes.
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el raton virtual");
    raton.mover_a(960, 540, 1920, 1080);
    let mut ventana = Ventana::abrir("lunui-test", 640, 480).expect("sway acepta la ventana");
    ventana
        .pintar(|lienzo, _, _| lienzo.fill(0))
        .expect("el primer fotograma");
    esperar(&mut ventana, "que la ventana reciba el raton", |v| {
        v.tiene_puntero()
    });
    // Y hasta que el raton este **encima de la ventana**, que es otra cosa: la
    // capacidad dice que hay raton, el `Entra` dice que apunta aqui. Un boton
    // pulsado antes de eso se pierde, medido: llega el `Entra` y la pulsacion
    // no aparece nunca.
    //
    // Entrar es cosa del arnes y no de este test, porque **donde cae la ventana
    // depende del compositor**: apuntar al centro de la pantalla y dar por
    // hecho que cae dentro funciona aqui y no tiene por que funcionar en otra
    // configuracion. `entrar_en_la_ventana` prueba puntos hasta que el
    // compositor dice que el raton esta encima, y de paso devuelve el desfase.
    // **El raton tiene que MOVERSE de verdad**: pedir el mismo punto en el que
    // ya esta no manda nada, y medido aqui, el clic que va detras tampoco
    // llega. Asi que el punto del clic es otro, no el de la entrada: el centro
    // de la ventana, ya en sus coordenadas.
    let (ancho, alto) = ventana.medida();
    apuntar_en_la_ventana(
        &mut raton,
        &mut ventana,
        (ancho / 2, alto / 2),
        (1920, 1080),
    );
    raton.clic();

    let eventos = esperar_puntero(&mut ventana);
    assert!(
        eventos.iter().any(|e| matches!(
            e,
            Puntero::Pulsa {
                boton: Boton::Izquierdo,
                ..
            }
        )),
        "falta la pulsacion: {eventos:?}"
    );
    assert!(
        eventos.iter().any(|e| matches!(
            e,
            Puntero::Suelta {
                boton: Boton::Izquierdo,
                ..
            }
        )),
        "y la suelta, que es la que cierra un clic: {eventos:?}"
    );
}

/// Da vueltas a la cola hasta que se cumpla lo que se pide, o se acabe el
/// plazo. Veinte segundos, que es lo que ya se le da a sway en los demas
/// tests: un compositor sin pantalla en una maquina cargada va a su ritmo.
fn esperar(ventana: &mut Ventana, que: &str, condicion: impl Fn(&Ventana) -> bool) {
    let empezo = Instant::now();
    while !condicion(ventana) {
        assert!(
            empezo.elapsed() < Duration::from_secs(20),
            "se acabo el plazo esperando {que}"
        );
        ventana.bombear(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Espera a que haya teclas y se las lleva todas.
///
/// Una pulsacion son **dos** eventos (la pulsa y la suelta) y pueden llegar en
/// dos vueltas distintas de la cola, asi que no vale con parar en el primero:
/// se sigue dando vueltas hasta que llegue la suelta.
fn esperar_teclas(ventana: &mut Ventana) -> Vec<Tecla> {
    let empezo = Instant::now();
    let mut juntadas = Vec::new();
    loop {
        juntadas.extend(ventana.eventos_de_teclas());
        if juntadas.iter().any(|t| matches!(t, Tecla::Suelta { .. })) {
            return juntadas;
        }
        assert!(
            empezo.elapsed() < Duration::from_secs(20),
            "no llego ninguna tecla: {juntadas:?}"
        );
        ventana.bombear(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Espera a que el raton haya hecho algo y se lo lleva todo, hasta la suelta.
fn esperar_puntero(ventana: &mut Ventana) -> Vec<Puntero> {
    let empezo = Instant::now();
    let mut juntados = Vec::new();
    loop {
        juntados.extend(ventana.eventos_del_puntero());
        if juntados.iter().any(|e| matches!(e, Puntero::Suelta { .. })) {
            return juntados;
        }
        assert!(
            empezo.elapsed() < Duration::from_secs(20),
            "no llego ningun clic: {juntados:?}"
        );
        ventana.bombear(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(20));
    }
}
