//! **Un control de LunUI pintado dentro de una ventana de verdad**, y pulsado.
//!
//! Es el gemelo de `panel_con_ferroui.rs` para la otra concha: la aplicacion se
//! arranca sobre la plataforma de LunUI, se le pide una **ventana** con
//! [`lunui::sistema::montar_ventana`], se le cuelga un boton y lo que pinta
//! Vello acaba en sway. Lo que esto prueba, y que no probaba ninguno de los
//! otros, es que **el mismo techo sirve para las dos conchas**: el panel y la
//! ventana entran por el mismo `ITopLevelImpl`.
//!
//! Binario aparte, como los demas que montan aplicacion: una aplicacion y una
//! plataforma son de proceso.

mod comun;

use comun::aplicacion;
use comun::raton::{apuntar_en_la_ventana, RatonVirtual};
use comun::Sway;
use ferroui_base::media::Color;
use ferroui_base::threading::Dispatcher;
use ferroui_base::Thickness;
use ferroui_controls::Control;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Cuantos pixeles del fotograma estan a menos de `tolerancia` de `color`.
/// El fotograma viene en BGRA, que es el formato que pide `wl_shm`.
fn cuantos(pixeles: &[u8], color: Color, tolerancia: i32) -> usize {
    let cerca = |a: u8, b: u8| i32::from(a).abs_diff(i32::from(b)) as i32 <= tolerancia;
    pixeles
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| cerca(p[2], color.r) && cerca(p[1], color.g) && cerca(p[0], color.b))
        .count()
}

/// Un boton de LunUI dentro de una ventana: se pinta con los colores de
/// Eclipse, el compositor acepta el fotograma y un clic de verdad lo pulsa.
#[test]
fn un_boton_de_lunui_se_pinta_y_se_pulsa_en_la_ventana() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El raton, antes que la ventana y ya puesto encima: hasta que el
    // compositor no anuncia la capacidad no hay a quien mandar los clics.
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    // La aplicacion vive en el hilo de la interfaz, que aqui es el del test.
    let _ambito = aplicacion::arrancar();

    let montada =
        lunui::sistema::montar_ventana("lunui-test", 800, 600).expect("sway acepta la ventana");
    let (ancho, alto) = montada.ventana().borrow().medida();
    assert!(ancho > 0 && alto > 0, "la ventana mide {ancho}x{alto}");

    let boton = aplicacion::boton("Aceptar");
    boton.set_margin(Thickness::uniform(4.0));
    let pulsado = Rc::new(Cell::new(0u32));
    {
        let pulsado = pulsado.clone();
        boton.click(move |_, _| pulsado.set(pulsado.get() + 1));
    }
    montada
        .raiz
        .set_content(Some(Control::boxed(boton.clone().upcast::<Control>())));

    // El reloj de dibujo es de fondo, asi que el fotograma no esta listo al
    // volver: se deja correr el despachador hasta que la superficie tenga uno.
    let empezo = Instant::now();
    while !montada.techo().superficie().hay_fotograma() {
        Dispatcher::ui_thread().run_jobs(None);
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "el hilo de render no entrego ningun fotograma"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let (medida, fondo, placa, texto) = montada
        .techo()
        .superficie()
        .mirar_fotograma(|f| {
            (
                f.medida,
                cuantos(&f.pixeles, lunui::tecno::FONDO, 2),
                cuantos(&f.pixeles, lunui::tecno::PLACA, 2),
                cuantos(&f.pixeles, lunui::tecno::TEXTO, 2),
            )
        })
        .expect("acaba de decir que lo tenia");
    assert_eq!(medida.width, ancho as i32);
    assert_eq!(medida.height, alto as i32);
    assert!(
        fondo > 0 && placa > 0 && texto > 0,
        "la ventana deberia tener fondo, la placa del boton y el texto del tema, \
         y tiene fondo {fondo}, placa {placa} y texto {texto} pixeles"
    );

    // Y el fotograma se le puede dar al compositor sin que nos eche: un error
    // de protocolo en Wayland cierra la conexion, asi que la prueba de que el
    // buffer estaba bien es que la conexion siga viva despues.
    assert!(montada.presentar().expect("el compositor lo acepta"));

    // Ahora el clic, que es lo que dice que la entrada tambien cruza el techo.
    // **Pintar antes no es un adorno**: una superficie sin buffer no esta en la
    // pantalla, y el compositor no le manda ni teclas ni raton.
    let sitio = boton.bounds();
    let x = (sitio.x + sitio.width / 2.0) as u32;
    let y = (sitio.y + sitio.height / 2.0) as u32;
    esperar(&montada, "que la ventana reciba el raton", || {
        montada.ventana().borrow().tiene_puntero()
    });
    // El arnes apunta por realimentacion: ni donde coloca el compositor la
    // ventana ni el marco que le pone son cosas que este test pueda suponer.
    apuntar_en_la_ventana(
        &mut raton,
        &mut montada.ventana().borrow_mut(),
        (x.max(1), y.max(1)),
        (1920, 1080),
    );
    esperar(&montada, "que el boton se sepa apuntado", || {
        boton.is_pointer_over()
    });
    raton.clic();
    esperar(&montada, "que el clic llegue al boton", || {
        pulsado.get() > 0
    });
    assert_eq!(pulsado.get(), 1, "un clic es una pulsacion, no dos");
}

/// Da vueltas al bucle de la ventana hasta que se cumpla lo que se pide.
///
/// Es `atender` lo que se llama, y no solo `bombear`: lo que hace falta es que
/// el raton se reparta y que FerroUI haga su trabajo, que es justo lo que un
/// `lunar*` llama en su bucle.
fn esperar(montada: &lunui::sistema::VentanaMontada, que: &str, condicion: impl Fn() -> bool) {
    let empezo = Instant::now();
    while !condicion() {
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "se acabo el plazo esperando {que}"
        );
        montada.atender(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(10));
    }
}
